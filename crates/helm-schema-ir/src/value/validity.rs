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

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use ahash::AHashMap;
use helm_schema_core::{ConditionalGuard, Predicate, Validity, ValidityAtom, ValuesPath};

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
}

/// The chain nodes and atoms of one analysis, and the atoms each node holds with its anchors'.
#[derive(Debug, Default)]
pub(super) struct Chain {
    nodes: AHashMap<u64, Validity>,
    held: AHashMap<u64, Rc<BTreeSet<u32>>>,
    both_cache: AHashMap<(u64, u64), Validity>,
    atom_ids: AHashMap<(Predicate, bool, Option<Predicate>), u32>,
    atoms: Vec<ValidityAtom>,
    conditions: AHashMap<Predicate, Option<ConditionalGuard>>,
    scope_bounds: AHashMap<ValuesPath, ScopeBounds>,
}

impl Chain {
    fn intern(&mut self, node: Validity, held: Rc<BTreeSet<u32>>) -> Validity {
        if let Some(existing) = self.nodes.get(&node.key())
            && *existing == node
        {
            return existing.clone();
        }
        let _node =
            tracing::debug_span!(target: "helm_schema_ir::counters", "validity_node").entered();
        self.held.insert(node.key(), held);
        self.nodes.insert(node.key(), node.clone());
        node
    }

    fn held_by(&self, node: Option<&Validity>) -> Rc<BTreeSet<u32>> {
        node.and_then(|node| self.held.get(&node.key()))
            .cloned()
            .unwrap_or_default()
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
            let atom = ValidityAtom::new(reach, exact_reach, ok, &mut |predicate| {
                self.conditions
                    .entry(predicate.clone())
                    .or_insert_with(|| {
                        crate::contract_signal_builder::validity_condition(predicate)
                    })
                    .clone()
            });
            self.atoms.push(atom);
        }
        id
    }

    /// `head ∧ atom(id)`, or `head` when it already holds `id`.
    fn append_id(&mut self, head: Option<&Validity>, id: u32) -> Validity {
        let head_atoms = self.held_by(head);
        if let Some(head) = head
            && head_atoms.contains(&id)
        {
            return head.clone();
        }
        let Some(atom) = self.atoms.get(id as usize).cloned() else {
            return head
                .cloned()
                .unwrap_or_else(|| Validity::new(None, Vec::new()));
        };
        let mut next_held = BTreeSet::clone(&head_atoms);
        next_held.insert(id);
        self.intern(Validity::new(head.cloned(), vec![atom]), Rc::new(next_held))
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
        let result = if left_held.is_subset(&right_held) {
            right.clone()
        } else if right_held.is_subset(&left_held) {
            left.clone()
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
            let held = left_held
                .union(&right_held)
                .copied()
                .collect::<BTreeSet<_>>();
            let atoms = held
                .difference(&anchored)
                .filter_map(|id| self.atoms.get(*id as usize).cloned())
                .collect();
            self.intern(Validity::new(anchor, atoms), Rc::new(held))
        };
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
                    || self
                        .held_by(Some(other))
                        .is_subset(&self.held_by(Some(head)))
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

    fn get(&self, scope: &ValuesPath) -> Option<&Validity> {
        self.0.get(scope)
    }
}

impl super::Arena {
    /// The heads after an effect whose reachable objects span `scopes`.
    pub(super) fn append_validity(
        &self,
        heads: &Heads,
        scopes: &[ValuesPath],
        atom: Atom,
    ) -> Heads {
        let mut chain = self.validity.borrow_mut();
        let id = chain.intern_atom(atom);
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
            for id in chain.held_by(Some(head)).difference(&held) {
                if let Some(atom) = chain.atoms.get(*id as usize) {
                    stated.push(atom.ok().cloned());
                }
            }
        }
        stated
    }

    /// The conjunction of the heads of the scopes a fact reading `paths` in `instance` depends on:
    /// those whose values region overlaps a read one, plus the executing instance (and its
    /// ancestors) when a read targets `.Values.global`. An effect writes only what its data
    /// argument reaches of the values: its own instance's region (`engine.go` scopes each
    /// subchart's `.Values` to its own subtree and copies `global` per instance). The root
    /// instance's region is every values path.
    pub(super) fn validity_reading(
        &self,
        heads: &Heads,
        paths: &BTreeSet<ValuesPath>,
        instance: Option<&ValuesPath>,
    ) -> Option<Validity> {
        if heads.is_empty() {
            return None;
        }
        if !heads.has_instance_scopes() {
            return heads.0.values().next().cloned();
        }
        let reads_global = !paths.is_empty() && paths_contain_global(paths);
        let mut chain = self.validity.borrow_mut();
        let mut conjoined: Option<Validity> = None;
        for (scope, head) in heads.0.iter() {
            let selected = scope.segments().next().is_none()
                || (reads_global
                    && instance
                        .is_some_and(|owner| owner == scope || owner.is_descendant_of(scope)))
                || chain.paths_overlap_scope(paths, scope);
            if !selected {
                continue;
            }
            conjoined = Some(match conjoined {
                Some(existing) => chain.both(&existing, head),
                None => head.clone(),
            });
        }
        conjoined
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
            let selected = scope.segments().next().is_none()
                || (reads_global
                    && instance
                        .is_some_and(|owner| owner == scope || owner.is_descendant_of(scope)))
                || chain.paths_overlap_scope(paths, scope);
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
            let selected = scope.segments().next().is_none()
                || (reads_global
                    && instance
                        .is_some_and(|owner| owner == scope || owner.is_descendant_of(scope)))
                || path == scope
                || path.is_descendant_of(scope)
                || scope.is_descendant_of(path);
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
