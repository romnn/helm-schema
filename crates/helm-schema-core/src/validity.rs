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

/// The chain nodes one deterministic path mapping has rewritten, each held with its original so
/// the allocation address stays unique while the mapping runs.
#[derive(Default)]
pub struct ValidityMapping(ahash::AHashMap<*const ValidityNode, (Validity, Validity)>);

/// One unknown effect's atom, `reach ⇒ ok`.
#[derive(Clone)]
pub struct ValidityAtom(Arc<AtomNode>);

struct AtomNode {
    key: u64,
    reach: Predicate,
    exact_reach: bool,
    ok: Option<Predicate>,
    exact_ok: bool,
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

/// Polarity-aware lowering callback for validity atoms: `lower(predicate, true)` over-approximates
/// `reach` (`predicate ⇒ guard`, returning `(guard, exact)`), and `lower(predicate, false)`
/// under-approximates `ok` (`guard ⇒ predicate`).
pub type PolarityLowerer<'a> = dyn FnMut(&Predicate, bool) -> Option<(ConditionalGuard, bool)> + 'a;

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
        Self::new_with_polarity(reach, exact_reach, ok, &mut |predicate, _| {
            lower(predicate).map(|guard| (guard, true))
        })
    }

    /// Like [`Self::new`], with a polarity-aware lowerer: `lower(predicate, true)` encodes
    /// `reach` (over-approximation `predicate ⇒ guard`, returning `(guard, exact)`), and
    /// `lower(predicate, false)` encodes `ok` (under-approximation `guard ⇒ predicate`).
    #[must_use]
    pub fn new_with_polarity(
        reach: Predicate,
        exact_reach: bool,
        ok: Option<Predicate>,
        lower: &mut PolarityLowerer<'_>,
    ) -> Self {
        let (lowered_reach, exact_reach) = match lower(&reach, true) {
            Some((guard, exact)) => (Some(guard), exact_reach && exact),
            None if reach == Predicate::True => (None, exact_reach),
            None => match lower_necessary_reach(&reach, &mut |predicate| {
                lower(predicate, true).map(|(guard, _)| guard)
            }) {
                Some(guard) => (Some(guard), false),
                None => (None, exact_reach),
            },
        };
        let (lowered_ok, exact_ok) = match ok.as_ref() {
            Some(predicate) => match lower(predicate, false) {
                Some((guard, exact)) => (Some(guard), exact),
                None => (None, false),
            },
            None => (None, true),
        };
        let lowered = LoweredEffect {
            reach: lowered_reach,
            ok: lowered_ok,
        };
        Self::with_lowered(reach, exact_reach, ok, exact_ok, lowered)
    }

    fn with_lowered(
        reach: Predicate,
        exact_reach: bool,
        ok: Option<Predicate>,
        exact_ok: bool,
        lowered: LoweredEffect,
    ) -> Self {
        let mut hasher = DefaultHasher::new();
        reach.hash(&mut hasher);
        exact_reach.hash(&mut hasher);
        ok.hash(&mut hasher);
        exact_ok.hash(&mut hasher);
        let mut value_paths = reach.value_paths();
        if let Some(ok) = &ok {
            value_paths.extend(ok.value_paths());
            if let crate::PredicateKind::Guard(crate::Guard::Validity(inner)) = ok.kind() {
                value_paths.extend(inner.value_paths_ref().iter().cloned());
            }
        }
        if let Some(reach) = &lowered.reach {
            value_paths.extend(reach.value_paths());
        }
        if let Some(ok) = &lowered.ok {
            value_paths.extend(ok.value_paths());
            if let ConditionalGuard::Validity(inner) = ok {
                value_paths.extend(inner.value_paths_ref().iter().cloned());
            }
        }
        let value_paths = if value_paths.is_empty() {
            empty_value_paths()
        } else {
            Arc::new(value_paths)
        };
        Self(Arc::new(AtomNode {
            key: hasher.finish(),
            reach,
            exact_reach,
            ok,
            exact_ok,
            lowered,
            value_paths,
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

    /// Whether the lowered [`Self::ok`] guard is exact (not under-approximated).
    #[must_use]
    pub fn exact_ok(&self) -> bool {
        self.0.exact_ok
    }

    /// The atom's conditions as the seam encodes them.
    #[must_use]
    pub fn lowered(&self) -> &LoweredEffect {
        &self.0.lowered
    }

    fn map_value_paths_changed<F>(&self, map: &mut F) -> (Self, bool)
    where
        F: FnMut(ValuesPath) -> ValuesPath,
    {
        let LoweredEffect { reach, ok } = &self.0.lowered;
        let (mapped_reach, reach_changed) = self.0.reach.map_paths_changed(map, None);
        let (mapped_ok, ok_changed) = match &self.0.ok {
            Some(predicate) => {
                let (mapped, changed) = predicate.map_paths_changed(map, None);
                (Some(mapped), changed)
            }
            None => (None, false),
        };
        let (lowered_reach, lowered_reach_changed) = match reach {
            Some(guard) => {
                let (mapped, changed) = guard.clone().map_value_paths_changed(map);
                (Some(mapped), changed)
            }
            None => (None, false),
        };
        let (lowered_ok, lowered_ok_changed) = match ok {
            Some(guard) => {
                let (mapped, changed) = guard.clone().map_value_paths_changed(map);
                (Some(mapped), changed)
            }
            None => (None, false),
        };
        if !(reach_changed || ok_changed || lowered_reach_changed || lowered_ok_changed) {
            return (self.clone(), false);
        }
        (
            Self::with_lowered(
                mapped_reach,
                self.0.exact_reach,
                mapped_ok,
                self.0.exact_ok,
                LoweredEffect {
                    reach: lowered_reach,
                    ok: lowered_ok,
                },
            ),
            true,
        )
    }
}

/// Extracts a compact encodable necessary condition implied by `predicate` (`predicate ⇒ result`)
/// when the whole predicate does not lower directly.
///
/// Keeps a few shallow guards and one compact witness that covers every arm of a disjunction.
fn lower_necessary_reach(
    predicate: &Predicate,
    lower: &mut dyn FnMut(&Predicate) -> Option<ConditionalGuard>,
) -> Option<ConditionalGuard> {
    const MAX_NECESSARY_GUARDS: usize = 3;
    let mut remaining = 256;
    let NecessaryReach { guards, witness } =
        necessary_reach_guards(predicate, lower, &mut remaining);
    let mut guards = guards.into_iter().collect::<Vec<_>>();
    guards.sort_by_key(reach_guard_rank);
    guards.truncate(MAX_NECESSARY_GUARDS);
    if let Some(witness) = witness.filter(|witness| !guards.contains(witness)) {
        guards.push(witness);
    }
    match guards.len() {
        0 => None,
        1 => guards.into_iter().next(),
        _ => Some(ConditionalGuard::AllOf(Arc::new(guards))),
    }
}

fn reach_guard_rank(guard: &ConditionalGuard) -> (usize, usize, ConditionalGuard) {
    let paths = guard.value_paths();
    let depth = paths
        .iter()
        .map(|path| path.segments().count())
        .min()
        .unwrap_or(usize::MAX);
    (depth, paths.len(), guard.clone())
}

fn is_simple_reach_guard(guard: &ConditionalGuard) -> bool {
    is_simple_leaf_guard(guard) || is_compact_reach_guard(guard)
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

/// Whether `guard` is a small boolean formula of simple leaf guards over at most a few values
/// paths (such as a chart dependency's activation condition `enabled == true ∨ (enabled != false ∧
/// enabled != true)`, or a conditional-widening disjunction `widened ∨ target`).
fn is_compact_reach_guard(guard: &ConditionalGuard) -> bool {
    const MAX_PATHS: usize = 3;
    const MAX_NODES: usize = 12;

    fn visit(guard: &ConditionalGuard, paths: &mut Vec<ValuesPath>, nodes: &mut usize) -> bool {
        *nodes += 1;
        if *nodes > MAX_NODES {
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
                if !paths.iter().any(|existing| existing == current) {
                    if paths.len() >= MAX_PATHS {
                        return false;
                    }
                    paths.push(current.clone());
                }
                true
            }
            ConditionalGuard::Not(inner) => visit(inner, paths, nodes),
            ConditionalGuard::AllOf(items) | ConditionalGuard::AnyOf(items) => {
                !items.is_empty() && items.iter().all(|item| visit(item, paths, nodes))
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
    let mut paths = Vec::new();
    let mut nodes = 0;
    visit(guard, &mut paths, &mut nodes)
}

#[derive(Default)]
struct NecessaryReach {
    guards: BTreeSet<ConditionalGuard>,
    witness: Option<ConditionalGuard>,
}

fn necessary_reach_guards(
    predicate: &Predicate,
    lower: &mut dyn FnMut(&Predicate) -> Option<ConditionalGuard>,
    remaining: &mut usize,
) -> NecessaryReach {
    if *remaining == 0 {
        return NecessaryReach::default();
    }
    *remaining -= 1;
    let guards = match predicate.kind() {
        crate::PredicateKind::And(parts) => {
            let mut combined = NecessaryReach::default();
            for part in parts {
                let NecessaryReach { guards, witness } =
                    necessary_reach_guards(part, lower, remaining);
                combined.guards.extend(guards);
                combined.witness = combined.witness.or(witness);
            }
            return combined;
        }
        crate::PredicateKind::Or(arms) => {
            if predicate.node_work(16).is_some()
                && let Some(guard) = lower(predicate).filter(is_simple_reach_guard)
            {
                return NecessaryReach {
                    guards: BTreeSet::from([guard]),
                    witness: None,
                };
            }
            return necessary_reach_disjunction(arms, lower, remaining);
        }
        crate::PredicateKind::Guard(guard) => {
            if let Some(lowered) = lower(predicate).filter(is_simple_reach_guard) {
                BTreeSet::from([lowered])
            } else {
                implied_truthy_path(guard)
                    .and_then(|path| {
                        lower(&Predicate::from(crate::Guard::Truthy { path }))
                            .filter(is_simple_reach_guard)
                    })
                    .into_iter()
                    .collect()
            }
        }
        crate::PredicateKind::Not(_) => lower(predicate)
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
    };
    NecessaryReach {
        guards,
        witness: None,
    }
}

fn necessary_reach_disjunction(
    arms: &[Predicate],
    lower: &mut dyn FnMut(&Predicate) -> Option<ConditionalGuard>,
    remaining: &mut usize,
) -> NecessaryReach {
    let Some((first, rest)) = arms.split_first() else {
        return NecessaryReach::default();
    };
    let first = necessary_reach_guards(first, lower, remaining);
    let mut common = first.guards.clone();
    let mut per_arm = (arms.len() <= 3).then(|| vec![first]);
    for arm in rest {
        if common.is_empty() && per_arm.is_none() {
            break;
        }
        let reach = necessary_reach_guards(arm, lower, remaining);
        common.retain(|guard| reach.guards.contains(guard));
        if let Some(collected) = &mut per_arm {
            collected.push(reach);
        }
    }
    let Some(per_arm) = per_arm else {
        return NecessaryReach {
            guards: common,
            witness: None,
        };
    };
    // Keep positive value tests through projection even when the arms share shallower checks.
    let witness = compact_disjunction(per_arm.iter().map(|arm| {
        arm.witness
            .iter()
            .chain(&arm.guards)
            .find(|guard| !common.contains(*guard) && is_positive_truth_guard(guard))
    }));
    if common.is_empty()
        && let Some(shallow) = compact_disjunction(per_arm.iter().map(|arm| {
            arm.guards
                .iter()
                .min_by_key(|guard| reach_guard_rank(guard))
        }))
    {
        common.insert(shallow);
    }
    NecessaryReach {
        guards: common,
        witness,
    }
}

fn compact_disjunction<'a>(
    arms: impl Iterator<Item = Option<&'a ConditionalGuard>>,
) -> Option<ConditionalGuard> {
    let disjuncts = arms.collect::<Option<BTreeSet<_>>>()?;
    match disjuncts.len() {
        0 => None,
        1 => disjuncts.into_iter().next().cloned(),
        _ => Some(ConditionalGuard::AnyOf(Arc::new(
            disjuncts.into_iter().cloned().collect(),
        )))
        .filter(is_simple_reach_guard),
    }
}

fn is_positive_truth_guard(guard: &ConditionalGuard) -> bool {
    match guard {
        ConditionalGuard::Truthy { path: _ } | ConditionalGuard::With { path: _ } => true,
        ConditionalGuard::AnyOf(arms) => arms.iter().all(is_positive_truth_guard),
        _ => false,
    }
}

/// Returns `path` when `guard` structurally implies `Truthy { path }` in Go templates (so
/// `lower_necessary_reach` retains a compact truthiness guard even after normalization absorbs
/// `Truthy { path }` into a stronger non-simple guard like `Guard::Range`).
fn implied_truthy_path(guard: &crate::Guard) -> Option<ValuesPath> {
    match guard {
        crate::Guard::Range { path }
        | crate::Guard::HasKey { path, key: _ }
        | crate::Guard::ContainsEquals { path, value: _ }
        | crate::Guard::ContainsMemberEquals {
            path,
            member: _,
            value: _,
        }
        | crate::Guard::ContainsTruthyMember { path, member: _ } => Some(path.clone()),
        crate::Guard::IntGt { path, bound } if *bound >= 0 => Some(path.clone()),
        crate::Guard::IntLt { path, bound } if *bound <= 0 => Some(path.clone()),
        crate::Guard::MinMembers { path, bound } if *bound >= 1 => Some(path.clone()),
        crate::Guard::IntGt { path: _, bound: _ }
        | crate::Guard::IntLt { path: _, bound: _ }
        | crate::Guard::MinMembers { path: _, bound: _ }
        | crate::Guard::Truthy { path: _ }
        | crate::Guard::Not { path: _ }
        | crate::Guard::Eq { path: _, value: _ }
        | crate::Guard::NotEq { path: _, value: _ }
        | crate::Guard::Absent { path: _ }
        | crate::Guard::MatchesPattern {
            path: _,
            pattern: _,
            templated: _,
        }
        | crate::Guard::MatchesValue {
            path: _,
            pattern: _,
        }
        | crate::Guard::CollectionPattern {
            path: _,
            domain: _,
            quantifier: _,
            pattern: _,
        }
        | crate::Guard::NotMatchesPattern {
            path: _,
            pattern: _,
        }
        | crate::Guard::RangeKeyPrefix { path: _, prefix: _ }
        | crate::Guard::RangeKeyEquals { path: _, key: _ }
        | crate::Guard::RangeKeyMatches {
            path: _,
            pattern: _,
        }
        | crate::Guard::Or { paths: _ }
        | crate::Guard::AnyOf { alternatives: _ }
        | crate::Guard::With { path: _ }
        | crate::Guard::Default { path: _ }
        | crate::Guard::TypeIs {
            path: _,
            schema_type: _,
        }
        | crate::Guard::NotTypeIs {
            path: _,
            schema_type: _,
        }
        | crate::Guard::AtMostOneMember { path: _ }
        | crate::Guard::NotHasKey { path: _, key: _ }
        | crate::Guard::Validity(_) => None,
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
        let value_paths =
            combine_value_paths(anchor.as_ref().map(|node| &node.0.value_paths), &atoms);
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
        self.map_value_paths_in(map, &mut ValidityMapping::default())
    }

    #[must_use]
    pub(crate) fn map_value_paths_changed<F>(&self, map: &mut F) -> (Self, bool)
    where
        F: FnMut(ValuesPath) -> ValuesPath,
    {
        let mapped = self.map_value_paths(map);
        let changed = !mapped.ptr_eq(self);
        (mapped, changed)
    }

    /// [`Self::map_value_paths`] for one deterministic mapping applied across many facts: `mapped`
    /// keeps each rewritten node so shared chains are rewritten once and stay shared.
    #[must_use]
    pub fn map_value_paths_in<F>(&self, map: &mut F, mapped: &mut ValidityMapping) -> Self
    where
        F: FnMut(ValuesPath) -> ValuesPath,
    {
        let mut pending = Vec::new();
        let mut anchor = None;
        for ancestor in self.ancestry() {
            let key = Arc::as_ptr(&ancestor.0);
            if let Some((_, existing)) = mapped.0.get(&key) {
                anchor = Some(existing.clone());
                break;
            }
            if ancestor
                .value_paths_ref()
                .iter()
                .all(|path| map(path.clone()) == *path)
            {
                mapped.0.insert(key, (ancestor.clone(), ancestor.clone()));
                anchor = Some(ancestor.clone());
                break;
            }
            pending.push(ancestor);
        }
        for ancestor in pending.into_iter().rev() {
            let anchor_changed = match (&anchor, ancestor.anchor()) {
                (None, None) => false,
                (Some(mapped_anchor), Some(original)) => !mapped_anchor.ptr_eq(original),
                _ => true,
            };
            let (rewritten, _) = ancestor.map_anchored_paths_changed(anchor, anchor_changed, map);
            mapped.0.insert(
                Arc::as_ptr(&ancestor.0),
                (ancestor.clone(), rewritten.clone()),
            );
            anchor = Some(rewritten);
        }
        anchor.unwrap_or_else(|| self.clone())
    }

    /// Returns a mapper that reuses mapped chain nodes across a deterministic path rewrite.
    pub fn path_mapper(mut map: impl FnMut(ValuesPath) -> ValuesPath) -> impl FnMut(&Self) -> Self {
        let mut mapped = ValidityMapping::default();
        move |node| node.map_value_paths_in(&mut map, &mut mapped)
    }

    fn map_anchored_paths_changed(
        &self,
        anchor: Option<Self>,
        anchor_changed: bool,
        map: &mut impl FnMut(ValuesPath) -> ValuesPath,
    ) -> (Self, bool) {
        let mut atoms: Option<Vec<ValidityAtom>> = None;
        for (index, atom) in self.atoms().iter().enumerate() {
            let (mapped, changed) = atom.map_value_paths_changed(map);
            if changed {
                let vec = atoms.get_or_insert_with(|| {
                    let mut prefix = Vec::with_capacity(self.atoms().len());
                    if let Some(unchanged) = self.atoms().get(..index) {
                        prefix.extend(unchanged.iter().cloned());
                    }
                    prefix
                });
                vec.push(mapped);
            } else if let Some(vec) = &mut atoms {
                vec.push(mapped);
            }
        }
        if !anchor_changed && atoms.is_none() {
            return (self.clone(), false);
        }
        let atoms = atoms.unwrap_or_else(|| self.atoms().to_vec());
        let mapped = Self::new(anchor, atoms);
        if mapped == *self {
            (self.clone(), false)
        } else {
            (mapped, true)
        }
    }

    /// Every values path the chain's conditions carry, precomputed once per node.
    #[must_use]
    pub fn value_paths_ref(&self) -> &BTreeSet<ValuesPath> {
        &self.0.value_paths
    }

    /// Shared handle to every values path the chain's conditions carry.
    #[must_use]
    pub fn value_paths_arc(&self) -> Arc<BTreeSet<ValuesPath>> {
        Arc::clone(&self.0.value_paths)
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
    anchor: Option<&Arc<BTreeSet<ValuesPath>>>,
    atoms: &[ValidityAtom],
) -> Arc<BTreeSet<ValuesPath>> {
    match (anchor, atoms) {
        (None, []) => empty_value_paths(),
        (None, [only]) => Arc::clone(only.value_paths_arc()),
        (Some(anchor), []) => Arc::clone(anchor),
        (Some(anchor), atoms) => {
            let mut missing: Vec<ValuesPath> = Vec::new();
            for atom in atoms {
                let paths = atom.value_paths_arc();
                if paths.is_empty() || Arc::ptr_eq(paths, anchor) {
                    continue;
                }
                for path in paths.iter() {
                    if !anchor.contains(path) {
                        missing.push(path.clone());
                    }
                }
            }
            if missing.is_empty() {
                return Arc::clone(anchor);
            }
            let mut merged = BTreeSet::clone(anchor);
            for path in missing {
                merged.insert(path);
            }
            Arc::new(merged)
        }
        (None, atoms) => {
            if let Some((first, rest)) = atoms.split_first() {
                let first_paths = first.value_paths_arc();
                let mut missing: Vec<ValuesPath> = Vec::new();
                for atom in rest {
                    let paths = atom.value_paths_arc();
                    if paths.is_empty() || Arc::ptr_eq(paths, first_paths) {
                        continue;
                    }
                    for path in paths.iter() {
                        if !first_paths.contains(path) {
                            missing.push(path.clone());
                        }
                    }
                }
                if missing.is_empty() {
                    return Arc::clone(first_paths);
                }
                let mut merged = BTreeSet::clone(first_paths);
                for path in missing {
                    merged.insert(path);
                }
                return Arc::new(merged);
            }
            empty_value_paths()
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
                && self.0.ok == other.0.ok
                && self.0.exact_ok == other.0.exact_ok)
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
                                atom.exact_ok(),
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
