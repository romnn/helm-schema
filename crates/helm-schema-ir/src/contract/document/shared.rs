//! The inspection format for contracts whose condition trees exceed the flat format's budget.

use std::collections::BTreeSet;

use ahash::AHashMap;
use helm_schema_core::{ApproximationRole, Guard, GuardDnf, Predicate, PredicateKind, ValuesPath};
use serde::{Deserialize, Serialize};

use super::{ContractDocument, ContractUse};

pub(super) fn fits_flat(uses: &[ContractUse]) -> bool {
    const FLAT_GUARD_WORK: usize = 32_768;
    let mut remaining = FLAT_GUARD_WORK;
    uses.iter()
        .flat_map(|claim| claim.condition.disjuncts().iter().flatten())
        .all(|predicate| {
            let size = predicate.syntax_size();
            if size > remaining {
                return false;
            }
            remaining -= size;
            true
        })
}

#[derive(Serialize, Deserialize)]
pub(super) struct SharedDocument {
    pub(super) version: u32,
    predicates: Vec<PredicateNode>,
    conditions: Vec<Vec<Vec<usize>>>,
    uses: Vec<UseRun>,
}

#[derive(Serialize, Deserialize)]
struct UseRun {
    claim: ContractUse,
    conditions: Vec<usize>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PredicateNode {
    True,
    False,
    Guard(Guard),
    Not(usize),
    And(Vec<usize>),
    Or(Vec<usize>),
    Approximate {
        marker: String,
        paths: BTreeSet<ValuesPath>,
        role: Role,
        subset: Option<usize>,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Role {
    Control,
    OutputSelection,
    OutputBranch,
    OutputSide { taken: bool },
}

impl From<ApproximationRole> for Role {
    fn from(role: ApproximationRole) -> Self {
        match role {
            ApproximationRole::Control => Self::Control,
            ApproximationRole::OutputSelection => Self::OutputSelection,
            ApproximationRole::OutputBranch => Self::OutputBranch,
            ApproximationRole::OutputSide { taken } => Self::OutputSide { taken },
        }
    }
}

impl From<Role> for ApproximationRole {
    fn from(role: Role) -> Self {
        match role {
            Role::Control => Self::Control,
            Role::OutputSelection => Self::OutputSelection,
            Role::OutputBranch => Self::OutputBranch,
            Role::OutputSide { taken } => Self::OutputSide { taken },
        }
    }
}

impl SharedDocument {
    pub(super) fn from_uses(uses: &[ContractUse]) -> Option<Self> {
        let mut predicates = PredicateTable::default();
        let mut condition_ids = AHashMap::<&GuardDnf, usize>::new();
        let mut conditions = Vec::new();
        let mut runs: Vec<UseRun> = Vec::new();

        for claim in uses {
            let condition = match condition_ids.entry(&claim.condition) {
                std::collections::hash_map::Entry::Occupied(found) => *found.get(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let condition = claim
                        .condition
                        .disjuncts()
                        .iter()
                        .map(|row| {
                            row.iter()
                                .map(|predicate| predicates.intern(predicate))
                                .collect()
                        })
                        .collect::<Option<Vec<_>>>()?;
                    let id = conditions.len();
                    entry.insert(id);
                    conditions.push(condition);
                    id
                }
            };
            let mut claim = claim.clone();
            claim.condition = GuardDnf::unconditional();
            if let Some(prior) = runs.last_mut()
                && prior.claim == claim
            {
                prior.conditions.push(condition);
            } else {
                runs.push(UseRun {
                    claim,
                    conditions: vec![condition],
                });
            }
        }

        Some(Self {
            version: ContractDocument::VERSION,
            predicates: predicates.nodes,
            conditions,
            uses: runs,
        })
    }

    pub(super) fn into_uses(self) -> Option<Vec<ContractUse>> {
        let Self {
            version: _,
            predicates,
            conditions,
            uses,
        } = self;
        let mut decoded = Vec::with_capacity(predicates.len());
        for predicate in predicates {
            decoded.push(predicate.decode(&decoded)?);
        }
        let conditions = conditions
            .into_iter()
            .map(|rows| {
                let predicates = rows
                    .into_iter()
                    .map(|ids| ids.into_iter().map(|id| decoded.get(id).cloned()).collect())
                    .collect::<Option<Vec<Vec<_>>>>()?;
                Some(GuardDnf::from_disjunction(predicates))
            })
            .collect::<Option<Vec<_>>>()?;
        let mut claims = Vec::new();
        for UseRun {
            claim,
            conditions: ids,
        } in uses
        {
            for id in ids {
                let mut claim = claim.clone();
                claim.condition = conditions.get(id)?.clone();
                claims.push(claim);
            }
        }
        Some(claims)
    }
}

#[derive(Default)]
struct PredicateTable<'a> {
    ids: AHashMap<&'a Predicate, usize>,
    nodes: Vec<PredicateNode>,
}

impl<'a> PredicateTable<'a> {
    fn intern(&mut self, root: &'a Predicate) -> Option<usize> {
        let mut pending = vec![root];
        while let Some(predicate) = pending.pop() {
            if self.ids.contains_key(predicate) {
                continue;
            }
            if let Some(node) = PredicateNode::encode(predicate.kind(), &self.ids) {
                self.ids.insert(predicate, self.nodes.len());
                self.nodes.push(node);
                continue;
            }
            pending.push(predicate);
            match predicate.kind() {
                PredicateKind::And(parts) | PredicateKind::Or(parts) => {
                    pending.extend(parts.iter().rev());
                }
                PredicateKind::Not(child)
                | PredicateKind::Approximate {
                    sound_subset: Some(child),
                    ..
                } => {
                    pending.push(child);
                }
                PredicateKind::True
                | PredicateKind::False
                | PredicateKind::Guard(_)
                | PredicateKind::Approximate {
                    sound_subset: None, ..
                } => return None,
            }
        }
        self.ids.get(root).copied()
    }
}

impl PredicateNode {
    fn encode(kind: PredicateKind<'_>, ids: &AHashMap<&Predicate, usize>) -> Option<Self> {
        let reference = |predicate: &Predicate| ids.get(predicate).copied();
        let children =
            |predicates: &[Predicate]| predicates.iter().map(reference).collect::<Option<Vec<_>>>();
        Some(match kind {
            PredicateKind::True => Self::True,
            PredicateKind::False => Self::False,
            PredicateKind::Guard(guard) => Self::Guard(guard.clone()),
            PredicateKind::Not(child) => Self::Not(reference(child)?),
            PredicateKind::And(parts) => Self::And(children(parts)?),
            PredicateKind::Or(parts) => Self::Or(children(parts)?),
            PredicateKind::Approximate {
                marker,
                paths,
                role,
                sound_subset,
            } => Self::Approximate {
                marker: marker.to_owned(),
                paths: paths.clone(),
                role: role.into(),
                subset: match sound_subset {
                    Some(child) => Some(reference(child)?),
                    None => None,
                },
            },
        })
    }

    fn decode(self, predicates: &[Predicate]) -> Option<Predicate> {
        let reference = |id| predicates.get(id).cloned();
        let children = |ids: Vec<usize>| {
            ids.into_iter()
                .map(reference)
                .collect::<Option<Vec<Predicate>>>()
        };
        Some(match self {
            Self::True => Predicate::True,
            Self::False => Predicate::False,
            Self::Guard(guard) => Predicate::Guard(guard),
            Self::Not(child) => Predicate::Not(reference(child)?),
            Self::And(parts) => Predicate::And(children(parts)?),
            Self::Or(parts) => Predicate::Or(children(parts)?),
            Self::Approximate {
                marker,
                paths,
                role,
                subset,
            } => Predicate::Approximate(
                marker,
                paths,
                role.into(),
                match subset {
                    Some(id) => Some(Box::new(reference(id)?)),
                    None => None,
                },
            ),
        })
    }
}
