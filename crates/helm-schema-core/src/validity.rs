//! Analysis validity beside the guard (ADR 0072 §2, §5).
//!
//! An unknown effect (a `tpl` whose program cannot be decided at the call) is analysed under one
//! atom, `reach ⇒ ok`: `reach` is the path that ran the effect and `ok` the condition under which
//! it changed nothing. The atoms form a hash-consed chain owned by the analysis. A node is the
//! conjunction of its anchor's validity and its own atoms: an effect appends one atom to the
//! current head, and a join anchors at the arms' deepest common node and holds the atoms either
//! arm stated after it. Each node references one anchor, so evaluating a node visits every
//! anchor and atom once. A fact takes the node current when it is recorded and conjoins it once,
//! as one [`crate::Guard::Validity`] atom. Validity never enters a decision, a value or a
//! feasibility query; the generator emits one definition per node and atom and one reference per
//! fact.

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, LazyLock};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::{ConditionalGuard, Predicate, ValuesPath};

/// One node of an analysis-validity chain: its anchor's validity and its own atoms.
#[derive(Clone)]
pub struct Validity(Arc<ValidityNode>);

struct ValidityNode {
    key: u64,
    anchor: Option<Validity>,
    atoms: Vec<ValidityAtom>,
    value_paths: Arc<BTreeSet<ValuesPath>>,
}

/// One unknown effect's atom, `reach ⇒ ok`.
#[derive(Clone)]
pub struct ValidityAtom(Arc<AtomNode>);

struct AtomNode {
    key: u64,
    reach: Predicate,
    exact_reach: bool,
    ok: Option<Predicate>,
    lowered: LoweredEffect,
    value_paths: Arc<BTreeSet<ValuesPath>>,
}

/// An atom's conditions as the seam lowers them. `None` is a condition the seam cannot encode:
/// an unlowerable reach degrades the atom to `ok`; an unlowerable `ok` leaves `¬reach`; with
/// neither the atom is `false`. Each degradation implies the real atom.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct LoweredEffect {
    /// The encoded reach, used only under negation.
    pub reach: Option<ConditionalGuard>,
    /// The encoded write-free condition.
    pub ok: Option<ConditionalGuard>,
}

impl ValidityAtom {
    /// The atom `reach ⇒ ok`: `reach` is a NECESSARY condition of reaching the effect, exact
    /// when `exact_reach`; `ok` is where the effect changes nothing, or `None` when that cannot
    /// be stated (the atom is then `¬reach`). `lower` encodes both conditions for the seam.
    #[must_use]
    pub fn new(
        reach: Predicate,
        exact_reach: bool,
        ok: Option<Predicate>,
        lower: &mut dyn FnMut(&Predicate) -> Option<ConditionalGuard>,
    ) -> Self {
        let (lowered_reach, exact_reach) = match lower(&reach) {
            Some(guard) => (Some(guard), exact_reach),
            None if reach == Predicate::True => (None, exact_reach),
            None => match lower_necessary_reach(&reach, lower) {
                Some(guard) => (Some(guard), false),
                None => (None, exact_reach),
            },
        };
        let lowered = LoweredEffect {
            reach: lowered_reach,
            ok: ok.as_ref().and_then(&mut *lower),
        };
        Self::with_lowered(reach, exact_reach, ok, lowered)
    }

    fn with_lowered(
        reach: Predicate,
        exact_reach: bool,
        ok: Option<Predicate>,
        lowered: LoweredEffect,
    ) -> Self {
        let mut hasher = DefaultHasher::new();
        reach.hash(&mut hasher);
        exact_reach.hash(&mut hasher);
        ok.hash(&mut hasher);
        let mut value_paths = reach.value_paths();
        if let Some(ok) = &ok {
            value_paths.extend(ok.value_paths());
        }
        Self(Arc::new(AtomNode {
            key: hasher.finish(),
            reach,
            exact_reach,
            ok,
            lowered,
            value_paths: Arc::new(value_paths),
        }))
    }

    fn value_paths_arc(&self) -> &Arc<BTreeSet<ValuesPath>> {
        &self.0.value_paths
    }

    /// The structural identity of the atom, stable across runs.
    #[must_use]
    pub fn key(&self) -> u64 {
        self.0.key
    }

    /// The necessary condition of reaching the effect.
    #[must_use]
    pub fn reach(&self) -> &Predicate {
        &self.0.reach
    }

    /// Whether [`Self::reach`] is also sufficient.
    #[must_use]
    pub fn exact_reach(&self) -> bool {
        self.0.exact_reach
    }

    /// Where the effect changes nothing, if that can be stated.
    #[must_use]
    pub fn ok(&self) -> Option<&Predicate> {
        self.0.ok.as_ref()
    }

    /// The atom's conditions as the seam encodes them.
    #[must_use]
    pub fn lowered(&self) -> &LoweredEffect {
        &self.0.lowered
    }

    fn map_value_paths<F>(&self, map: &mut F) -> Self
    where
        F: FnMut(ValuesPath) -> ValuesPath,
    {
        let LoweredEffect { reach, ok } = &self.0.lowered;
        let mapped = Self::with_lowered(
            self.0.reach.clone().map_value_paths(map),
            self.0.exact_reach,
            self.0.ok.clone().map(|ok| ok.map_value_paths(map)),
            LoweredEffect {
                reach: reach.clone().map(|reach| reach.map_value_paths(map)),
                ok: ok.clone().map(|ok| ok.map_value_paths(map)),
            },
        );
        if mapped == *self {
            return self.clone();
        }
        mapped
    }
}

/// Extracts a compact encodable necessary condition implied by `predicate` (`predicate ⇒ result`)
/// when the whole predicate does not lower directly.
///
/// Only simple atomic guards (single-path truthiness / equality checks) are retained, bounded to a
/// few shallowest guards, so validity chains stay small and never expand into exponential `$ref`
/// DAGs during schema validation.
fn lower_necessary_reach(
    predicate: &Predicate,
    lower: &mut dyn FnMut(&Predicate) -> Option<ConditionalGuard>,
) -> Option<ConditionalGuard> {
    const MAX_NECESSARY_GUARDS: usize = 3;
    let mut remaining = 256;
    let mut guards = necessary_reach_guards(predicate, lower, &mut remaining)
        .into_iter()
        .filter(is_simple_reach_guard)
        .collect::<Vec<_>>();
    guards.sort_by_key(|guard| {
        let paths = guard.value_paths();
        let depth = paths
            .iter()
            .map(|path| path.segments().count())
            .min()
            .unwrap_or(usize::MAX);
        (depth, paths.len(), guard.clone())
    });
    guards.truncate(MAX_NECESSARY_GUARDS);
    match guards.len() {
        0 => None,
        1 => guards.into_iter().next(),
        _ => Some(ConditionalGuard::AllOf(Arc::new(guards))),
    }
}

fn is_simple_reach_guard(guard: &ConditionalGuard) -> bool {
    is_simple_leaf_guard(guard) || is_compact_single_path_guard(guard)
}

fn is_simple_leaf_guard(guard: &ConditionalGuard) -> bool {
    match guard {
        ConditionalGuard::Truthy { path: _ }
        | ConditionalGuard::With { path: _ }
        | ConditionalGuard::Eq { path: _, value: _ }
        | ConditionalGuard::NotEq { path: _, value: _ }
        | ConditionalGuard::Absent { path: _ } => true,
        ConditionalGuard::Not(inner) => is_simple_leaf_guard(inner),
        ConditionalGuard::Validity(_)
        | ConditionalGuard::Decision(_)
        | ConditionalGuard::Requirement(_)
        | ConditionalGuard::TypeIs {
            path: _,
            schema_type: _,
        }
        | ConditionalGuard::MatchesPattern {
            path: _,
            pattern: _,
        }
        | ConditionalGuard::MatchesValue {
            path: _,
            pattern: _,
        }
        | ConditionalGuard::CollectionPattern {
            path: _,
            domain: _,
            quantifier: _,
            pattern: _,
        }
        | ConditionalGuard::IntGt { path: _, bound: _ }
        | ConditionalGuard::IntLt { path: _, bound: _ }
        | ConditionalGuard::HasKey { path: _, key: _ }
        | ConditionalGuard::ContainsMemberEquals {
            path: _,
            member: _,
            value: _,
        }
        | ConditionalGuard::ContainsTruthyMember { path: _, member: _ }
        | ConditionalGuard::ContainsEquals { path: _, value: _ }
        | ConditionalGuard::AtMostOneMember { path: _ }
        | ConditionalGuard::MinMembers { path: _, bound: _ }
        | ConditionalGuard::AllOf(_)
        | ConditionalGuard::AnyOf(_) => false,
    }
}

/// Whether `guard` is a small boolean formula of simple leaf guards over a single values path
/// (such as a chart dependency's activation condition `enabled == true ∨ (enabled != false ∧
/// enabled != true)`).
fn is_compact_single_path_guard(guard: &ConditionalGuard) -> bool {
    fn visit(guard: &ConditionalGuard, path: &mut Option<ValuesPath>, nodes: &mut usize) -> bool {
        *nodes += 1;
        if *nodes > 12 {
            return false;
        }
        match guard {
            ConditionalGuard::Truthy { path: current }
            | ConditionalGuard::With { path: current }
            | ConditionalGuard::Eq {
                path: current,
                value: _,
            }
            | ConditionalGuard::NotEq {
                path: current,
                value: _,
            }
            | ConditionalGuard::Absent { path: current } => {
                if let Some(existing) = path.as_ref() {
                    existing == current
                } else {
                    *path = Some(current.clone());
                    true
                }
            }
            ConditionalGuard::Not(inner) => visit(inner, path, nodes),
            ConditionalGuard::AllOf(items) | ConditionalGuard::AnyOf(items) => {
                !items.is_empty() && items.iter().all(|item| visit(item, path, nodes))
            }
            ConditionalGuard::Validity(_)
            | ConditionalGuard::Decision(_)
            | ConditionalGuard::Requirement(_)
            | ConditionalGuard::TypeIs {
                path: _,
                schema_type: _,
            }
            | ConditionalGuard::MatchesPattern {
                path: _,
                pattern: _,
            }
            | ConditionalGuard::MatchesValue {
                path: _,
                pattern: _,
            }
            | ConditionalGuard::CollectionPattern {
                path: _,
                domain: _,
                quantifier: _,
                pattern: _,
            }
            | ConditionalGuard::IntGt { path: _, bound: _ }
            | ConditionalGuard::IntLt { path: _, bound: _ }
            | ConditionalGuard::HasKey { path: _, key: _ }
            | ConditionalGuard::ContainsMemberEquals {
                path: _,
                member: _,
                value: _,
            }
            | ConditionalGuard::ContainsTruthyMember { path: _, member: _ }
            | ConditionalGuard::ContainsEquals { path: _, value: _ }
            | ConditionalGuard::AtMostOneMember { path: _ }
            | ConditionalGuard::MinMembers { path: _, bound: _ } => false,
        }
    }
    let mut path = None;
    let mut nodes = 0;
    visit(guard, &mut path, &mut nodes)
}

fn necessary_reach_guards(
    predicate: &Predicate,
    lower: &mut dyn FnMut(&Predicate) -> Option<ConditionalGuard>,
    remaining: &mut usize,
) -> BTreeSet<ConditionalGuard> {
    if *remaining == 0 {
        return BTreeSet::new();
    }
    *remaining -= 1;
    match predicate.kind() {
        crate::PredicateKind::And(parts) => {
            let mut guards = BTreeSet::new();
            for part in parts {
                guards.extend(necessary_reach_guards(part, lower, remaining));
            }
            guards
        }
        crate::PredicateKind::Or(arms) => {
            if predicate.node_work(16).is_some()
                && let Some(guard) = lower(predicate).filter(is_simple_reach_guard)
            {
                return BTreeSet::from([guard]);
            }
            let Some((first, rest)) = arms.split_first() else {
                return BTreeSet::new();
            };
            let mut common = necessary_reach_guards(first, lower, remaining);
            for arm in rest {
                if common.is_empty() {
                    break;
                }
                let arm_guards = necessary_reach_guards(arm, lower, remaining);
                common.retain(|guard| arm_guards.contains(guard));
            }
            common
        }
        crate::PredicateKind::Guard(_) | crate::PredicateKind::Not(_) => lower(predicate)
            .filter(is_simple_reach_guard)
            .into_iter()
            .collect(),
        crate::PredicateKind::True
        | crate::PredicateKind::False
        | crate::PredicateKind::Approximate {
            marker: _,
            paths: _,
            role: _,
            sound_subset: _,
        } => BTreeSet::new(),
    }
}

impl Validity {
    /// The validity `anchor ∧ atoms`, with the atoms in canonical order.
    #[must_use]
    pub fn new(anchor: Option<Self>, mut atoms: Vec<ValidityAtom>) -> Self {
        atoms.sort_by_key(ValidityAtom::key);
        atoms.dedup_by(|left, right| left == right);
        let mut hasher = DefaultHasher::new();
        anchor.as_ref().map(Self::key).hash(&mut hasher);
        for atom in &atoms {
            atom.key().hash(&mut hasher);
        }
        let value_paths = combine_value_paths(anchor.as_ref(), &atoms);
        Self(Arc::new(ValidityNode {
            key: hasher.finish(),
            anchor,
            atoms,
            value_paths,
        }))
    }

    /// The structural identity of the node, stable across runs.
    #[must_use]
    pub fn key(&self) -> u64 {
        self.0.key
    }

    /// The node this one conjoins its atoms with, if any.
    #[must_use]
    pub fn anchor(&self) -> Option<&Self> {
        self.0.anchor.as_ref()
    }

    /// The atoms this node holds beyond its anchor.
    #[must_use]
    pub fn atoms(&self) -> &[ValidityAtom] {
        &self.0.atoms
    }

    /// Whether both handles are the same node.
    #[must_use]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Whether this node conjoins `other`'s atoms through its anchors, so it implies `other`.
    #[must_use]
    pub fn extends(&self, other: &Self) -> bool {
        self.ancestry().any(|node| node == other)
    }

    /// The distinct nodes among `nodes` that no other one extends: their conjunction is the
    /// conjunction of all of `nodes`.
    #[must_use]
    pub fn strongest<'a>(nodes: impl IntoIterator<Item = &'a Self>) -> Vec<Self> {
        let mut nodes = nodes.into_iter().cloned().collect::<Vec<_>>();
        nodes.sort();
        nodes.dedup();
        nodes
            .iter()
            .filter(|node| {
                !nodes
                    .iter()
                    .any(|other| other != *node && other.extends(node))
            })
            .cloned()
            .collect()
    }

    /// The conjunction of all `nodes` as a single chain node anchored at their deepest common
    /// ancestor, so downstream encoders emit one linear anchor chain instead of overlapping `$ref`
    /// subsets.
    #[must_use]
    pub fn conjoin<'a>(nodes: impl IntoIterator<Item = &'a Self>) -> Option<Self> {
        let strongest = Self::strongest(nodes);
        match strongest.len() {
            0 => None,
            1 => strongest.into_iter().next(),
            _ => {
                let mut common_keys = strongest
                    .first()?
                    .ancestry()
                    .map(Self::key)
                    .collect::<std::collections::HashSet<_>>();
                for node in strongest.iter().skip(1) {
                    let keys = node
                        .ancestry()
                        .map(Self::key)
                        .collect::<std::collections::HashSet<_>>();
                    common_keys.retain(|key| keys.contains(key));
                    if common_keys.is_empty() {
                        break;
                    }
                }
                let anchor = strongest
                    .first()?
                    .ancestry()
                    .find(|node| common_keys.contains(&node.key()))
                    .cloned();
                let anchor_key = anchor.as_ref().map(Self::key);
                let mut atoms = Vec::new();
                for node in &strongest {
                    for ancestor in node.ancestry() {
                        if Some(ancestor.key()) == anchor_key {
                            break;
                        }
                        atoms.extend(ancestor.atoms().iter().cloned());
                    }
                }
                Some(Self::new(anchor, atoms))
            }
        }
    }

    /// This node and its anchors, the node first.
    pub fn ancestry(&self) -> impl Iterator<Item = &Self> {
        std::iter::successors(Some(self), |node| node.anchor())
    }

    /// Rewrites every values path the chain's conditions carry.
    #[must_use]
    pub fn map_value_paths<F>(&self, map: &mut F) -> Self
    where
        F: FnMut(ValuesPath) -> ValuesPath,
    {
        let anchor = self.anchor().map(|anchor| anchor.map_value_paths(map));
        self.map_anchored_paths(anchor, map)
    }

    /// Returns a mapper that reuses mapped chain nodes across a deterministic path rewrite.
    pub fn path_mapper(mut map: impl FnMut(ValuesPath) -> ValuesPath) -> impl FnMut(&Self) -> Self {
        struct MappedNode {
            // The weak reference reserves the allocation address for the cache key.
            _source: std::sync::Weak<ValidityNode>,
            mapped: Validity,
        }

        let mut mapped_nodes = ahash::AHashMap::<*const ValidityNode, MappedNode>::new();
        move |node| {
            let mut pending = Vec::new();
            let mut anchor = None;
            for ancestor in node.ancestry() {
                let key = Arc::as_ptr(&ancestor.0);
                if let Some(entry) = mapped_nodes.get(&key) {
                    anchor = Some(entry.mapped.clone());
                    break;
                }
                pending.push(ancestor);
            }
            for ancestor in pending.into_iter().rev() {
                let mapped = ancestor.map_anchored_paths(anchor, &mut map);
                let source = Arc::downgrade(&ancestor.0);
                mapped_nodes.insert(
                    source.as_ptr(),
                    MappedNode {
                        _source: source,
                        mapped: mapped.clone(),
                    },
                );
                anchor = Some(mapped);
            }
            anchor.unwrap_or_else(|| node.clone())
        }
    }

    fn map_anchored_paths(
        &self,
        anchor: Option<Self>,
        map: &mut impl FnMut(ValuesPath) -> ValuesPath,
    ) -> Self {
        let atoms = self
            .atoms()
            .iter()
            .map(|atom| atom.map_value_paths(map))
            .collect();
        let mapped = Self::new(anchor, atoms);
        if mapped == *self {
            self.clone()
        } else {
            mapped
        }
    }

    /// Every values path the chain's conditions carry, precomputed once per node.
    #[must_use]
    pub fn value_paths_ref(&self) -> &BTreeSet<ValuesPath> {
        &self.0.value_paths
    }

    /// Every values path the chain's conditions carry.
    #[must_use]
    pub fn value_paths(&self) -> BTreeSet<ValuesPath> {
        self.value_paths_ref().clone()
    }
}

fn empty_value_paths() -> Arc<BTreeSet<ValuesPath>> {
    static EMPTY: LazyLock<Arc<BTreeSet<ValuesPath>>> = LazyLock::new(|| Arc::new(BTreeSet::new()));
    Arc::clone(&EMPTY)
}

fn combine_value_paths(
    anchor: Option<&Validity>,
    atoms: &[ValidityAtom],
) -> Arc<BTreeSet<ValuesPath>> {
    match (anchor, atoms) {
        (None, []) => empty_value_paths(),
        (None, [only]) => Arc::clone(only.value_paths_arc()),
        (Some(anchor), []) => Arc::clone(&anchor.0.value_paths),
        (Some(anchor), atoms) => {
            if atoms
                .iter()
                .all(|atom| atom.value_paths_arc().is_subset(&anchor.0.value_paths))
            {
                return Arc::clone(&anchor.0.value_paths);
            }
            let mut merged = BTreeSet::clone(&anchor.0.value_paths);
            for atom in atoms {
                merged.extend(atom.value_paths_arc().iter().cloned());
            }
            Arc::new(merged)
        }
        (None, atoms) => {
            if let Some((first, rest)) = atoms.split_first()
                && rest
                    .iter()
                    .all(|atom| atom.value_paths_arc().is_subset(first.value_paths_arc()))
            {
                return Arc::clone(first.value_paths_arc());
            }
            let mut merged = BTreeSet::new();
            for atom in atoms {
                merged.extend(atom.value_paths_arc().iter().cloned());
            }
            Arc::new(merged)
        }
    }
}

impl std::fmt::Debug for Validity {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "Validity({:016x})", self.key())
    }
}

impl std::fmt::Debug for ValidityAtom {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "ValidityAtom({:016x})", self.key())
    }
}

impl PartialEq for ValidityAtom {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
            || (self.key() == other.key()
                && self.0.reach == other.0.reach
                && self.0.exact_reach == other.0.exact_reach
                && self.0.ok == other.0.ok)
    }
}

impl Eq for ValidityAtom {}

impl Hash for ValidityAtom {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key().hash(state);
    }
}

impl PartialEq for Validity {
    fn eq(&self, other: &Self) -> bool {
        self.ptr_eq(other)
            || (self.key() == other.key()
                && self.anchor() == other.anchor()
                && self.atoms() == other.atoms())
    }
}

impl Eq for Validity {}

impl Hash for Validity {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key().hash(state);
    }
}

impl PartialOrd for Validity {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Validity {
    fn cmp(&self, other: &Self) -> Ordering {
        if self.ptr_eq(other) {
            return Ordering::Equal;
        }
        self.key()
            .cmp(&other.key())
            .then_with(|| self.anchor().cmp(&other.anchor()))
            .then_with(|| {
                let atoms = |node: &Self| {
                    node.atoms()
                        .iter()
                        .map(|atom| {
                            (
                                atom.key(),
                                atom.reach().clone(),
                                atom.exact_reach(),
                                atom.ok().cloned(),
                            )
                        })
                        .collect::<Vec<_>>()
                };
                atoms(self).cmp(&atoms(other))
            })
    }
}

impl Serialize for Validity {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&format!("{:016x}", self.key()))
    }
}

impl<'de> Deserialize<'de> for Validity {
    fn deserialize<D>(_deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Err(serde::de::Error::custom(
            "analysis validity exists only within one analysis",
        ))
    }
}
