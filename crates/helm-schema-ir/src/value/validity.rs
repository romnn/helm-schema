//! The analysis-validity chain beside the guard (ADR 0072 §2, §5).
//!
//! Each unknown effect appends one atom, `reach ⇒ ok`, to the chain head of the chart instance
//! whose objects it may write. A fact conjoins the heads of the instances whose values it reads,
//! once, when it is recorded. Heads join by conjunction: a join keeps every atom either arm
//! stated, each scoped by its own reach, so the join adds no decision, test or value choice. A
//! join node anchors at the arms' deepest common node and holds the atoms either arm stated
//! after it, so every node references one anchor. Nodes and atoms are hash-consed and an atom a
//! head already holds is not appended again, so a helper called many times with one program adds
//! one node and loop passes reach a fixpoint.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use ahash::{AHashMap, AHashSet};
use helm_schema_core::{
    ConditionalGuard, Guard, Predicate, PredicateKind, PredicateMemo, Validity, ValidityAtom,
    ValuePattern, ValuesPath,
};

/// Precomputed `BTreeSet` probes for one non-root instance scope so `validity_reading` never
/// allocates parent or descendant-bound `ValuesPath` keys on hot queries.
#[derive(Debug)]
struct ScopeBounds {
    ancestors: Box<[ValuesPath]>,
    first_child: ValuesPath,
}

impl ScopeBounds {
    fn new(scope: &ValuesPath) -> Self {
        let mut ancestors = Vec::new();
        let mut ancestor = scope.parent();
        while let Some(parent) = ancestor {
            ancestor = parent.parent();
            ancestors.push(parent);
        }
        let mut first_child = scope.clone();
        first_child.push("\0");
        Self {
            ancestors: ancestors.into_boxed_slice(),
            first_child,
        }
    }

    fn overlaps(&self, paths: &BTreeSet<ValuesPath>, scope: &ValuesPath) -> bool {
        paths.contains(scope)
            || self
                .ancestors
                .iter()
                .any(|ancestor| paths.contains(ancestor))
            || paths
                .range(&self.first_child..)
                .next()
                .is_some_and(|path| path.is_descendant_of(scope))
    }

    /// Whether any path in `paths` lies within `scope` (`path == scope || path.is_descendant_of(scope)`).
    /// Used for shallow node-header checks (such as `Absent`, `TypeIs`, `Truthy`, `HasKey`) that a
    /// strict descendant subchart cannot alter.
    fn contains_within(&self, paths: &BTreeSet<ValuesPath>, scope: &ValuesPath) -> bool {
        paths.contains(scope)
            || paths
                .range(&self.first_child..)
                .next()
                .is_some_and(|path| path.is_descendant_of(scope))
    }
}

/// The chain nodes and atoms of one analysis, and the atoms each node holds with its anchors'.
#[derive(Debug, Default)]
pub(super) struct Chain {
    nodes: AHashMap<Rc<[u32]>, Validity>,
    held: AHashMap<u64, Rc<[u32]>>,
    both_cache: AHashMap<(u64, u64), Validity>,
    atom_ids: AHashMap<(Predicate, bool, Option<Predicate>), u32>,
    /// The atoms of each effect: those that share one `ok`.
    effects: AHashMap<Option<Predicate>, Vec<u32>>,
    atoms: Vec<ValidityAtom>,
    reach_conditions: AHashMap<Predicate, Option<(ConditionalGuard, bool)>>,
    ok_conditions: AHashMap<Predicate, Option<(ConditionalGuard, bool)>>,
    scope_bounds: AHashMap<ValuesPath, ScopeBounds>,
    refuters: AHashMap<u64, Rc<RootValidityRefuter>>,
}

fn sorted_contains(set: &[u32], id: u32) -> bool {
    set.binary_search(&id).is_ok()
}

fn sorted_insert(set: &[u32], id: u32) -> Rc<[u32]> {
    let position = set.partition_point(|existing| *existing < id);
    let mut next = Vec::with_capacity(set.len() + 1);
    if let Some(prefix) = set.get(..position) {
        next.extend_from_slice(prefix);
    }
    next.push(id);
    if let Some(suffix) = set.get(position..) {
        next.extend_from_slice(suffix);
    }
    Rc::from(next)
}

fn sorted_is_subset(sub: &[u32], sup: &[u32]) -> bool {
    if sub.len() > sup.len() {
        return false;
    }
    let mut sup_iter = sup.iter().copied();
    'outer: for &needed in sub {
        for candidate in sup_iter.by_ref() {
            if candidate == needed {
                continue 'outer;
            }
            if candidate > needed {
                return false;
            }
        }
        return false;
    }
    true
}

fn sorted_union(left: &[u32], right: &[u32]) -> Rc<[u32]> {
    let mut merged = Vec::with_capacity(left.len() + right.len());
    let mut left_iter = left.iter().copied().peekable();
    let mut right_iter = right.iter().copied().peekable();
    while let (Some(&l), Some(&r)) = (left_iter.peek(), right_iter.peek()) {
        match l.cmp(&r) {
            std::cmp::Ordering::Less => {
                merged.push(l);
                left_iter.next();
            }
            std::cmp::Ordering::Greater => {
                merged.push(r);
                right_iter.next();
            }
            std::cmp::Ordering::Equal => {
                merged.push(l);
                left_iter.next();
                right_iter.next();
            }
        }
    }
    merged.extend(left_iter);
    merged.extend(right_iter);
    Rc::from(merged)
}

fn sorted_difference(left: &[u32], right: &[u32]) -> Vec<u32> {
    let mut diff = Vec::new();
    let mut right_iter = right.iter().copied().peekable();
    for &item in left {
        while right_iter.peek().is_some_and(|&r| r < item) {
            right_iter.next();
        }
        if right_iter.peek() == Some(&item) {
            right_iter.next();
        } else {
            diff.push(item);
        }
    }
    diff
}

impl Chain {
    fn intern(&mut self, node: Validity, held: Rc<[u32]>) -> Validity {
        if let Some(existing) = self.nodes.get(&held) {
            return existing.clone();
        }
        let _node =
            tracing::debug_span!(target: "helm_schema_ir::counters", "validity_node").entered();
        self.held.insert(node.key(), Rc::clone(&held));
        self.nodes.insert(held, node.clone());
        node
    }

    fn held_by(&self, node: Option<&Validity>) -> Rc<[u32]> {
        node.and_then(|node| self.held.get(&node.key()))
            .cloned()
            .unwrap_or_else(|| Rc::from([]))
    }

    /// Interns `atom` once and returns its stable identifier in this chain.
    fn intern_atom(&mut self, atom: Atom) -> u32 {
        let Atom {
            reach,
            exact_reach,
            ok,
        } = atom;
        let next = u32::try_from(self.atoms.len()).unwrap_or(u32::MAX);
        let id = *self
            .atom_ids
            .entry((reach.clone(), exact_reach, ok.clone()))
            .or_insert(next);
        if id == next {
            self.effects.entry(ok.clone()).or_default().push(id);
            let reach_conditions = &mut self.reach_conditions;
            let ok_conditions = &mut self.ok_conditions;
            let atom = ValidityAtom::new_with_polarity(
                reach,
                exact_reach,
                ok,
                &mut |predicate, over_approx| {
                    if over_approx {
                        if let Some(cached) = reach_conditions.get(predicate) {
                            return cached.clone();
                        }
                        let lowered =
                            crate::contract_signal_builder::validity_reach_condition(predicate);
                        if reach_conditions.len() >= 16_384 {
                            reach_conditions.clear();
                        }
                        reach_conditions.insert(predicate.clone(), lowered.clone());
                        lowered
                    } else {
                        if let Some(cached) = ok_conditions.get(predicate) {
                            return cached.clone();
                        }
                        let lowered =
                            crate::contract_signal_builder::validity_ok_condition(predicate);
                        if ok_conditions.len() >= 16_384 {
                            ok_conditions.clear();
                        }
                        ok_conditions.insert(predicate.clone(), lowered.clone());
                        lowered
                    }
                },
            );
            self.atoms.push(atom);
        }
        id
    }

    /// `head ∧ atom(id)`, or `head` when it already holds `id`.
    fn append_id(&mut self, head: Option<&Validity>, id: u32) -> Validity {
        let head_atoms = self.held_by(head);
        if let Some(head) = head
            && sorted_contains(&head_atoms, id)
        {
            return head.clone();
        }
        let Some(atom) = self.atoms.get(id as usize).cloned() else {
            return head
                .cloned()
                .unwrap_or_else(|| Validity::new(None, Vec::new()));
        };
        let next_held = sorted_insert(&head_atoms, id);
        if let Some(existing) = self.nodes.get(&next_held) {
            return existing.clone();
        }
        self.intern(Validity::new(head.cloned(), vec![atom]), next_held)
    }

    /// `head ∧ (reach ⇒ ok)`, or `head` when it already holds the atom.
    fn append(&mut self, head: Option<&Validity>, atom: Atom) -> Validity {
        let id = self.intern_atom(atom);
        self.append_id(head, id)
    }

    /// `left ∧ right`, sharing a side that already holds every atom of the other. Otherwise the
    /// node anchors at the deepest node both descend from and holds the atoms either stated
    /// after it.
    fn both(&mut self, left: &Validity, right: &Validity) -> Validity {
        if left.ptr_eq(right) {
            return left.clone();
        }
        let cache_key = if left.key() <= right.key() {
            (left.key(), right.key())
        } else {
            (right.key(), left.key())
        };
        if let Some(cached) = self.both_cache.get(&cache_key) {
            return cached.clone();
        }
        let left_held = self.held_by(Some(left));
        let right_held = self.held_by(Some(right));
        let result = if sorted_is_subset(&left_held, &right_held) {
            right.clone()
        } else if sorted_is_subset(&right_held, &left_held) {
            left.clone()
        } else {
            let held = sorted_union(&left_held, &right_held);
            if let Some(existing) = self.nodes.get(&held) {
                existing.clone()
            } else {
                let left_ancestry = left
                    .ancestry()
                    .map(Validity::key)
                    .collect::<ahash::AHashSet<_>>();
                let anchor = right
                    .ancestry()
                    .find(|node| left_ancestry.contains(&node.key()))
                    .cloned();
                let anchored = self.held_by(anchor.as_ref());
                let atoms = sorted_difference(&held, &anchored)
                    .into_iter()
                    .filter_map(|id| self.atoms.get(id as usize).cloned())
                    .collect();
                self.intern(Validity::new(anchor, atoms), held)
            }
        };
        if self.both_cache.len() >= 32_768 {
            self.both_cache.clear();
        }
        self.both_cache.insert(cache_key, result.clone());
        result
    }

    /// Whether `head` holds every atom of `other`.
    fn holds(&self, head: Option<&Validity>, other: Option<&Validity>) -> bool {
        match (head, other) {
            (_, None) => true,
            (None, Some(_)) => false,
            (Some(head), Some(other)) => {
                head.ptr_eq(other)
                    || sorted_is_subset(&self.held_by(Some(other)), &self.held_by(Some(head)))
            }
        }
    }
}

/// One unknown effect's atom, `reach ⇒ ok`.
pub(super) struct Atom {
    /// A necessary condition of reaching the effect: the exported path predicate.
    pub(super) reach: Predicate,
    /// Whether every test on that path had exact coverage, so `reach` is also sufficient.
    pub(super) exact_reach: bool,
    /// Where the effect changes nothing, or `None` when that cannot be stated.
    pub(super) ok: Option<Predicate>,
}

/// `reach` without what the failing `ok` says itself: `reach ⇒ ok` is the same condition without
/// it. A program that only runs where its text holds an action restates `ok` that way.
pub(super) fn reach_beside(reach: &Predicate, ok: &Predicate, memo: &PredicateMemo) -> Predicate {
    let failing = memo.normalize(ok.negated());
    let parts = match reach.kind() {
        PredicateKind::And(parts) => parts,
        _ => std::slice::from_ref(reach),
    };
    let beside = parts
        .iter()
        .filter(|part| {
            // What holds of some member of a loop says nothing about the member `reach` speaks of.
            predicate_about_one_round(part) || !memo.exactly_implies(&failing, part)
        })
        .cloned()
        .collect::<Vec<_>>();
    if beside.len() == parts.len() {
        reach.clone()
    } else {
        Predicate::all(beside)
    }
}

/// The chain head of each chart instance whose objects an unknown effect may have written, by
/// the values path the instance's `.Values` is bound to. The root instance's path is empty and
/// also stands for an effect whose reach no instance bounds: every fact reads below it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Heads(Rc<BTreeMap<ValuesPath, Validity>>);

impl Heads {
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether an effect ran in a chart instance below the root.
    pub(super) fn has_instance_scopes(&self) -> bool {
        self.0.keys().any(|scope| scope.segments().next().is_some())
    }

    pub(super) fn get(&self, scope: &ValuesPath) -> Option<&Validity> {
        self.0.get(scope)
    }

    pub(super) fn root(&self) -> Option<&Validity> {
        self.0.get(&ValuesPath::default())
    }
}

/// Scope classification for an opaque `tpl` write effect.
#[derive(Clone, Copy)]
pub(super) struct OpaqueWriteScope {
    pub(super) in_subchart: bool,
    pub(super) subchart_own_scope_only: bool,
    pub(super) reaches_shared_global: bool,
}

/// Outcome of attempting to record one lowered validity atom on `scopes`.
pub(super) enum AppendValidity {
    /// Atom recorded on `scopes`; heap remains untouched.
    Appended(Heads),
    /// Defaults-active `ok: None` subchart effect confined to the subchart's own scope: widen
    /// only that subchart's `.Values` subtree (and shared nested `global.<k>.*` maps) without
    /// appending a defaults-false validity atom to the subchart's own scope or widening shared
    /// `.Release`, while carrying any updated shared-global scope heads.
    WidenValues(Heads),
    /// No satisfiable atom can be stated (or the effect requires full argument widening), while
    /// carrying any updated shared-global scope heads.
    Unsatisfiable(Heads),
}

/// Dedicated non-root scope tracking opaque subchart writes that may mutate nested maps shared
/// across chart instances through Helm's shallow copy of `.Values.global` (`copyValues`).
pub(super) fn shared_nested_global_scope() -> ValuesPath {
    ValuesPath::from_segments([
        helm_schema_core::Segment::Literal("global".to_owned()),
        helm_schema_core::Segment::EachMember,
        helm_schema_core::Segment::EachMember,
    ])
}

fn is_shared_nested_global_scope(scope: &ValuesPath) -> bool {
    let mut segments = scope.segments();
    matches!(
        (
            segments.next(),
            segments.next(),
            segments.next(),
            segments.next(),
        ),
        (
            Some(helm_schema_core::Segment::Literal(first)),
            Some(helm_schema_core::Segment::EachMember),
            Some(helm_schema_core::Segment::EachMember),
            None,
        ) if first == "global"
    )
}

/// Whether `path` is a container at or below depth 3 under `.Values.global`
/// (`global.<k1>.<k2>...`). Helm's `coalesceGlobals` (`coalesceTables`) creates fresh maps for
/// `global` (depth 1) and each `global.<k1>` table (depth 2) while copying entries of
/// `global.<k1>` one level deep, so maps at depth >= 3 (including maps inside a `global.<k1>`
/// slice) are shared by reference across chart instances and another instance can mutate their
/// interior (keys, emptiness/truthiness, member count).
pub(super) fn path_is_shared_global_container(path: &ValuesPath) -> bool {
    path_is_global(path) && path.segments().len() >= 3
}

/// Whether `path` is a member living inside a shared depth >= 3 `global` map
/// (`global.<k1>.<k2>.<k3>...`), so another chart instance can mutate its header (presence, Go
/// type, or scalar value) via `set`/`unset`/`merge`.
pub(super) fn path_is_shared_global_member(path: &ValuesPath) -> bool {
    path_is_global(path) && path.segments().len() >= 4
}

fn paths_contain_shared_global_member(paths: &BTreeSet<ValuesPath>) -> bool {
    paths.iter().any(path_is_shared_global_member)
}

/// How a read of one path can observe a foreign subchart's mutation to
/// [`shared_nested_global_scope`].
enum SharedGlobalRead {
    /// Cannot observe another instance's shared-global mutation.
    None,
    /// May observe another instance's shared-global mutation regardless of runtime type.
    Unconditional,
    /// May observe another instance's shared-global mutation only when this guard holds (for
    /// example when a depth 1..=3 `global` path is itself a container whose nested maps are shared).
    Guarded(Predicate),
}

fn all_literal_segments(path: &ValuesPath) -> bool {
    path.segments().all(|segment| segment.literal().is_some())
}

/// How a deep read of `path` (inspecting `path` and any descendants) can observe a foreign
/// subchart's mutation under Helm's `coalesceGlobals`.
///
/// Depth 1 (`global`) is only propagated to subcharts when `global` is a table (`object`).
/// Depth 2 (`global.<k1>`) and depth 3 (`global.<k1>.<k2>`) live in per-instance parent tables, so
/// another instance can only mutate inside `path` when `path` is an `object` or `array` (slices of
/// maps share their element maps). Depth >= 4 (or non-literal `global` paths) are unconditionally
/// shared.
fn shared_global_deep_read(path: &ValuesPath) -> SharedGlobalRead {
    match path.segments().next() {
        None => SharedGlobalRead::Unconditional,
        Some(helm_schema_core::Segment::Literal(first)) if first == "global" => {
            let depth = path.segments().len();
            if depth >= 4 || !all_literal_segments(path) {
                return SharedGlobalRead::Unconditional;
            }
            if depth == 1 {
                SharedGlobalRead::Guarded(Predicate::from(Guard::TypeIs {
                    path: path.clone(),
                    schema_type: "object".to_owned(),
                }))
            } else {
                SharedGlobalRead::Guarded(Predicate::Or(vec![
                    Predicate::from(Guard::TypeIs {
                        path: path.clone(),
                        schema_type: "object".to_owned(),
                    }),
                    Predicate::from(Guard::TypeIs {
                        path: path.clone(),
                        schema_type: "array".to_owned(),
                    }),
                ]))
            }
        }
        Some(_) => SharedGlobalRead::None,
    }
}

/// How a shallow interior read (`Truthy`, `HasKey`, `Range`, `MinMembers`, etc.) of `path` can
/// observe a foreign subchart's mutation under Helm's `coalesceGlobals`.
///
/// Depth <= 2 (`global`, `global.<k1>`) is copied per chart instance. Depth 3 (`global.<k1>.<k2>`)
/// lives in a per-instance parent map, so another instance can only alter its keys/emptiness when
/// `path` itself is a shared `object`. Depth >= 4 (or non-literal depth >= 3) is unconditionally
/// shared.
fn shared_global_interior_read(path: &ValuesPath) -> SharedGlobalRead {
    if !path_is_shared_global_container(path) {
        return SharedGlobalRead::None;
    }
    if path.segments().len() == 3 && all_literal_segments(path) {
        SharedGlobalRead::Guarded(Predicate::from(Guard::TypeIs {
            path: path.clone(),
            schema_type: "object".to_owned(),
        }))
    } else {
        SharedGlobalRead::Unconditional
    }
}

fn collect_shared_global_reads<'a>(
    deep: impl IntoIterator<Item = &'a ValuesPath>,
    interior: impl IntoIterator<Item = &'a ValuesPath>,
    unconditional: &mut bool,
    guards: &mut Vec<Predicate>,
) {
    for path in deep {
        match shared_global_deep_read(path) {
            SharedGlobalRead::None => {}
            SharedGlobalRead::Unconditional => {
                *unconditional = true;
                return;
            }
            SharedGlobalRead::Guarded(guard) => {
                if !guards.contains(&guard) {
                    guards.push(guard);
                }
            }
        }
    }
    for path in interior {
        match shared_global_interior_read(path) {
            SharedGlobalRead::None => {}
            SharedGlobalRead::Unconditional => {
                *unconditional = true;
                return;
            }
            SharedGlobalRead::Guarded(guard) => {
                if !guards.contains(&guard) {
                    guards.push(guard);
                }
            }
        }
    }
}

fn collect_predicate_shared_global_reads(
    predicate: &Predicate,
    unconditional: &mut bool,
    guards: &mut Vec<Predicate>,
) {
    let mut header = BTreeSet::new();
    let mut interior = BTreeSet::new();
    let mut deep = BTreeSet::new();
    collect_predicate_scoped_paths(predicate, &mut header, &mut interior, &mut deep);
    if paths_contain_shared_global_member(&header) {
        *unconditional = true;
        return;
    }
    collect_shared_global_reads(&deep, &interior, unconditional, guards);
}

fn push_overflow_regular_scope_guards(
    reads: &ConditionalReads,
    scope: &ValuesPath,
    in_instance: bool,
    chain: &mut Chain,
    guards: &mut Vec<Predicate>,
) {
    for (guard, paths) in &reads.guarded {
        if (in_instance && !paths.is_empty() && paths_contain_global(paths))
            || chain.paths_overlap_scope(paths, scope)
        {
            guards.push(guard.clone());
        }
    }
    for (guard, paths) in reads.guarded_interior.iter().chain(&reads.guarded_header) {
        if (in_instance && !paths.is_empty() && paths_contain_global(paths))
            || chain.shallow_paths_overlap_scope(paths, scope)
        {
            guards.push(guard.clone());
        }
    }
}

fn push_overflow_shared_global_guards(
    reads: &ConditionalReads,
    unconditional_shared_guards: &[Predicate],
    guards: &mut Vec<Predicate>,
) {
    guards.extend(unconditional_shared_guards.iter().cloned());
    for (guard, paths) in &reads.guarded {
        let mut uncond = false;
        let mut shared = Vec::new();
        collect_shared_global_reads(paths, std::iter::empty(), &mut uncond, &mut shared);
        if uncond {
            guards.push(guard.clone());
        } else {
            for sg in shared {
                guards.push(Predicate::all(vec![guard.clone(), sg]));
            }
        }
    }
    for (guard, paths) in &reads.guarded_interior {
        let mut uncond = false;
        let mut shared = Vec::new();
        collect_shared_global_reads(std::iter::empty(), paths, &mut uncond, &mut shared);
        if uncond {
            guards.push(guard.clone());
        } else {
            for sg in shared {
                guards.push(Predicate::all(vec![guard.clone(), sg]));
            }
        }
    }
    for (guard, paths) in &reads.guarded_header {
        if !paths.is_empty() && paths_contain_shared_global_member(paths) {
            guards.push(guard.clone());
        }
    }
}

impl super::Arena {
    /// The heads after an effect whose reachable objects span `scopes`.
    pub(super) fn append_validity_scopes(
        &self,
        heads: &Heads,
        scopes: &[ValuesPath],
        atom: Atom,
    ) -> Heads {
        let mut chain = self.validity.borrow_mut();
        let id = chain.intern_atom(atom);
        Self::append_validity_id(&mut chain, heads, scopes, id)
    }

    /// The heads after an effect whose reachable objects span `scopes`.
    #[cfg(test)]
    pub(super) fn append_validity(
        &self,
        heads: &Heads,
        scopes: &[ValuesPath],
        atom: Atom,
    ) -> Heads {
        self.append_validity_scopes(heads, scopes, atom)
    }

    /// `head` extended by every one of `conditions`, each an atom that holds unconditionally.
    pub(super) fn state_conditions(
        &self,
        head: Option<&Validity>,
        conditions: &[Predicate],
    ) -> Validity {
        let mut chain = self.validity.borrow_mut();
        let mut head = head.cloned();
        for condition in conditions {
            head = Some(chain.append(
                head.as_ref(),
                Atom {
                    reach: Predicate::True,
                    exact_reach: true,
                    ok: Some(condition.clone()),
                },
            ));
        }
        head.unwrap_or_else(|| Validity::new(None, Vec::new()))
    }

    /// Whether the atoms `heads` holds on every scope in `scopes` already entail `reach ⇒ ok`
    /// (regardless of `exact_reach`, e.g. a loop's `rest_fixpoint` pass repeating an
    /// already-recorded exact pass). A program printed at many places is one such effect: it
    /// writes nothing at a place whose reach the earlier places cover.
    pub(super) fn validity_covers_atom(
        &self,
        heads: &Heads,
        scopes: &[ValuesPath],
        reach: &Predicate,
        ok: Option<&Predicate>,
    ) -> bool {
        if scopes.is_empty() || heads.is_empty() {
            return false;
        }
        let chain = self.validity.borrow();
        let Some(stated) = chain.effects.get(&ok.cloned()) else {
            return false;
        };
        scopes.iter().all(|scope| {
            let Some(latest) = heads.get(scope) else {
                return false;
            };
            let held = chain.held_by(Some(latest));
            let reaches = stated
                .iter()
                .filter(|id| sorted_contains(&held, **id))
                .filter_map(|id| chain.atoms.get(*id as usize))
                .map(|atom| atom.reach().clone())
                .collect::<Vec<_>>();
            !reaches.is_empty()
                && (reaches.contains(reach)
                    || self.predicate_memo.exactly_implies(
                        &Predicate::all(
                            std::iter::once(reach.clone())
                                .chain(ok.map(Predicate::negated))
                                .collect(),
                        ),
                        &Predicate::Or(reaches),
                    ))
        })
    }

    /// The heads after an effect whose reachable objects span `scopes`, classifying whether the
    /// lowered atom keeps the heap untouched, widens only a subchart's own `.Values` subtree, or
    /// falls back to widening `argument`.
    pub(super) fn append_validity_if_satisfiable(
        &self,
        heads: &Heads,
        scopes: &[ValuesPath],
        atom: Atom,
        write_scope: OpaqueWriteScope,
        chart_defaults: Option<&serde_json::Value>,
    ) -> AppendValidity {
        let OpaqueWriteScope {
            in_subchart,
            subchart_own_scope_only,
            reaches_shared_global,
        } = write_scope;
        let exact_reach = atom.exact_reach;
        let mut chain = self.validity.borrow_mut();
        let id = chain.intern_atom(atom);
        let shared_global_heads = |chain: &mut Chain| {
            if reaches_shared_global {
                Self::append_validity_id(chain, heads, &[shared_nested_global_scope()], id)
            } else {
                heads.clone()
            }
        };
        let Some(lowered) = chain
            .atoms
            .get(id as usize)
            .map(|atom| atom.lowered().clone())
        else {
            return AppendValidity::Unsatisfiable(shared_global_heads(&mut chain));
        };
        if lowered.ok.is_none() {
            let Some(lowered_reach) = lowered.reach.as_ref() else {
                return AppendValidity::Unsatisfiable(shared_global_heads(&mut chain));
            };
            let enabled_implies = self
                .instance_enabled
                .borrow()
                .as_ref()
                .is_some_and(|enabled| {
                    let mut budget = 64_usize;
                    lowered_guard_predicate(lowered_reach, &mut budget).is_some_and(|reach_pred| {
                        predicate_implies(enabled, &reach_pred, &self.predicate_memo)
                    })
                });
            if enabled_implies {
                let updated = shared_global_heads(&mut chain);
                if !in_subchart || exact_reach || !subchart_own_scope_only {
                    return AppendValidity::Unsatisfiable(updated);
                }
                return AppendValidity::WidenValues(updated);
            }
        }
        if subchart_own_scope_only
            && let Some(defaults) = chart_defaults
            && let Some(lowered_reach) = lowered.reach.as_ref()
            && guard_holds_on_defaults(lowered_reach, defaults) == Some(true)
            && lowered.ok.as_ref().is_none_or(|lowered_ok| {
                guard_holds_on_defaults(lowered_ok, defaults) == Some(false)
            })
        {
            return AppendValidity::WidenValues(shared_global_heads(&mut chain));
        }
        AppendValidity::Appended(Self::append_validity_id(&mut chain, heads, scopes, id))
    }

    fn append_validity_id(
        chain: &mut Chain,
        heads: &Heads,
        scopes: &[ValuesPath],
        id: u32,
    ) -> Heads {
        let mut map: Option<BTreeMap<ValuesPath, Validity>> = None;
        for scope in scopes {
            let current = map
                .as_ref()
                .map_or_else(|| heads.get(scope), |updated| updated.get(scope));
            let next = chain.append_id(current, id);
            if current.is_some_and(|head| head.ptr_eq(&next)) {
                continue;
            }
            map.get_or_insert_with(|| BTreeMap::clone(&heads.0))
                .insert(scope.clone(), next);
        }
        map.map_or_else(|| heads.clone(), |updated| Heads(Rc::new(updated)))
    }

    /// The heads after a join: every scope keeps the atoms of both arms.
    pub(super) fn join_validity(&self, left: &Heads, right: &Heads) -> Heads {
        if Rc::ptr_eq(&left.0, &right.0) || right.is_empty() {
            return left.clone();
        }
        if left.is_empty() {
            return right.clone();
        }
        let mut chain = self.validity.borrow_mut();
        let mut map = BTreeMap::clone(&left.0);
        for (scope, head) in right.0.iter() {
            let joined = match map.get(scope) {
                Some(existing) => chain.both(existing, head),
                None => head.clone(),
            };
            map.insert(scope.clone(), joined);
        }
        Heads(Rc::new(map))
    }

    /// Whether `heads` holds every atom of `other`, scope by scope.
    pub(super) fn validity_holds(&self, heads: &Heads, other: &Heads) -> bool {
        if Rc::ptr_eq(&heads.0, &other.0) {
            return true;
        }
        let chain = self.validity.borrow();
        other
            .0
            .iter()
            .all(|(scope, head)| chain.holds(heads.get(scope), Some(head)))
    }

    /// The `ok` condition of every atom `heads` holds beyond `base`.
    pub(super) fn validity_atoms_since(
        &self,
        heads: &Heads,
        base: &Heads,
    ) -> Vec<Option<Predicate>> {
        let chain = self.validity.borrow();
        let mut stated = Vec::new();
        for (scope, head) in heads.0.iter() {
            let held = chain.held_by(base.get(scope));
            for id in sorted_difference(&chain.held_by(Some(head)), &held) {
                if let Some(atom) = chain.atoms.get(id as usize) {
                    stated.push(atom.ok().cloned());
                }
            }
        }
        stated
    }

    /// Bitmask of scopes in `heads` selected by `paths` (for `heads.len() <= 128`).
    pub(super) fn validity_scope_mask_for_paths(
        &self,
        heads: &Heads,
        paths: &BTreeSet<ValuesPath>,
        instance: Option<&ValuesPath>,
    ) -> u128 {
        let reads_global = !paths.is_empty() && paths_contain_global(paths);
        let mut chain = self.validity.borrow_mut();
        let mut mask = 0_u128;
        for (bit, scope) in heads.0.keys().enumerate() {
            let selected = if is_shared_nested_global_scope(scope) {
                reads_global
            } else {
                scope.segments().next().is_none()
                    || (reads_global
                        && instance
                            .is_some_and(|owner| owner == scope || owner.is_descendant_of(scope)))
                    || chain.paths_overlap_scope(paths, scope)
            };
            if selected && bit < 128 {
                mask |= 1_u128 << bit;
            }
        }
        mask
    }

    /// Bitmask of scopes in `heads` selected by a single `path` (for `heads.len() <= 128`).
    pub(super) fn validity_scope_mask_for_path(
        heads: &Heads,
        path: &ValuesPath,
        instance: Option<&ValuesPath>,
    ) -> u128 {
        let reads_global = path_is_global(path);
        let mut mask = 0_u128;
        for (bit, scope) in heads.0.keys().enumerate() {
            let selected = if is_shared_nested_global_scope(scope) {
                reads_global
            } else {
                scope.segments().next().is_none()
                    || (reads_global
                        && instance
                            .is_some_and(|owner| owner == scope || owner.is_descendant_of(scope)))
                    || path == scope
                    || path.is_descendant_of(scope)
                    || scope.is_descendant_of(path)
            };
            if selected && bit < 128 {
                mask |= 1_u128 << bit;
            }
        }
        mask
    }

    /// Conjoins the heads whose bit is set in `mask`, in `heads` key order.
    pub(super) fn validity_for_scope_mask(&self, heads: &Heads, mask: u128) -> Option<Validity> {
        if mask == 0 {
            return None;
        }
        let mut chain = self.validity.borrow_mut();
        let mut conjoined: Option<Validity> = None;
        for (bit, head) in heads.0.values().enumerate() {
            if bit >= 128 || (mask & (1_u128 << bit)) == 0 {
                continue;
            }
            conjoined = Some(match conjoined {
                Some(existing) => chain.both(&existing, head),
                None => head.clone(),
            });
        }
        conjoined
    }

    /// The conjunction of the heads of `instance` and its enclosing ancestors (always including the
    /// root instance). When no render graph scopes `instance`, every head applies.
    pub(super) fn validity_for_instance(
        &self,
        heads: &Heads,
        instance: Option<&ValuesPath>,
    ) -> Option<Validity> {
        let Some(instance) = instance else {
            return self.validity_of(heads, |_| true);
        };
        self.validity_of(heads, |scope| {
            scope.segments().next().is_none()
                || instance == scope
                || instance.is_descendant_of(scope)
        })
    }

    /// The conjunction of all non-shared-global heads when a fact reads no `.Values` paths.
    pub(super) fn validity_for_zero_reads(&self, heads: &Heads) -> Option<Validity> {
        self.validity_of(heads, |scope| !is_shared_nested_global_scope(scope))
    }

    /// The conjunction of the heads of every scope `reads` selects.
    pub(super) fn validity_of(
        &self,
        heads: &Heads,
        mut reads: impl FnMut(&ValuesPath) -> bool,
    ) -> Option<Validity> {
        let mut chain = self.validity.borrow_mut();
        let mut conjoined: Option<Validity> = None;
        for (scope, head) in heads.0.iter() {
            if !reads(scope) {
                continue;
            }
            conjoined = Some(match conjoined {
                Some(existing) => chain.both(&existing, head),
                None => head.clone(),
            });
        }
        conjoined
    }
}

fn path_is_global(path: &ValuesPath) -> bool {
    matches!(
        path.segments().next(),
        Some(helm_schema_core::Segment::Literal(segment)) if segment == "global"
    )
}

fn paths_contain_global(paths: &BTreeSet<ValuesPath>) -> bool {
    static GLOBAL: std::sync::LazyLock<ValuesPath> =
        std::sync::LazyLock::new(|| ValuesPath::from_segments(["global"]));
    static GLOBAL_FIRST_CHILD: std::sync::LazyLock<ValuesPath> = std::sync::LazyLock::new(|| {
        let mut path = ValuesPath::from_segments(["global"]);
        path.push("\0");
        path
    });
    paths.contains(&*GLOBAL)
        || paths
            .range(&*GLOBAL_FIRST_CHILD..)
            .next()
            .is_some_and(|path| path.is_descendant_of(&GLOBAL))
}

impl Chain {
    fn paths_overlap_scope(&mut self, paths: &BTreeSet<ValuesPath>, scope: &ValuesPath) -> bool {
        if paths.is_empty() {
            return false;
        }
        if paths.len() <= 8 {
            return paths.iter().any(|path| {
                path == scope || path.is_descendant_of(scope) || scope.is_descendant_of(path)
            });
        }
        if let Some(bounds) = self.scope_bounds.get(scope) {
            return bounds.overlaps(paths, scope);
        }
        let bounds = ScopeBounds::new(scope);
        let overlaps = bounds.overlaps(paths, scope);
        self.scope_bounds.insert(scope.clone(), bounds);
        overlaps
    }

    fn shallow_paths_overlap_scope(
        &mut self,
        paths: &BTreeSet<ValuesPath>,
        scope: &ValuesPath,
    ) -> bool {
        if paths.is_empty() {
            return false;
        }
        if paths.len() <= 8 {
            return paths
                .iter()
                .any(|path| path == scope || path.is_descendant_of(scope));
        }
        if let Some(bounds) = self.scope_bounds.get(scope) {
            return bounds.contains_within(paths, scope);
        }
        let bounds = ScopeBounds::new(scope);
        let overlaps = bounds.contains_within(paths, scope);
        self.scope_bounds.insert(scope.clone(), bounds);
        overlaps
    }
}

impl super::Arena {
    pub(super) fn validity_implies(
        &self,
        left: Option<&Validity>,
        right: Option<&Validity>,
    ) -> bool {
        self.validity.borrow().holds(left, right)
    }

    pub(super) fn validity_atom_count(&self, head: Option<&Validity>) -> usize {
        head.map_or(0, |head| self.validity.borrow().held_by(Some(head)).len())
    }

    /// The conjunction of several facts' validity.
    pub(super) fn conjoined_validity(
        &self,
        validities: impl IntoIterator<Item = Option<Validity>>,
    ) -> Option<Validity> {
        let validities = validities.into_iter().flatten().collect::<Vec<_>>();
        let mut chain = self.validity.borrow_mut();
        validities
            .into_iter()
            .reduce(|left, right| chain.both(&left, &right))
    }

    /// Re-guards every atom of `validity` under `caller_reach`, returning `None` when every atom
    /// becomes vacuously true and falling back to `validity` when normalization exceeds budget.
    fn reguard_validity_bounded(
        &self,
        validity: &Validity,
        caller_reach: &Predicate,
        caller_exact: bool,
    ) -> Option<Validity> {
        if *caller_reach == Predicate::True && caller_exact {
            return Some(validity.clone());
        }
        if *caller_reach == Predicate::False {
            return None;
        }
        if caller_reach.node_work(128).is_none() {
            return Some(validity.clone());
        }
        let atoms = {
            let chain = self.validity.borrow();
            chain
                .held_by(Some(validity))
                .iter()
                .filter_map(|id| chain.atoms.get(*id as usize).cloned())
                .collect::<Vec<_>>()
        };
        let mut chain = self.validity.borrow_mut();
        let wrap_shared = |chain: &mut Chain| {
            Some(chain.append(
                None,
                Atom {
                    reach: caller_reach.clone(),
                    exact_reach: caller_exact,
                    ok: Some(Predicate::from(helm_schema_core::Guard::Validity(
                        validity.clone(),
                    ))),
                },
            ))
        };
        if atoms.len() > 4 {
            return wrap_shared(&mut chain);
        }
        let mut current: Option<Validity> = None;
        for atom in atoms {
            let mut budget = 1024_usize;
            let Some(reach) = self.predicate_memo.normalize_bounded(
                Predicate::all(vec![caller_reach.clone(), atom.reach().clone()]),
                &mut budget,
            ) else {
                return wrap_shared(&mut chain);
            };
            if reach == Predicate::False {
                continue;
            }
            let next = chain.append(
                current.as_ref(),
                Atom {
                    reach,
                    exact_reach: caller_exact && atom.exact_reach(),
                    ok: atom.ok().cloned(),
                },
            );
            current = Some(next);
        }
        current
    }

    /// Returns the cached root-scope validity refuter for `heads`'s root (`""`) chain head.
    pub(super) fn root_validity_refuter(&self, heads: &Heads) -> Rc<RootValidityRefuter> {
        let Some(root) = heads.get(&ValuesPath::default()) else {
            return Rc::new(RootValidityRefuter::default());
        };
        let key = root.key();
        if let Some(cached) = self.validity.borrow().refuters.get(&key) {
            return Rc::clone(cached);
        }
        let atoms = {
            let chain = self.validity.borrow();
            chain
                .held_by(Some(root))
                .iter()
                .filter_map(|id| chain.atoms.get(*id as usize))
                .filter_map(|atom| {
                    let under_reach = under_approximate(atom.reach());
                    if under_reach == Predicate::False {
                        return None;
                    }
                    let over_ok = atom.ok().map(over_approximate);
                    if over_ok == Some(Predicate::True) {
                        return None;
                    }
                    let reach_paths = under_reach.value_paths();
                    Some(RefutingAtom {
                        under_reach,
                        over_ok,
                        reach_paths,
                    })
                })
                .collect()
        };
        let refuter = Rc::new(RootValidityRefuter {
            atoms,
            cache: RefCell::new(AHashMap::new()),
        });
        let mut chain = self.validity.borrow_mut();
        if chain.refuters.len() >= 1024 {
            chain.refuters.clear();
        }
        chain.refuters.insert(key, Rc::clone(&refuter));
        refuter
    }

    /// Resolves validity for a fact whose condition is `condition` and whose subject reads
    /// unconditional deep `subjects` (fast path avoiding `ConditionalInputCollector` when no
    /// conditional text/selector refinement is possible).
    pub(super) fn validity_reading_predicate_and_paths(
        &self,
        heads: &Heads,
        condition: &Predicate,
        subjects: &BTreeSet<ValuesPath>,
        instance: Option<&ValuesPath>,
    ) -> Option<Validity> {
        self.validity_reading_predicate_and_scoped_paths(
            heads,
            condition,
            subjects,
            &BTreeSet::new(),
            &BTreeSet::new(),
            instance,
        )
    }

    /// Resolves validity for a fact whose condition is `condition` and whose subject only inspects
    /// the interior (emptiness/truthiness or top-level keys, not descendants) of `path`.
    pub(super) fn validity_reading_predicate_and_interior_path(
        &self,
        heads: &Heads,
        condition: &Predicate,
        path: &ValuesPath,
        instance: Option<&ValuesPath>,
    ) -> Option<Validity> {
        self.validity_reading_predicate_and_scoped_paths(
            heads,
            condition,
            &BTreeSet::new(),
            &BTreeSet::from([path.clone()]),
            &BTreeSet::new(),
            instance,
        )
    }

    /// Resolves validity for a fact whose condition is `condition` and whose subject only inspects
    /// the header (type, presence, or scalar value) of `path`.
    pub(super) fn validity_reading_predicate_and_header_path(
        &self,
        heads: &Heads,
        condition: &Predicate,
        path: &ValuesPath,
        instance: Option<&ValuesPath>,
    ) -> Option<Validity> {
        self.validity_reading_predicate_and_scoped_paths(
            heads,
            condition,
            &BTreeSet::new(),
            &BTreeSet::new(),
            &BTreeSet::from([path.clone()]),
            instance,
        )
    }

    fn validity_reading_predicate_and_scoped_paths(
        &self,
        heads: &Heads,
        condition: &Predicate,
        deep_subjects: &BTreeSet<ValuesPath>,
        interior_subjects: &BTreeSet<ValuesPath>,
        header_subjects: &BTreeSet<ValuesPath>,
        instance: Option<&ValuesPath>,
    ) -> Option<Validity> {
        if heads.is_empty() {
            return None;
        }
        if !heads.has_instance_scopes() {
            return heads.0.values().next().cloned();
        }
        let mut cache = ScopeMaskCache::new(self, heads, instance);
        let mut combined = cache
            .deep_paths_summary(deep_subjects)
            .join(cache.predicate_summary(condition));
        for path in interior_subjects {
            combined = combined.join(cache.shallow_interior_path_summary(path));
        }
        for path in header_subjects {
            combined = combined.join(cache.header_path_summary(path));
        }
        let shared_mask = cache.shared_global_mask();
        if !combined.overflow && !combined.has_conditional_shared_global(shared_mask) {
            return cache.resolve_unconditional(combined);
        }
        if !combined.overflow {
            let mut shared_unconditional = false;
            let mut shared_guards = Vec::new();
            collect_shared_global_reads(
                deep_subjects,
                interior_subjects,
                &mut shared_unconditional,
                &mut shared_guards,
            );
            if !shared_unconditional {
                collect_predicate_shared_global_reads(
                    condition,
                    &mut shared_unconditional,
                    &mut shared_guards,
                );
            }
            if shared_unconditional {
                return cache.resolve_unconditional(combined);
            }
            let base = self
                .validity_for_scope_mask(heads, cache.root_mask() | (combined.mask & !shared_mask));
            let shared_validity = heads.get(&shared_nested_global_scope()).and_then(|head| {
                self.filter_and_reguard_shared_global(heads, head, condition, shared_guards)
            });
            return self.conjoined_validity([base, shared_validity]);
        }
        self.validity_reading_scoped_overflow(
            heads,
            condition,
            deep_subjects,
            interior_subjects,
            header_subjects,
            instance,
        )
    }

    fn validity_reading_scoped_overflow(
        &self,
        heads: &Heads,
        condition: &Predicate,
        deep_subjects: &BTreeSet<ValuesPath>,
        interior_subjects: &BTreeSet<ValuesPath>,
        header_subjects: &BTreeSet<ValuesPath>,
        instance: Option<&ValuesPath>,
    ) -> Option<Validity> {
        let mut unconditional = deep_subjects.clone();
        let mut unconditional_interior = interior_subjects.clone();
        let mut unconditional_header = header_subjects.clone();
        collect_predicate_scoped_paths(
            condition,
            &mut unconditional_header,
            &mut unconditional_interior,
            &mut unconditional,
        );
        if unconditional.is_empty()
            && unconditional_interior.is_empty()
            && unconditional_header.is_empty()
        {
            return self.validity_for_zero_reads(heads);
        }
        let reads_global = (!unconditional.is_empty() && paths_contain_global(&unconditional))
            || (!unconditional_interior.is_empty()
                && paths_contain_global(&unconditional_interior))
            || (!unconditional_header.is_empty() && paths_contain_global(&unconditional_header));
        let mut shared_unconditional = !unconditional_header.is_empty()
            && paths_contain_shared_global_member(&unconditional_header);
        let mut shared_guards = Vec::new();
        if !shared_unconditional {
            collect_shared_global_reads(
                &unconditional,
                &unconditional_interior,
                &mut shared_unconditional,
                &mut shared_guards,
            );
        }
        let mut direct = Vec::new();
        let mut shared_head_conditional: Option<Validity> = None;
        {
            let mut chain = self.validity.borrow_mut();
            for (scope, head) in heads.0.iter() {
                if is_shared_nested_global_scope(scope) {
                    if shared_unconditional {
                        direct.push(head.clone());
                    } else if !shared_guards.is_empty() {
                        shared_head_conditional = Some(head.clone());
                    }
                    continue;
                }
                let selected = scope.segments().next().is_none()
                    || (reads_global
                        && instance
                            .is_some_and(|owner| owner == scope || owner.is_descendant_of(scope)))
                    || chain.paths_overlap_scope(&unconditional, scope)
                    || chain.shallow_paths_overlap_scope(&unconditional_interior, scope)
                    || chain.shallow_paths_overlap_scope(&unconditional_header, scope);
                if selected {
                    direct.push(head.clone());
                }
            }
        }
        if let Some(head) = shared_head_conditional
            && let Some(reguarded) =
                self.filter_and_reguard_shared_global(heads, &head, condition, shared_guards)
        {
            direct.push(reguarded);
        }
        let mut chain = self.validity.borrow_mut();
        direct
            .into_iter()
            .reduce(|left, right| chain.both(&left, &right))
    }

    fn filter_and_reguard_shared_global(
        &self,
        heads: &Heads,
        shared_head: &Validity,
        ambient: &Predicate,
        shared_guards: Vec<Predicate>,
    ) -> Option<Validity> {
        if shared_guards.is_empty() {
            return None;
        }
        let refuter = self.root_validity_refuter(heads);
        let mut feasible = Vec::with_capacity(shared_guards.len());
        for guard in shared_guards {
            let effective = if *ambient == Predicate::True {
                guard.clone()
            } else {
                let mut norm_budget = 256_usize;
                self.predicate_memo
                    .normalize_bounded(
                        Predicate::all(vec![ambient.clone(), guard.clone()]),
                        &mut norm_budget,
                    )
                    .unwrap_or_else(|| Predicate::And(vec![ambient.clone(), guard.clone()]))
            };
            if effective == Predicate::False {
                continue;
            }
            if effective.node_work(512).is_some()
                && !self.predicate_memo.may_be_true(effective.clone())
            {
                continue;
            }
            if refuter.refutes(&effective, &self.predicate_memo) {
                continue;
            }
            feasible.push(guard);
        }
        if feasible.is_empty() {
            return None;
        }
        if feasible.len() > 1 {
            feasible.sort();
            feasible.dedup();
        }
        self.reguard_head_under_guards(shared_head, feasible)
    }

    /// Resolves validity for a fact whose reads split into unconditional paths and guarded paths.
    ///
    /// Root scope `""` and every non-root scope overlapping an unconditional read are conjoined
    /// directly. A non-root scope `S` overlapping only guarded reads `g_1, ..., g_k` is conjoined
    /// re-guarded under an over-approximation of `g_1 ∨ ... ∨ g_k`, preserving soundness while
    /// keeping unrelated subchart atoms off inactive branches.
    pub(super) fn validity_reading_conditional(
        &self,
        heads: &Heads,
        reads: &ConditionalReads,
        instance: Option<&ValuesPath>,
    ) -> Option<Validity> {
        if heads.is_empty() {
            return None;
        }
        if !heads.has_instance_scopes() {
            return heads.0.values().next().cloned();
        }
        if reads.unconditional_mask == 0
            && reads.guarded_by_scope.is_empty()
            && reads.unconditional.is_empty()
            && reads.unconditional_interior.is_empty()
            && reads.unconditional_header.is_empty()
            && reads.guarded.is_empty()
            && reads.guarded_interior.is_empty()
            && reads.guarded_header.is_empty()
            && !reads.saw_any_read
        {
            return self.validity_for_zero_reads(heads);
        }
        let (mut direct, mut reguarded_scopes) =
            self.collect_conditional_scopes(heads, reads, instance);
        let mut selected = std::mem::take(&mut direct);
        for (head, guards) in reguarded_scopes.drain(..) {
            if let Some(reguarded) = self.reguard_head_under_guards(&head, guards) {
                selected.push(reguarded);
            }
        }
        let mut chain = self.validity.borrow_mut();
        selected
            .into_iter()
            .reduce(|left, right| chain.both(&left, &right))
    }

    fn reguard_head_under_guards(
        &self,
        head: &Validity,
        guards: Vec<Predicate>,
    ) -> Option<Validity> {
        let combined = if let [single] = guards.as_slice() {
            single.clone()
        } else {
            let disjunction = Predicate::Or(guards);
            let mut budget = 256_usize;
            self.predicate_memo
                .normalize_bounded(disjunction.clone(), &mut budget)
                .unwrap_or(disjunction)
        };
        let exact = !combined.contains_approximation();
        let over = over_approximate(&combined);
        if over == Predicate::False {
            return None;
        }
        if over == Predicate::True {
            return Some(head.clone());
        }
        self.reguard_validity_bounded(head, &over, exact)
    }

    fn collect_conditional_scopes(
        &self,
        heads: &Heads,
        reads: &ConditionalReads,
        instance: Option<&ValuesPath>,
    ) -> (Vec<Validity>, Vec<(Validity, Vec<Predicate>)>) {
        let has_overflow_paths = !reads.unconditional.is_empty()
            || !reads.unconditional_interior.is_empty()
            || !reads.unconditional_header.is_empty()
            || !reads.guarded.is_empty()
            || !reads.guarded_interior.is_empty()
            || !reads.guarded_header.is_empty();
        if has_overflow_paths {
            return self.collect_overflow_conditional_scopes(heads, reads, instance);
        }
        let mut direct = Vec::new();
        let mut reguarded_scopes = Vec::new();
        for (bit, (scope, head)) in heads.0.iter().enumerate() {
            if scope.segments().next().is_none()
                || (bit < 128 && (reads.unconditional_mask & (1_u128 << bit)) != 0)
            {
                direct.push(head.clone());
                continue;
            }
            if let Some(guards) = u8::try_from(bit)
                .ok()
                .and_then(|index| reads.guarded_by_scope.get(&index))
                && !guards.is_empty()
            {
                let mut sorted = guards.clone();
                if sorted.len() > 1 {
                    sorted.sort();
                    sorted.dedup();
                }
                reguarded_scopes.push((head.clone(), sorted));
            }
        }
        (direct, reguarded_scopes)
    }

    fn collect_overflow_conditional_scopes(
        &self,
        heads: &Heads,
        reads: &ConditionalReads,
        instance: Option<&ValuesPath>,
    ) -> (Vec<Validity>, Vec<(Validity, Vec<Predicate>)>) {
        let mut direct = Vec::new();
        let mut reguarded_scopes = Vec::new();
        let unconditional_global = (!reads.unconditional.is_empty()
            && paths_contain_global(&reads.unconditional))
            || (!reads.unconditional_interior.is_empty()
                && paths_contain_global(&reads.unconditional_interior))
            || (!reads.unconditional_header.is_empty()
                && paths_contain_global(&reads.unconditional_header));
        let mut unconditional_shared_global = !reads.unconditional_header.is_empty()
            && paths_contain_shared_global_member(&reads.unconditional_header);
        let mut unconditional_shared_guards = Vec::new();
        if !unconditional_shared_global {
            collect_shared_global_reads(
                &reads.unconditional,
                &reads.unconditional_interior,
                &mut unconditional_shared_global,
                &mut unconditional_shared_guards,
            );
        }
        let mut chain = self.validity.borrow_mut();
        for (bit, (scope, head)) in heads.0.iter().enumerate() {
            let shared_global_scope = is_shared_nested_global_scope(scope);
            let in_instance =
                instance.is_some_and(|owner| owner == scope || owner.is_descendant_of(scope));
            let unconditional_selected = if shared_global_scope {
                (bit < 128 && (reads.unconditional_mask & (1_u128 << bit)) != 0)
                    || unconditional_shared_global
            } else {
                scope.segments().next().is_none()
                    || (bit < 128 && (reads.unconditional_mask & (1_u128 << bit)) != 0)
                    || (unconditional_global && in_instance)
                    || chain.paths_overlap_scope(&reads.unconditional, scope)
                    || chain.shallow_paths_overlap_scope(&reads.unconditional_interior, scope)
                    || chain.shallow_paths_overlap_scope(&reads.unconditional_header, scope)
            };
            if unconditional_selected {
                direct.push(head.clone());
                continue;
            }
            let mut guards = u8::try_from(bit)
                .ok()
                .and_then(|index| reads.guarded_by_scope.get(&index))
                .cloned()
                .unwrap_or_default();
            if shared_global_scope {
                push_overflow_shared_global_guards(
                    reads,
                    &unconditional_shared_guards,
                    &mut guards,
                );
            } else {
                push_overflow_regular_scope_guards(
                    reads,
                    scope,
                    in_instance,
                    &mut chain,
                    &mut guards,
                );
            }
            if !guards.is_empty() {
                if guards.len() > 1 {
                    guards.sort();
                    guards.dedup();
                }
                reguarded_scopes.push((head.clone(), guards));
            }
        }
        (direct, reguarded_scopes)
    }

    /// Re-guards every atom of `validity` under `caller_reach` and returns their conjunction, or
    /// `None` when `caller_reach` makes every atom vacuously true.
    pub(super) fn reguard_validity(
        &self,
        validity: &Validity,
        caller_reach: &Predicate,
        caller_exact: bool,
    ) -> Option<Validity> {
        if *caller_reach == Predicate::True && caller_exact {
            return Some(validity.clone());
        }
        if *caller_reach == Predicate::False {
            return None;
        }
        let atoms = {
            let chain = self.validity.borrow();
            chain
                .held_by(Some(validity))
                .iter()
                .filter_map(|id| chain.atoms.get(*id as usize).cloned())
                .collect::<Vec<_>>()
        };
        let mut chain = self.validity.borrow_mut();
        let mut current: Option<Validity> = None;
        for atom in atoms {
            let reach = self.predicate_memo.normalize(Predicate::all(vec![
                caller_reach.clone(),
                atom.reach().clone(),
            ]));
            if reach == Predicate::False {
                continue;
            }
            let next = chain.append(
                current.as_ref(),
                Atom {
                    reach,
                    exact_reach: caller_exact && atom.exact_reach(),
                    ok: atom.ok().cloned(),
                },
            );
            current = Some(next);
        }
        current
    }

    /// Appends every atom of `summary` onto `caller`, re-guarded by `caller_reach`.
    pub(super) fn reguard_heads(
        &self,
        caller: &Heads,
        summary: &Heads,
        caller_reach: &Predicate,
        caller_exact: bool,
    ) -> Heads {
        if summary.is_empty() || *caller_reach == Predicate::False {
            return caller.clone();
        }
        let mut map = BTreeMap::clone(&caller.0);
        for (scope, head) in summary.0.iter() {
            let Some(reguarded) = self.reguard_validity(head, caller_reach, caller_exact) else {
                continue;
            };
            let mut chain = self.validity.borrow_mut();
            let merged = match map.get(scope) {
                Some(existing) => chain.both(existing, &reguarded),
                None => reguarded,
            };
            map.insert(scope.clone(), merged);
        }
        Heads(Rc::new(map))
    }
}

impl super::DocumentExecution {
    pub(crate) fn joined_validity(
        &self,
        left: Option<&Validity>,
        right: Option<&Validity>,
    ) -> Option<Validity> {
        let (Some(left), Some(right)) = (left, right) else {
            return left.or(right).cloned();
        };
        if left.ptr_eq(right) {
            return Some(left.clone());
        }
        let arena = &self.exits.first()?.state.heap.arena;
        arena.conjoined_validity([Some(left.clone()), Some(right.clone())])
    }
}

/// `predicate ∧ validity`: the condition a fact recorded under `validity` is claimed under.
pub(super) fn conjoin(predicate: Predicate, validity: Option<&Validity>) -> Predicate {
    match validity {
        Some(validity) if predicate != Predicate::False => Predicate::all(vec![
            predicate,
            Predicate::from(helm_schema_core::Guard::Validity(validity.clone())),
        ]),
        Some(_) | None => predicate,
    }
}

/// Whether `antecedent` entails `consequent` under the domain-aware feasibility solver.
pub(super) fn predicate_implies(
    antecedent: &Predicate,
    consequent: &Predicate,
    memo: &PredicateMemo,
) -> bool {
    if antecedent.contains_approximation() || consequent.contains_approximation() {
        return false;
    }
    let counterexample = Predicate::And(vec![antecedent.clone(), consequent.negated()]);
    counterexample.node_work(512).is_some() && !memo.may_be_true(counterexample)
}

/// Over-approximation of `predicate` with no `Approximate` nodes (`predicate ⇒ result`).
pub(crate) fn over_approximate(predicate: &Predicate) -> Predicate {
    if !predicate.contains_approximation() {
        return predicate.clone();
    }
    let mut cache = AHashMap::new();
    approx_with_polarity(predicate, true, None, &mut cache)
}

/// Under-approximation of `predicate` with no `Approximate` nodes (`result ⇒ predicate`).
pub(crate) fn under_approximate(predicate: &Predicate) -> Predicate {
    if !predicate.contains_approximation() {
        return predicate.clone();
    }
    let mut cache = AHashMap::new();
    approx_with_polarity(predicate, false, None, &mut cache)
}

/// Under-approximation of `predicate` with neither `Approximate` nodes nor single-round
/// conditions (`EachMember` paths or `RangeKey*` tests) outside `bound_collections`
/// (`result ⇒ predicate` for every member instantiation).
pub(crate) fn under_approximate_unbound_wildcards(
    predicate: &Predicate,
    bound_collections: &BTreeSet<ValuesPath>,
) -> Predicate {
    if !predicate.contains_approximation()
        && !predicate_has_unbound_one_round(predicate, Some(bound_collections))
    {
        return predicate.clone();
    }
    let mut cache = AHashMap::new();
    approx_with_polarity(predicate, false, Some(bound_collections), &mut cache)
}

/// Whether `predicate` speaks about a single round of a loop: it mentions an each-member path or a
/// range-key condition anywhere in the formula.
pub(crate) fn predicate_about_one_round(predicate: &Predicate) -> bool {
    predicate_has_unbound_one_round(predicate, None)
}

/// Collects every collection path bound positively by `Guard::Range` in `predicate`.
pub(crate) fn positive_range_collections(predicate: &Predicate) -> BTreeSet<ValuesPath> {
    let mut out = BTreeSet::new();
    let mut visited = ahash::AHashSet::new();
    collect_positive_range_collections(predicate, &mut visited, &mut out);
    out
}

fn collect_positive_range_collections(
    predicate: &Predicate,
    visited: &mut ahash::AHashSet<usize>,
    out: &mut BTreeSet<ValuesPath>,
) {
    if !visited.insert(predicate.node_id()) {
        return;
    }
    match predicate.kind() {
        PredicateKind::Guard(Guard::Range { path }) => {
            out.insert(path.clone());
        }
        PredicateKind::And(items) => {
            for item in items {
                collect_positive_range_collections(item, visited, out);
            }
        }
        PredicateKind::Approximate {
            sound_subset: Some(subset),
            ..
        } => collect_positive_range_collections(subset, visited, out),
        PredicateKind::True
        | PredicateKind::False
        | PredicateKind::Guard(_)
        | PredicateKind::Not(_)
        | PredicateKind::Or(_)
        | PredicateKind::Approximate {
            sound_subset: None, ..
        } => {}
    }
}

fn path_has_unbound_each_member(
    path: &ValuesPath,
    bound_collections: Option<&BTreeSet<ValuesPath>>,
) -> bool {
    let Some(bound_collections) = bound_collections else {
        return path
            .segments()
            .any(helm_schema_core::Segment::is_each_member);
    };
    let segments = path.segments().collect::<Vec<_>>();
    for (idx, segment) in segments.iter().enumerate() {
        if segment.is_each_member() {
            let collection = ValuesPath::from_segments(
                segments
                    .get(..idx)
                    .unwrap_or_default()
                    .iter()
                    .copied()
                    .cloned(),
            );
            if !bound_collections.contains(&collection) {
                return true;
            }
        }
    }
    false
}

fn guard_speaks_about_one_round(
    guard: &Guard,
    bound_collections: Option<&BTreeSet<ValuesPath>>,
) -> bool {
    match guard {
        Guard::RangeKeyPrefix { path, prefix: _ }
        | Guard::RangeKeyEquals { path, key: _ }
        | Guard::RangeKeyMatches { path, pattern: _ } => {
            bound_collections.is_none_or(|bound| !bound.contains(path))
                || path_has_unbound_each_member(path, bound_collections)
        }
        Guard::AnyOf { alternatives } => alternatives.iter().any(|branch| {
            branch
                .iter()
                .any(|inner| guard_speaks_about_one_round(inner, bound_collections))
        }),
        Guard::Or { paths } => paths
            .iter()
            .any(|path| path_has_unbound_each_member(path, bound_collections)),
        Guard::Truthy { path }
        | Guard::Not { path }
        | Guard::Eq { path, value: _ }
        | Guard::NotEq { path, value: _ }
        | Guard::Absent { path }
        | Guard::MatchesPattern {
            path,
            pattern: _,
            templated: _,
        }
        | Guard::MatchesValue { path, pattern: _ }
        | Guard::CollectionPattern {
            path,
            domain: _,
            quantifier: _,
            pattern: _,
        }
        | Guard::NotMatchesPattern { path, pattern: _ }
        | Guard::Range { path }
        | Guard::With { path }
        | Guard::Default { path }
        | Guard::TypeIs {
            path,
            schema_type: _,
        }
        | Guard::NotTypeIs {
            path,
            schema_type: _,
        }
        | Guard::IntGt { path, bound: _ }
        | Guard::IntLt { path, bound: _ }
        | Guard::AtMostOneMember { path }
        | Guard::MinMembers { path, bound: _ }
        | Guard::HasKey { path, key: _ }
        | Guard::NotHasKey { path, key: _ }
        | Guard::ContainsEquals { path, value: _ }
        | Guard::ContainsMemberEquals {
            path,
            member: _,
            value: _,
        }
        | Guard::ContainsTruthyMember { path, member: _ } => {
            path_has_unbound_each_member(path, bound_collections)
        }
        Guard::Validity(_) => false,
    }
}

fn predicate_has_unbound_one_round(
    predicate: &Predicate,
    bound_collections: Option<&BTreeSet<ValuesPath>>,
) -> bool {
    fn walk(
        predicate: &Predicate,
        bound_collections: Option<&BTreeSet<ValuesPath>>,
        visited: &mut Option<AHashSet<usize>>,
    ) -> bool {
        if let Some(seen) = visited.as_mut()
            && !seen.insert(predicate.node_id())
        {
            return false;
        }
        match predicate.kind() {
            PredicateKind::True | PredicateKind::False => false,
            PredicateKind::Guard(guard) => guard_speaks_about_one_round(guard, bound_collections),
            PredicateKind::Approximate {
                marker: _,
                paths,
                role: _,
                sound_subset,
            } => {
                paths
                    .iter()
                    .any(|path| path_has_unbound_each_member(path, bound_collections))
                    || sound_subset.is_some_and(|subset| walk(subset, bound_collections, visited))
            }
            PredicateKind::Not(inner) => walk(inner, bound_collections, visited),
            PredicateKind::And(items) | PredicateKind::Or(items) => items
                .iter()
                .any(|item| walk(item, bound_collections, visited)),
        }
    }

    let mut visited = (predicate.syntax_size() > 32).then(AHashSet::new);
    walk(predicate, bound_collections, &mut visited)
}

/// The guard of `predicate` if it tests one round of a loop outside `bound_collections`.
fn one_round_test<'predicate>(
    predicate: &'predicate Predicate,
    bound_collections: Option<&BTreeSet<ValuesPath>>,
) -> Option<&'predicate Guard> {
    match predicate.kind() {
        PredicateKind::Guard(guard)
            if bound_collections.is_some()
                && guard_speaks_about_one_round(guard, bound_collections) =>
        {
            Some(guard)
        }
        _ => None,
    }
}

fn approx_with_polarity(
    predicate: &Predicate,
    over: bool,
    bound_collections: Option<&BTreeSet<ValuesPath>>,
    cache: &mut AHashMap<(usize, bool), Predicate>,
) -> Predicate {
    let key = (predicate.node_id(), over);
    if let Some(cached) = cache.get(&key) {
        return cached.clone();
    }
    let resolved = match predicate.kind() {
        PredicateKind::True => Predicate::True,
        PredicateKind::False => Predicate::False,
        PredicateKind::Guard(_) => match one_round_test(predicate, bound_collections) {
            None => predicate.clone(),
            Some(_) if over => Predicate::True,
            Some(test) => super::quoted::all_members_match(&[test])
                .pop()
                .unwrap_or(Predicate::False),
        },
        PredicateKind::Approximate {
            marker: _,
            paths: _,
            role: _,
            sound_subset,
        } => {
            if over {
                Predicate::True
            } else if let Some(subset) = sound_subset {
                approx_with_polarity(subset, false, bound_collections, cache)
            } else {
                Predicate::False
            }
        }
        PredicateKind::Not(inner) => {
            approx_with_polarity(inner, !over, bound_collections, cache).negated()
        }
        PredicateKind::And(items) => {
            let mut resolved = Vec::with_capacity(items.len());
            for item in items {
                let next = approx_with_polarity(item, over, bound_collections, cache);
                if next == Predicate::False {
                    cache.insert(key, Predicate::False);
                    return Predicate::False;
                }
                if next != Predicate::True {
                    resolved.push(next);
                }
            }
            Predicate::all(resolved)
        }
        PredicateKind::Or(items) => {
            let mut resolved = Vec::with_capacity(items.len());
            let mut round_tests = Vec::new();
            for item in items {
                if !over && let Some(test) = one_round_test(item, bound_collections) {
                    round_tests.push(test);
                    continue;
                }
                let next = approx_with_polarity(item, over, bound_collections, cache);
                if next == Predicate::True {
                    cache.insert(key, Predicate::True);
                    return Predicate::True;
                }
                if next != Predicate::False {
                    resolved.push(next);
                }
            }
            resolved.extend(super::quoted::all_members_match(&round_tests));
            match resolved.as_slice() {
                [] => Predicate::False,
                [single] => single.clone(),
                _ => Predicate::Or(resolved),
            }
        }
    };
    cache.insert(key, resolved.clone());
    resolved
}

#[derive(Debug)]
struct RefutingAtom {
    under_reach: Predicate,
    over_ok: Option<Predicate>,
    reach_paths: BTreeSet<ValuesPath>,
}

/// For any JSON string, `¬MatchesPattern(path, r"\{\{")` entails `MatchesValue(path, TemplateActionFree)`,
/// bridging `input_shape`'s string pattern guard and `toJson`'s recursive `TemplateActionFree` guard.
fn collect_string_action_free_consequences(predicate: &Predicate, out: &mut Vec<Predicate>) {
    match predicate.kind() {
        PredicateKind::And(items) => {
            for item in items {
                collect_string_action_free_consequences(item, out);
            }
        }
        PredicateKind::Not(inner) => {
            if let PredicateKind::Guard(Guard::MatchesPattern {
                path,
                pattern,
                templated: false,
            }) = inner.kind()
                && pattern == r"\{\{"
            {
                out.push(Predicate::Or(vec![
                    Predicate::from(Guard::TypeIs {
                        path: path.clone(),
                        schema_type: "string".to_owned(),
                    })
                    .negated(),
                    Predicate::from(Guard::MatchesValue {
                        path: path.clone(),
                        pattern: ValuePattern::TemplateActionFree.into(),
                    }),
                ]));
            }
        }
        PredicateKind::True
        | PredicateKind::False
        | PredicateKind::Guard(_)
        | PredicateKind::Or(_)
        | PredicateKind::Approximate {
            marker: _,
            paths: _,
            role: _,
            sound_subset: _,
        } => {}
    }
}

/// Atoms from the root validity scope (`""`), which is always conjoined into every fact's validity.
/// Any branch condition refuted by these atoms is impossible whenever the fact's validity holds.
#[derive(Debug, Default)]
pub(super) struct RootValidityRefuter {
    atoms: Vec<RefutingAtom>,
    cache: RefCell<AHashMap<Predicate, bool>>,
}

impl RootValidityRefuter {
    pub(super) fn refutes(&self, condition: &Predicate, memo: &PredicateMemo) -> bool {
        if self.atoms.is_empty() {
            return false;
        }
        if let Some(&cached) = self.cache.borrow().get(condition) {
            return cached;
        }
        let refuted = self.compute_refutes(condition, memo);
        let mut cache = self.cache.borrow_mut();
        if cache.len() >= 4096 {
            cache.clear();
        }
        cache.insert(condition.clone(), refuted);
        refuted
    }

    fn compute_refutes(&self, condition: &Predicate, memo: &PredicateMemo) -> bool {
        let over_cond = over_approximate(condition);
        if over_cond == Predicate::False {
            return true;
        }
        if over_cond.node_work(512).is_none() {
            return false;
        }
        if !memo.may_be_true(over_cond.clone()) {
            return true;
        }
        let cond_paths = over_cond.value_paths();
        let mut contradicting_reaches = Vec::new();
        for atom in &self.atoms {
            let overlaps = atom.under_reach == Predicate::True
                || atom.reach_paths.iter().any(|reach_path| {
                    cond_paths.iter().any(|cond_path| {
                        cond_path == reach_path
                            || cond_path.is_descendant_of(reach_path)
                            || reach_path.is_descendant_of(cond_path)
                    })
                });
            if !overlaps {
                continue;
            }
            let ok_contradicted = match &atom.over_ok {
                None => true,
                Some(ok) if *ok == Predicate::False => true,
                Some(ok) if memo.independent(&over_cond, ok) => false,
                Some(ok) => {
                    let mut conjuncts = vec![over_cond.clone(), ok.clone()];
                    collect_string_action_free_consequences(ok, &mut conjuncts);
                    let conj = Predicate::And(conjuncts);
                    conj.node_work(512).is_some() && !memo.may_be_true(conj)
                }
            };
            if !ok_contradicted {
                continue;
            }
            if predicate_implies(&over_cond, &atom.under_reach, memo) {
                return true;
            }
            if contradicting_reaches.len() < 8 {
                contradicting_reaches.push(atom.under_reach.clone());
            }
        }
        if contradicting_reaches.len() >= 2 {
            let combined = Predicate::Or(contradicting_reaches);
            if predicate_implies(&over_cond, &combined, memo) {
                return true;
            }
        }
        false
    }
}

/// Over-approximating bitmask of `heads` non-root scopes that a predicate, value, or output
/// subtree can touch, plus whether it reads any `.Values` path at all.
///
/// Computed without BDD normalization or path cloning so documents, `Select` arms, and `observe`
/// sites whose reachable scopes are already unconditionally selected or covered by an ancestor
/// guard bypass `ConditionalInputCollector` and `refine_guard` entirely.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ScopeSummary {
    /// Bit `i` is set iff the `i`-th entry of `heads.0` (a non-root scope) may be touched.
    pub(super) mask: u128,
    /// Whether `shared_global_mask` is touched unconditionally (depth >= 4, non-literal global,
    /// root `""`, or budget exhaustion). When `false` while `(mask & shared_global_mask) != 0`,
    /// every shared-global dependency in this subtree is guarded by a container `TypeIs` check on
    /// a depth 1..=3 literal `global` path.
    pub(super) shared_global_unconditional: bool,
    /// Whether any `.Values` path (root or non-root) is read.
    pub(super) any_read: bool,
    /// Set when `heads.0.len() > 128` so bitmask pruning falls back to full traversal.
    pub(super) overflow: bool,
}

impl ScopeSummary {
    pub(super) const EMPTY: Self = Self {
        mask: 0,
        shared_global_unconditional: false,
        any_read: false,
        overflow: false,
    };

    pub(super) fn join(self, other: Self) -> Self {
        Self {
            mask: self.mask | other.mask,
            shared_global_unconditional: self.shared_global_unconditional
                || other.shared_global_unconditional,
            any_read: self.any_read || other.any_read,
            overflow: self.overflow || other.overflow,
        }
    }

    /// Whether this summary may touch a scope not already covered by `selected` (or overflows).
    pub(super) fn has_unselected_scope(self, selected: u128) -> bool {
        self.overflow || (self.mask & !selected) != 0
    }

    /// Whether this summary touches `shared_global_mask` only conditionally via depth 1..=3
    /// literal `global` container checks.
    pub(super) fn has_conditional_shared_global(self, shared_global_mask: u128) -> bool {
        shared_global_mask != 0
            && (self.mask & shared_global_mask) != 0
            && !self.shared_global_unconditional
    }

    /// The scope bits of `self` that are touched unconditionally (stripping `shared_global_mask`
    /// when it is only conditionally touched).
    pub(super) fn unconditional_mask(self, shared_global_mask: u128) -> u128 {
        if self.shared_global_unconditional {
            self.mask
        } else {
            self.mask & !shared_global_mask
        }
    }
}

/// Per-exit zero-BDD memo classifying predicates, output nodes, parts, text terms, and frozen
/// values into exact bitmasks over the non-root scopes in `heads`.
pub(super) struct ScopeMaskCache<'a> {
    arena: &'a super::Arena,
    heads: &'a Heads,
    overflow: bool,
    root_mask: u128,
    all_mask: u128,
    non_root_all_mask: u128,
    global_mask: u128,
    shared_global_mask: u128,
    non_root_scopes: Vec<(u128, &'a ValuesPath, Option<&'a str>)>,
    predicates: AHashMap<Predicate, ScopeSummary>,
    parts: AHashMap<*const super::text_dag::TextParts, ScopeSummary>,
    nodes: AHashMap<*const super::OutputNode, ScopeSummary>,
    values: AHashMap<(*const super::ValueNode, u64), ScopeSummary>,
    terms: AHashMap<*const super::text::TextTerm, ScopeSummary>,
}

impl<'a> ScopeMaskCache<'a> {
    pub(super) fn new(
        arena: &'a super::Arena,
        heads: &'a Heads,
        instance: Option<&'a ValuesPath>,
    ) -> Self {
        let overflow = heads.0.len() > 128;
        let mut root_mask = 0_u128;
        let mut all_mask = 0_u128;
        let mut non_root_all_mask = 0_u128;
        let mut global_mask = 0_u128;
        let mut shared_global_mask = 0_u128;
        let mut non_root_scopes = Vec::with_capacity(heads.0.len());
        for (bit, scope) in heads.0.keys().enumerate() {
            if bit >= 128 {
                break;
            }
            let mask_bit = 1_u128 << bit;
            all_mask |= mask_bit;
            match scope.segments().next() {
                None => {
                    root_mask |= mask_bit;
                }
                Some(first) => {
                    non_root_all_mask |= mask_bit;
                    if is_shared_nested_global_scope(scope) {
                        shared_global_mask |= mask_bit;
                        continue;
                    }
                    if instance.is_some_and(|owner| owner == scope || owner.is_descendant_of(scope))
                    {
                        global_mask |= mask_bit;
                    }
                    non_root_scopes.push((mask_bit, scope, first.literal()));
                }
            }
        }
        Self {
            arena,
            heads,
            overflow,
            root_mask,
            all_mask,
            non_root_all_mask,
            global_mask,
            shared_global_mask,
            non_root_scopes,
            predicates: AHashMap::new(),
            parts: AHashMap::new(),
            nodes: AHashMap::new(),
            values: AHashMap::new(),
            terms: AHashMap::new(),
        }
    }

    pub(super) fn root_mask(&self) -> u128 {
        self.root_mask
    }

    pub(super) fn all_mask(&self) -> u128 {
        self.all_mask
    }

    pub(super) fn shared_global_mask(&self) -> u128 {
        self.shared_global_mask
    }

    pub(super) fn is_overflow(&self) -> bool {
        self.overflow
    }

    pub(super) fn resolve_unconditional(&self, summary: ScopeSummary) -> Option<Validity> {
        if !summary.any_read {
            return self.arena.validity_for_zero_reads(self.heads);
        }
        self.arena
            .validity_for_scope_mask(self.heads, self.root_mask | summary.mask)
    }

    fn is_saturated(&self, summary: ScopeSummary) -> bool {
        summary.overflow
            || (summary.any_read
                && summary.mask == self.non_root_all_mask
                && (self.shared_global_mask == 0 || summary.shared_global_unconditional))
    }

    fn deep_path_summary(&self, path: &ValuesPath) -> ScopeSummary {
        match path.segments().next() {
            None => ScopeSummary {
                mask: self.non_root_all_mask,
                shared_global_unconditional: self.shared_global_mask != 0,
                any_read: true,
                overflow: self.overflow,
            },
            Some(helm_schema_core::Segment::Literal(first)) => {
                let (mut mask, shared_global_unconditional) = if first == "global" {
                    let shared_read = shared_global_deep_read(path);
                    let shared_bits = match shared_read {
                        SharedGlobalRead::None => 0,
                        SharedGlobalRead::Unconditional | SharedGlobalRead::Guarded(_) => {
                            self.shared_global_mask
                        }
                    };
                    (
                        self.global_mask | shared_bits,
                        self.shared_global_mask != 0
                            && matches!(shared_read, SharedGlobalRead::Unconditional),
                    )
                } else {
                    (0, false)
                };
                for &(bit, scope, scope_first) in &self.non_root_scopes {
                    if (mask & bit) != 0 {
                        continue;
                    }
                    if scope_first.is_some_and(|seg| seg != first.as_str()) {
                        continue;
                    }
                    if path == scope || path.is_descendant_of(scope) || scope.is_descendant_of(path)
                    {
                        mask |= bit;
                    }
                }
                ScopeSummary {
                    mask,
                    shared_global_unconditional,
                    any_read: true,
                    overflow: self.overflow,
                }
            }
            Some(_) => {
                let mut mask = 0_u128;
                for &(bit, scope, _) in &self.non_root_scopes {
                    if path == scope || path.is_descendant_of(scope) || scope.is_descendant_of(path)
                    {
                        mask |= bit;
                    }
                }
                ScopeSummary {
                    mask,
                    shared_global_unconditional: false,
                    any_read: true,
                    overflow: self.overflow,
                }
            }
        }
    }

    /// Summary for a shallow check that inspects only the Go type, presence, or scalar value at
    /// `path` (never a map's entries). Under Helm's `coalesceGlobals`, `global` (depth 1) and each
    /// `global.<k1>` table (depth 2) are copied per chart instance, so another instance can alter
    /// such a header check only at depth >= 4 (`global.<k1>.<k2>.<k3>...`).
    fn header_path_summary(&self, path: &ValuesPath) -> ScopeSummary {
        let shared = path_is_shared_global_member(path);
        self.shallow_path_summary_with_shared(path, shared, shared)
    }

    /// Summary for a shallow check that inspects a container's interior (`Truthy`, `HasKey`,
    /// `Range`, `MinMembers`). Under Helm's `coalesceGlobals`, `global` (depth 1) and
    /// `global.<k1>` (depth 2) are copied per instance while depth 3 (`global.<k1>.<k2>`) is
    /// shared only when it is an `object`, and depth >= 4 is shared unconditionally.
    fn shallow_interior_path_summary(&self, path: &ValuesPath) -> ScopeSummary {
        match shared_global_interior_read(path) {
            SharedGlobalRead::None => self.shallow_path_summary_with_shared(path, false, false),
            SharedGlobalRead::Guarded(_) => {
                self.shallow_path_summary_with_shared(path, true, false)
            }
            SharedGlobalRead::Unconditional => {
                self.shallow_path_summary_with_shared(path, true, true)
            }
        }
    }

    fn shallow_path_summary_with_shared(
        &self,
        path: &ValuesPath,
        selects_shared_global: bool,
        shared_global_unconditional: bool,
    ) -> ScopeSummary {
        match path.segments().next() {
            None => ScopeSummary {
                mask: 0,
                shared_global_unconditional: false,
                any_read: true,
                overflow: false,
            },
            Some(helm_schema_core::Segment::Literal(first)) => {
                let mut mask = if first == "global" {
                    self.global_mask
                        | if selects_shared_global {
                            self.shared_global_mask
                        } else {
                            0
                        }
                } else {
                    0
                };
                for &(bit, scope, scope_first) in &self.non_root_scopes {
                    if (mask & bit) != 0 {
                        continue;
                    }
                    if scope_first.is_some_and(|seg| seg != first.as_str()) {
                        continue;
                    }
                    if path == scope || path.is_descendant_of(scope) {
                        mask |= bit;
                    }
                }
                ScopeSummary {
                    mask,
                    shared_global_unconditional: first == "global"
                        && shared_global_unconditional
                        && self.shared_global_mask != 0,
                    any_read: true,
                    overflow: self.overflow,
                }
            }
            Some(_) => {
                let mut mask = 0_u128;
                for &(bit, scope, _) in &self.non_root_scopes {
                    if path == scope || path.is_descendant_of(scope) {
                        mask |= bit;
                    }
                }
                ScopeSummary {
                    mask,
                    shared_global_unconditional: false,
                    any_read: true,
                    overflow: self.overflow,
                }
            }
        }
    }

    pub(super) fn deep_paths_summary(&self, paths: &BTreeSet<ValuesPath>) -> ScopeSummary {
        if paths.is_empty() {
            return ScopeSummary::EMPTY;
        }
        if self.overflow {
            return ScopeSummary {
                mask: self.non_root_all_mask,
                shared_global_unconditional: self.shared_global_mask != 0,
                any_read: true,
                overflow: true,
            };
        }
        if paths.len() <= 8 {
            let mut acc = ScopeSummary::EMPTY;
            for path in paths {
                acc = acc.join(self.deep_path_summary(path));
                if self.is_saturated(acc) {
                    break;
                }
            }
            return acc;
        }
        let has_root = paths.contains(&ValuesPath::default());
        if has_root {
            return ScopeSummary {
                mask: self.non_root_all_mask,
                shared_global_unconditional: self.shared_global_mask != 0,
                any_read: true,
                overflow: false,
            };
        }
        let has_global =
            (self.global_mask | self.shared_global_mask) != 0 && paths_contain_global(paths);
        let mut mask = if has_global {
            self.global_mask | self.shared_global_mask
        } else {
            0
        };
        let shared_global_unconditional = self.shared_global_mask != 0
            && has_global
            && paths.iter().any(|path| {
                matches!(
                    shared_global_deep_read(path),
                    SharedGlobalRead::Unconditional
                )
            });
        let mut chain = self.arena.validity.borrow_mut();
        for &(bit, scope, _) in &self.non_root_scopes {
            if (mask & bit) != 0 {
                continue;
            }
            if chain.paths_overlap_scope(paths, scope) {
                mask |= bit;
            }
        }
        ScopeSummary {
            mask,
            shared_global_unconditional,
            any_read: true,
            overflow: false,
        }
    }

    pub(super) fn predicate_summary(&mut self, predicate: &Predicate) -> ScopeSummary {
        match predicate.kind() {
            PredicateKind::True | PredicateKind::False => return ScopeSummary::EMPTY,
            PredicateKind::Guard(guard) => return self.guard_summary(guard),
            PredicateKind::Not(_)
            | PredicateKind::And(_)
            | PredicateKind::Or(_)
            | PredicateKind::Approximate {
                marker: _,
                paths: _,
                role: _,
                sound_subset: _,
            } => {}
        }
        if let Some(&cached) = self.predicates.get(predicate) {
            return cached;
        }
        let summary = match predicate.kind() {
            PredicateKind::True | PredicateKind::False => ScopeSummary::EMPTY,
            PredicateKind::Guard(guard) => self.guard_summary(guard),
            PredicateKind::Not(inner) => self.predicate_summary(inner),
            PredicateKind::And(items) | PredicateKind::Or(items) => {
                let mut acc = ScopeSummary::EMPTY;
                for item in items {
                    acc = acc.join(self.predicate_summary(item));
                    if self.is_saturated(acc) {
                        break;
                    }
                }
                acc
            }
            PredicateKind::Approximate {
                marker: _,
                paths,
                role: _,
                sound_subset,
            } => {
                let acc = self.deep_paths_summary(paths);
                if self.is_saturated(acc) {
                    acc
                } else if let Some(subset) = sound_subset {
                    acc.join(self.predicate_summary(subset))
                } else {
                    acc
                }
            }
        };
        self.predicates.insert(predicate.clone(), summary);
        summary
    }

    fn guard_summary(&self, guard: &Guard) -> ScopeSummary {
        match guard {
            Guard::Eq { path, value: _ }
            | Guard::NotEq { path, value: _ }
            | Guard::Absent { path }
            | Guard::MatchesPattern {
                path,
                pattern: _,
                templated: _,
            }
            | Guard::NotMatchesPattern { path, pattern: _ }
            | Guard::TypeIs {
                path,
                schema_type: _,
            }
            | Guard::NotTypeIs {
                path,
                schema_type: _,
            }
            | Guard::IntGt { path, bound: _ }
            | Guard::IntLt { path, bound: _ } => self.header_path_summary(path),
            Guard::Truthy { path }
            | Guard::Not { path }
            | Guard::RangeKeyPrefix { path, prefix: _ }
            | Guard::RangeKeyEquals { path, key: _ }
            | Guard::RangeKeyMatches { path, pattern: _ }
            | Guard::Range { path }
            | Guard::With { path }
            | Guard::Default { path }
            | Guard::AtMostOneMember { path }
            | Guard::MinMembers { path, bound: _ }
            | Guard::HasKey { path, key: _ }
            | Guard::NotHasKey { path, key: _ } => self.shallow_interior_path_summary(path),
            Guard::Or { paths } => {
                let mut acc = ScopeSummary::EMPTY;
                for path in paths {
                    acc = acc.join(self.shallow_interior_path_summary(path));
                    if self.is_saturated(acc) {
                        break;
                    }
                }
                acc
            }
            Guard::AnyOf { alternatives } => {
                let mut acc = ScopeSummary::EMPTY;
                for branch in alternatives {
                    for inner in branch {
                        acc = acc.join(self.guard_summary(inner));
                        if self.is_saturated(acc) {
                            return acc;
                        }
                    }
                }
                acc
            }
            Guard::MatchesValue { path, pattern: _ }
            | Guard::CollectionPattern {
                path,
                domain: _,
                quantifier: _,
                pattern: _,
            }
            | Guard::ContainsEquals { path, value: _ }
            | Guard::ContainsMemberEquals {
                path,
                member: _,
                value: _,
            }
            | Guard::ContainsTruthyMember { path, member: _ } => self.deep_path_summary(path),
            Guard::Validity(_) => ScopeSummary::EMPTY,
        }
    }

    pub(super) fn parts_summary(&mut self, parts: &super::text_dag::TextParts) -> ScopeSummary {
        let key = std::ptr::from_ref(parts);
        if let Some(&cached) = self.parts.get(&key) {
            return cached;
        }
        let mut acc = ScopeSummary::EMPTY;
        for node in parts {
            acc = acc.join(self.output_node_summary(node));
            if self.is_saturated(acc) {
                break;
            }
        }
        self.parts.insert(key, acc);
        acc
    }

    pub(super) fn output_node_summary(&mut self, node: &super::OutputNode) -> ScopeSummary {
        let key = std::ptr::from_ref(node);
        if let Some(&cached) = self.nodes.get(&key) {
            return cached;
        }
        let summary = match node.content() {
            super::TextPart::Bytes(_) => ScopeSummary::EMPTY,
            super::TextPart::Unknown(paths) => self.deep_paths_summary(paths),
            super::TextPart::Repeat(repeat) => self.deep_paths_summary(&repeat.inputs),
            super::TextPart::Frozen(frozen) => self.frozen_summary(frozen),
            super::TextPart::Select { decision, yes, no } => {
                let mut acc = self.predicate_summary(&decision.when_true);
                if !self.is_saturated(acc) {
                    acc = acc.join(self.predicate_summary(&decision.when_false));
                }
                if !self.is_saturated(acc) && decision.possible_predicate(true) != Predicate::False
                {
                    acc = acc.join(self.parts_summary(&yes.parts));
                }
                if !self.is_saturated(acc) && decision.possible_predicate(false) != Predicate::False
                {
                    acc = acc.join(self.parts_summary(&no.parts));
                }
                acc
            }
        };
        self.nodes.insert(key, summary);
        summary
    }

    pub(super) fn text_term_summary(&mut self, term: &super::text::TextTerm) -> ScopeSummary {
        let key = std::ptr::from_ref(term);
        if let Some(&cached) = self.terms.get(&key) {
            return cached;
        }
        let summary = match term {
            super::text::TextTerm::Resolved { term, literal: _ } => self.text_term_summary(term),
            super::text::TextTerm::Capture {
                graph,
                strip_marker: _,
            } => self.parts_summary(&graph.parts),
            super::text::TextTerm::Indent {
                value,
                width: _,
                newline: _,
            }
            | super::text::TextTerm::Quote { value }
            | super::text::TextTerm::Yaml { value, pretty: _ }
            | super::text::TextTerm::Json {
                value,
                pretty: _,
                escape_html: _,
                literal: _,
            }
            | super::text::TextTerm::Encoded { value, alphabet: _ } => self.frozen_summary(value),
            super::text::TextTerm::Tpl { source, result } => {
                let acc = self.frozen_summary(source);
                if self.is_saturated(acc) {
                    acc
                } else {
                    acc.join(self.frozen_summary(result))
                }
            }
        };
        self.terms.insert(key, summary);
        summary
    }

    pub(super) fn frozen_summary(&mut self, frozen: &super::FrozenValue) -> ScopeSummary {
        let key = (Rc::as_ptr(&frozen.value.node), frozen.heap.id.ordinal);
        if let Some(&cached) = self.values.get(&key) {
            return cached;
        }
        let summary = match frozen.value.node.as_ref() {
            super::ValueNode::Select { decision, yes, no } => {
                let mut acc = self.predicate_summary(&decision.when_true);
                if !self.is_saturated(acc) {
                    acc = acc.join(self.predicate_summary(&decision.when_false));
                }
                if !self.is_saturated(acc) && decision.possible_predicate(true) != Predicate::False
                {
                    let yes_frozen = super::FrozenValue {
                        heap: Rc::clone(&frozen.heap),
                        value: yes.clone(),
                    };
                    acc = acc.join(self.frozen_summary(&yes_frozen));
                }
                if !self.is_saturated(acc) && decision.possible_predicate(false) != Predicate::False
                {
                    let no_frozen = super::FrozenValue {
                        heap: Rc::clone(&frozen.heap),
                        value: no.clone(),
                    };
                    acc = acc.join(self.frozen_summary(&no_frozen));
                }
                acc
            }
            super::ValueNode::Leaf(super::Leaf {
                datum: super::Datum::Text(text),
                origin,
            }) if !text.has_extra_influences() && origin.identity.is_none() => {
                self.text_term_summary(text.term())
            }
            super::ValueNode::Leaf(super::Leaf {
                datum:
                    super::Datum::Text(_)
                    | super::Datum::Scalar {
                        go_type: _,
                        content: _,
                    }
                    | super::Datum::Unknown(_)
                    | super::Datum::Map {
                        target: None,
                        view: _,
                    }
                    | super::Datum::Sequence(super::InterfaceSequence {
                        storage: None,
                        start: _,
                        length: _,
                        capacity: _,
                    }),
                origin,
            }) => {
                let acc = self.deep_paths_summary(&origin.influences);
                if self.is_saturated(acc) {
                    acc
                } else if let Some(identity) = &origin.identity {
                    acc.join(self.deep_path_summary(identity))
                } else {
                    acc
                }
            }
            super::ValueNode::Leaf(super::Leaf {
                datum: _,
                origin: _,
            }) => {
                let mut budget = super::work::WorkBudget::new(65_536);
                let inputs = frozen.collect_inputs_with_budget(false, &mut budget);
                if budget.is_exhausted() {
                    ScopeSummary {
                        mask: self.non_root_all_mask,
                        shared_global_unconditional: self.shared_global_mask != 0,
                        any_read: true,
                        overflow: self.overflow,
                    }
                } else {
                    self.deep_paths_summary(&inputs)
                }
            }
        };
        self.values.insert(key, summary);
        summary
    }
}

/// Values paths and scope masks read by a fact, split into unconditional and guarded reads.
#[derive(Default)]
pub(super) struct ConditionalReads {
    pub(super) unconditional_mask: u128,
    pub(super) guarded_by_scope: BTreeMap<u8, Vec<Predicate>>,
    pub(super) unconditional: BTreeSet<ValuesPath>,
    pub(super) unconditional_interior: BTreeSet<ValuesPath>,
    pub(super) unconditional_header: BTreeSet<ValuesPath>,
    pub(super) guarded: BTreeMap<Predicate, BTreeSet<ValuesPath>>,
    pub(super) guarded_interior: BTreeMap<Predicate, BTreeSet<ValuesPath>>,
    pub(super) guarded_header: BTreeMap<Predicate, BTreeSet<ValuesPath>>,
    pub(super) saw_any_read: bool,
}

fn collect_predicate_scoped_paths(
    predicate: &Predicate,
    header: &mut BTreeSet<ValuesPath>,
    interior: &mut BTreeSet<ValuesPath>,
    deep: &mut BTreeSet<ValuesPath>,
) {
    if *predicate == Predicate::True || *predicate == Predicate::False {
        return;
    }
    let mut seen = AHashSet::new();
    let mut stack = vec![predicate];
    while let Some(current) = stack.pop() {
        if !seen.insert(current.node_id()) {
            continue;
        }
        match current.kind() {
            PredicateKind::True | PredicateKind::False => {}
            PredicateKind::Guard(guard) => {
                collect_guard_scoped_paths(guard, header, interior, deep);
            }
            PredicateKind::Not(inner) => stack.push(inner),
            PredicateKind::And(items) | PredicateKind::Or(items) => {
                stack.extend(items.iter());
            }
            PredicateKind::Approximate {
                marker: _,
                paths,
                role: _,
                sound_subset,
            } => {
                deep.extend(paths.iter().cloned());
                if let Some(subset) = sound_subset {
                    stack.push(subset);
                }
            }
        }
    }
}

fn collect_guard_scoped_paths(
    guard: &Guard,
    header: &mut BTreeSet<ValuesPath>,
    interior: &mut BTreeSet<ValuesPath>,
    deep: &mut BTreeSet<ValuesPath>,
) {
    match guard {
        Guard::Eq { path, value: _ }
        | Guard::NotEq { path, value: _ }
        | Guard::Absent { path }
        | Guard::MatchesPattern {
            path,
            pattern: _,
            templated: _,
        }
        | Guard::NotMatchesPattern { path, pattern: _ }
        | Guard::TypeIs {
            path,
            schema_type: _,
        }
        | Guard::NotTypeIs {
            path,
            schema_type: _,
        }
        | Guard::IntGt { path, bound: _ }
        | Guard::IntLt { path, bound: _ } => {
            header.insert(path.clone());
        }
        Guard::Truthy { path }
        | Guard::Not { path }
        | Guard::RangeKeyPrefix { path, prefix: _ }
        | Guard::RangeKeyEquals { path, key: _ }
        | Guard::RangeKeyMatches { path, pattern: _ }
        | Guard::Range { path }
        | Guard::With { path }
        | Guard::Default { path }
        | Guard::AtMostOneMember { path }
        | Guard::MinMembers { path, bound: _ }
        | Guard::HasKey { path, key: _ }
        | Guard::NotHasKey { path, key: _ } => {
            interior.insert(path.clone());
        }
        Guard::Or { paths } => {
            interior.extend(paths.iter().cloned());
        }
        Guard::AnyOf { alternatives } => {
            for branch in alternatives {
                for inner in branch {
                    collect_guard_scoped_paths(inner, header, interior, deep);
                }
            }
        }
        Guard::MatchesValue { path, pattern: _ }
        | Guard::CollectionPattern {
            path,
            domain: _,
            quantifier: _,
            pattern: _,
        }
        | Guard::ContainsEquals { path, value: _ }
        | Guard::ContainsMemberEquals {
            path,
            member: _,
            value: _,
        }
        | Guard::ContainsTruthyMember { path, member: _ } => {
            deep.insert(path.clone());
        }
        Guard::Validity(_) => {}
    }
}

/// Collects conditional reads from output graphs and frozen values while pruning arms that are
/// unreachable under `ambient`, refuted by the root validity scope, or whose scopes are already
/// unconditionally selected or covered by an enclosing guard.
pub(super) struct ConditionalInputCollector<'a, 'b, 'c> {
    arena: &'a super::Arena,
    ambient: &'c Predicate,
    refuter: &'c RootValidityRefuter,
    cache: &'b mut ScopeMaskCache<'a>,
    unconditional_mask: u128,
    budget: super::work::WorkBudget,
    reads: ConditionalReads,
    seen_parts: AHashSet<(*const super::text_dag::TextParts, Predicate)>,
    seen_values: AHashSet<(*const super::ValueNode, u64, Predicate)>,
    seen_terms: AHashSet<(*const super::text::TextTerm, Predicate)>,
}

impl<'a, 'b, 'c> ConditionalInputCollector<'a, 'b, 'c> {
    pub(super) fn new(
        arena: &'a super::Arena,
        ambient: &'c Predicate,
        refuter: &'c RootValidityRefuter,
        cache: &'b mut ScopeMaskCache<'a>,
    ) -> Self {
        let unconditional_mask = cache.root_mask();
        Self {
            arena,
            ambient,
            refuter,
            cache,
            unconditional_mask,
            budget: super::work::WorkBudget::new(16_384),
            reads: ConditionalReads::default(),
            seen_parts: AHashSet::new(),
            seen_values: AHashSet::new(),
            seen_terms: AHashSet::new(),
        }
    }

    fn record_summary(&mut self, guard: &Predicate, summary: ScopeSummary, covered: u128) -> u128 {
        if *guard == Predicate::False || !summary.any_read {
            return covered | self.unconditional_mask;
        }
        self.reads.saw_any_read = true;
        let effective_covered = covered | self.unconditional_mask;
        let mut new_bits = summary.mask & !effective_covered;
        if new_bits == 0 {
            return effective_covered;
        }
        if *guard == Predicate::True {
            self.unconditional_mask |= new_bits;
            self.reads.unconditional_mask |= new_bits;
            return effective_covered | new_bits;
        }
        while new_bits != 0 {
            let Ok(bit) = u8::try_from(new_bits.trailing_zeros()) else {
                break;
            };
            new_bits &= new_bits - 1;
            let entry = self.reads.guarded_by_scope.entry(bit).or_default();
            if !entry
                .iter()
                .any(|existing| existing.ptr_eq(guard) || existing == guard)
            {
                entry.push(guard.clone());
            }
        }
        effective_covered | summary.mask
    }

    fn record_shared_global_guards(
        &mut self,
        guard: &Predicate,
        shared_unconditional: bool,
        shared_guards: Vec<Predicate>,
        covered: u128,
    ) -> u128 {
        let shared_mask = self.cache.shared_global_mask();
        if shared_mask == 0 || (shared_mask & !(covered | self.unconditional_mask)) == 0 {
            return 0;
        }
        let shared_summary = ScopeSummary {
            mask: shared_mask,
            shared_global_unconditional: true,
            any_read: true,
            overflow: false,
        };
        if shared_unconditional {
            let _ = self.record_summary(guard, shared_summary, covered);
            return shared_mask;
        }
        for sg in shared_guards {
            let Some(next_guard) = self.refine_guard(guard, &sg) else {
                continue;
            };
            let _ = self.record_summary(&next_guard, shared_summary, covered);
        }
        0
    }

    fn record_non_shared_summary(
        &mut self,
        guard: &Predicate,
        summary: ScopeSummary,
        covered: u128,
    ) -> u128 {
        let stripped = ScopeSummary {
            mask: summary.mask & !self.cache.shared_global_mask(),
            shared_global_unconditional: false,
            any_read: summary.any_read,
            overflow: summary.overflow,
        };
        self.record_summary(guard, stripped, covered)
    }

    pub(super) fn record_unconditional_predicate(&mut self, predicate: &Predicate) {
        let summary = self.cache.predicate_summary(predicate);
        let shared_mask = self.cache.shared_global_mask();
        if summary.has_conditional_shared_global(shared_mask)
            && (shared_mask & !self.unconditional_mask) != 0
        {
            let _ =
                self.record_non_shared_summary(&Predicate::True, summary, self.unconditional_mask);
            let mut shared_unconditional = false;
            let mut shared_guards = Vec::new();
            collect_predicate_shared_global_reads(
                predicate,
                &mut shared_unconditional,
                &mut shared_guards,
            );
            let _ = self.record_shared_global_guards(
                &Predicate::True,
                shared_unconditional,
                shared_guards,
                self.unconditional_mask,
            );
        } else {
            let _ = self.record_summary(&Predicate::True, summary, self.unconditional_mask);
        }
        if summary.overflow {
            collect_predicate_scoped_paths(
                predicate,
                &mut self.reads.unconditional_header,
                &mut self.reads.unconditional_interior,
                &mut self.reads.unconditional,
            );
        }
    }

    fn record_guarded_predicate(
        &mut self,
        guard: &Predicate,
        predicate: &Predicate,
        covered: u128,
    ) -> u128 {
        if *guard == Predicate::False {
            return covered | self.unconditional_mask;
        }
        let summary = self.cache.predicate_summary(predicate);
        let shared_mask = self.cache.shared_global_mask();
        let next_covered = if summary.has_conditional_shared_global(shared_mask)
            && (shared_mask & !(covered | self.unconditional_mask)) != 0
        {
            let base_covered = self.record_non_shared_summary(guard, summary, covered);
            let mut shared_unconditional = false;
            let mut shared_guards = Vec::new();
            collect_predicate_shared_global_reads(
                predicate,
                &mut shared_unconditional,
                &mut shared_guards,
            );
            base_covered
                | self.record_shared_global_guards(
                    guard,
                    shared_unconditional,
                    shared_guards,
                    covered,
                )
        } else {
            self.record_summary(guard, summary, covered)
        };
        if summary.overflow {
            if *guard == Predicate::True {
                collect_predicate_scoped_paths(
                    predicate,
                    &mut self.reads.unconditional_header,
                    &mut self.reads.unconditional_interior,
                    &mut self.reads.unconditional,
                );
            } else {
                let mut header = BTreeSet::new();
                let mut interior = BTreeSet::new();
                let mut deep = BTreeSet::new();
                collect_predicate_scoped_paths(predicate, &mut header, &mut interior, &mut deep);
                if !header.is_empty() {
                    self.reads
                        .guarded_header
                        .entry(guard.clone())
                        .or_default()
                        .extend(header);
                }
                if !interior.is_empty() {
                    self.reads
                        .guarded_interior
                        .entry(guard.clone())
                        .or_default()
                        .extend(interior);
                }
                if !deep.is_empty() {
                    self.reads
                        .guarded
                        .entry(guard.clone())
                        .or_default()
                        .extend(deep);
                }
            }
        }
        next_covered
    }

    fn record_guarded_paths(
        &mut self,
        guard: &Predicate,
        paths: &BTreeSet<ValuesPath>,
        covered: u128,
    ) {
        if *guard == Predicate::False || paths.is_empty() {
            return;
        }
        let summary = self.cache.deep_paths_summary(paths);
        let shared_mask = self.cache.shared_global_mask();
        if summary.has_conditional_shared_global(shared_mask)
            && (shared_mask & !(covered | self.unconditional_mask)) != 0
        {
            let _ = self.record_non_shared_summary(guard, summary, covered);
            let mut shared_unconditional = false;
            let mut shared_guards = Vec::new();
            collect_shared_global_reads(
                paths,
                std::iter::empty(),
                &mut shared_unconditional,
                &mut shared_guards,
            );
            let _ = self.record_shared_global_guards(
                guard,
                shared_unconditional,
                shared_guards,
                covered,
            );
        } else {
            let _ = self.record_summary(guard, summary, covered);
        }
        if summary.overflow {
            if *guard == Predicate::True {
                self.reads.unconditional.extend(paths.iter().cloned());
            } else {
                self.reads
                    .guarded
                    .entry(guard.clone())
                    .or_default()
                    .extend(paths.iter().cloned());
            }
        }
    }

    pub(super) fn collect_output_node(
        &mut self,
        node: &super::OutputNode,
        local_guard: &Predicate,
    ) {
        let summary = self.cache.output_node_summary(node);
        if summary.any_read {
            self.reads.saw_any_read = true;
        }
        if !summary.has_unselected_scope(self.unconditional_mask) {
            return;
        }
        let Some(guard) = (if *local_guard == Predicate::True {
            Some(Predicate::True)
        } else {
            self.refine_guard(&Predicate::True, local_guard)
        }) else {
            return;
        };
        let covered = self.unconditional_mask;
        self.visit_output_node(node, &guard, covered);
    }

    pub(super) fn collect_frozen(&mut self, frozen: &super::FrozenValue, guard: &Predicate) {
        let covered = self.unconditional_mask;
        self.collect_frozen_covered(frozen, guard, covered);
    }

    fn collect_frozen_covered(
        &mut self,
        frozen: &super::FrozenValue,
        guard: &Predicate,
        covered: u128,
    ) {
        if self.budget.is_exhausted() {
            return;
        }
        let covered = covered | self.unconditional_mask;
        let summary = self.cache.frozen_summary(frozen);
        if summary.any_read {
            self.reads.saw_any_read = true;
        }
        if !summary.has_unselected_scope(covered) {
            return;
        }
        if !self.budget.charge(1) {
            self.exhaust();
            return;
        }
        let key = (
            Rc::as_ptr(&frozen.value.node),
            frozen.heap.id.ordinal,
            guard.clone(),
        );
        if !self.seen_values.insert(key) {
            return;
        }
        match frozen.value.node.as_ref() {
            super::ValueNode::Select { decision, yes, no } => {
                let covered = self.record_guarded_predicate(guard, &decision.when_true, covered);
                let covered = self.record_guarded_predicate(guard, &decision.when_false, covered);
                for (taken, arm) in [(true, yes), (false, no)] {
                    let branch = decision.possible_predicate(taken);
                    if branch == Predicate::False {
                        continue;
                    }
                    let arm_frozen = super::FrozenValue {
                        heap: Rc::clone(&frozen.heap),
                        value: arm.clone(),
                    };
                    let arm_summary = self.cache.frozen_summary(&arm_frozen);
                    if arm_summary.any_read {
                        self.reads.saw_any_read = true;
                    }
                    if !arm_summary.has_unselected_scope(covered | self.unconditional_mask) {
                        continue;
                    }
                    let Some(next_guard) = self.refine_guard(guard, &branch) else {
                        continue;
                    };
                    self.collect_frozen_covered(&arm_frozen, &next_guard, covered);
                }
            }
            super::ValueNode::Leaf(super::Leaf {
                datum: super::Datum::Text(text),
                origin,
            }) if !text.has_extra_influences() && origin.identity.is_none() => {
                self.collect_text_term(text.term(), guard, covered);
            }
            super::ValueNode::Leaf(leaf) => {
                self.record_leaf_frozen(frozen, leaf, summary, guard, covered);
            }
        }
    }

    fn record_leaf_frozen(
        &mut self,
        frozen: &super::FrozenValue,
        leaf: &super::Leaf,
        summary: ScopeSummary,
        guard: &Predicate,
        covered: u128,
    ) {
        let shared_mask = self.cache.shared_global_mask();
        if summary.has_conditional_shared_global(shared_mask)
            && (shared_mask & !(covered | self.unconditional_mask)) != 0
        {
            let _ = self.record_non_shared_summary(guard, summary, covered);
            let mut shared_unconditional = false;
            let mut shared_guards = Vec::new();
            match &leaf.datum {
                super::Datum::Text(_)
                | super::Datum::Scalar {
                    go_type: _,
                    content: _,
                }
                | super::Datum::Unknown(_)
                | super::Datum::Map {
                    target: None,
                    view: _,
                }
                | super::Datum::Sequence(super::InterfaceSequence {
                    storage: None,
                    start: _,
                    length: _,
                    capacity: _,
                }) => {
                    collect_shared_global_reads(
                        leaf.origin
                            .influences
                            .iter()
                            .chain(leaf.origin.identity.iter()),
                        std::iter::empty(),
                        &mut shared_unconditional,
                        &mut shared_guards,
                    );
                }
                _ => {
                    let mut leaf_budget = super::work::WorkBudget::new(65_536);
                    let inputs = frozen.collect_inputs_with_budget(false, &mut leaf_budget);
                    if leaf_budget.is_exhausted() {
                        self.exhaust();
                        return;
                    }
                    collect_shared_global_reads(
                        &inputs,
                        std::iter::empty(),
                        &mut shared_unconditional,
                        &mut shared_guards,
                    );
                }
            }
            let _ = self.record_shared_global_guards(
                guard,
                shared_unconditional,
                shared_guards,
                covered,
            );
        } else {
            let _ = self.record_summary(guard, summary, covered);
        }
        if summary.overflow {
            let mut leaf_budget = super::work::WorkBudget::new(65_536);
            let inputs = frozen.collect_inputs_with_budget(false, &mut leaf_budget);
            if leaf_budget.is_exhausted() {
                self.exhaust();
            } else if *guard == Predicate::True {
                self.reads.unconditional.extend(inputs);
            } else if *guard != Predicate::False {
                self.reads
                    .guarded
                    .entry(guard.clone())
                    .or_default()
                    .extend(inputs);
            }
        }
    }

    pub(super) fn finish(self) -> ConditionalReads {
        self.reads
    }

    fn exhaust(&mut self) {
        self.budget.exhaust();
        self.reads.saw_any_read = true;
        let all = self.cache.all_mask();
        self.unconditional_mask |= all;
        self.reads.unconditional_mask |= all;
        if self.cache.is_overflow() {
            self.reads.unconditional.insert(ValuesPath::default());
        }
    }

    fn refine_guard(&self, guard: &Predicate, branch: &Predicate) -> Option<Predicate> {
        if *branch == Predicate::False {
            return None;
        }
        if *branch == Predicate::True {
            return Some(guard.clone());
        }
        let memo = &self.arena.predicate_memo;
        let next_guard = if *guard == Predicate::True {
            branch.clone()
        } else {
            let mut norm_budget = 256_usize;
            memo.normalize_bounded(
                Predicate::all(vec![guard.clone(), branch.clone()]),
                &mut norm_budget,
            )
            .unwrap_or_else(|| guard.clone())
        };
        if next_guard == Predicate::False {
            return None;
        }
        let effective = if *self.ambient == Predicate::True {
            next_guard.clone()
        } else {
            let mut norm_budget = 256_usize;
            memo.normalize_bounded(
                Predicate::all(vec![self.ambient.clone(), next_guard.clone()]),
                &mut norm_budget,
            )
            .unwrap_or_else(|| Predicate::And(vec![self.ambient.clone(), next_guard.clone()]))
        };
        if effective == Predicate::False {
            return None;
        }
        if effective.node_work(512).is_some() && !memo.may_be_true(effective.clone()) {
            return None;
        }
        if self.refuter.refutes(&effective, memo) {
            return None;
        }
        Some(next_guard)
    }

    fn visit_output_node(&mut self, node: &super::OutputNode, guard: &Predicate, covered: u128) {
        if self.budget.is_exhausted() {
            return;
        }
        if !self.budget.charge(1) {
            self.exhaust();
            return;
        }
        let covered = covered | self.unconditional_mask;
        match node.content() {
            super::TextPart::Bytes(_) => {}
            super::TextPart::Unknown(paths) => {
                self.record_guarded_paths(guard, paths, covered);
            }
            super::TextPart::Repeat(repeat) => {
                self.record_guarded_paths(guard, &repeat.inputs, covered);
            }
            super::TextPart::Frozen(frozen) => {
                self.collect_frozen_covered(frozen, guard, covered);
            }
            super::TextPart::Select { decision, yes, no } => {
                let covered = self.record_guarded_predicate(guard, &decision.when_true, covered);
                let covered = self.record_guarded_predicate(guard, &decision.when_false, covered);
                for (taken, arm) in [(true, yes), (false, no)] {
                    let branch = decision.possible_predicate(taken);
                    if branch == Predicate::False {
                        continue;
                    }
                    let arm_summary = self.cache.parts_summary(&arm.parts);
                    if arm_summary.any_read {
                        self.reads.saw_any_read = true;
                    }
                    if !arm_summary.has_unselected_scope(covered | self.unconditional_mask) {
                        continue;
                    }
                    let Some(next_guard) = self.refine_guard(guard, &branch) else {
                        continue;
                    };
                    self.collect_parts_covered(&arm.parts, &next_guard, covered);
                }
            }
        }
    }

    fn collect_parts_covered(
        &mut self,
        parts: &super::text_dag::TextParts,
        guard: &Predicate,
        covered: u128,
    ) {
        if self.budget.is_exhausted() {
            return;
        }
        let covered = covered | self.unconditional_mask;
        let summary = self.cache.parts_summary(parts);
        if summary.any_read {
            self.reads.saw_any_read = true;
        }
        if !summary.has_unselected_scope(covered) {
            return;
        }
        if !self
            .seen_parts
            .insert((std::ptr::from_ref(parts), guard.clone()))
        {
            return;
        }
        for node in parts {
            if self.budget.is_exhausted() {
                return;
            }
            let node_summary = self.cache.output_node_summary(node);
            if node_summary.any_read {
                self.reads.saw_any_read = true;
            }
            if !node_summary.has_unselected_scope(covered | self.unconditional_mask) {
                continue;
            }
            self.visit_output_node(node, guard, covered);
        }
    }

    fn collect_text_term(
        &mut self,
        term: &super::text::TextTerm,
        guard: &Predicate,
        covered: u128,
    ) {
        if self.budget.is_exhausted() {
            return;
        }
        let covered = covered | self.unconditional_mask;
        let summary = self.cache.text_term_summary(term);
        if summary.any_read {
            self.reads.saw_any_read = true;
        }
        if !summary.has_unselected_scope(covered) {
            return;
        }
        if !self.budget.charge(1) {
            self.exhaust();
            return;
        }
        if !self
            .seen_terms
            .insert((std::ptr::from_ref(term), guard.clone()))
        {
            return;
        }
        match term {
            super::text::TextTerm::Resolved { term, literal: _ } => {
                self.collect_text_term(term, guard, covered);
            }
            super::text::TextTerm::Capture {
                graph,
                strip_marker: _,
            } => {
                self.collect_parts_covered(&graph.parts, guard, covered);
            }
            super::text::TextTerm::Indent {
                value,
                width: _,
                newline: _,
            }
            | super::text::TextTerm::Quote { value }
            | super::text::TextTerm::Yaml { value, pretty: _ }
            | super::text::TextTerm::Json {
                value,
                pretty: _,
                escape_html: _,
                literal: _,
            }
            | super::text::TextTerm::Encoded { value, alphabet: _ } => {
                self.collect_frozen_covered(value, guard, covered);
            }
            super::text::TextTerm::Tpl { source, result } => {
                self.collect_frozen_covered(source, guard, covered);
                self.collect_frozen_covered(result, guard, covered);
            }
        }
    }
}

fn eval_default_path(
    root: &serde_json::Value,
    path: &ValuesPath,
    predicate: impl FnOnce(Option<&serde_json::Value>) -> Option<bool>,
) -> Option<bool> {
    let mut current = root;
    for segment in path.segments() {
        let key = segment.literal()?;
        let Some(next) = current.as_object().and_then(|map| map.get(key)) else {
            return predicate(None);
        };
        current = next;
    }
    predicate(Some(current))
}

fn json_is_helm_truthy(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => false,
        serde_json::Value::Bool(flag) => *flag,
        serde_json::Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        serde_json::Value::String(text) => !text.is_empty(),
        serde_json::Value::Array(items) => !items.is_empty(),
        serde_json::Value::Object(fields) => !fields.is_empty(),
    }
}

fn json_equals_guard_value(
    value: &serde_json::Value,
    expected: &helm_schema_core::GuardValue,
) -> bool {
    match expected {
        helm_schema_core::GuardValue::Null => value.is_null(),
        helm_schema_core::GuardValue::Bool(flag) => value.as_bool() == Some(*flag),
        helm_schema_core::GuardValue::String(text) => value.as_str() == Some(text.as_str()),
        helm_schema_core::GuardValue::Int(integer) => {
            value.as_i64() == Some(*integer)
                || value.as_f64().is_some_and(|number| {
                    number.is_finite()
                        && number.fract() == 0.0
                        && ((number == 0.0 && *integer == 0)
                            || number.to_string() == integer.to_string())
                })
        }
        helm_schema_core::GuardValue::Float(text) => text.parse::<f64>().is_ok_and(|target| {
            value.as_f64().is_some_and(|actual| {
                actual.to_bits() == target.to_bits() || (actual == 0.0 && target == 0.0)
            })
        }),
    }
}

fn json_matches_schema_type(value: &serde_json::Value, schema_type: &str) -> bool {
    match schema_type {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "string" => value.is_string(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "number" => value.is_number(),
        "integer" => {
            value.is_i64()
                || value.is_u64()
                || value.as_f64().is_some_and(|number| number.fract() == 0.0)
        }
        _ => false,
    }
}

/// Evaluates whether a lowered validity `reach` guard holds on the chart's coalesced `values.yaml`
/// defaults (`Some(true)` means `¬reach` is false on defaults). Returns `None` when a guard cannot
/// be decided cheaply or exactly.
pub(super) fn guard_holds_on_defaults(
    guard: &ConditionalGuard,
    defaults: &serde_json::Value,
) -> Option<bool> {
    let mut budget = 512_usize;
    guard_holds_on_defaults_inner(guard, defaults, &mut budget)
}

fn guard_holds_on_defaults_inner(
    guard: &ConditionalGuard,
    defaults: &serde_json::Value,
    budget: &mut usize,
) -> Option<bool> {
    *budget = budget.checked_sub(1)?;
    match guard {
        ConditionalGuard::Not(inner) => {
            guard_holds_on_defaults_inner(inner, defaults, budget).map(|value| !value)
        }
        ConditionalGuard::AllOf(items) => {
            let mut all_known = true;
            for item in items.iter() {
                match guard_holds_on_defaults_inner(item, defaults, budget) {
                    Some(false) => return Some(false),
                    Some(true) => {}
                    None => all_known = false,
                }
            }
            all_known.then_some(true)
        }
        ConditionalGuard::AnyOf(items) => {
            let mut all_known = true;
            for item in items.iter() {
                match guard_holds_on_defaults_inner(item, defaults, budget) {
                    Some(true) => return Some(true),
                    Some(false) => {}
                    None => all_known = false,
                }
            }
            all_known.then_some(false)
        }
        _ => guard_leaf_holds_on_defaults(guard, defaults),
    }
}

/// Whether `condition` holds on the chart's own values. `None` where that cannot be told cheaply.
pub(super) fn condition_holds_on_defaults(
    condition: &Predicate,
    defaults: &serde_json::Value,
) -> Option<bool> {
    fn holds(
        condition: &Predicate,
        defaults: &serde_json::Value,
        budget: &mut usize,
    ) -> Option<bool> {
        *budget = budget.checked_sub(1)?;
        let (parts, decisive) = match condition.kind() {
            PredicateKind::True => return Some(true),
            PredicateKind::False => return Some(false),
            PredicateKind::Not(inner) => {
                return holds(inner, defaults, budget).map(|holds| !holds);
            }
            PredicateKind::Guard(guard) => {
                let guard = ConditionalGuard::try_from(guard).ok()?;
                return guard_holds_on_defaults_inner(&guard, defaults, budget);
            }
            PredicateKind::Approximate {
                marker: _,
                paths: _,
                role: _,
                sound_subset: _,
            } => return None,
            PredicateKind::And(parts) => (parts, false),
            PredicateKind::Or(parts) => (parts, true),
        };
        let mut all_known = true;
        for part in parts {
            match holds(part, defaults, budget) {
                Some(holds) if holds == decisive => return Some(decisive),
                Some(_) => {}
                None => all_known = false,
            }
        }
        all_known.then_some(!decisive)
    }
    holds(condition, defaults, &mut 512)
}

fn guard_leaf_holds_on_defaults(
    guard: &ConditionalGuard,
    defaults: &serde_json::Value,
) -> Option<bool> {
    match guard {
        ConditionalGuard::Truthy { path } | ConditionalGuard::With { path } => {
            eval_default_path(defaults, path, |value| {
                Some(value.is_some_and(json_is_helm_truthy))
            })
        }
        ConditionalGuard::Eq { path, value } => eval_default_path(defaults, path, |current| {
            Some(match current {
                Some(item) => json_equals_guard_value(item, value),
                None => *value == helm_schema_core::GuardValue::Null,
            })
        }),
        ConditionalGuard::NotEq { path, value } => eval_default_path(defaults, path, |current| {
            Some(match current {
                Some(item) => !json_equals_guard_value(item, value),
                None => *value != helm_schema_core::GuardValue::Null,
            })
        }),
        ConditionalGuard::Absent { path } => {
            eval_default_path(defaults, path, |current| Some(current.is_none()))
        }
        ConditionalGuard::TypeIs { path, schema_type } => {
            eval_default_path(defaults, path, |current| {
                Some(current.is_some_and(|item| json_matches_schema_type(item, schema_type)))
            })
        }
        ConditionalGuard::MatchesPattern { path, pattern } => {
            eval_default_path(defaults, path, |current| {
                let Some(text) = current.and_then(serde_json::Value::as_str) else {
                    return Some(false);
                };
                let ecma = helm_schema_core::re2_to_ecma_pattern(pattern)?;
                let regex = helm_schema_core::compiled_regex(&ecma)?;
                Some(regex.is_match(text))
            })
        }
        ConditionalGuard::MatchesValue { path, pattern } => {
            eval_default_path(defaults, path, |current| {
                let Some(item) = current else {
                    return Some(false);
                };
                pattern.matches(item)
            })
        }
        ConditionalGuard::IntGt { path, bound } => eval_default_path(defaults, path, |current| {
            Some(
                current
                    .and_then(serde_json::Value::as_i64)
                    .is_some_and(|value| value > *bound),
            )
        }),
        ConditionalGuard::IntLt { path, bound } => eval_default_path(defaults, path, |current| {
            Some(
                current
                    .and_then(serde_json::Value::as_i64)
                    .is_some_and(|value| value < *bound),
            )
        }),
        ConditionalGuard::HasKey { path, key } => eval_default_path(defaults, path, |current| {
            Some(
                current
                    .and_then(serde_json::Value::as_object)
                    .is_some_and(|fields| fields.contains_key(key)),
            )
        }),
        ConditionalGuard::Not(_)
        | ConditionalGuard::AllOf(_)
        | ConditionalGuard::AnyOf(_)
        | ConditionalGuard::CollectionPattern {
            path: _,
            domain: _,
            quantifier: _,
            pattern: _,
        }
        | ConditionalGuard::ContainsMemberEquals {
            path: _,
            member: _,
            value: _,
        }
        | ConditionalGuard::ContainsTruthyMember { path: _, member: _ }
        | ConditionalGuard::ContainsEquals { path: _, value: _ }
        | ConditionalGuard::AtMostOneMember { path: _ }
        | ConditionalGuard::MinMembers { path: _, bound: _ }
        | ConditionalGuard::Decision(_)
        | ConditionalGuard::Requirement(_)
        | ConditionalGuard::Validity(_) => None,
    }
}

fn lowered_leaf_guard(guard: &ConditionalGuard) -> Option<helm_schema_core::Guard> {
    Some(match guard {
        ConditionalGuard::Truthy { path } => helm_schema_core::Guard::Truthy { path: path.clone() },
        ConditionalGuard::With { path } => helm_schema_core::Guard::With { path: path.clone() },
        ConditionalGuard::Eq { path, value } => helm_schema_core::Guard::Eq {
            path: path.clone(),
            value: value.clone(),
        },
        ConditionalGuard::NotEq { path, value } => helm_schema_core::Guard::NotEq {
            path: path.clone(),
            value: value.clone(),
        },
        ConditionalGuard::Absent { path } => helm_schema_core::Guard::Absent { path: path.clone() },
        ConditionalGuard::TypeIs { path, schema_type } => helm_schema_core::Guard::TypeIs {
            path: path.clone(),
            schema_type: schema_type.clone(),
        },
        ConditionalGuard::MatchesPattern { path, pattern } => {
            helm_schema_core::Guard::MatchesPattern {
                path: path.clone(),
                pattern: pattern.clone(),
                templated: false,
            }
        }
        ConditionalGuard::MatchesValue { path, pattern } => helm_schema_core::Guard::MatchesValue {
            path: path.clone(),
            pattern: std::sync::Arc::clone(pattern),
        },
        ConditionalGuard::CollectionPattern {
            path,
            domain,
            quantifier,
            pattern,
        } => helm_schema_core::Guard::CollectionPattern {
            path: path.clone(),
            domain: *domain,
            quantifier: *quantifier,
            pattern: pattern.clone(),
        },
        ConditionalGuard::IntGt { path, bound } => helm_schema_core::Guard::IntGt {
            path: path.clone(),
            bound: *bound,
        },
        ConditionalGuard::IntLt { path, bound } => helm_schema_core::Guard::IntLt {
            path: path.clone(),
            bound: *bound,
        },
        ConditionalGuard::HasKey { path, key } => helm_schema_core::Guard::HasKey {
            path: path.clone(),
            key: key.clone(),
        },
        ConditionalGuard::ContainsMemberEquals {
            path,
            member,
            value,
        } => helm_schema_core::Guard::ContainsMemberEquals {
            path: path.clone(),
            member: member.clone(),
            value: value.clone(),
        },
        ConditionalGuard::ContainsTruthyMember { path, member } => {
            helm_schema_core::Guard::ContainsTruthyMember {
                path: path.clone(),
                member: member.clone(),
            }
        }
        ConditionalGuard::ContainsEquals { path, value } => {
            helm_schema_core::Guard::ContainsEquals {
                path: path.clone(),
                value: value.clone(),
            }
        }
        ConditionalGuard::AtMostOneMember { path } => {
            helm_schema_core::Guard::AtMostOneMember { path: path.clone() }
        }
        ConditionalGuard::MinMembers { path, bound } => helm_schema_core::Guard::MinMembers {
            path: path.clone(),
            bound: *bound,
        },
        ConditionalGuard::Not(_)
        | ConditionalGuard::AllOf(_)
        | ConditionalGuard::AnyOf(_)
        | ConditionalGuard::Validity(_)
        | ConditionalGuard::Decision(_)
        | ConditionalGuard::Requirement(_) => return None,
    })
}

/// Converts a lowered [`ConditionalGuard`] back into a [`Predicate`] for domain entailment checks,
/// returning `None` when the guard exceeds `budget` or contains a non-predicate seam reference.
fn lowered_guard_predicate(guard: &ConditionalGuard, budget: &mut usize) -> Option<Predicate> {
    if *budget == 0 {
        return None;
    }
    *budget -= 1;
    match guard {
        ConditionalGuard::Not(inner) => Some(lowered_guard_predicate(inner, budget)?.negated()),
        ConditionalGuard::AllOf(items) => {
            let parts = items
                .iter()
                .map(|item| lowered_guard_predicate(item, budget))
                .collect::<Option<Vec<_>>>()?;
            Some(Predicate::all(parts))
        }
        ConditionalGuard::AnyOf(items) => {
            let parts = items
                .iter()
                .map(|item| lowered_guard_predicate(item, budget))
                .collect::<Option<Vec<_>>>()?;
            Some(if parts.is_empty() {
                Predicate::False
            } else {
                Predicate::Or(parts)
            })
        }
        _ => lowered_leaf_guard(guard).map(Predicate::from),
    }
}
