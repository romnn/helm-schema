use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hash, Hasher};
use std::rc::Rc;

use ahash::{AHashMap, AHashSet};

use crate::{Guard, GuardDnf, Predicate, PredicateKind};

const FALSE: usize = 0;
const TRUE: usize = 1;
const MAX_BDD_NODES: usize = 4_096;
const MAX_BDD_WORK: usize = 16_384;
const MAX_RESIDUAL_INPUT_DEPTH: usize = 512;
const MAX_NORMAL_FORM_PATHS: usize = 256;
const MAX_NORMAL_FORM_LITERALS: usize = 8_192;
const MAX_PREDICATE_MEMO_ENTRIES: usize = 1 << 19;
const MAX_COMPONENT_KEY_ENTRIES: usize = 1 << 16;

fn bounded_insert<K: Eq + Hash, V>(map: &mut AHashMap<K, V>, key: K, value: V) {
    if map.len() >= MAX_PREDICATE_MEMO_ENTRIES {
        map.clear();
    }
    map.insert(key, value);
}

#[derive(Default)]
struct FastUsizeHasher(u64);

impl Hasher for FastUsizeHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    }

    #[inline]
    fn write_usize(&mut self, value: usize) {
        let mut h = u64::try_from(value).unwrap_or(u64::MAX);
        h = (h ^ (h >> 32)).wrapping_mul(0xd6e8_feb8_6659_fd93);
        self.0 = h ^ (h >> 32);
    }
}

type FastUsizeMap<V> = HashMap<usize, V, BuildHasherDefault<FastUsizeHasher>>;
type FastUsizeSet = HashSet<usize, BuildHasherDefault<FastUsizeHasher>>;

/// Per-analysis cache for bounded Boolean predicate operations.
#[derive(Debug, Default)]
pub struct PredicateMemo {
    normalized: RefCell<AHashMap<Predicate, Predicate>>,
    simplified: RefCell<AHashMap<Predicate, Predicate>>,
    normal_forms: RefCell<AHashMap<Predicate, Predicate>>,
    irredundant_forms: RefCell<AHashMap<Predicate, Predicate>>,
    /// Exact normal forms proved idempotent under `normalize_simplified` (no domain drops).
    idempotent_normal_forms: RefCell<AHashSet<Predicate>>,
    implications: RefCell<AHashMap<(Predicate, Predicate), bool>>,
    feasibility: RefCell<AHashMap<Predicate, bool>>,
    fallback_feasibility: RefCell<AHashMap<Predicate, FeasibilityEntry>>,
    path_ids: RefCell<AHashMap<crate::ValuesPath, u32>>,
    part_keys: RefCell<FastUsizeMap<ComponentKeys>>,
}

#[derive(Debug)]
struct ComponentKeys {
    _owner: Predicate,
    ids: Rc<[u32]>,
    has_pathless: bool,
    has_has_key: bool,
}

struct ComponentKeySummary {
    ids: Rc<[u32]>,
    has_pathless: bool,
    has_has_key: bool,
}

#[derive(Clone, Copy, Debug)]
struct FeasibilityEntry {
    feasible: bool,
    sharing_independent: bool,
}

#[derive(Clone, Copy, Debug)]
struct ImplicationEntry {
    implies: bool,
    sharing_independent: bool,
}

impl PredicateMemo {
    /// Creates an empty cache owned by one analysis run.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Canonicalizes a predicate and reuses an identical result from this run.
    #[must_use]
    pub fn normalize(&self, predicate: Predicate) -> Predicate {
        if normalization_leaf(&predicate) {
            return predicate;
        }
        if self.idempotent_normal_forms.borrow().contains(&predicate) {
            return predicate;
        }
        if let Some(cached) = self.normalized.borrow().get(&predicate) {
            return cached.clone();
        }
        let key = predicate.clone();
        let normalized = normalize_with_memo(predicate, self);
        bounded_insert(&mut self.normalized.borrow_mut(), key, normalized.clone());
        normalized
    }

    /// Normalizes within a shared work allowance, returning `None` on exhaustion.
    ///
    /// Input DAG nodes and Boolean apply steps consume the allowance before work begins.
    #[tracing::instrument(skip_all)]
    #[must_use]
    pub fn normalize_bounded(
        &self,
        predicate: Predicate,
        remaining: &mut usize,
    ) -> Option<Predicate> {
        self.normalize_bounded_inner(predicate, remaining, true, Alternatives::Disjoint)
    }

    /// Normalizes like [`Self::normalize`], and drops the tests an alternative repeats only to
    /// stay apart from the others.
    ///
    /// The alternatives may overlap, so this is not the normal form other queries share. A
    /// predicate that exhausts the Boolean budgets comes back unchanged.
    #[must_use]
    pub fn normalize_irredundant(&self, predicate: Predicate) -> Predicate {
        if normalization_leaf(&predicate) {
            return predicate;
        }
        if let Some(cached) = self.irredundant_forms.borrow().get(&predicate) {
            return cached.clone();
        }
        let mut remaining = MAX_BDD_WORK;
        let shortest = self
            .normalize_bounded_inner(
                predicate.clone(),
                &mut remaining,
                true,
                Alternatives::Irredundant,
            )
            .map_or_else(
                || predicate.clone(),
                |shortest| simplify_structure(shortest, self),
            );
        bounded_insert(
            &mut self.irredundant_forms.borrow_mut(),
            predicate,
            shortest.clone(),
        );
        shortest
    }

    fn normalize_bounded_inner(
        &self,
        predicate: Predicate,
        remaining: &mut usize,
        allow_split: bool,
        alternatives: Alternatives,
    ) -> Option<Predicate> {
        let Some(size) = predicate.node_work(*remaining) else {
            *remaining = 0;
            tracing::debug!("widen exhausted predicate traversal");
            return None;
        };
        *remaining -= size;
        let predicate = if predicate.contains_approximation() {
            predicate
        } else {
            simplify_structure(predicate, self)
        };
        if normalization_leaf(&predicate) {
            return Some(predicate);
        }
        let shared = alternatives == Alternatives::Disjoint;
        if shared && let Some(cached) = self.normal_forms.borrow().get(&predicate).cloned() {
            let Some(size) = cached.node_work(*remaining) else {
                *remaining = 0;
                return None;
            };
            *remaining -= size;
            return Some(cached);
        }
        let result = normalize_literal_conjunction(&predicate).or_else(|| {
            if allow_split
                && matches!(predicate.kind(), PredicateKind::And(parts) if parts.len() >= 2)
                && predicate.node_work(32).is_none()
                && let Some(components) = self.split_disjoint_conjunction(&predicate)
            {
                let mut normalized = Vec::with_capacity(components.len());
                for component in components {
                    let part =
                        self.normalize_bounded_inner(component, remaining, false, alternatives)?;
                    if part == Predicate::False {
                        return Some(Predicate::False);
                    }
                    if part != Predicate::True {
                        normalized.push(part);
                    }
                }
                return Some(Predicate::all(normalized));
            }
            normalize_simplified_with_work(predicate.clone(), remaining, alternatives)
                .map(|(normalized, _)| normalized)
        });
        if result.is_none() {
            tracing::debug!("widen exhausted predicate normalization");
        }
        let result = result?;
        if shared {
            bounded_insert(
                &mut self.normal_forms.borrow_mut(),
                predicate,
                result.clone(),
            );
        }
        Some(result)
    }

    /// Whether normalization can leave this predicate potentially true.
    ///
    /// Returns `true` for unknowns and exhausted Boolean budgets, matching
    /// [`Self::normalize`] without constructing the normalized output predicate.
    #[must_use]
    pub fn may_be_true(&self, predicate: Predicate) -> bool {
        if normalization_leaf(&predicate) {
            return predicate != Predicate::False;
        }
        if let Some(cached) = self.normalized.borrow().get(&predicate) {
            return cached != &Predicate::False;
        }
        if let Some(&cached) = self.feasibility.borrow().get(&predicate) {
            return cached;
        }
        let key = predicate.clone();
        let simplified = simplify_structure(predicate, self);
        let feasible = self.may_be_true_simplified(simplified, true);
        bounded_insert(&mut self.feasibility.borrow_mut(), key, feasible);
        feasible
    }

    fn may_be_true_simplified(&self, simplified: Predicate, allow_split: bool) -> bool {
        if normalization_leaf(&simplified) {
            return simplified != Predicate::False;
        }
        if let Some(cached) = self.normal_forms.borrow().get(&simplified) {
            return cached != &Predicate::False;
        }
        if simplified == Predicate::False {
            false
        } else if simplified == Predicate::True || simplified.contains_approximation() {
            true
        } else if let Some(normalized) = normalize_literal_conjunction(&simplified) {
            let feasible = normalized != Predicate::False;
            bounded_insert(&mut self.normal_forms.borrow_mut(), simplified, normalized);
            feasible
        } else if allow_split
            && matches!(simplified.kind(), PredicateKind::And(parts) if parts.len() >= 2)
            && simplified.node_work(32).is_none()
            && let Some(components) = self.split_disjoint_conjunction(&simplified)
        {
            for component in components {
                if !self.may_be_true_simplified(component, false) {
                    return false;
                }
            }
            true
        } else {
            self.fallback_may_be_true(simplified)
        }
    }

    fn component_keys_for(&self, part: &Predicate) -> ComponentKeySummary {
        let node_id = part.node_id();
        if let Some(entry) = self.part_keys.borrow().get(&node_id) {
            return ComponentKeySummary {
                ids: Rc::clone(&entry.ids),
                has_pathless: entry.has_pathless,
                has_has_key: entry.has_has_key,
            };
        }
        let mut raw_paths = Vec::new();
        let mut visited = AHashSet::new();
        let mut has_pathless = false;
        let mut has_has_key = false;
        collect_predicate_component_keys(
            part,
            &mut raw_paths,
            &mut has_pathless,
            &mut has_has_key,
            &mut visited,
        );
        let mut ids = Vec::with_capacity(raw_paths.len());
        {
            let mut path_ids = self.path_ids.borrow_mut();
            if path_ids.len() >= MAX_PREDICATE_MEMO_ENTRIES {
                path_ids.clear();
                self.part_keys.borrow_mut().clear();
            }
            for path in raw_paths {
                let next_id = u32::try_from(path_ids.len()).unwrap_or(u32::MAX);
                let id = *path_ids.entry(path.clone()).or_insert(next_id);
                ids.push(id);
            }
        }
        ids.sort_unstable();
        ids.dedup();
        let ids: Rc<[u32]> = Rc::from(ids);
        let mut part_keys = self.part_keys.borrow_mut();
        if part_keys.len() >= MAX_COMPONENT_KEY_ENTRIES {
            part_keys.clear();
        }
        part_keys.insert(
            node_id,
            ComponentKeys {
                _owner: part.clone(),
                ids: Rc::clone(&ids),
                has_pathless,
                has_has_key,
            },
        );
        ComponentKeySummary {
            ids,
            has_pathless,
            has_has_key,
        }
    }

    /// Splits a simplified conjunction into path-disjoint connected components when at least two
    /// independent components exist. Because every atom interaction in [`PredicateBdd`] and
    /// [`GuardDnf`] is restricted to guards sharing a `ValuesPath` (plus pathless atoms, which are
    /// grouped together, and `HasKey` guards which are unioned with their child subtrees), a
    /// conjunction is satisfiable iff every component is satisfiable.
    fn split_disjoint_conjunction(&self, predicate: &Predicate) -> Option<Vec<Predicate>> {
        let PredicateKind::And(parts) = predicate.kind() else {
            return None;
        };
        if parts.len() < 2 {
            return None;
        }
        let mut parent: Vec<usize> = (0..parts.len()).collect();
        let mut path_owner: FastUsizeMap<usize> = FastUsizeMap::default();
        let mut pathless_owner: Option<usize> = None;
        let mut has_key_parts = Vec::new();
        for (index, part) in parts.iter().enumerate() {
            let ComponentKeySummary {
                ids,
                has_pathless,
                has_has_key,
            } = self.component_keys_for(part);
            if has_has_key {
                has_key_parts.push(index);
            }
            if has_pathless || ids.is_empty() {
                if let Some(owner) = pathless_owner {
                    union_roots(&mut parent, owner, index);
                } else {
                    pathless_owner = Some(index);
                }
            }
            for &path_id in ids.iter() {
                let key = usize::try_from(path_id).unwrap_or(usize::MAX);
                if let Some(&owner) = path_owner.get(&key) {
                    union_roots(&mut parent, owner, index);
                } else {
                    path_owner.insert(key, index);
                }
            }
        }
        if !has_key_parts.is_empty() {
            let mut has_key_children: Vec<(usize, crate::ValuesPath)> = Vec::new();
            for &hk_index in &has_key_parts {
                if let Some(part) = parts.get(hk_index) {
                    let mut visited = AHashSet::new();
                    collect_has_key_children(part, hk_index, &mut has_key_children, &mut visited);
                }
            }
            if !has_key_children.is_empty() {
                for (index, part) in parts.iter().enumerate() {
                    let mut part_paths = Vec::new();
                    let mut ignored_pathless = false;
                    let mut ignored_has_key = false;
                    let mut visited = AHashSet::new();
                    collect_predicate_component_keys(
                        part,
                        &mut part_paths,
                        &mut ignored_pathless,
                        &mut ignored_has_key,
                        &mut visited,
                    );
                    for &(hk_index, ref child) in &has_key_children {
                        if find_root(&mut parent, index) == find_root(&mut parent, hk_index) {
                            continue;
                        }
                        if part_paths
                            .iter()
                            .any(|path| *path == child || path.is_descendant_of(child))
                        {
                            union_roots(&mut parent, hk_index, index);
                        }
                    }
                }
            }
        }
        let mut groups: Vec<Vec<Predicate>> = vec![Vec::new(); parts.len()];
        for (index, part) in parts.iter().enumerate() {
            let root = find_root(&mut parent, index);
            if let Some(group) = groups.get_mut(root) {
                group.push(part.clone());
            }
        }
        let mut components: Vec<Vec<Predicate>> = groups
            .into_iter()
            .filter(|group| !group.is_empty())
            .collect();
        if components.len() < 2 {
            return None;
        }
        components.sort_by_key(Vec::len);
        Some(components.into_iter().map(Predicate::all).collect())
    }

    fn fallback_may_be_true(&self, simplified: Predicate) -> bool {
        if let Some((previous, entry)) = self
            .fallback_feasibility
            .borrow()
            .get_key_value(&simplified)
            && (entry.sharing_independent || same_build_sharing([(previous, &simplified)]))
        {
            return entry.feasible;
        }
        let entry = feasible_simplified(&simplified);
        let mut cache = self.fallback_feasibility.borrow_mut();
        if cache.len() >= MAX_PREDICATE_MEMO_ENTRIES {
            cache.clear();
        }
        cache.entry(simplified).or_insert(entry);
        entry.feasible
    }

    /// Reports whether a fast sound witness proves this predicate satisfiable without
    /// normalizing it or running the full BDD.
    #[must_use]
    pub fn has_consistent_witness(&self, predicate: &Predicate) -> bool {
        if normalization_leaf(predicate) {
            return *predicate != Predicate::False && !predicate.contains_approximation();
        }
        if predicate.contains_approximation() {
            return false;
        }
        if let Some(&feasible) = self.feasibility.borrow().get(predicate)
            && !feasible
        {
            return false;
        }
        has_dnf_consistent_witness(predicate)
    }

    /// Reports exact entailment and reuses an identical result from this run.
    #[must_use]
    pub fn exactly_implies(&self, antecedent: &Predicate, consequent: &Predicate) -> bool {
        let key = (antecedent.clone(), consequent.clone());
        if let Some(cached) = self.implications.borrow().get(&key) {
            return *cached;
        }
        let implies = exact_implies(antecedent, consequent);
        bounded_insert(&mut self.implications.borrow_mut(), key, implies);
        implies
    }
}

// A cold build charges nodes by identity, so equal roots must share in the same places.
fn same_build_sharing<const N: usize>(roots: [(&Predicate, &Predicate); N]) -> bool {
    if roots
        .iter()
        .all(|(left, right)| left.node_id() == right.node_id())
        || roots
            .iter()
            .map(|(left, _)| left.syntax_size())
            .sum::<usize>()
            <= crate::predicate::DIRECT_WALK_NODES.saturating_sub(if N == 1 { 0 } else { 2 })
    {
        return true;
    }
    // Common case for `fallback_may_be_true` (`N == 1`): one fresh outer wrapper over
    // identical shared children cannot share the outer node inside its strictly smaller children.
    if let [(left_root, right_root)] = roots.as_slice()
        && left_root.children().len() == right_root.children().len()
        && left_root
            .children()
            .iter()
            .zip(right_root.children())
            .all(|(left_child, right_child)| left_child.node_id() == right_child.node_id())
    {
        return true;
    }
    // Common case for `exact_implies`: one fresh outer conjunction over identical shared
    // children paired with an identical smaller consequent cannot share the outer node
    // anywhere inside its descendants or the smaller root, so the bijection is trivial.
    if let [(left_ant, right_ant), (left_cons, right_cons)] = roots.as_slice()
        && left_cons.node_id() == right_cons.node_id()
        && left_cons.syntax_size() < left_ant.syntax_size()
        && left_ant.children().len() == right_ant.children().len()
        && left_ant
            .children()
            .iter()
            .zip(right_ant.children())
            .all(|(left_child, right_child)| left_child.node_id() == right_child.node_id())
    {
        return true;
    }
    let mut scratch = SameSharingScratch::take();
    let mut pending = Vec::with_capacity(16);
    pending.extend(roots);
    while let Some((left, right)) = pending.pop() {
        let right_id = right.node_id();
        if let Some(previous) = scratch.left_ids.insert(left.node_id(), right_id) {
            if previous != right_id {
                return false;
            }
            continue;
        }
        if !scratch.right_ids.insert(right_id) {
            return false;
        }
        pending.extend(left.children().iter().zip(right.children()));
    }
    true
}

#[derive(Default)]
struct SameSharingBuffers {
    left_ids: FastUsizeMap<usize>,
    right_ids: FastUsizeSet,
}

thread_local! {
    static SAME_SHARING_SCRATCH: RefCell<SameSharingBuffers> = RefCell::default();
}

struct SameSharingScratch {
    left_ids: FastUsizeMap<usize>,
    right_ids: FastUsizeSet,
}

impl SameSharingScratch {
    fn take() -> Self {
        let SameSharingBuffers {
            left_ids,
            right_ids,
        } = SAME_SHARING_SCRATCH
            .try_with(|cell| {
                cell.try_borrow_mut()
                    .map(|mut scratch| std::mem::take(&mut *scratch))
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        Self {
            left_ids,
            right_ids,
        }
    }
}

impl Drop for SameSharingScratch {
    fn drop(&mut self) {
        let mut left_ids = std::mem::take(&mut self.left_ids);
        let mut right_ids = std::mem::take(&mut self.right_ids);
        left_ids.clear();
        right_ids.clear();
        if left_ids.capacity() > MAX_RETAINED_BDD_CAPACITY {
            left_ids = FastUsizeMap::default();
        }
        if right_ids.capacity() > MAX_RETAINED_BDD_CAPACITY {
            right_ids = FastUsizeSet::default();
        }
        let _ = SAME_SHARING_SCRATCH.try_with(|cell| {
            if let Ok(mut scratch) = cell.try_borrow_mut() {
                *scratch = SameSharingBuffers {
                    left_ids,
                    right_ids,
                };
            }
        });
    }
}

fn collect_guard_component_keys<'a>(
    guard: &'a Guard,
    paths: &mut Vec<&'a crate::ValuesPath>,
    has_pathless: &mut bool,
    has_has_key: &mut bool,
) {
    match guard {
        Guard::Validity(_) => *has_pathless = true,
        Guard::Or { paths: or_paths } => {
            if or_paths.is_empty() {
                *has_pathless = true;
            } else {
                paths.extend(or_paths.iter());
            }
        }
        Guard::AnyOf { alternatives } => {
            if alternatives.is_empty() {
                *has_pathless = true;
            } else {
                for alternative in alternatives {
                    if alternative.is_empty() {
                        *has_pathless = true;
                    }
                    for inner in alternative {
                        collect_guard_component_keys(inner, paths, has_pathless, has_has_key);
                    }
                }
            }
        }
        Guard::HasKey { path, key: _ } | Guard::NotHasKey { path, key: _ } => {
            *has_has_key = true;
            paths.push(path);
        }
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
        | Guard::CollectionPattern {
            path,
            domain: _,
            quantifier: _,
            pattern: _,
        }
        | Guard::MatchesValue { path, pattern: _ }
        | Guard::NotMatchesPattern { path, pattern: _ }
        | Guard::RangeKeyPrefix { path, prefix: _ }
        | Guard::RangeKeyEquals { path, key: _ }
        | Guard::RangeKeyMatches { path, pattern: _ }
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
        | Guard::ContainsEquals { path, value: _ }
        | Guard::ContainsMemberEquals {
            path,
            member: _,
            value: _,
        }
        | Guard::ContainsTruthyMember { path, member: _ } => {
            paths.push(path);
        }
    }
}

fn collect_predicate_component_keys<'a>(
    predicate: &'a Predicate,
    paths: &mut Vec<&'a crate::ValuesPath>,
    has_pathless: &mut bool,
    has_has_key: &mut bool,
    visited: &mut AHashSet<usize>,
) {
    if predicate.syntax_size() > 4 && !visited.insert(predicate.node_id()) {
        return;
    }
    match predicate.kind() {
        PredicateKind::True | PredicateKind::False => {}
        PredicateKind::Approximate {
            marker: _,
            paths: _,
            role: _,
            sound_subset: _,
        } => {
            *has_pathless = true;
        }
        PredicateKind::Guard(guard) => {
            collect_guard_component_keys(guard, paths, has_pathless, has_has_key);
        }
        PredicateKind::Not(inner) => {
            collect_predicate_component_keys(inner, paths, has_pathless, has_has_key, visited);
        }
        PredicateKind::And(items) | PredicateKind::Or(items) => {
            for item in items {
                collect_predicate_component_keys(item, paths, has_pathless, has_has_key, visited);
            }
        }
    }
}

fn collect_guard_has_key_children(
    guard: &Guard,
    part_index: usize,
    children: &mut Vec<(usize, crate::ValuesPath)>,
) {
    match guard {
        Guard::HasKey { path, key } | Guard::NotHasKey { path, key } => {
            let mut child = path.clone();
            child.push(key.as_str());
            children.push((part_index, child));
        }
        Guard::AnyOf { alternatives } => {
            for alternative in alternatives {
                for inner in alternative {
                    collect_guard_has_key_children(inner, part_index, children);
                }
            }
        }
        _ => {}
    }
}

fn collect_has_key_children(
    predicate: &Predicate,
    part_index: usize,
    children: &mut Vec<(usize, crate::ValuesPath)>,
    visited: &mut AHashSet<usize>,
) {
    if predicate.syntax_size() > 4 && !visited.insert(predicate.node_id()) {
        return;
    }
    match predicate.kind() {
        PredicateKind::True | PredicateKind::False | PredicateKind::Approximate { .. } => {}
        PredicateKind::Guard(guard) => {
            collect_guard_has_key_children(guard, part_index, children);
        }
        PredicateKind::Not(inner) => {
            collect_has_key_children(inner, part_index, children, visited);
        }
        PredicateKind::And(items) | PredicateKind::Or(items) => {
            for item in items {
                collect_has_key_children(item, part_index, children, visited);
            }
        }
    }
}

fn find_root(parent: &mut [usize], mut node: usize) -> usize {
    while let Some(&next) = parent.get(node)
        && next != node
    {
        if let Some(&grandparent) = parent.get(next)
            && let Some(slot) = parent.get_mut(node)
        {
            *slot = grandparent;
        }
        node = next;
    }
    node
}

fn union_roots(parent: &mut [usize], left: usize, right: usize) {
    let left_root = find_root(parent, left);
    let right_root = find_root(parent, right);
    if left_root != right_root
        && let Some(slot) = parent.get_mut(right_root)
    {
        *slot = left_root;
    }
}

fn feasible_simplified(predicate: &Predicate) -> FeasibilityEntry {
    if has_dnf_consistent_witness(predicate) {
        return FeasibilityEntry {
            feasible: true,
            sharing_independent: true,
        };
    }
    let Some(mut bdd) = PredicateBdd::for_predicate(predicate) else {
        return FeasibilityEntry {
            feasible: true,
            sharing_independent: false,
        };
    };
    if bdd.atoms.iter().any(|atom| {
        matches!(
            atom,
            GuardAtom::Other(Guard::Or { paths: _ } | Guard::AnyOf { alternatives: _ })
        )
    }) {
        return FeasibilityEntry {
            feasible: normalize_simplified(predicate.clone()) != Predicate::False,
            sharing_independent: false,
        };
    }
    let Some(root) = bdd.build(predicate) else {
        return FeasibilityEntry {
            feasible: true,
            sharing_independent: false,
        };
    };
    let mut remaining = bdd.remaining_work;
    let root = bdd.restrict_disjoint_atoms(root, &mut remaining);
    bdd.remaining_work = remaining;
    let syntax_size = predicate.syntax_size();
    let sharing_independent =
        syntax_size <= MAX_BDD_WORK && bdd.remaining_work >= syntax_size.saturating_mul(3);
    if root == FALSE {
        return FeasibilityEntry {
            feasible: false,
            sharing_independent,
        };
    }
    if let Some(path) = bdd.first_true_path(root)
        && !GuardDnf::from_conjunction(path).is_never()
    {
        return FeasibilityEntry {
            feasible: true,
            sharing_independent,
        };
    }
    let feasible = bdd.paths_to(root, TRUE).is_none_or(|paths| {
        paths
            .into_iter()
            .any(|path| !GuardDnf::from_conjunction(path).is_never())
    });
    FeasibilityEntry {
        feasible,
        sharing_independent,
    }
}

#[derive(Clone, Copy)]
enum WitnessAtom<'a> {
    Truthy(&'a crate::ValuesPath),
    Eq(&'a crate::ValuesPath, &'a crate::GuardValue),
    TypeIs(&'a crate::ValuesPath, &'a str),
    Other { guard: &'a Guard, hash: u64 },
}

impl<'a> WitnessAtom<'a> {
    fn from_predicate(predicate: &'a Predicate, guard: &'a Guard) -> (Self, bool) {
        match guard {
            Guard::Truthy { path } => (Self::Truthy(path), true),
            Guard::Not { path } => (Self::Truthy(path), false),
            Guard::Eq { path, value } => (Self::Eq(path, value), true),
            Guard::NotEq { path, value } => (Self::Eq(path, value), false),
            Guard::TypeIs { path, schema_type } => (Self::TypeIs(path, schema_type), true),
            Guard::NotTypeIs { path, schema_type } => (Self::TypeIs(path, schema_type), false),
            _ => (
                Self::Other {
                    guard,
                    hash: predicate.structural_hash(),
                },
                true,
            ),
        }
    }
}

impl WitnessAtom<'_> {
    /// The truth of a value that equals the literal of this atom.
    fn implied_truth(self) -> Option<(Self, bool)> {
        match self {
            Self::Eq(path, value) => Some((Self::Truthy(path), literal_truth(path, value)?)),
            Self::Truthy(_) | Self::TypeIs(_, _) | Self::Other { guard: _, hash: _ } => None,
        }
    }
}

impl PartialEq for WitnessAtom<'_> {
    fn eq(&self, other: &Self) -> bool {
        match (*self, *other) {
            (Self::Truthy(left), Self::Truthy(right)) => left == right,
            (Self::Eq(left_path, left_value), Self::Eq(right_path, right_value)) => {
                left_path == right_path && left_value == right_value
            }
            (Self::TypeIs(left_path, left_type), Self::TypeIs(right_path, right_type)) => {
                left_path == right_path && left_type == right_type
            }
            (
                Self::Other {
                    guard: left_guard,
                    hash: left_hash,
                },
                Self::Other {
                    guard: right_guard,
                    hash: right_hash,
                },
            ) => {
                std::ptr::eq(left_guard, right_guard)
                    || (left_hash == right_hash
                        && crate::guard::guards_equal(left_guard, right_guard))
            }
            _ => false,
        }
    }
}

impl Eq for WitnessAtom<'_> {}

impl Hash for WitnessAtom<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match *self {
            Self::Truthy(path) => {
                0_u8.hash(state);
                path.hash(state);
            }
            Self::Eq(path, value) => {
                1_u8.hash(state);
                path.hash(state);
                value.hash(state);
            }
            Self::TypeIs(path, schema_type) => {
                2_u8.hash(state);
                path.hash(state);
                schema_type.hash(state);
            }
            Self::Other { guard: _, hash } => {
                3_u8.hash(state);
                hash.hash(state);
            }
        }
    }
}

struct WitnessSolver<'a> {
    env: AHashMap<WitnessAtom<'a>, bool>,
    positive_eqs: Vec<(&'a crate::ValuesPath, &'a crate::GuardValue)>,
    positive_constraints: Vec<WitnessAtom<'a>>,
    reject_compound_guards: bool,
    require_dnf_consistent: bool,
}

impl<'a> WitnessSolver<'a> {
    fn new(reject_compound_guards: bool, require_dnf_consistent: bool) -> Self {
        Self {
            env: AHashMap::new(),
            positive_eqs: Vec::new(),
            positive_constraints: Vec::new(),
            reject_compound_guards,
            require_dnf_consistent,
        }
    }

    #[inline]
    fn record_positive(&mut self, atom: WitnessAtom<'a>) {
        if !self.require_dnf_consistent {
            return;
        }
        match atom {
            WitnessAtom::Eq(path, value) => self.positive_eqs.push((path, value)),
            WitnessAtom::TypeIs(_, _)
            | WitnessAtom::Other {
                guard: Guard::MatchesPattern { .. },
                ..
            } => self.positive_constraints.push(atom),
            _ => {}
        }
    }

    fn collect_forced(
        &mut self,
        predicate: &'a Predicate,
        want: bool,
        visited: &mut FastUsizeSet,
        remaining: &mut usize,
    ) -> bool {
        let Some(next) = remaining.checked_sub(1) else {
            return false;
        };
        *remaining = next;
        if predicate.syntax_size() > crate::predicate::DIRECT_WALK_NODES
            && !visited.insert(predicate.node_id() | usize::from(want))
        {
            return true;
        }
        match (predicate.kind(), want) {
            (PredicateKind::True | PredicateKind::Or(_), true)
            | (PredicateKind::False | PredicateKind::And(_), false) => true,
            (PredicateKind::True, false)
            | (PredicateKind::False, true)
            | (PredicateKind::Approximate { .. }, _) => false,
            (PredicateKind::Not(inner), _) => self.collect_forced(inner, !want, visited, remaining),
            (PredicateKind::And(parts), true) => parts
                .iter()
                .all(|part| self.collect_forced(part, true, visited, remaining)),
            (PredicateKind::Or(parts), false) => parts
                .iter()
                .all(|part| self.collect_forced(part, false, visited, remaining)),
            (PredicateKind::Guard(guard), _) => {
                if self.reject_compound_guards
                    && matches!(guard, Guard::Or { .. } | Guard::AnyOf { .. })
                {
                    return false;
                }
                if self.require_dnf_consistent
                    && matches!(
                        guard,
                        Guard::HasKey { path: _, key: _ } | Guard::NotHasKey { path: _, key: _ }
                    )
                {
                    return false;
                }
                let (atom, positive) = WitnessAtom::from_predicate(predicate, guard);
                let assigned = positive == want;
                if let Some(previous) = self.env.insert(atom, assigned) {
                    return previous == assigned;
                }
                if assigned {
                    self.record_positive(atom);
                    if let Some((truthy, holds)) = atom.implied_truth() {
                        return self.env.insert(truthy, holds).unwrap_or(holds) == holds;
                    }
                }
                true
            }
        }
    }

    fn satisfy_branch(
        &mut self,
        predicate: &'a Predicate,
        want: bool,
        trail: &mut Vec<WitnessAtom<'a>>,
        budget: &mut usize,
    ) -> bool {
        let Some(next) = budget.checked_sub(1) else {
            return false;
        };
        *budget = next;
        match (predicate.kind(), want) {
            (PredicateKind::True, true) | (PredicateKind::False, false) => true,
            (PredicateKind::True, false)
            | (PredicateKind::False, true)
            | (PredicateKind::Approximate { .. }, _) => false,
            (PredicateKind::Not(inner), _) => self.satisfy_branch(inner, !want, trail, budget),
            (PredicateKind::Guard(guard), _) => {
                if self.reject_compound_guards
                    && matches!(guard, Guard::Or { .. } | Guard::AnyOf { .. })
                {
                    return false;
                }
                if self.require_dnf_consistent
                    && matches!(
                        guard,
                        Guard::HasKey { path: _, key: _ } | Guard::NotHasKey { path: _, key: _ }
                    )
                {
                    return false;
                }
                let (atom, positive) = WitnessAtom::from_predicate(predicate, guard);
                let assigned = positive == want;
                if let Some(&existing) = self.env.get(&atom) {
                    return existing == assigned;
                }
                if assigned
                    && self.require_dnf_consistent
                    && !self.can_assign_true_dnf_consistent(atom)
                {
                    return false;
                }
                if assigned && let Some((truthy, holds)) = atom.implied_truth() {
                    match self.env.get(&truthy) {
                        Some(&existing) if existing != holds => return false,
                        Some(_) => {}
                        None => {
                            self.env.insert(truthy, holds);
                            trail.push(truthy);
                        }
                    }
                }
                self.env.insert(atom, assigned);
                if assigned {
                    self.record_positive(atom);
                }
                trail.push(atom);
                true
            }
            (PredicateKind::And(parts), true) | (PredicateKind::Or(parts), false) => {
                let mark = (
                    trail.len(),
                    self.positive_eqs.len(),
                    self.positive_constraints.len(),
                );
                for part in parts {
                    if !self.satisfy_branch(part, want, trail, budget) {
                        self.rollback(trail, mark);
                        return false;
                    }
                }
                true
            }
            (PredicateKind::Or(parts), true) | (PredicateKind::And(parts), false) => {
                for part in parts {
                    let mark = (
                        trail.len(),
                        self.positive_eqs.len(),
                        self.positive_constraints.len(),
                    );
                    if self.satisfy_branch(part, want, trail, budget) {
                        return true;
                    }
                    self.rollback(trail, mark);
                    if *budget == 0 {
                        break;
                    }
                }
                false
            }
        }
    }

    fn rollback(
        &mut self,
        trail: &mut Vec<WitnessAtom<'a>>,
        (trail_mark, eq_mark, constraint_mark): (usize, usize, usize),
    ) {
        while trail.len() > trail_mark {
            if let Some(atom) = trail.pop() {
                self.env.remove(&atom);
            }
        }
        self.positive_eqs.truncate(eq_mark);
        self.positive_constraints.truncate(constraint_mark);
    }

    fn can_assign_true_dnf_consistent(&self, candidate: WitnessAtom<'a>) -> bool {
        match candidate {
            WitnessAtom::Eq(path, value) => {
                if !self.positive_eqs.iter().all(|&(other_path, other_value)| {
                    other_path != path || !other_value.excludes(value)
                }) {
                    return false;
                }
                self.positive_constraints.iter().all(|&atom| match atom {
                    WitnessAtom::TypeIs(other_path, schema_type) => {
                        other_path != path || !value.excludes_type(schema_type)
                    }
                    WitnessAtom::Other {
                        guard:
                            Guard::MatchesPattern {
                                path: other_path, ..
                            },
                        hash: _,
                    } => other_path != path || matches!(value, crate::GuardValue::String(_)),
                    _ => true,
                })
            }
            WitnessAtom::TypeIs(path, schema_type) => {
                self.positive_eqs.iter().all(|&(other_path, value)| {
                    other_path != path || !value.excludes_type(schema_type)
                })
            }
            WitnessAtom::Other {
                guard: Guard::MatchesPattern { path, .. },
                hash: _,
            } => self.positive_eqs.iter().all(|&(other_path, value)| {
                other_path != path || matches!(value, crate::GuardValue::String(_))
            }),
            _ => true,
        }
    }

    fn env_is_dnf_consistent(&self) -> bool {
        if self.positive_eqs.is_empty() {
            return true;
        }
        if self.positive_eqs.len() <= 8 {
            for (index, &(path, value)) in self.positive_eqs.iter().enumerate() {
                if let Some(rest) = self.positive_eqs.get(index + 1..)
                    && rest.iter().any(|&(other_path, other_value)| {
                        other_path == path && other_value.excludes(value)
                    })
                {
                    return false;
                }
            }
            for &atom in &self.positive_constraints {
                match atom {
                    WitnessAtom::TypeIs(path, schema_type)
                        if self.positive_eqs.iter().any(|&(other_path, value)| {
                            other_path == path && value.excludes_type(schema_type)
                        }) =>
                    {
                        return false;
                    }
                    WitnessAtom::Other {
                        guard: Guard::MatchesPattern { path, .. },
                        hash: _,
                    } if self.positive_eqs.iter().any(|&(other_path, value)| {
                        other_path == path && !matches!(value, crate::GuardValue::String(_))
                    }) =>
                    {
                        return false;
                    }
                    _ => {}
                }
            }
            return true;
        }
        let mut eq_by_path: AHashMap<&crate::ValuesPath, &crate::GuardValue> =
            AHashMap::with_capacity(self.positive_eqs.len());
        for &(path, value) in &self.positive_eqs {
            if let Some(previous) = eq_by_path.insert(path, value)
                && previous.excludes(value)
            {
                return false;
            }
        }
        for &atom in &self.positive_constraints {
            match atom {
                WitnessAtom::TypeIs(path, schema_type) => {
                    if let Some(value) = eq_by_path.get(path)
                        && value.excludes_type(schema_type)
                    {
                        return false;
                    }
                }
                WitnessAtom::Other {
                    guard: Guard::MatchesPattern { path, .. },
                    hash: _,
                } => {
                    if let Some(value) = eq_by_path.get(path)
                        && !matches!(value, crate::GuardValue::String(_))
                    {
                        return false;
                    }
                }
                _ => {}
            }
        }
        true
    }

    fn eval_predicate(
        &self,
        predicate: &'a Predicate,
        default_value: bool,
        memo: &mut FastUsizeMap<bool>,
        remaining: &mut usize,
    ) -> Option<bool> {
        let next = remaining.checked_sub(1)?;
        *remaining = next;
        let cacheable = predicate.syntax_size() > crate::predicate::DIRECT_WALK_NODES;
        if cacheable && let Some(&value) = memo.get(&predicate.node_id()) {
            return Some(value);
        }
        let value = match predicate.kind() {
            PredicateKind::True => true,
            PredicateKind::False => false,
            PredicateKind::Approximate { .. } => return None,
            PredicateKind::Guard(guard) => {
                if self.reject_compound_guards
                    && matches!(guard, Guard::Or { .. } | Guard::AnyOf { .. })
                {
                    return None;
                }
                if self.require_dnf_consistent
                    && matches!(
                        guard,
                        Guard::HasKey { path: _, key: _ } | Guard::NotHasKey { path: _, key: _ }
                    )
                {
                    return None;
                }
                let (atom, positive) = WitnessAtom::from_predicate(predicate, guard);
                self.env.get(&atom).copied().unwrap_or(default_value) == positive
            }
            PredicateKind::Not(inner) => {
                !self.eval_predicate(inner, default_value, memo, remaining)?
            }
            PredicateKind::And(parts) => {
                let mut all = true;
                for part in parts {
                    if !self.eval_predicate(part, default_value, memo, remaining)? {
                        all = false;
                        break;
                    }
                }
                all
            }
            PredicateKind::Or(parts) => {
                let mut any = false;
                for part in parts {
                    if self.eval_predicate(part, default_value, memo, remaining)? {
                        any = true;
                        break;
                    }
                }
                any
            }
        };
        if cacheable {
            memo.insert(predicate.node_id(), value);
        }
        Some(value)
    }

    fn verify(&self, predicate: &'a Predicate, want: bool, default_value: bool) -> bool {
        let mut memo = FastUsizeMap::default();
        let mut remaining = MAX_BDD_WORK;
        self.eval_predicate(predicate, default_value, &mut memo, &mut remaining) == Some(want)
    }

    fn verify_pair(
        &self,
        antecedent: &'a Predicate,
        consequent: &'a Predicate,
        default_value: bool,
    ) -> bool {
        let mut memo = FastUsizeMap::default();
        let mut remaining = MAX_BDD_WORK;
        self.eval_predicate(antecedent, default_value, &mut memo, &mut remaining) == Some(true)
            && self.eval_predicate(consequent, default_value, &mut memo, &mut remaining)
                == Some(false)
    }
}

fn has_dnf_consistent_witness(predicate: &Predicate) -> bool {
    let mut solver = WitnessSolver::new(true, true);
    let mut visited = FastUsizeSet::default();
    let mut remaining = MAX_BDD_WORK;
    if !solver.collect_forced(predicate, true, &mut visited, &mut remaining) {
        return false;
    }
    if !solver.env_is_dnf_consistent() {
        return false;
    }
    if solver.verify(predicate, true, false) {
        return true;
    }
    let mut trail = Vec::new();
    let mut budget = 512;
    solver.satisfy_branch(predicate, true, &mut trail, &mut budget)
        && solver.env_is_dnf_consistent()
        && solver.verify(predicate, true, false)
}

fn has_propositional_counterexample(antecedent: &Predicate, consequent: &Predicate) -> bool {
    let mut solver = WitnessSolver::new(false, true);
    let mut visited = FastUsizeSet::default();
    let mut remaining = MAX_BDD_WORK;
    if !solver.collect_forced(antecedent, true, &mut visited, &mut remaining)
        || !solver.collect_forced(consequent, false, &mut visited, &mut remaining)
    {
        return false;
    }
    if !solver.env_is_dnf_consistent() {
        return false;
    }
    if solver.verify_pair(antecedent, consequent, false) {
        return true;
    }
    let mut trail = Vec::new();
    let mut budget = 512;
    solver.satisfy_branch(antecedent, true, &mut trail, &mut budget)
        && solver.satisfy_branch(consequent, false, &mut trail, &mut budget)
        && solver.env_is_dnf_consistent()
        && solver.verify_pair(antecedent, consequent, false)
}

fn structural_leaf(predicate: &Predicate) -> bool {
    matches!(
        predicate.kind(),
        PredicateKind::True
            | PredicateKind::False
            | PredicateKind::Guard(_)
            | PredicateKind::Approximate {
                marker: _,
                paths: _,
                role: _,
                sound_subset: _,
            }
    )
}

// An atomic guard already costs one syntax node; its normal forms cannot improve it.
fn normalization_leaf(predicate: &Predicate) -> bool {
    if let PredicateKind::Guard(guard) = predicate.kind() {
        is_atomic_guard(guard)
    } else {
        structural_leaf(predicate)
    }
}

fn is_atomic_guard(guard: &Guard) -> bool {
    match guard {
        Guard::Or { paths: _ } | Guard::AnyOf { alternatives: _ } => false,
        Guard::Truthy { path: _ }
        | Guard::Not { path: _ }
        | Guard::Eq { path: _, value: _ }
        | Guard::NotEq { path: _, value: _ }
        | Guard::Absent { path: _ }
        | Guard::MatchesPattern {
            path: _,
            pattern: _,
            templated: _,
        }
        | Guard::NotMatchesPattern {
            path: _,
            pattern: _,
        }
        | Guard::MatchesValue {
            path: _,
            pattern: _,
        }
        | Guard::CollectionPattern {
            path: _,
            domain: _,
            quantifier: _,
            pattern: _,
        }
        | Guard::RangeKeyPrefix { path: _, prefix: _ }
        | Guard::RangeKeyEquals { path: _, key: _ }
        | Guard::RangeKeyMatches {
            path: _,
            pattern: _,
        }
        | Guard::Range { path: _ }
        | Guard::With { path: _ }
        | Guard::Default { path: _ }
        | Guard::TypeIs {
            path: _,
            schema_type: _,
        }
        | Guard::NotTypeIs {
            path: _,
            schema_type: _,
        }
        | Guard::IntGt { path: _, bound: _ }
        | Guard::IntLt { path: _, bound: _ }
        | Guard::AtMostOneMember { path: _ }
        | Guard::MinMembers { path: _, bound: _ }
        | Guard::HasKey { path: _, key: _ }
        | Guard::NotHasKey { path: _, key: _ }
        | Guard::ContainsEquals { path: _, value: _ }
        | Guard::ContainsMemberEquals {
            path: _,
            member: _,
            value: _,
        }
        | Guard::ContainsTruthyMember { path: _, member: _ }
        | Guard::Validity(_) => true,
    }
}

// The certificate guarantees both old normal forms finish within every bound.
// Distinct literals have one true path; the false-path CNF cannot beat its encoding.
fn normalize_literal_conjunction(predicate: &Predicate) -> Option<Predicate> {
    let parts = if let PredicateKind::And(parts) = predicate.kind() {
        parts
    } else {
        std::slice::from_ref(predicate)
    };
    let count = parts.len();
    if count > MAX_NORMAL_FORM_PATHS {
        return None;
    }
    let pairs = count.saturating_mul(count.saturating_add(1));
    if pairs.saturating_mul(2) > MAX_BDD_NODES || pairs / 2 > MAX_NORMAL_FORM_LITERALS {
        return None;
    }
    let mut literals = BTreeMap::new();
    let mut contradictory = false;
    for part in parts {
        let (literal, negated) = match part.kind() {
            PredicateKind::Not(inner) => (inner, true),
            _ => (part, false),
        };
        let PredicateKind::Guard(guard) = literal.kind() else {
            return None;
        };
        if !is_atomic_guard(guard) {
            return None;
        }
        if count >= 2
            && matches!(
                guard,
                Guard::HasKey { path: _, key: _ } | Guard::NotHasKey { path: _, key: _ }
            )
        {
            return None;
        }
        let atom = GuardAtom::new(guard);
        let positive = atom.is_positive() != negated;
        contradictory |= literals
            .insert(atom, positive)
            .is_some_and(|old| old != positive);
    }
    contradictory |= literals.iter().any(|(atom, &positive)| match atom {
        GuardAtom::Eq(path, value, _) if positive => literal_truth(path, value)
            .is_some_and(|truth| literals.get(&GuardAtom::Truthy(path, true)) == Some(&!truth)),
        _ => false,
    });
    if contradictory {
        return Some(Predicate::False);
    }
    let literals = literals
        .into_iter()
        .map(|(atom, positive)| {
            let literal = Predicate::from(atom.to_guard()?);
            Some(if positive { literal } else { literal.negated() })
        })
        .collect::<Option<Vec<_>>>()?;
    let normalized = predicate_from_disjunction([literals]);
    let norm_size = normalized.syntax_size();
    let orig_size = predicate.syntax_size();
    Some(
        if norm_size < orig_size || (norm_size == orig_size && normalized < *predicate) {
            normalized
        } else {
            predicate.clone()
        },
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum BooleanOp {
    And,
    Or,
}

const MAX_PACKED_BDD_FIELD: usize = (1 << 21) - 1;

#[inline]
fn pack_unique_node(variable: usize, when_false: usize, when_true: usize) -> Option<u64> {
    if (variable | when_false | when_true) > MAX_PACKED_BDD_FIELD {
        return None;
    }
    Some(((variable as u64) << 42) | ((when_false as u64) << 21) | (when_true as u64))
}

#[inline]
fn pack_apply_key_const<const IS_OR: bool>(left: usize, right: usize) -> Option<u64> {
    if (left | right) > MAX_PACKED_BDD_FIELD {
        return None;
    }
    let op_bits = u64::from(IS_OR);
    Some((op_bits << 42) | ((left as u64) << 21) | (right as u64))
}

#[inline]
fn fast_hash_u64(value: u64) -> u64 {
    (value ^ (value >> 32)).wrapping_mul(0xd6e8_feb8_6659_fd93)
}

#[inline]
fn shifted_index(hash: u64, shift: u32) -> usize {
    usize::try_from(hash >> shift).unwrap_or(0)
}

#[derive(Clone, Copy, Default)]
struct GenMapSlot {
    key: u64,
    value: u32,
    generation: u32,
}

/// Generation-stamped open-addressing map for bounded BDD tables.
///
/// Clearing bumps a generation counter in O(1) without zeroing unused table buckets.
struct GenU64Map {
    slots: Vec<GenMapSlot>,
    generation: u32,
    shift: u32,
    len: usize,
}

impl Default for GenU64Map {
    fn default() -> Self {
        Self {
            slots: Vec::new(),
            generation: 1,
            shift: 64,
            len: 0,
        }
    }
}

impl GenU64Map {
    fn clear(&mut self) {
        if self.len == 0 {
            return;
        }
        self.len = 0;
        let (next, wrapped) = self.generation.overflowing_add(1);
        if wrapped || next == 0 {
            self.slots.fill(GenMapSlot::default());
            self.generation = 1;
        } else {
            self.generation = next;
        }
    }

    fn capacity(&self) -> usize {
        self.slots.capacity()
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.len
    }

    #[inline]
    fn get_with_hash(&self, key: u64, hash: u64) -> Option<u32> {
        if self.len == 0 {
            return None;
        }
        let mask = self.slots.len() - 1;
        let generation = self.generation;
        let mut index = shifted_index(hash, self.shift);
        loop {
            let slot = self.slots.get(index)?;
            if slot.generation != generation {
                return None;
            }
            if slot.key == key {
                return Some(slot.value);
            }
            index = (index + 1) & mask;
        }
    }

    #[cold]
    #[inline(never)]
    fn grow(&mut self) {
        let new_len = if self.slots.is_empty() {
            128
        } else {
            self.slots.len() * 2
        };
        let new_shift = 64 - new_len.trailing_zeros();
        let mask = new_len - 1;
        let mut next_slots = vec![GenMapSlot::default(); new_len];
        for slot in &self.slots {
            if slot.generation != self.generation {
                continue;
            }
            let mut index = shifted_index(fast_hash_u64(slot.key), new_shift);
            while let Some(target) = next_slots.get_mut(index) {
                if target.generation == 0 {
                    *target = GenMapSlot {
                        key: slot.key,
                        value: slot.value,
                        generation: 1,
                    };
                    break;
                }
                index = (index + 1) & mask;
            }
        }
        self.slots = next_slots;
        self.generation = 1;
        self.shift = new_shift;
    }

    #[inline]
    fn insert(&mut self, key: u64, value: u32) {
        self.insert_with_hash(key, fast_hash_u64(key), value);
    }

    #[inline]
    fn insert_with_hash(&mut self, key: u64, hash: u64, value: u32) {
        if self.slots.is_empty() || (self.len + 1) * 2 >= self.slots.len() {
            self.grow();
        }
        let mask = self.slots.len() - 1;
        let generation = self.generation;
        let mut index = shifted_index(hash, self.shift);
        loop {
            let Some(slot) = self.slots.get_mut(index) else {
                return;
            };
            if slot.generation != generation {
                *slot = GenMapSlot {
                    key,
                    value,
                    generation,
                };
                self.len += 1;
                return;
            }
            if slot.key == key {
                slot.value = value;
                return;
            }
            index = (index + 1) & mask;
        }
    }

    #[inline]
    fn find_slot(&mut self, key: u64) -> Result<u32, usize> {
        if self.slots.is_empty() || (self.len + 1) * 2 >= self.slots.len() {
            self.grow();
        }
        let mask = self.slots.len() - 1;
        let generation = self.generation;
        let mut index = shifted_index(fast_hash_u64(key), self.shift);
        loop {
            let Some(slot) = self.slots.get(index) else {
                return Err(index);
            };
            if slot.generation != generation {
                return Err(index);
            }
            if slot.key == key {
                return Ok(slot.value);
            }
            index = (index + 1) & mask;
        }
    }

    #[inline]
    fn insert_at(&mut self, index: usize, key: u64, value: u32) {
        if let Some(slot) = self.slots.get_mut(index) {
            *slot = GenMapSlot {
                key,
                value,
                generation: self.generation,
            };
            self.len += 1;
        }
    }

    fn remove(&mut self, key: u64) {
        if self.len == 0 {
            return;
        }
        let mask = self.slots.len() - 1;
        let generation = self.generation;
        let shift = self.shift;
        let mut hole = shifted_index(fast_hash_u64(key), shift);
        loop {
            let Some(slot) = self.slots.get(hole) else {
                return;
            };
            if slot.generation != generation {
                return;
            }
            if slot.key == key {
                break;
            }
            hole = (hole + 1) & mask;
        }
        let mut current = (hole + 1) & mask;
        while let Some(slot) = self.slots.get(current).copied() {
            if slot.generation != generation {
                break;
            }
            let natural = shifted_index(fast_hash_u64(slot.key), shift);
            let from_natural = current.wrapping_sub(natural) & mask;
            let from_hole = current.wrapping_sub(hole) & mask;
            if from_natural >= from_hole {
                if let Some(target) = self.slots.get_mut(hole) {
                    *target = slot;
                }
                hole = current;
            }
            current = (current + 1) & mask;
        }
        if let Some(target) = self.slots.get_mut(hole) {
            target.generation = 0;
        }
        self.len = self.len.saturating_sub(1);
    }
}

#[derive(Clone, Copy, Default)]
struct GenSetSlot {
    key: usize,
    generation: u32,
}

struct GenUsizeSet {
    slots: Vec<GenSetSlot>,
    generation: u32,
    shift: u32,
    len: usize,
}

impl Default for GenUsizeSet {
    fn default() -> Self {
        Self {
            slots: Vec::new(),
            generation: 1,
            shift: 64,
            len: 0,
        }
    }
}

impl GenUsizeSet {
    fn clear(&mut self) {
        if self.len == 0 {
            return;
        }
        self.len = 0;
        let (next, wrapped) = self.generation.overflowing_add(1);
        if wrapped || next == 0 {
            self.slots.fill(GenSetSlot::default());
            self.generation = 1;
        } else {
            self.generation = next;
        }
    }

    fn capacity(&self) -> usize {
        self.slots.capacity()
    }

    #[cold]
    #[inline(never)]
    fn grow(&mut self) {
        let new_len = if self.slots.is_empty() {
            128
        } else {
            self.slots.len() * 2
        };
        let new_shift = 64 - new_len.trailing_zeros();
        let mask = new_len - 1;
        let mut next_slots = vec![GenSetSlot::default(); new_len];
        for slot in &self.slots {
            if slot.generation != self.generation {
                continue;
            }
            let mut index = shifted_index(fast_hash_u64(slot.key as u64), new_shift);
            while let Some(target) = next_slots.get_mut(index) {
                if target.generation == 0 {
                    *target = GenSetSlot {
                        key: slot.key,
                        generation: 1,
                    };
                    break;
                }
                index = (index + 1) & mask;
            }
        }
        self.slots = next_slots;
        self.generation = 1;
        self.shift = new_shift;
    }

    #[inline]
    fn insert(&mut self, key: usize) -> bool {
        if self.slots.is_empty() || (self.len + 1) * 2 >= self.slots.len() {
            self.grow();
        }
        let mask = self.slots.len() - 1;
        let generation = self.generation;
        let mut index = shifted_index(fast_hash_u64(key as u64), self.shift);
        loop {
            let Some(slot) = self.slots.get_mut(index) else {
                return false;
            };
            if slot.generation != generation {
                *slot = GenSetSlot { key, generation };
                self.len += 1;
                return true;
            }
            if slot.key == key {
                return false;
            }
            index = (index + 1) & mask;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BddNode {
    variable: u32,
    when_false: u32,
    when_true: u32,
    depth: u32,
}

#[derive(Clone, Copy)]
enum NodeBudget {
    Arena { charge_allocations: bool },
    Operation { remaining_nodes: usize },
}

enum PredicateBuilds<'a> {
    Uncached,
    Identity,
    Structural(AHashMap<&'a Predicate, usize>),
}

/// Tests that hold wherever another one does.
#[derive(Default)]
struct Implications {
    premise_above: Vec<(u32, Vec<u32>)>,
    ancestor_above: Vec<(u32, Vec<u32>)>,
}

struct PredicateBdd<'a> {
    atoms: Vec<GuardAtom<'a>>,
    other_by_ptr: Option<FastUsizeMap<usize>>,
    atom_indices: Option<AHashMap<AtomIndexKey<'a>, usize>>,
    disjoint_exclusions: Option<Vec<(u32, Vec<u32>)>>,
    has_key_implications: Option<Implications>,
    literal_truths: Option<LiteralTruths>,
    literal_prototypes: RefCell<Vec<Option<Predicate>>>,
    tables: BddTables,
    built: PredicateBuilds<'a>,
    remaining_work: usize,
    node_budget: NodeBudget,
}

#[derive(Clone, Copy, Default)]
struct GenDirectSlot {
    value: u32,
    generation: u32,
}

/// Generation-stamped direct-indexed map for dense BDD node IDs (`negation_cache`).
struct GenDirectMap {
    slots: Vec<GenDirectSlot>,
    generation: u32,
    used: bool,
}

impl Default for GenDirectMap {
    fn default() -> Self {
        Self {
            slots: Vec::new(),
            generation: 1,
            used: false,
        }
    }
}

impl GenDirectMap {
    fn clear(&mut self) {
        if !self.used {
            return;
        }
        self.used = false;
        let (next, wrapped) = self.generation.overflowing_add(1);
        if wrapped || next == 0 {
            for slot in &mut self.slots {
                slot.generation = 0;
            }
            self.generation = 1;
        } else {
            self.generation = next;
        }
    }

    fn capacity(&self) -> usize {
        self.slots.capacity()
    }

    #[inline]
    fn get(&self, key: usize) -> Option<u32> {
        let slot = self.slots.get(key)?;
        (slot.generation == self.generation).then_some(slot.value)
    }

    #[inline]
    fn insert(&mut self, key: usize, value: u32) {
        if key >= self.slots.len() {
            let new_len = (key + 1).next_power_of_two().max(64);
            self.slots.resize(new_len, GenDirectSlot::default());
        }
        if let Some(slot) = self.slots.get_mut(key) {
            *slot = GenDirectSlot {
                value,
                generation: self.generation,
            };
            self.used = true;
        }
    }
}

#[derive(Default)]
struct BddScratch {
    nodes: Vec<BddNode>,
    unique_nodes: GenU64Map,
    apply_cache: GenU64Map,
    negation_cache: GenDirectMap,
    op_memo: GenDirectMap,
    var_cache: GenDirectMap,
    collect_visited: GenUsizeSet,
    built_identity: GenU64Map,
    guard_atoms: GenU64Map,
}

#[derive(Default)]
struct BddScratchPool {
    small: BddScratch,
    medium: BddScratch,
    large: BddScratch,
}

#[derive(Clone, Copy)]
enum BddTier {
    Small,
    Medium,
    Large,
}

impl BddTier {
    fn for_size(syntax_size: usize) -> Self {
        if syntax_size <= 48 {
            Self::Small
        } else if syntax_size <= 256 {
            Self::Medium
        } else {
            Self::Large
        }
    }

    fn max_capacity(self) -> usize {
        match self {
            Self::Small => MAX_SMALL_BDD_CAPACITY,
            Self::Medium => MAX_MEDIUM_BDD_CAPACITY,
            Self::Large => MAX_RETAINED_BDD_CAPACITY,
        }
    }
}

/// Owned scratch tables returned to the thread-local pool on drop without
/// tying `PredicateBdd<'a>`'s drop-check to `'a`.
struct BddTables {
    tier: BddTier,
    scratch: BddScratch,
}

impl BddTables {
    fn take() -> Self {
        Self::take_for_size(usize::MAX)
    }

    fn take_for_size(syntax_size: usize) -> Self {
        let tier = BddTier::for_size(syntax_size);
        let scratch = BDD_SCRATCH
            .try_with(|cell| {
                cell.try_borrow_mut()
                    .map(|mut pool| match tier {
                        BddTier::Small => std::mem::take(&mut pool.small),
                        BddTier::Medium => std::mem::take(&mut pool.medium),
                        BddTier::Large => std::mem::take(&mut pool.large),
                    })
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        Self { tier, scratch }
    }
}

thread_local! {
    static BDD_SCRATCH: RefCell<BddScratchPool> = RefCell::default();
}

const MAX_SMALL_BDD_CAPACITY: usize = 4_096;
const MAX_MEDIUM_BDD_CAPACITY: usize = 16_384;
const MAX_RETAINED_BDD_CAPACITY: usize = 262_144;

impl Drop for BddTables {
    fn drop(&mut self) {
        let BddScratch {
            mut nodes,
            mut unique_nodes,
            mut apply_cache,
            mut negation_cache,
            mut op_memo,
            mut var_cache,
            mut collect_visited,
            mut built_identity,
            mut guard_atoms,
        } = std::mem::take(&mut self.scratch);
        nodes.clear();
        unique_nodes.clear();
        apply_cache.clear();
        negation_cache.clear();
        op_memo.clear();
        var_cache.clear();
        collect_visited.clear();
        built_identity.clear();
        guard_atoms.clear();
        let cap_limit = self.tier.max_capacity();
        if nodes.capacity() > cap_limit {
            nodes = Vec::new();
        }
        if unique_nodes.capacity() > cap_limit {
            unique_nodes = GenU64Map::default();
        }
        if apply_cache.capacity() > cap_limit {
            apply_cache = GenU64Map::default();
        }
        if negation_cache.capacity() > cap_limit {
            negation_cache = GenDirectMap::default();
        }
        if op_memo.capacity() > cap_limit {
            op_memo = GenDirectMap::default();
        }
        if var_cache.capacity() > cap_limit {
            var_cache = GenDirectMap::default();
        }
        if collect_visited.capacity() > cap_limit {
            collect_visited = GenUsizeSet::default();
        }
        if built_identity.capacity() > cap_limit {
            built_identity = GenU64Map::default();
        }
        if guard_atoms.capacity() > cap_limit {
            guard_atoms = GenU64Map::default();
        }
        let returned = BddScratch {
            nodes,
            unique_nodes,
            apply_cache,
            negation_cache,
            op_memo,
            var_cache,
            collect_visited,
            built_identity,
            guard_atoms,
        };
        let tier = self.tier;
        let _ = BDD_SCRATCH.try_with(|cell| {
            if let Ok(mut pool) = cell.try_borrow_mut() {
                let slot = match tier {
                    BddTier::Small => &mut pool.small,
                    BddTier::Medium => &mut pool.medium,
                    BddTier::Large => &mut pool.large,
                };
                if returned.apply_cache.capacity() >= slot.apply_cache.capacity() {
                    *slot = returned;
                }
            }
        });
    }
}

pub(crate) fn normalize(predicate: Predicate) -> Predicate {
    normalize_with_memo(predicate, &PredicateMemo::new())
}

#[cfg(test)]
fn normalize_uncached(predicate: Predicate) -> Predicate {
    normalize_with_memo(predicate, &PredicateMemo::new())
}

fn normalize_with_memo(predicate: Predicate, memo: &PredicateMemo) -> Predicate {
    let (normalized, _) = normalize_with_memo_checked(predicate, memo, true);
    normalized
}

fn normalize_with_memo_checked(
    predicate: Predicate,
    memo: &PredicateMemo,
    allow_split: bool,
) -> (Predicate, bool) {
    let predicate = simplify_structure(predicate, memo);
    if normalization_leaf(&predicate) {
        return (predicate, true);
    }
    if memo.idempotent_normal_forms.borrow().contains(&predicate) {
        return (predicate, true);
    }
    if let Some(cached) = memo.normal_forms.borrow().get(&predicate).cloned() {
        let idempotent = memo.idempotent_normal_forms.borrow().contains(&cached);
        return (cached, idempotent);
    }
    let key = predicate.clone();
    let (normalized, idempotent) =
        if let Some(normalized) = normalize_literal_conjunction(&predicate) {
            let idempotent = normalized != Predicate::False;
            (normalized, idempotent)
        } else if allow_split
            && !predicate.contains_approximation()
            && predicate.node_work(32).is_none()
            && let Some(components) = memo.split_disjoint_conjunction(&predicate)
        {
            let mut normalized_parts = Vec::with_capacity(components.len());
            let mut all_idempotent = true;
            let mut falsified = false;
            for component in components {
                let (part, part_idempotent) = normalize_with_memo_checked(component, memo, false);
                all_idempotent &= part_idempotent;
                if part == Predicate::False {
                    falsified = true;
                    break;
                }
                if part != Predicate::True {
                    normalized_parts.push(part);
                }
            }
            if falsified {
                (Predicate::False, true)
            } else {
                (Predicate::all(normalized_parts), all_idempotent)
            }
        } else {
            normalize_simplified_checked(predicate)
        };
    bounded_insert(&mut memo.normal_forms.borrow_mut(), key, normalized.clone());
    if idempotent
        && !normalization_leaf(&normalized)
        && simplify_structure(normalized.clone(), memo) == normalized
    {
        let mut idempotent_forms = memo.idempotent_normal_forms.borrow_mut();
        if idempotent_forms.len() >= MAX_PREDICATE_MEMO_ENTRIES {
            idempotent_forms.clear();
        }
        idempotent_forms.insert(normalized.clone());
    }
    (normalized, idempotent)
}

#[tracing::instrument(skip_all)]
fn normalize_simplified(predicate: Predicate) -> Predicate {
    let (normalized, _) = normalize_simplified_checked(predicate);
    normalized
}

fn normalize_simplified_checked(predicate: Predicate) -> (Predicate, bool) {
    let mut remaining = MAX_BDD_WORK;
    normalize_simplified_with_work(predicate.clone(), &mut remaining, Alternatives::Disjoint)
        .unwrap_or((predicate, false))
}

/// Whether the alternatives of a normal form exclude each other, as the paths of its decision
/// diagram do, or leave out what another alternative covers.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Alternatives {
    Disjoint,
    Irredundant,
}

impl Alternatives {
    fn shorten(self, rows: Vec<Vec<u32>>, atom_count: u32) -> Vec<Vec<u32>> {
        match self {
            Self::Disjoint => rows,
            Self::Irredundant => {
                crate::guard_algebra::irredundant_ranked_u32_disjunction(rows, atom_count)
            }
        }
    }
}

fn normalize_simplified_with_work(
    predicate: Predicate,
    remaining: &mut usize,
    alternatives: Alternatives,
) -> Option<(Predicate, bool)> {
    if predicate.contains_approximation() {
        return Some((predicate, false));
    }
    let mut bdd = PredicateBdd::for_predicate(&predicate)?;
    let has_compound_guard = bdd.atoms.iter().any(|atom| {
        matches!(
            atom,
            GuardAtom::Other(Guard::Or { paths: _ } | Guard::AnyOf { alternatives: _ })
        )
    });
    bdd.remaining_work = *remaining;
    let root = bdd.build(&predicate);
    *remaining = bdd.remaining_work;
    let original_root = root?;
    let root = bdd.restrict_disjoint_atoms(original_root, remaining);
    let restricted_root = root != original_root;
    if root == TRUE {
        drop(bdd);
        return Some((Predicate::True, !restricted_root));
    }
    if root == FALSE {
        drop(bdd);
        return Some((Predicate::False, !restricted_root));
    }
    if has_compound_guard {
        let true_paths = bdd.paths_to_with_work(root, TRUE, remaining);
        let false_paths = bdd.paths_to_with_work(root, FALSE, remaining);
        drop(bdd);
        return normalize_compound_guard_paths(predicate, true_paths, false_paths, remaining);
    }

    let true_paths = bdd.path_ids_to_with_work(root, TRUE, remaining);
    let false_paths = bdd.path_ids_to_with_work(root, FALSE, remaining);
    if *remaining == 0 {
        return None;
    }
    // Normal-form conversion normalizes its emitted literals as new input.
    for paths in [&true_paths, &false_paths].into_iter().flatten() {
        let cost = paths.iter().map(|path| path.len() + 1).sum::<usize>();
        let Some(next) = remaining.checked_sub(cost) else {
            *remaining = 0;
            return None;
        };
        *remaining = next;
    }
    let both_complete = true_paths.is_some() && false_paths.is_some();
    let atom_count = u32::try_from(bdd.atoms.len()).ok()?;
    let mut atom_order: Vec<usize> = (0..bdd.atoms.len()).collect();
    atom_order.sort_unstable_by(|&left, &right| {
        match (bdd.atoms.get(left), bdd.atoms.get(right)) {
            (Some(&left), Some(&right)) => cmp_atoms_by_guard_order(left, right),
            _ => std::cmp::Ordering::Equal,
        }
    });
    let mut atom_rank = vec![0_u32; bdd.atoms.len()];
    for (rank, &var) in atom_order.iter().enumerate() {
        if let Some(slot) = atom_rank.get_mut(var) {
            *slot = u32::try_from(rank).ok()?;
        }
    }

    let mut best: Option<Predicate> = None;
    let mut best_size = predicate.syntax_size();
    let mut dropped_any = restricted_root;
    let has_eq_atom = bdd
        .atoms
        .iter()
        .any(|atom| matches!(atom, GuardAtom::Eq(_, _, _)));

    if let Some(paths) = true_paths {
        let minimized = rank_and_minimize_true_paths(
            paths,
            &bdd.atoms,
            &atom_rank,
            atom_count,
            has_eq_atom,
            &mut dropped_any,
        )?;
        let minimized = alternatives.shorten(minimized, atom_count);
        let dnf_size = ranked_dnf_syntax_size(&minimized, atom_count);
        if dnf_size <= best_size {
            let dnf = materialize_ranked_dnf(&bdd, &minimized, &atom_order, atom_count)?;
            if dnf_size < best_size || dnf < *best.as_ref().unwrap_or(&predicate) {
                best_size = dnf_size;
                best = Some(dnf);
            }
        }
    }

    if let Some(paths) = false_paths {
        let minimized = rank_and_minimize_false_paths(paths, &atom_rank, atom_count)?;
        let cnf_size = ranked_dnf_syntax_size(&minimized, atom_count);
        if cnf_size <= best_size {
            let cnf = materialize_ranked_cnf(&bdd, &minimized, &atom_order, atom_count)?;
            if cnf_size < best_size || cnf < *best.as_ref().unwrap_or(&predicate) {
                best = Some(cnf);
            }
        }
    }
    drop(bdd);
    let best = best.unwrap_or(predicate);
    // When both normal forms completed without dropping any domain-contradictory path,
    // every candidate has the same reduced BDD, so re-normalizing the chosen minimum is a no-op.
    let idempotent = both_complete && !dropped_any;
    Some((best, idempotent))
}

fn normalize_compound_guard_paths(
    predicate: Predicate,
    true_paths: Option<Vec<Vec<Predicate>>>,
    false_paths: Option<Vec<Vec<Predicate>>>,
    remaining: &mut usize,
) -> Option<(Predicate, bool)> {
    if *remaining == 0 {
        return None;
    }
    for paths in [&true_paths, &false_paths].into_iter().flatten() {
        let cost = paths.iter().map(|path| path.len() + 1).sum::<usize>();
        let Some(next) = remaining.checked_sub(cost) else {
            *remaining = 0;
            return None;
        };
        *remaining = next;
    }
    let mut candidates = vec![predicate];
    if let Some(paths) = true_paths {
        candidates.push(predicate_from_disjunction(paths));
    }
    if let Some(paths) = false_paths {
        candidates.push(predicate_from_false_paths(paths));
    }
    let normalized = candidates
        .into_iter()
        .min_by(|left, right| {
            left.syntax_size()
                .cmp(&right.syntax_size())
                .then_with(|| left.cmp(right))
        })
        .unwrap_or(Predicate::False);
    Some((normalized, false))
}

fn simplify_structure(predicate: Predicate, memo: &PredicateMemo) -> Predicate {
    if structural_leaf(&predicate) {
        return predicate;
    }
    if let Some(cached) = memo.simplified.borrow().get(&predicate) {
        return cached.clone();
    }
    let key_id = predicate.node_id();
    let key = predicate.clone();
    let simplified = simplify_structure_uncached(predicate, memo);
    let mut cache = memo.simplified.borrow_mut();
    if cache.len() >= MAX_PREDICATE_MEMO_ENTRIES {
        cache.clear();
    }
    cache.insert(key, simplified.clone());
    if simplified.node_id() != key_id && !structural_leaf(&simplified) {
        // Removing approximate factors leaves the exact entailment antecedent unchanged.
        cache
            .entry(simplified.clone())
            .or_insert_with(|| simplified.clone());
    }
    simplified
}

#[tracing::instrument(skip_all)]
fn simplify_structure_uncached(predicate: Predicate, memo: &PredicateMemo) -> Predicate {
    let simplified = match predicate.kind() {
        PredicateKind::Not(inner) => {
            let inner_id = inner.node_id();
            let inner = simplify_structure(inner.clone(), memo);
            match inner.kind() {
                PredicateKind::True => Predicate::False,
                PredicateKind::False => Predicate::True,
                PredicateKind::Not(nested) => nested.clone(),
                _ if inner.node_id() == inner_id => return predicate,
                _ => Predicate::Not(Box::new(inner)),
            }
        }
        PredicateKind::And(predicates) => {
            return simplify_and_structure(&predicate, predicates, memo).unwrap_or(predicate);
        }
        PredicateKind::Or(predicates) => {
            return simplify_or_structure(&predicate, predicates, memo).unwrap_or(predicate);
        }
        _ => return predicate,
    };
    if simplified == predicate {
        predicate
    } else {
        simplified
    }
}

fn simplify_or_structure(
    predicate: &Predicate,
    predicates: &[Predicate],
    memo: &PredicateMemo,
) -> Option<Predicate> {
    let mut alternatives: Option<Vec<Predicate>> =
        (!predicate.has_sorted_children()).then(|| Vec::with_capacity(predicates.len()));
    for (idx, item) in predicates.iter().enumerate() {
        let item_id = item.node_id();
        let simplified = simplify_structure(item.clone(), memo);
        if let Some(list) = &mut alternatives {
            match simplified.kind() {
                PredicateKind::True => return Some(Predicate::True),
                PredicateKind::False => {}
                PredicateKind::Or(inner) => list.extend(inner.iter().cloned()),
                _ => list.push(simplified),
            }
        } else if simplified.node_id() != item_id
            || matches!(
                simplified.kind(),
                PredicateKind::True | PredicateKind::False | PredicateKind::Or(_)
            )
        {
            if matches!(simplified.kind(), PredicateKind::True) {
                return Some(Predicate::True);
            }
            let mut list = Vec::with_capacity(predicates.len());
            if let Some(prefix) = predicates.get(..idx) {
                list.extend(prefix.iter().cloned());
            }
            match simplified.kind() {
                PredicateKind::False => {}
                PredicateKind::Or(inner) => list.extend(inner.iter().cloned()),
                _ => list.push(simplified),
            }
            alternatives = Some(list);
        }
    }
    let mut alternatives = alternatives?;
    if !alternatives.windows(2).all(|pair| match pair {
        [left, right] => left < right,
        _ => true,
    }) {
        alternatives.sort_unstable();
        alternatives.dedup();
    }
    if alternatives.len() >= 2
        && alternatives.len() == predicates.len()
        && alternatives
            .iter()
            .zip(predicates)
            .all(|(left, right)| left.node_id() == right.node_id())
    {
        return None;
    }
    let simplified = match alternatives.len() {
        0 => Predicate::False,
        1 => alternatives.pop().unwrap_or(Predicate::False),
        _ => Predicate::or_sorted(alternatives),
    };
    (simplified != *predicate).then_some(simplified)
}

#[inline]
fn is_approx_with_subset(predicate: &Predicate) -> bool {
    matches!(
        predicate.kind(),
        PredicateKind::Approximate {
            sound_subset: Some(_),
            ..
        }
    )
}

#[inline]
fn push_and_factor(
    simplified: Predicate,
    list: &mut Vec<Predicate>,
    has_approx_subset: &mut bool,
) -> bool {
    match simplified.kind() {
        PredicateKind::False => return false,
        PredicateKind::True => {}
        PredicateKind::And(inner) => {
            for nested in inner {
                *has_approx_subset |= is_approx_with_subset(nested);
                list.push(nested.clone());
            }
        }
        _ => {
            *has_approx_subset |= is_approx_with_subset(&simplified);
            list.push(simplified);
        }
    }
    true
}

fn simplify_and_structure(
    predicate: &Predicate,
    predicates: &[Predicate],
    memo: &PredicateMemo,
) -> Option<Predicate> {
    let mut factors: Option<Vec<Predicate>> =
        (!predicate.has_sorted_children()).then(|| Vec::with_capacity(predicates.len()));
    let mut has_approx_subset = false;
    let mut has_or = false;
    for (idx, item) in predicates.iter().enumerate() {
        let item_id = item.node_id();
        let simplified = simplify_structure(item.clone(), memo);
        has_or |= matches!(simplified.kind(), PredicateKind::Or(_));
        if let Some(list) = &mut factors {
            if !push_and_factor(simplified, list, &mut has_approx_subset) {
                return Some(Predicate::False);
            }
        } else if simplified.node_id() != item_id
            || is_approx_with_subset(&simplified)
            || matches!(
                simplified.kind(),
                PredicateKind::False | PredicateKind::True | PredicateKind::And(_)
            )
        {
            if matches!(simplified.kind(), PredicateKind::False) {
                return Some(Predicate::False);
            }
            let mut list = Vec::with_capacity(predicates.len());
            if let Some(prefix) = predicates.get(..idx) {
                list.extend(prefix.iter().cloned());
            }
            if !push_and_factor(simplified, &mut list, &mut has_approx_subset) {
                return Some(Predicate::False);
            }
            factors = Some(list);
        }
    }
    if factors.is_none() && has_or && has_absorbed_or_factor(predicates) {
        factors = Some(predicates.to_vec());
    }
    let mut factors = factors?;
    if !factors.windows(2).all(|pair| match pair {
        [left, right] => left < right,
        _ => true,
    }) {
        factors.sort_unstable();
        factors.dedup();
    }
    if has_or {
        let non_or: Vec<Predicate> = factors
            .iter()
            .filter(|factor| !matches!(factor.kind(), PredicateKind::Or(_)))
            .cloned()
            .collect();
        if !non_or.is_empty() {
            factors.retain(|factor| {
                !matches!(
                    factor.kind(),
                    PredicateKind::Or(alts) if or_is_absorbed_by(alts, &non_or)
                )
            });
        }
    }
    if has_approx_subset {
        let exact = Predicate::all_sorted(
            factors
                .iter()
                .filter(|factor| !factor.contains_approximation())
                .cloned()
                .collect(),
        );
        factors.retain(|factor| {
            let PredicateKind::Approximate {
                sound_subset: Some(sound_subset),
                ..
            } = factor.kind()
            else {
                return true;
            };
            // The subset implies the opaque runtime condition. When the
            // other exact conjuncts already imply that subset, the
            // runtime condition is known true and contributes nothing.
            !memo.exactly_implies(&exact, sound_subset)
        });
    }
    if factors.len() >= 2
        && factors.len() == predicates.len()
        && factors
            .iter()
            .zip(predicates)
            .all(|(left, right)| left.node_id() == right.node_id())
    {
        return None;
    }
    let simplified = match factors.len() {
        0 => Predicate::True,
        1 => factors.pop().unwrap_or(Predicate::True),
        _ => Predicate::and_sorted(factors),
    };
    (simplified != *predicate).then_some(simplified)
}

fn has_absorbed_or_factor(factors: &[Predicate]) -> bool {
    factors.iter().any(|factor| {
        matches!(
            factor.kind(),
            PredicateKind::Or(alts) if or_is_absorbed_by(alts, factors)
        )
    })
}

fn or_is_absorbed_by(alts: &[Predicate], factors: &[Predicate]) -> bool {
    alts.iter().any(|alt| {
        factors.iter().any(|factor| {
            !matches!(factor.kind(), PredicateKind::Or(_))
                && factor_implies_or_alternative(factor, alt)
        })
    })
}

fn factor_implies_or_alternative(factor: &Predicate, alt: &Predicate) -> bool {
    if factor == alt {
        return true;
    }
    // `¬A` implies `¬(A ∧ B)` and `A` implies `¬(¬A ∧ B)`.
    if let PredicateKind::Not(inner) = alt.kind()
        && let PredicateKind::And(items) = inner.kind()
    {
        return items.iter().any(|item| {
            matches!(factor.kind(), PredicateKind::Not(neg) if neg == item)
                || matches!(item.kind(), PredicateKind::Not(neg) if neg == factor)
        });
    }
    false
}

pub(crate) fn exact_implies(antecedent: &Predicate, consequent: &Predicate) -> bool {
    thread_local! {
        static IMPLICATIONS: RefCell<AHashMap<(Predicate, Predicate), ImplicationEntry>> =
            RefCell::default();
    }
    let key = (antecedent.clone(), consequent.clone());
    if let Some(implies) = IMPLICATIONS.with_borrow(|implications| {
        let ((previous_antecedent, previous_consequent), entry) =
            implications.get_key_value(&key)?;
        (entry.sharing_independent
            || same_build_sharing([
                (previous_antecedent, antecedent),
                (previous_consequent, consequent),
            ]))
        .then_some(entry.implies)
    }) {
        return implies;
    }
    let entry = exact_implies_entry(antecedent, consequent);
    IMPLICATIONS.with_borrow_mut(|implications| {
        if implications.len() >= 1 << 14 {
            implications.clear();
        }
        implications.entry(key).or_insert(entry);
    });
    entry.implies
}

#[cfg(test)]
fn exact_implies_uncached(antecedent: &Predicate, consequent: &Predicate) -> bool {
    exact_implies_entry(antecedent, consequent).implies
}

fn exact_implies_entry(antecedent: &Predicate, consequent: &Predicate) -> ImplicationEntry {
    if antecedent.contains_approximation() || consequent.contains_approximation() {
        return ImplicationEntry {
            implies: false,
            sharing_independent: true,
        };
    }
    if has_propositional_counterexample(antecedent, consequent) {
        return ImplicationEntry {
            implies: false,
            sharing_independent: true,
        };
    }
    let counterexample = Predicate::And(vec![
        antecedent.clone(),
        Predicate::Not(Box::new(consequent.clone())),
    ]);
    let syntax_size = counterexample.syntax_size();
    let Some(mut bdd) = PredicateBdd::for_predicate(&counterexample) else {
        return ImplicationEntry {
            implies: false,
            sharing_independent: false,
        };
    };
    let built = bdd.build(&counterexample).map(|root| {
        let mut remaining = bdd.remaining_work;
        let root = bdd.restrict_disjoint_atoms(root, &mut remaining);
        bdd.remaining_work = remaining;
        root
    });
    // Unshared trees repeat at most one build call and one direct apply/negate cache hit
    // per syntax node while sharing canonical BDD work, so 3 * syntax_size spare work
    // guarantees every structurally equal sharing finishes identically.
    let sharing_independent = built.is_some()
        && syntax_size <= MAX_BDD_WORK
        && bdd.remaining_work >= syntax_size.saturating_mul(3);
    ImplicationEntry {
        implies: built == Some(FALSE),
        sharing_independent,
    }
}

#[cfg(test)]
fn memo_sizes(memo: &PredicateMemo) -> (usize, usize) {
    (
        memo.normalized.borrow().len(),
        memo.implications.borrow().len(),
    )
}

impl<'a> PredicateBdd<'a> {
    #[tracing::instrument(skip_all, level = "debug")]
    fn for_predicate(predicate: &'a Predicate) -> Option<Self> {
        predicate.node_work(MAX_BDD_WORK)?;
        let syntax_size = predicate.syntax_size();
        let mut tables = BddTables::take_for_size(syntax_size);
        let mut atoms = Vec::with_capacity(syntax_size.min(64));
        let memoize_walks = syntax_size > crate::predicate::DIRECT_WALK_NODES;
        if memoize_walks {
            collect_atoms::<true>(predicate, &mut atoms, &mut tables.scratch.collect_visited)?;
        } else {
            collect_atoms::<false>(predicate, &mut atoms, &mut tables.scratch.collect_visited)?;
        }
        if atoms.len() > 16 {
            let mut seen_fast = AHashSet::with_capacity(atoms.len());
            let mut seen_other_ptrs = FastUsizeSet::default();
            atoms.retain(|&atom| match atom {
                GuardAtom::Other(guard) => seen_other_ptrs.insert(std::ptr::from_ref(guard).addr()),
                _ => seen_fast.insert(atom.index_key()),
            });
        }
        atoms.sort_unstable();
        atoms.dedup();
        Some(Self::from_sorted_atoms(
            atoms,
            tables,
            if memoize_walks {
                PredicateBuilds::Identity
            } else {
                PredicateBuilds::Uncached
            },
            NodeBudget::Arena {
                charge_allocations: false,
            },
            MAX_BDD_WORK,
        ))
    }

    fn from_sorted_atoms(
        atoms: Vec<GuardAtom<'a>>,
        tables: BddTables,
        built: PredicateBuilds<'a>,
        node_budget: NodeBudget,
        remaining_work: usize,
    ) -> Self {
        Self {
            atoms,
            other_by_ptr: None,
            atom_indices: None,
            disjoint_exclusions: None,
            has_key_implications: None,
            literal_truths: None,
            literal_prototypes: RefCell::default(),
            tables,
            built,
            remaining_work,
            node_budget,
        }
    }

    fn atom_index(&mut self, atom: GuardAtom<'_>) -> Option<usize> {
        if let GuardAtom::Other(guard) = atom {
            if self.atoms.len() > 8 {
                let map = self.other_by_ptr.get_or_insert_with(|| {
                    let mut map = FastUsizeMap::default();
                    for (index, existing) in self.atoms.iter().copied().enumerate() {
                        if let GuardAtom::Other(existing_guard) = existing {
                            map.insert(std::ptr::from_ref(existing_guard).addr(), index);
                        }
                    }
                    map
                });
                if let Some(&index) = map.get(&std::ptr::from_ref(guard).addr()) {
                    return Some(index);
                }
            }
            return self.atoms.binary_search(&atom).ok();
        }
        if self.atoms.len() <= 32 {
            return self.atoms.binary_search(&atom).ok();
        }
        if self.atom_indices.is_none() {
            let mut map = AHashMap::with_capacity(self.atoms.len());
            for (index, existing) in self.atoms.iter().copied().enumerate() {
                if !matches!(existing, GuardAtom::Other(_)) {
                    map.insert(existing.index_key(), index);
                }
            }
            self.atom_indices = Some(map);
        }
        self.atom_indices.as_ref()?.get(&atom.index_key()).copied()
    }

    fn build(&mut self, predicate: &'a Predicate) -> Option<usize> {
        let mut identity_key_hash = None;
        let cached = match &self.built {
            PredicateBuilds::Uncached => None,
            PredicateBuilds::Identity => {
                let key = predicate.node_id() as u64;
                let hash = fast_hash_u64(key);
                identity_key_hash = Some((key, hash));
                self.tables
                    .scratch
                    .built_identity
                    .get_with_hash(key, hash)
                    .map(|id| id as usize)
            }
            PredicateBuilds::Structural(built) => built.get(predicate).copied(),
        };
        if let Some(result) = cached {
            return Some(result);
        }
        self.remaining_work = self.remaining_work.checked_sub(1)?;
        let result = self.build_uncached(predicate)?;
        match &mut self.built {
            PredicateBuilds::Uncached => {}
            PredicateBuilds::Identity => {
                if let Some((key, hash)) = identity_key_hash {
                    self.tables.scratch.built_identity.insert_with_hash(
                        key,
                        hash,
                        u32::try_from(result).ok()?,
                    );
                }
            }
            PredicateBuilds::Structural(built) => {
                built.insert(predicate, result);
            }
        }
        Some(result)
    }

    fn build_uncached(&mut self, predicate: &'a Predicate) -> Option<usize> {
        match predicate.kind() {
            PredicateKind::True => Some(TRUE),
            PredicateKind::False => Some(FALSE),
            PredicateKind::Guard(guard) => {
                let ptr = std::ptr::from_ref(guard).addr() as u64;
                let hash = fast_hash_u64(ptr);
                let (variable, is_positive) = if let Some(packed) =
                    self.tables.scratch.guard_atoms.get_with_hash(ptr, hash)
                {
                    ((packed >> 1) as usize, (packed & 1) != 0)
                } else {
                    let atom = GuardAtom::new(guard);
                    let variable = self.atom_index(atom)?;
                    let is_positive = atom.is_positive();
                    if let Ok(packed) = u32::try_from((variable << 1) | usize::from(is_positive)) {
                        self.tables
                            .scratch
                            .guard_atoms
                            .insert_with_hash(ptr, hash, packed);
                    }
                    (variable, is_positive)
                };
                let node = self.make_node(variable, FALSE, TRUE)?;
                if is_positive {
                    Some(node)
                } else {
                    self.negated(node)
                }
            }
            PredicateKind::Not(inner) => {
                let inner = self.build(inner)?;
                self.negated(inner)
            }
            PredicateKind::And(predicates) => {
                let mut result = TRUE;
                for predicate in predicates {
                    let next = self.build(predicate)?;
                    result = self.apply(BooleanOp::And, result, next)?;
                }
                Some(result)
            }
            PredicateKind::Or(predicates) => {
                let mut result = FALSE;
                for predicate in predicates {
                    let next = self.build(predicate)?;
                    result = self.apply(BooleanOp::Or, result, next)?;
                }
                Some(result)
            }
            PredicateKind::Approximate { .. } => None,
        }
    }

    #[inline]
    fn apply_child<const IS_OR: bool>(&mut self, left: usize, right: usize) -> Option<usize> {
        let terminal = if IS_OR {
            if left == TRUE || right == TRUE {
                Some(TRUE)
            } else if left == FALSE {
                Some(right)
            } else if right == FALSE || left == right {
                Some(left)
            } else {
                None
            }
        } else if left == FALSE || right == FALSE {
            Some(FALSE)
        } else if left == TRUE {
            Some(right)
        } else if right == TRUE || left == right {
            Some(left)
        } else {
            None
        };
        self.remaining_work = self.remaining_work.checked_sub(1)?;
        if let Some(terminal) = terminal {
            return Some(terminal);
        }
        let (left, right) = if left > right {
            (right, left)
        } else {
            (left, right)
        };
        self.apply_nonterminal_charged::<IS_OR>(left, right)
    }

    fn apply(&mut self, op: BooleanOp, mut left: usize, mut right: usize) -> Option<usize> {
        self.remaining_work = self.remaining_work.checked_sub(1)?;
        if left > right {
            std::mem::swap(&mut left, &mut right);
        }
        match op {
            BooleanOp::And => {
                if left == FALSE {
                    return Some(FALSE);
                }
                if left == TRUE {
                    return Some(right);
                }
                if left == right {
                    return Some(left);
                }
                self.apply_nonterminal_charged::<false>(left, right)
            }
            BooleanOp::Or => {
                if left == FALSE {
                    return Some(right);
                }
                if left == TRUE {
                    return Some(TRUE);
                }
                if left == right {
                    return Some(left);
                }
                self.apply_nonterminal_charged::<true>(left, right)
            }
        }
    }

    fn apply_nonterminal_charged<const IS_OR: bool>(
        &mut self,
        left: usize,
        right: usize,
    ) -> Option<usize> {
        let key = pack_apply_key_const::<IS_OR>(left, right)?;
        let hash = fast_hash_u64(key);
        if let Some(result) = self.tables.scratch.apply_cache.get_with_hash(key, hash) {
            return Some(result as usize);
        }
        let left_node = self.node(left)?;
        let right_node = self.node(right)?;
        let (variable, left_false, right_false, left_true, right_true) =
            match left_node.variable.cmp(&right_node.variable) {
                std::cmp::Ordering::Less => (
                    left_node.variable,
                    left_node.when_false as usize,
                    right,
                    left_node.when_true as usize,
                    right,
                ),
                std::cmp::Ordering::Greater => (
                    right_node.variable,
                    left,
                    right_node.when_false as usize,
                    left,
                    right_node.when_true as usize,
                ),
                std::cmp::Ordering::Equal => (
                    left_node.variable,
                    left_node.when_false as usize,
                    right_node.when_false as usize,
                    left_node.when_true as usize,
                    right_node.when_true as usize,
                ),
            };
        let when_false = self.apply_child::<IS_OR>(left_false, right_false)?;
        let when_true = self.apply_child::<IS_OR>(left_true, right_true)?;
        let result = self.make_node(variable as usize, when_false, when_true)?;
        self.tables
            .scratch
            .apply_cache
            .insert_with_hash(key, hash, u32::try_from(result).ok()?);
        Some(result)
    }

    fn negated(&mut self, node: usize) -> Option<usize> {
        self.remaining_work = self.remaining_work.checked_sub(1)?;
        match node {
            FALSE => return Some(TRUE),
            TRUE => return Some(FALSE),
            _ => {}
        }
        let node_key = u32::try_from(node).ok()?;
        if let Some(cached) = self.tables.scratch.negation_cache.get(node) {
            return Some(cached as usize);
        }
        let current = self.node(node)?;
        let when_false = self.negated(current.when_false as usize)?;
        let when_true = self.negated(current.when_true as usize)?;
        let negated = self.make_node(current.variable as usize, when_false, when_true)?;
        let negated_key = u32::try_from(negated).ok()?;
        self.tables.scratch.negation_cache.insert(node, negated_key);
        self.tables.scratch.negation_cache.insert(negated, node_key);
        Some(negated)
    }

    fn make_node(&mut self, variable: usize, when_false: usize, when_true: usize) -> Option<usize> {
        if when_false == when_true {
            return Some(when_false);
        }
        let depth = match &mut self.node_budget {
            NodeBudget::Arena { .. } => 0,
            NodeBudget::Operation { remaining_nodes } => {
                *remaining_nodes = remaining_nodes.checked_sub(1)?;
                self.remaining_work = self.remaining_work.checked_sub(1)?;
                let no_depth = self.node(when_false).map_or(0, |node| node.depth as usize);
                let yes_depth = self.node(when_true).map_or(0, |node| node.depth as usize);
                let depth = no_depth.max(yes_depth) + 1;
                if depth > MAX_BDD_NODES {
                    return None;
                }
                depth
            }
        };
        let key = pack_unique_node(variable, when_false, when_true)?;
        let slot_index = match self.tables.scratch.unique_nodes.find_slot(key) {
            Ok(existing) => return Some(existing as usize),
            Err(slot_index) => slot_index,
        };
        if let NodeBudget::Arena { charge_allocations } = self.node_budget {
            if self.tables.scratch.nodes.len() >= MAX_BDD_NODES {
                return None;
            }
            if charge_allocations {
                self.remaining_work = self.remaining_work.checked_sub(1)?;
            }
        }
        let node = BddNode {
            variable: u32::try_from(variable).ok()?,
            when_false: u32::try_from(when_false).ok()?,
            when_true: u32::try_from(when_true).ok()?,
            depth: u32::try_from(depth).ok()?,
        };
        let id = self.tables.scratch.nodes.len() + 2;
        self.tables.scratch.nodes.push(node);
        self.tables
            .scratch
            .unique_nodes
            .insert_at(slot_index, key, u32::try_from(id).ok()?);
        Some(id)
    }

    #[inline]
    fn node(&self, id: usize) -> Option<BddNode> {
        self.tables.scratch.nodes.get(id.checked_sub(2)?).copied()
    }

    fn paths_to(&self, root: usize, target: usize) -> Option<Vec<Vec<Predicate>>> {
        self.paths_to_with_work(root, target, &mut { MAX_BDD_WORK })
    }

    #[tracing::instrument(skip_all, level = "debug", fields(root, target, nodes = self.tables.scratch.nodes.len(), complete = tracing::field::Empty, paths = tracing::field::Empty, literals = tracing::field::Empty))]
    fn paths_to_with_work(
        &self,
        root: usize,
        target: usize,
        remaining: &mut usize,
    ) -> Option<Vec<Vec<Predicate>>> {
        let mut paths = Vec::new();
        let mut current = Vec::new();
        let mut literal_count = 0;
        let complete = self
            .collect_paths(
                root,
                target,
                &mut current,
                &mut paths,
                &mut literal_count,
                remaining,
            )
            .is_some();
        let span = tracing::Span::current();
        span.record("complete", complete);
        span.record("paths", paths.len());
        span.record("literals", literal_count);
        complete.then_some(paths)
    }

    fn first_true_path(&self, mut node: usize) -> Option<Vec<Predicate>> {
        let mut path = Vec::new();
        let mut remaining = MAX_BDD_WORK;
        while node != TRUE {
            let current = self.node(node)?;
            let atom = self
                .atoms
                .get(current.variable as usize)?
                .predicate_with_work(&mut remaining)?;
            if current.when_false as usize == FALSE {
                path.push(atom);
                node = current.when_true as usize;
            } else {
                path.push(atom.negated());
                node = current.when_false as usize;
            }
        }
        Some(path)
    }

    fn fresh_atom_literal(&self, variable: usize) -> Option<Predicate> {
        if let Some(Some(prototype)) = self.literal_prototypes.borrow().get(variable)
            && let Some(literal) = prototype.fresh_guard_copy()
        {
            return Some(literal);
        }
        let atom = self.atoms.get(variable).copied()?;
        let literal = Predicate::from(atom.to_guard()?);
        if matches!(literal.kind(), PredicateKind::Guard(_)) {
            let mut prototypes = self.literal_prototypes.borrow_mut();
            if prototypes.len() <= variable {
                prototypes.resize(self.atoms.len(), None);
            }
            if let Some(slot) = prototypes.get_mut(variable) {
                *slot = Some(literal.clone());
            }
        }
        Some(literal)
    }

    fn path_literal(&self, variable: usize, remaining: &mut usize) -> Option<Predicate> {
        let atom = self.atoms.get(variable).copied()?;
        atom.charge_predicate(remaining)?;
        self.fresh_atom_literal(variable)
    }

    fn restrict_disjoint_atoms_in_place(&mut self, root: usize) -> usize {
        let mut remaining = self.remaining_work;
        let restricted = self.restrict_disjoint_atoms(root, &mut remaining);
        self.remaining_work = remaining;
        restricted
    }

    /// Simplifies `root` modulo what its atoms say about each other: equalities, types and patterns
    /// at one path exclude each other, a present key needs its parents, and equality with a literal
    /// decides truth. Never introduces variables not already tested in `root`, and falls back to
    /// the last valid root on budget exhaustion.
    fn restrict_disjoint_atoms(&mut self, root: usize, remaining: &mut usize) -> usize {
        if root == FALSE || root == TRUE {
            return root;
        }
        let exclusions = self
            .disjoint_exclusions
            .take()
            .unwrap_or_else(|| disjoint_atom_exclusions(&self.atoms).unwrap_or_default());
        let root = self.restrict_exclusions(root, &exclusions, remaining);
        self.disjoint_exclusions = Some(exclusions);

        let implications = self
            .has_key_implications
            .take()
            .unwrap_or_else(|| has_key_implications(&self.atoms));
        let root = self.restrict_implications(root, &implications, remaining);
        self.has_key_implications = Some(implications);

        // The truth of literals has an allowance of its own and gives back the nodes that its
        // result does not need: what the caller still wants to do does not depend on it.
        let truths = self
            .literal_truths
            .take()
            .unwrap_or_else(|| literal_truths(&self.atoms));
        let (work, nodes) = (self.remaining_work, self.node_budget);
        let committed = self.tables.scratch.nodes.len();
        let mut allowance = MAX_BDD_WORK;
        let restricted = self.restrict_exclusions(root, &truths.excluded, &mut allowance);
        let restricted = self.restrict_implications(restricted, &truths.implied, &mut allowance);
        (self.remaining_work, self.node_budget) = (work, nodes);
        self.literal_truths = Some(truths);
        self.compact_operation(committed, Some(restricted))
            .unwrap_or(root)
    }

    /// Simplifies `root` modulo pairs of atoms that never hold together (Coudert-Madre `restrict`
    /// with `!(first && second)`).
    fn restrict_exclusions(
        &mut self,
        mut root: usize,
        exclusions: &[(u32, Vec<u32>)],
        remaining: &mut usize,
    ) -> usize {
        let mut before_cache = AHashMap::new();
        let mut after_cache = AHashMap::new();
        for (first, forbidden) in exclusions {
            if root == FALSE || root == TRUE {
                break;
            }
            let Some(root_node) = self.node(root) else {
                break;
            };
            if root_node.variable > *first {
                continue;
            }
            let Some(&max_forbidden) = forbidden.last() else {
                continue;
            };
            before_cache.clear();
            after_cache.clear();
            self.remaining_work = *remaining;
            let next = self.restrict_disjoint_var(
                root,
                *first,
                forbidden,
                max_forbidden,
                &mut before_cache,
                &mut after_cache,
            );
            *remaining = self.remaining_work;
            let Some(next) = next else {
                break;
            };
            root = next;
        }
        root
    }

    /// Simplifies `root` modulo atoms that hold wherever another one does.
    fn restrict_implications(
        &mut self,
        mut root: usize,
        implications: &Implications,
        remaining: &mut usize,
    ) -> usize {
        let mut before_cache = AHashMap::new();
        let mut after_cache = AHashMap::new();
        for (premise, ancestors) in &implications.premise_above {
            if root == FALSE || root == TRUE {
                break;
            }
            let Some(root_node) = self.node(root) else {
                break;
            };
            if root_node.variable > *premise {
                continue;
            }
            let Some(&max_ancestor) = ancestors.last() else {
                continue;
            };
            before_cache.clear();
            after_cache.clear();
            self.remaining_work = *remaining;
            let next = self.restrict_ancestor_below_premise(
                root,
                *premise,
                ancestors,
                max_ancestor,
                &mut before_cache,
                &mut after_cache,
            );
            *remaining = self.remaining_work;
            let Some(next) = next else {
                return root;
            };
            root = next;
        }
        for (ancestor, premises) in &implications.ancestor_above {
            if root == FALSE || root == TRUE {
                break;
            }
            let Some(root_node) = self.node(root) else {
                break;
            };
            if root_node.variable > *ancestor {
                continue;
            }
            let Some(&max_premise) = premises.last() else {
                continue;
            };
            before_cache.clear();
            after_cache.clear();
            self.remaining_work = *remaining;
            let next = self.restrict_premises_below_ancestor(
                root,
                *ancestor,
                premises,
                max_premise,
                &mut before_cache,
                &mut after_cache,
            );
            *remaining = self.remaining_work;
            let Some(next) = next else {
                break;
            };
            root = next;
        }
        root
    }

    fn force_vars_true(
        &mut self,
        node: usize,
        forced: &[u32],
        max_forced: u32,
        cache: &mut AHashMap<usize, usize>,
    ) -> Option<usize> {
        if node == FALSE || node == TRUE {
            return Some(node);
        }
        let current = self.node(node)?;
        if current.variable > max_forced {
            return Some(node);
        }
        if let Some(&cached) = cache.get(&node) {
            return Some(cached);
        }
        self.remaining_work = self.remaining_work.checked_sub(1)?;
        let result = if forced.binary_search(&current.variable).is_ok() {
            self.force_vars_true(current.when_true as usize, forced, max_forced, cache)?
        } else {
            let when_false =
                self.force_vars_true(current.when_false as usize, forced, max_forced, cache)?;
            let when_true =
                self.force_vars_true(current.when_true as usize, forced, max_forced, cache)?;
            self.make_node(current.variable as usize, when_false, when_true)?
        };
        cache.insert(node, result);
        Some(result)
    }

    fn restrict_ancestor_below_premise(
        &mut self,
        node: usize,
        premise: u32,
        ancestors: &[u32],
        max_ancestor: u32,
        before_cache: &mut AHashMap<usize, usize>,
        after_cache: &mut AHashMap<usize, usize>,
    ) -> Option<usize> {
        if node == FALSE || node == TRUE {
            return Some(node);
        }
        let current = self.node(node)?;
        if current.variable > premise {
            return Some(node);
        }
        if let Some(&cached) = before_cache.get(&node) {
            return Some(cached);
        }
        self.remaining_work = self.remaining_work.checked_sub(1)?;
        let (when_false, when_true) = if current.variable == premise {
            let when_false = current.when_false as usize;
            let when_true = self.force_vars_true(
                current.when_true as usize,
                ancestors,
                max_ancestor,
                after_cache,
            )?;
            (when_false, when_true)
        } else {
            let when_false = self.restrict_ancestor_below_premise(
                current.when_false as usize,
                premise,
                ancestors,
                max_ancestor,
                before_cache,
                after_cache,
            )?;
            let when_true = self.restrict_ancestor_below_premise(
                current.when_true as usize,
                premise,
                ancestors,
                max_ancestor,
                before_cache,
                after_cache,
            )?;
            (when_false, when_true)
        };
        let result = self.make_node(current.variable as usize, when_false, when_true)?;
        before_cache.insert(node, result);
        Some(result)
    }

    fn restrict_premises_below_ancestor(
        &mut self,
        node: usize,
        ancestor: u32,
        premises: &[u32],
        max_premise: u32,
        before_cache: &mut AHashMap<usize, usize>,
        after_cache: &mut AHashMap<usize, usize>,
    ) -> Option<usize> {
        if node == FALSE || node == TRUE {
            return Some(node);
        }
        let current = self.node(node)?;
        if current.variable > ancestor {
            return Some(node);
        }
        if let Some(&cached) = before_cache.get(&node) {
            return Some(cached);
        }
        self.remaining_work = self.remaining_work.checked_sub(1)?;
        let result = if current.variable == ancestor {
            let when_false = self.force_vars_false(
                current.when_false as usize,
                premises,
                max_premise,
                after_cache,
            )?;
            let when_true = current.when_true as usize;
            let when_true_under_false =
                self.force_vars_false(when_true, premises, max_premise, after_cache)?;
            if when_true_under_false == when_false {
                when_true
            } else {
                self.make_node(current.variable as usize, when_false, when_true)?
            }
        } else {
            let when_false = self.restrict_premises_below_ancestor(
                current.when_false as usize,
                ancestor,
                premises,
                max_premise,
                before_cache,
                after_cache,
            )?;
            let when_true = self.restrict_premises_below_ancestor(
                current.when_true as usize,
                ancestor,
                premises,
                max_premise,
                before_cache,
                after_cache,
            )?;
            self.make_node(current.variable as usize, when_false, when_true)?
        };
        before_cache.insert(node, result);
        Some(result)
    }

    fn force_vars_false(
        &mut self,
        node: usize,
        forbidden: &[u32],
        max_forbidden: u32,
        cache: &mut AHashMap<usize, usize>,
    ) -> Option<usize> {
        if node == FALSE || node == TRUE {
            return Some(node);
        }
        let current = self.node(node)?;
        if current.variable > max_forbidden {
            return Some(node);
        }
        if let Some(&cached) = cache.get(&node) {
            return Some(cached);
        }
        self.remaining_work = self.remaining_work.checked_sub(1)?;
        let result = if forbidden.binary_search(&current.variable).is_ok() {
            self.force_vars_false(current.when_false as usize, forbidden, max_forbidden, cache)?
        } else {
            let when_false = self.force_vars_false(
                current.when_false as usize,
                forbidden,
                max_forbidden,
                cache,
            )?;
            let when_true =
                self.force_vars_false(current.when_true as usize, forbidden, max_forbidden, cache)?;
            self.make_node(current.variable as usize, when_false, when_true)?
        };
        cache.insert(node, result);
        Some(result)
    }

    fn restrict_disjoint_var(
        &mut self,
        node: usize,
        first: u32,
        forbidden: &[u32],
        max_forbidden: u32,
        before_cache: &mut AHashMap<usize, usize>,
        after_cache: &mut AHashMap<usize, usize>,
    ) -> Option<usize> {
        if node == FALSE || node == TRUE {
            return Some(node);
        }
        let current = self.node(node)?;
        if current.variable > first {
            return Some(node);
        }
        if let Some(&cached) = before_cache.get(&node) {
            return Some(cached);
        }
        self.remaining_work = self.remaining_work.checked_sub(1)?;
        let (when_false, when_true) = if current.variable == first {
            let when_false = current.when_false as usize;
            let when_true = self.force_vars_false(
                current.when_true as usize,
                forbidden,
                max_forbidden,
                after_cache,
            )?;
            (when_false, when_true)
        } else {
            let when_false = self.restrict_disjoint_var(
                current.when_false as usize,
                first,
                forbidden,
                max_forbidden,
                before_cache,
                after_cache,
            )?;
            let when_true = self.restrict_disjoint_var(
                current.when_true as usize,
                first,
                forbidden,
                max_forbidden,
                before_cache,
                after_cache,
            )?;
            (when_false, when_true)
        };
        let result = self.make_node(current.variable as usize, when_false, when_true)?;
        before_cache.insert(node, result);
        Some(result)
    }

    fn path_ids_to_with_work(
        &self,
        root: usize,
        target: usize,
        remaining: &mut usize,
    ) -> Option<Vec<Vec<u32>>> {
        let mut paths = Vec::new();
        let mut current = Vec::new();
        let mut literal_count = 0;
        self.collect_path_ids(
            root,
            target,
            &mut current,
            &mut paths,
            &mut literal_count,
            remaining,
        )?;
        Some(paths)
    }

    fn collect_path_ids(
        &self,
        node: usize,
        target: usize,
        current: &mut Vec<u32>,
        paths: &mut Vec<Vec<u32>>,
        literal_count: &mut usize,
        remaining: &mut usize,
    ) -> Option<()> {
        let cost = if node == target { current.len() + 1 } else { 1 };
        let Some(next) = remaining.checked_sub(cost) else {
            *remaining = 0;
            return None;
        };
        *remaining = next;
        if node == target {
            if paths.len() >= MAX_NORMAL_FORM_PATHS
                || *literal_count + current.len() > MAX_NORMAL_FORM_LITERALS
            {
                return None;
            }
            *literal_count += current.len();
            paths.push(current.clone());
            return Some(());
        }
        if node == FALSE || node == TRUE {
            return Some(());
        }
        let other_terminal = if target == TRUE { FALSE } else { TRUE };
        let node = self.node(node)?;
        let variable = node.variable as usize;
        let atom = self.atoms.get(variable).copied()?;
        atom.charge_predicate(remaining)?;
        if matches!(atom, GuardAtom::Choice(_)) {
            return None;
        }
        let var_bits = node.variable.checked_shl(1)?;
        let when_false = node.when_false as usize;
        let when_true = node.when_true as usize;
        if when_false == other_terminal {
            let Some(next) = remaining.checked_sub(1) else {
                *remaining = 0;
                return None;
            };
            *remaining = next;
        } else {
            current.push(var_bits | 1);
            self.collect_path_ids(when_false, target, current, paths, literal_count, remaining)?;
            current.pop();
        }
        if when_true == other_terminal {
            let Some(next) = remaining.checked_sub(1) else {
                *remaining = 0;
                return None;
            };
            *remaining = next;
        } else {
            current.push(var_bits);
            self.collect_path_ids(when_true, target, current, paths, literal_count, remaining)?;
            current.pop();
        }
        Some(())
    }

    fn collect_paths(
        &self,
        node: usize,
        target: usize,
        current: &mut Vec<Predicate>,
        paths: &mut Vec<Vec<Predicate>>,
        literal_count: &mut usize,
        remaining: &mut usize,
    ) -> Option<()> {
        let cost = if node == target { current.len() + 1 } else { 1 };
        let Some(next) = remaining.checked_sub(cost) else {
            *remaining = 0;
            return None;
        };
        *remaining = next;
        if node == target {
            if paths.len() >= MAX_NORMAL_FORM_PATHS
                || *literal_count + current.len() > MAX_NORMAL_FORM_LITERALS
            {
                return None;
            }
            *literal_count += current.len();
            paths.push(current.clone());
            return Some(());
        }
        if node == FALSE || node == TRUE {
            return Some(());
        }
        let other_terminal = if target == TRUE { FALSE } else { TRUE };
        let node = self.node(node)?;
        let atom = self.path_literal(node.variable as usize, remaining)?;
        let when_false = node.when_false as usize;
        let when_true = node.when_true as usize;
        if when_false == other_terminal {
            let Some(next) = remaining.checked_sub(1) else {
                *remaining = 0;
                return None;
            };
            *remaining = next;
        } else {
            current.push(atom.negated());
            self.collect_paths(when_false, target, current, paths, literal_count, remaining)?;
            current.pop();
        }
        if when_true == other_terminal {
            let Some(next) = remaining.checked_sub(1) else {
                *remaining = 0;
                return None;
            };
            *remaining = next;
        } else {
            current.push(atom);
            self.collect_paths(when_true, target, current, paths, literal_count, remaining)?;
            current.pop();
        }
        Some(())
    }
}

fn collect_atoms<'a, const MEMOIZE: bool>(
    predicate: &'a Predicate,
    atoms: &mut Vec<GuardAtom<'a>>,
    visited: &mut GenUsizeSet,
) -> Option<()> {
    match predicate.kind() {
        PredicateKind::True | PredicateKind::False => Some(()),
        PredicateKind::Approximate { .. } => None,
        PredicateKind::Guard(guard) => {
            if !MEMOIZE || visited.insert(predicate.node_id()) {
                atoms.push(GuardAtom::new(guard));
            }
            Some(())
        }
        PredicateKind::Not(inner) => {
            if MEMOIZE && !visited.insert(predicate.node_id()) {
                return Some(());
            }
            collect_atoms::<MEMOIZE>(inner, atoms, visited)
        }
        PredicateKind::And(children) | PredicateKind::Or(children) => {
            if MEMOIZE && !visited.insert(predicate.node_id()) {
                return Some(());
            }
            for child in children {
                collect_atoms::<MEMOIZE>(child, atoms, visited)?;
            }
            Some(())
        }
    }
}

#[derive(Clone, Copy)]
enum GuardAtom<'a> {
    Truthy(&'a crate::ValuesPath, bool),
    Eq(&'a crate::ValuesPath, &'a crate::GuardValue, bool),
    TypeIs(&'a crate::ValuesPath, &'a str, bool),
    Other(&'a Guard),
    Choice(&'a crate::RequirementChoice),
}

#[derive(PartialEq, Eq, Hash)]
enum AtomIndexKey<'a> {
    Truthy(&'a crate::ValuesPath),
    Eq(&'a crate::ValuesPath, &'a crate::GuardValue),
    TypeIs(&'a crate::ValuesPath, &'a str),
    Other(&'a Guard),
    Choice { scope: &'a str, decision: u64 },
}

impl<'a> GuardAtom<'a> {
    fn index_key(self) -> AtomIndexKey<'a> {
        // Polarity selects an edge of the same inventoried variable.
        match self {
            Self::Truthy(path, _positive) => AtomIndexKey::Truthy(path),
            Self::Eq(path, value, _positive) => AtomIndexKey::Eq(path, value),
            Self::TypeIs(path, schema_type, _positive) => AtomIndexKey::TypeIs(path, schema_type),
            Self::Other(guard) => AtomIndexKey::Other(guard),
            Self::Choice(crate::RequirementChoice { scope, decision }) => AtomIndexKey::Choice {
                scope,
                decision: *decision,
            },
        }
    }

    fn charge_predicate(self, remaining: &mut usize) -> Option<()> {
        let cost = match self {
            Self::Other(guard) => crate::predicate::guard_syntax_size(guard),
            _ => 1,
        };
        let Some(next) = remaining.checked_sub(cost) else {
            *remaining = 0;
            return None;
        };
        *remaining = next;
        Some(())
    }

    fn predicate_with_work(self, remaining: &mut usize) -> Option<Predicate> {
        self.charge_predicate(remaining)?;
        Some(Predicate::from(self.to_guard()?))
    }

    fn new(guard: &'a Guard) -> Self {
        match guard {
            Guard::Truthy { path } => Self::Truthy(path, true),
            Guard::Not { path } => Self::Truthy(path, false),
            Guard::Eq { path, value } => Self::Eq(path, value, true),
            Guard::NotEq { path, value } => Self::Eq(path, value, false),
            Guard::TypeIs { path, schema_type } => Self::TypeIs(path, schema_type, true),
            Guard::NotTypeIs { path, schema_type } => Self::TypeIs(path, schema_type, false),
            _ => Self::Other(guard),
        }
    }

    fn is_positive(self) -> bool {
        match self {
            Self::Truthy(_, positive) | Self::Eq(_, _, positive) | Self::TypeIs(_, _, positive) => {
                positive
            }
            Self::Other(_) | Self::Choice(_) => true,
        }
    }

    fn to_guard(self) -> Option<Guard> {
        Some(match self {
            Self::Truthy(path, _) => Guard::Truthy { path: path.clone() },
            Self::Eq(path, value, _) => Guard::Eq {
                path: path.clone(),
                value: value.clone(),
            },
            Self::TypeIs(path, schema_type, _) => Guard::TypeIs {
                path: path.clone(),
                schema_type: schema_type.to_string(),
            },
            Self::Other(guard) => guard.clone(),
            Self::Choice(_) => return None,
        })
    }

    fn rank(self) -> u8 {
        match self {
            Self::Truthy(_, _) => 0,
            Self::Eq(_, _, _) => 2,
            Self::TypeIs(_, _, _) => 15,
            Self::Other(guard) => guard_rank(guard),
            Self::Choice(_) => u8::MAX,
        }
    }
}

impl PartialEq for GuardAtom<'_> {
    fn eq(&self, other: &Self) -> bool {
        match (*self, *other) {
            (Self::Truthy(left, _), Self::Truthy(right, _)) => {
                std::ptr::eq(left, right) || left == right
            }
            (Self::Eq(left_path, left_value, _), Self::Eq(right_path, right_value, _)) => {
                (std::ptr::eq(left_path, right_path) || left_path == right_path)
                    && (std::ptr::eq(left_value, right_value) || left_value == right_value)
            }
            (Self::TypeIs(left_path, left_type, _), Self::TypeIs(right_path, right_type, _)) => {
                (std::ptr::eq(left_path, right_path) || left_path == right_path)
                    && left_type == right_type
            }
            (Self::Other(left), Self::Other(right)) => crate::guard::guards_equal(left, right),
            (Self::Choice(left), Self::Choice(right)) => std::ptr::eq(left, right) || left == right,
            _ => false,
        }
    }
}

impl Eq for GuardAtom<'_> {}

impl PartialOrd for GuardAtom<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for GuardAtom<'_> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;

        self.rank()
            .cmp(&other.rank())
            .then_with(|| match (*self, *other) {
                (Self::Truthy(left, _), Self::Truthy(right, _)) => {
                    if std::ptr::eq(left, right) {
                        Ordering::Equal
                    } else {
                        left.cmp(right)
                    }
                }
                (Self::Eq(left_path, left_value, _), Self::Eq(right_path, right_value, _)) => {
                    let path_ord = if std::ptr::eq(left_path, right_path) {
                        Ordering::Equal
                    } else {
                        left_path.cmp(right_path)
                    };
                    path_ord.then_with(|| {
                        if std::ptr::eq(left_value, right_value) {
                            Ordering::Equal
                        } else {
                            left_value.cmp(right_value)
                        }
                    })
                }
                (
                    Self::TypeIs(left_path, left_type, _),
                    Self::TypeIs(right_path, right_type, _),
                ) => {
                    let path_ord = if std::ptr::eq(left_path, right_path) {
                        Ordering::Equal
                    } else {
                        left_path.cmp(right_path)
                    };
                    path_ord.then_with(|| left_type.cmp(right_type))
                }
                (Self::Other(left), Self::Other(right)) => crate::guard::guards_cmp(left, right),
                (Self::Choice(left), Self::Choice(right)) => {
                    if std::ptr::eq(left, right) {
                        Ordering::Equal
                    } else {
                        left.cmp(right)
                    }
                }
                _ => Ordering::Equal,
            })
    }
}

fn guard_rank(guard: &Guard) -> u8 {
    match guard {
        Guard::Truthy { .. } => 0,
        Guard::Not { .. } => 1,
        Guard::Eq { .. } => 2,
        Guard::NotEq { .. } => 3,
        Guard::Absent { .. } => 4,
        Guard::MatchesPattern { .. } => 5,
        Guard::NotMatchesPattern { .. } => 6,
        Guard::RangeKeyPrefix { .. } => 7,
        Guard::RangeKeyEquals { .. } => 8,
        Guard::RangeKeyMatches { .. } => 9,
        Guard::Or { .. } => 10,
        Guard::AnyOf { .. } => 11,
        Guard::Range { .. } => 12,
        Guard::With { .. } => 13,
        Guard::Default { .. } => 14,
        Guard::TypeIs { .. } => 15,
        Guard::NotTypeIs { .. } => 16,
        Guard::IntGt { .. } => 17,
        Guard::IntLt { .. } => 18,
        Guard::AtMostOneMember { .. } => 19,
        Guard::MinMembers { .. } => 20,
        Guard::HasKey { .. } => 21,
        Guard::NotHasKey { .. } => 22,
        Guard::ContainsEquals { .. } => 23,
        Guard::ContainsMemberEquals { .. } => 24,
        Guard::ContainsTruthyMember { .. } => 25,
        Guard::MatchesValue {
            path: _,
            pattern: _,
        } => 27,
        Guard::CollectionPattern {
            path: _,
            domain: _,
            quantifier: _,
            pattern: _,
        } => 26,
        Guard::Validity(_) => 28,
    }
}

fn guard_decl_order(guard: &Guard) -> u8 {
    match guard {
        Guard::Truthy { .. } => 0,
        Guard::Not { .. } => 1,
        Guard::Eq { .. } => 2,
        Guard::NotEq { .. } => 3,
        Guard::Absent { .. } => 4,
        Guard::MatchesPattern { .. } => 5,
        Guard::MatchesValue {
            path: _,
            pattern: _,
        } => 6,
        Guard::CollectionPattern {
            path: _,
            domain: _,
            quantifier: _,
            pattern: _,
        } => 7,
        Guard::NotMatchesPattern { .. } => 8,
        Guard::RangeKeyPrefix { .. } => 9,
        Guard::RangeKeyEquals { .. } => 10,
        Guard::RangeKeyMatches { .. } => 11,
        Guard::Or { .. } => 12,
        Guard::AnyOf { .. } => 13,
        Guard::Range { .. } => 14,
        Guard::With { .. } => 15,
        Guard::Default { .. } => 16,
        Guard::TypeIs { .. } => 17,
        Guard::NotTypeIs { .. } => 18,
        Guard::IntGt { .. } => 19,
        Guard::IntLt { .. } => 20,
        Guard::AtMostOneMember { .. } => 21,
        Guard::MinMembers { .. } => 22,
        Guard::HasKey { .. } => 23,
        Guard::NotHasKey { .. } => 24,
        Guard::ContainsEquals { .. } => 25,
        Guard::ContainsMemberEquals { .. } => 26,
        Guard::ContainsTruthyMember { .. } => 27,
        Guard::Validity(_) => 28,
    }
}

fn atom_guard_decl_order(atom: GuardAtom<'_>) -> u8 {
    match atom {
        GuardAtom::Truthy(_, _) => 0,
        GuardAtom::Eq(_, _, _) => 2,
        GuardAtom::TypeIs(_, _, _) => 17,
        GuardAtom::Other(guard) => guard_decl_order(guard),
        GuardAtom::Choice(_) => u8::MAX,
    }
}

fn cmp_atoms_by_guard_order(left: GuardAtom<'_>, right: GuardAtom<'_>) -> std::cmp::Ordering {
    atom_guard_decl_order(left)
        .cmp(&atom_guard_decl_order(right))
        .then_with(|| match (left, right) {
            (GuardAtom::Truthy(l, _), GuardAtom::Truthy(r, _)) => l.cmp(r),
            (GuardAtom::Eq(lp, lv, _), GuardAtom::Eq(rp, rv, _)) => {
                lp.cmp(rp).then_with(|| lv.cmp(rv))
            }
            (GuardAtom::TypeIs(lp, lt, _), GuardAtom::TypeIs(rp, rt, _)) => {
                lp.cmp(rp).then_with(|| lt.cmp(rt))
            }
            (GuardAtom::Other(l), GuardAtom::Other(r)) => crate::guard::guards_cmp(l, r),
            (GuardAtom::Choice(l), GuardAtom::Choice(r)) => l.cmp(r),
            _ => std::cmp::Ordering::Equal,
        })
}

fn rank_and_minimize_true_paths(
    paths: Vec<Vec<u32>>,
    atoms: &[GuardAtom<'_>],
    atom_rank: &[u32],
    atom_count: u32,
    has_eq_atom: bool,
    dropped_any: &mut bool,
) -> Option<Vec<Vec<u32>>> {
    let mut ranked_paths: Vec<Vec<u32>> = Vec::with_capacity(paths.len());
    for path in paths {
        if has_eq_atom && path_ids_are_dnf_contradictory(&path, atoms) {
            *dropped_any = true;
            continue;
        }
        let mut ranked = Vec::with_capacity(path.len());
        for literal_id in path {
            let var = (literal_id >> 1) as usize;
            let base_rank = *atom_rank.get(var)?;
            let rank = if (literal_id & 1) != 0 {
                base_rank + atom_count
            } else {
                base_rank
            };
            ranked.push(rank);
        }
        ranked.sort_unstable();
        ranked_paths.push(ranked);
    }
    Some(crate::guard_algebra::minimize_ranked_u32_disjunction(
        ranked_paths,
        atom_count,
    ))
}

/// Groups mutually-exclusive atom pairs `(first, second)` with `first < second` by `first`.
///
/// Only includes pairs proved impossible for every JSON/YAML value under JSON Schema semantics.
fn disjoint_atom_exclusions(atoms: &[GuardAtom<'_>]) -> Option<Vec<(u32, Vec<u32>)>> {
    let mut eq_by_path: BTreeMap<&crate::ValuesPath, Vec<(u32, &crate::GuardValue)>> =
        BTreeMap::new();
    for (index, atom) in atoms.iter().enumerate() {
        if let GuardAtom::Eq(path, value, _) = atom {
            eq_by_path
                .entry(path)
                .or_default()
                .push((u32::try_from(index).ok()?, value));
        }
    }
    if eq_by_path.is_empty() {
        return None;
    }
    let mut exclusions: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    let mut record = |left: u32, right: u32| {
        let (first, second) = if left < right {
            (left, right)
        } else {
            (right, left)
        };
        exclusions.entry(first).or_default().push(second);
    };
    for eqs in eq_by_path.values() {
        for (position, &(left_var, left_val)) in eqs.iter().enumerate() {
            for &(right_var, right_val) in eqs.iter().skip(position + 1) {
                if left_val.excludes(right_val) {
                    record(left_var, right_var);
                }
            }
        }
    }
    for (index, atom) in atoms.iter().enumerate() {
        let var = u32::try_from(index).ok()?;
        match atom {
            GuardAtom::TypeIs(path, schema_type, _) => {
                if let Some(eqs) = eq_by_path.get(path) {
                    for &(eq_var, value) in eqs {
                        if value.excludes_type(schema_type) {
                            record(eq_var, var);
                        }
                    }
                }
            }
            GuardAtom::Other(Guard::MatchesPattern { path, .. }) => {
                if let Some(eqs) = eq_by_path.get(path) {
                    for &(eq_var, value) in eqs {
                        if !matches!(value, crate::GuardValue::String(_)) {
                            record(eq_var, var);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if exclusions.is_empty() {
        return None;
    }
    Some(
        exclusions
            .into_iter()
            .map(|(first, mut forbidden)| {
                forbidden.sort_unstable();
                forbidden.dedup();
                (first, forbidden)
            })
            .collect(),
    )
}

/// What equality with a literal says about the truth of the same value.
#[derive(Default)]
struct LiteralTruths {
    /// A truthy value equals none of these.
    excluded: Vec<(u32, Vec<u32>)>,
    /// A value that is not truthy equals none of these.
    implied: Implications,
}

fn literal_truths(atoms: &[GuardAtom<'_>]) -> LiteralTruths {
    let mut literals: AHashMap<&crate::ValuesPath, Vec<(u32, bool)>> = AHashMap::new();
    for (var, atom) in (0_u32..).zip(atoms) {
        if let GuardAtom::Eq(path, value, _) = atom
            && let Some(truth) = literal_truth(path, value)
        {
            literals.entry(path).or_default().push((var, truth));
        }
    }
    let mut truths = LiteralTruths::default();
    if literals.is_empty() {
        return truths;
    }
    for (truthy, atom) in (0_u32..).zip(atoms) {
        let GuardAtom::Truthy(path, _) = atom else {
            continue;
        };
        let of_truth = |wanted: bool| {
            literals
                .get(*path)
                .into_iter()
                .flatten()
                .filter(|(_, truth)| *truth == wanted)
                .map(|(literal, _)| *literal)
                .collect::<Vec<_>>()
        };
        // In the order of the atoms, truth stands above every equality.
        truths.excluded.push((truthy, of_truth(false)));
        truths.implied.ancestor_above.push((truthy, of_truth(true)));
    }
    truths
}

/// The truth of a value that equals `value`. Two loops over one input give their members the same
/// path, so a path through a member says nothing about one value.
fn literal_truth(path: &crate::ValuesPath, value: &crate::GuardValue) -> Option<bool> {
    if path.segments().any(crate::Segment::is_each_member) {
        return None;
    }
    value.truth()
}

fn has_key_implications(atoms: &[GuardAtom<'_>]) -> Implications {
    let mut has_key_by_child: AHashMap<crate::ValuesPath, Vec<u32>> = AHashMap::new();
    let mut has_key_by_parent: AHashMap<&crate::ValuesPath, Vec<u32>> = AHashMap::new();
    for (index, atom) in atoms.iter().enumerate() {
        let GuardAtom::Other(Guard::HasKey { path, key }) = atom else {
            continue;
        };
        let Ok(var) = u32::try_from(index) else {
            continue;
        };
        let mut child = (*path).clone();
        child.push(key.as_str());
        has_key_by_child.entry(child).or_default().push(var);
        has_key_by_parent.entry(path).or_default().push(var);
    }
    if has_key_by_child.is_empty() {
        return Implications {
            premise_above: Vec::new(),
            ancestor_above: Vec::new(),
        };
    }
    let mut premise_above: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    let mut ancestor_above: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    let mut record = |premise: u32, conclusion: u32| {
        if premise < conclusion {
            premise_above.entry(premise).or_default().push(conclusion);
        } else if conclusion < premise {
            ancestor_above.entry(conclusion).or_default().push(premise);
        }
    };
    for (index, atom) in atoms.iter().enumerate() {
        let Ok(var) = u32::try_from(index) else {
            continue;
        };
        if let GuardAtom::Truthy(path, _) | GuardAtom::TypeIs(path, "object", _) = atom
            && let Some(has_keys) = has_key_by_parent.get(*path)
        {
            for &has_key in has_keys {
                record(has_key, var);
            }
        }
        let Some(path) = atom_requires_present_path(atom) else {
            continue;
        };
        let segments = path.as_slice();
        for len in 1..=segments.len() {
            let prefix = crate::ValuesPath::from_segments(segments.iter().take(len).cloned());
            let Some(ancestor_vars) = has_key_by_child.get(&prefix) else {
                continue;
            };
            for &ancestor in ancestor_vars {
                record(var, ancestor);
            }
        }
    }
    let normalize = |map: BTreeMap<u32, Vec<u32>>| {
        map.into_iter()
            .map(|(key, mut values)| {
                values.sort_unstable();
                values.dedup();
                (key, values)
            })
            .collect()
    };
    Implications {
        premise_above: normalize(premise_above),
        ancestor_above: normalize(ancestor_above),
    }
}

fn atom_requires_present_path<'a>(atom: &GuardAtom<'a>) -> Option<&'a crate::ValuesPath> {
    match atom {
        GuardAtom::Truthy(path, _) => Some(path),
        GuardAtom::Eq(path, value, _) if !matches!(value, crate::GuardValue::Null) => Some(path),
        GuardAtom::TypeIs(path, schema_type, _) if *schema_type != "null" => Some(path),
        GuardAtom::Other(
            Guard::HasKey { path, key: _ }
            | Guard::MatchesPattern {
                path,
                pattern: _,
                templated: _,
            },
        ) => Some(path),
        _ => None,
    }
}

fn path_ids_are_dnf_contradictory(path: &[u32], atoms: &[GuardAtom<'_>]) -> bool {
    let mut eq_values: Vec<(&crate::ValuesPath, &crate::GuardValue)> = Vec::new();
    for &literal_id in path {
        if (literal_id & 1) != 0 {
            continue;
        }
        let Some(&GuardAtom::Eq(path, value, _)) = atoms.get((literal_id >> 1) as usize) else {
            continue;
        };
        if eq_values
            .iter()
            .any(|&(other_path, other_value)| other_path == path && other_value.excludes(value))
        {
            return true;
        }
        eq_values.push((path, value));
    }
    if eq_values.is_empty() {
        return false;
    }
    for &literal_id in path {
        if (literal_id & 1) != 0 {
            continue;
        }
        match atoms.get((literal_id >> 1) as usize) {
            Some(&GuardAtom::TypeIs(path, schema_type, _)) => {
                if eq_values
                    .iter()
                    .any(|&(eq_path, value)| eq_path == path && value.excludes_type(schema_type))
                {
                    return true;
                }
            }
            Some(&GuardAtom::Other(Guard::MatchesPattern { path, .. }))
                if eq_values.iter().any(|&(eq_path, value)| {
                    eq_path == path && !matches!(value, crate::GuardValue::String(_))
                }) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

fn ranked_dnf_syntax_size(rows: &[Vec<u32>], atom_count: u32) -> usize {
    let row_size = |row: &[u32]| -> usize {
        match row {
            [] => 1,
            [single] => {
                if *single < atom_count {
                    1
                } else {
                    2
                }
            }
            many => {
                1 + many
                    .iter()
                    .map(|&rank| if rank < atom_count { 1 } else { 2 })
                    .sum::<usize>()
            }
        }
    };
    match rows {
        [] => 1,
        [single] => row_size(single),
        many => 1 + many.iter().map(|row| row_size(row)).sum::<usize>(),
    }
}

fn materialize_ranked_literal(
    bdd: &PredicateBdd<'_>,
    rank: u32,
    atom_order: &[usize],
    atom_count: u32,
) -> Option<Predicate> {
    let negated = rank >= atom_count;
    let base_rank = if negated { rank - atom_count } else { rank } as usize;
    let variable = *atom_order.get(base_rank)?;
    let literal = bdd.fresh_atom_literal(variable)?;
    Some(if negated { literal.negated() } else { literal })
}

fn materialize_ranked_dnf(
    bdd: &PredicateBdd<'_>,
    rows: &[Vec<u32>],
    atom_order: &[usize],
    atom_count: u32,
) -> Option<Predicate> {
    let mut alternatives = Vec::with_capacity(rows.len());
    for row in rows {
        let mut literals = Vec::with_capacity(row.len());
        for &rank in row {
            literals.push(materialize_ranked_literal(
                bdd, rank, atom_order, atom_count,
            )?);
        }
        alternatives.push(Predicate::all(literals));
    }
    Some(match alternatives.as_slice() {
        [] => Predicate::False,
        [single] => single.clone(),
        _ => Predicate::Or(alternatives),
    })
}

fn rank_and_minimize_false_paths(
    paths: Vec<Vec<u32>>,
    atom_rank: &[u32],
    atom_count: u32,
) -> Option<Vec<Vec<u32>>> {
    let mut clauses: Vec<Vec<u32>> = Vec::with_capacity(paths.len());
    for path in paths {
        let mut ranks = Vec::with_capacity(path.len());
        for literal_id in path {
            let var = (literal_id >> 1) as usize;
            let base_rank = *atom_rank.get(var)?;
            // Negating a false-path literal flips its polarity.
            let negated_after_flip = (literal_id & 1) == 0;
            let rank = if negated_after_flip {
                base_rank + atom_count
            } else {
                base_rank
            };
            ranks.push(rank);
        }
        ranks.sort_unstable();
        ranks.dedup();
        clauses.push(ranks);
    }
    let mut seen_units = ahash::AHashSet::new();
    loop {
        let mut units: Vec<u32> = clauses
            .iter()
            .filter_map(|clause| match clause.as_slice() {
                [unit] if !seen_units.contains(unit) => Some(*unit),
                _ => None,
            })
            .collect();
        units.sort_unstable();
        units.dedup();
        if units.is_empty() {
            break;
        }
        for unit in units {
            seen_units.insert(unit);
            let complement = if unit < atom_count {
                unit + atom_count
            } else {
                unit - atom_count
            };
            let mut next = Vec::with_capacity(clauses.len());
            for mut clause in clauses {
                if clause.as_slice() == [unit] {
                    next.push(clause);
                    continue;
                }
                if clause.binary_search(&unit).is_ok() {
                    continue;
                }
                if let Ok(pos) = clause.binary_search(&complement) {
                    clause.remove(pos);
                }
                next.push(clause);
            }
            clauses = next;
        }
        if clauses.iter().any(Vec::is_empty) {
            return Some(vec![Vec::new()]);
        }
    }
    Some(clauses)
}

struct RankedCnfClause {
    kind_rank: u8,
    ranks: Vec<u32>,
}

fn materialize_ranked_cnf(
    bdd: &PredicateBdd<'_>,
    minimized_clauses: &[Vec<u32>],
    atom_order: &[usize],
    atom_count: u32,
) -> Option<Predicate> {
    if minimized_clauses.is_empty() {
        return Some(Predicate::True);
    }
    let mut ranked_clauses: Vec<RankedCnfClause> = Vec::with_capacity(minimized_clauses.len());
    for ranks in minimized_clauses {
        let kind_rank = match ranks.as_slice() {
            [] => 1_u8,
            [single] => {
                if *single < atom_count {
                    3_u8
                } else {
                    4_u8
                }
            }
            _ => 6_u8,
        };
        ranked_clauses.push(RankedCnfClause {
            kind_rank,
            ranks: ranks.clone(),
        });
    }
    ranked_clauses.sort_by(|left, right| {
        left.kind_rank
            .cmp(&right.kind_rank)
            .then_with(|| left.ranks.cmp(&right.ranks))
    });
    ranked_clauses
        .dedup_by(|right, left| left.kind_rank == right.kind_rank && left.ranks == right.ranks);
    let mut clauses = Vec::with_capacity(ranked_clauses.len());
    for clause in ranked_clauses {
        let predicate = match clause.ranks.as_slice() {
            [] => Predicate::False,
            [single] => materialize_ranked_literal(bdd, *single, atom_order, atom_count)?,
            many => {
                let mut literals = Vec::with_capacity(many.len());
                for &rank in many {
                    literals.push(materialize_ranked_literal(
                        bdd, rank, atom_order, atom_count,
                    )?);
                }
                Predicate::or_sorted(literals)
            }
        };
        clauses.push(predicate);
    }
    Some(Predicate::all_sorted(clauses))
}

fn predicate_from_disjunction(
    paths: impl IntoIterator<Item = impl IntoIterator<Item = Predicate>>,
) -> Predicate {
    let (predicate, _) = predicate_from_disjunction_reporting_drops(paths);
    predicate
}

fn predicate_from_disjunction_reporting_drops(
    paths: impl IntoIterator<Item = impl IntoIterator<Item = Predicate>>,
) -> (Predicate, bool) {
    let (normalized, dropped_any) = crate::guard_dnf::normalize_disjunction_reporting_drops(paths);
    let alternatives = normalized
        .into_iter()
        .map(Predicate::all)
        .collect::<Vec<_>>();
    let predicate = match alternatives.as_slice() {
        [] => Predicate::False,
        [predicate] => predicate.clone(),
        _ => Predicate::Or(alternatives),
    };
    (predicate, dropped_any)
}

fn predicate_clause_rank(predicate: &Predicate) -> u8 {
    match predicate.kind() {
        PredicateKind::True => 0,
        PredicateKind::False => 1,
        PredicateKind::Approximate { .. } => 2,
        PredicateKind::Guard(_) => 3,
        PredicateKind::Not(_) => 4,
        PredicateKind::And(_) => 5,
        PredicateKind::Or(_) => 6,
    }
}

struct RankedLiteralNode {
    rank: usize,
    predicate: Predicate,
}

struct RankedClause {
    kind_rank: u8,
    ranks: Vec<usize>,
    clause: Predicate,
}

fn predicate_from_false_paths(paths: Vec<Vec<Predicate>>) -> Predicate {
    if paths.is_empty() {
        return Predicate::True;
    }
    let mut ids: AHashMap<Predicate, usize> = AHashMap::with_capacity(64);
    let mut distinct: Vec<(Predicate, usize)> = Vec::new();
    let indexed_paths: Vec<Vec<(usize, Predicate)>> = paths
        .into_iter()
        .map(|path| {
            path.into_iter()
                .map(|literal| {
                    let negated = literal.negated();
                    let id = if let Some(&existing) = ids.get(&negated) {
                        existing
                    } else {
                        let next_id = distinct.len();
                        distinct.push((negated.clone(), next_id));
                        ids.insert(negated.clone(), next_id);
                        next_id
                    };
                    (id, negated)
                })
                .collect()
        })
        .collect();
    distinct.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
    let mut remap = vec![0_usize; distinct.len()];
    for (rank, (_, original_id)) in distinct.into_iter().enumerate() {
        if let Some(slot) = remap.get_mut(original_id) {
            *slot = rank;
        }
    }
    let mut ranked_clauses: Vec<RankedClause> = indexed_paths
        .into_iter()
        .map(|path| {
            let mut items: Vec<RankedLiteralNode> = path
                .into_iter()
                .filter_map(|(id, predicate)| {
                    let rank = *remap.get(id)?;
                    Some(RankedLiteralNode { rank, predicate })
                })
                .collect();
            items.sort_by_key(|item| item.rank);
            items.dedup_by_key(|item| item.rank);
            let clause_ranks: Vec<usize> = items.iter().map(|item| item.rank).collect();
            let literals: Vec<Predicate> = items.into_iter().map(|item| item.predicate).collect();
            let (kind_rank, clause) = match literals.as_slice() {
                [] => (1_u8, Predicate::False),
                [literal] => (predicate_clause_rank(literal), literal.clone()),
                _ => (6_u8, Predicate::Or(literals)),
            };
            RankedClause {
                kind_rank,
                ranks: clause_ranks,
                clause,
            }
        })
        .collect();
    ranked_clauses.sort_by(|left, right| {
        left.kind_rank
            .cmp(&right.kind_rank)
            .then_with(|| left.ranks.cmp(&right.ranks))
    });
    ranked_clauses
        .dedup_by(|right, left| left.kind_rank == right.kind_rank && left.ranks == right.ranks);
    let clauses = ranked_clauses
        .into_iter()
        .map(|ranked| ranked.clause)
        .collect();
    Predicate::all(clauses)
}

#[cfg(test)]
#[path = "tests/predicate_bdd.rs"]
mod tests;

/// An ordered Boolean atom within one predicate residual session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PredicateResidualAtom(usize);

impl PredicateResidualAtom {
    /// Returns this atom's dense ordinal in its residual session.
    #[must_use]
    pub fn ordinal(self) -> usize {
        let Self(ordinal) = self;
        ordinal
    }
}

/// A canonical residual within one predicate residual session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PredicateResidualNode(usize);

impl PredicateResidualNode {
    /// The impossible residual.
    pub const FALSE: Self = Self(FALSE);

    /// The residual that places no restrictions on the remaining atoms.
    pub const TRUE: Self = Self(TRUE);
}

/// A shared arena for bounded exact Boolean residuals.
///
/// The results of each operation remain available even when a later operation exhausts
/// its allowance.
/// A missing result leaves the corresponding proof unresolved.
pub struct PredicateResiduals<'input> {
    bdd: PredicateBdd<'input>,
    inventories: FastUsizeMap<Vec<PredicateResidualAtom>>,
}

impl<'input> PredicateResiduals<'input> {
    /// Inventories each supplied predicate within its own allowance.
    ///
    /// All completed inventories share one structural atom order.
    #[must_use]
    pub fn new(predicates: impl IntoIterator<Item = &'input Predicate>) -> Self {
        let mut all_atoms: Vec<GuardAtom<'input>> = Vec::new();
        let mut seen_all_fast = AHashSet::new();
        let mut seen_all_other_ptrs = FastUsizeSet::default();
        let mut inventories = FastUsizeMap::default();
        for predicate in predicates {
            inventories.entry(predicate.node_id()).or_insert_with(|| {
                if predicate.contains_approximation() {
                    return None;
                }
                let mut inventory = ResidualInventory {
                    atoms: Vec::new(),
                    seen_fast: AHashSet::new(),
                    seen_other_ptrs: FastUsizeSet::default(),
                    depths: FastUsizeMap::default(),
                    remaining: MAX_BDD_WORK,
                };
                if inventory
                    .visit(predicate, MAX_RESIDUAL_INPUT_DEPTH)
                    .is_none()
                {
                    let _bound = tracing::debug_span!(
                        target: "helm_schema_core::counters", "predicate_residual_inventory_bound"
                    )
                    .entered();
                    return None;
                }
                for &atom in &inventory.atoms {
                    let is_new = match atom {
                        GuardAtom::Other(guard) => {
                            seen_all_other_ptrs.insert(std::ptr::from_ref(guard).addr())
                        }
                        _ => seen_all_fast.insert(atom.index_key()),
                    };
                    if is_new {
                        all_atoms.push(atom);
                    }
                }
                Some(inventory.atoms)
            });
        }
        all_atoms.sort_unstable();
        all_atoms.dedup();
        let mut bdd = PredicateBdd::from_sorted_atoms(
            all_atoms,
            BddTables::take(),
            PredicateBuilds::Identity,
            NodeBudget::Operation {
                remaining_nodes: MAX_BDD_NODES,
            },
            MAX_BDD_WORK,
        );
        let inventories = inventories
            .into_iter()
            .filter_map(|(predicate, atoms)| {
                let mut atoms = atoms?
                    .into_iter()
                    .map(|atom| bdd.atom_index(atom).map(PredicateResidualAtom))
                    .collect::<Option<Vec<_>>>()?;
                atoms.sort_unstable();
                atoms.dedup();
                Some((predicate, atoms))
            })
            .collect();
        Self { bdd, inventories }
    }

    /// Returns the number of distinct atoms in the session.
    #[must_use]
    pub fn atom_count(&self) -> usize {
        self.bdd.atoms.len()
    }

    /// Returns inventoried atom identities, shared by both literal polarities.
    #[must_use]
    pub fn atoms(&self, predicate: &Predicate) -> Option<BTreeSet<PredicateResidualAtom>> {
        self.inventories
            .get(&predicate.node_id())
            .map(|atoms| atoms.iter().copied().collect())
    }

    /// Imports one supplied predicate using a fresh allowance.
    pub fn import(&mut self, predicate: &'input Predicate) -> Option<PredicateResidualNode> {
        self.inventories.get(&predicate.node_id())?;
        let committed = self.begin_operation();
        let root = self
            .bdd
            .build(predicate)
            .map(|root| self.bdd.restrict_disjoint_atoms_in_place(root));
        self.finish_operation(committed, root, "import")
    }

    /// Complements a residual from this session.
    pub fn not(&mut self, node: PredicateResidualNode) -> Option<PredicateResidualNode> {
        let PredicateResidualNode(node) = node;
        let committed = self.begin_operation();
        let root = self.bdd.negated(node);
        self.finish_operation(committed, root, "negate")
    }

    /// Conjoins two residuals from this session.
    pub fn and(
        &mut self,
        left: PredicateResidualNode,
        right: PredicateResidualNode,
    ) -> Option<PredicateResidualNode> {
        let PredicateResidualNode(left) = left;
        let PredicateResidualNode(right) = right;
        let committed = self.begin_operation();
        let root = self
            .bdd
            .apply(BooleanOp::And, left, right)
            .map(|root| self.bdd.restrict_disjoint_atoms_in_place(root));
        self.finish_operation(committed, root, "conjoin")
    }

    /// Existentially forgets every variable outside the live frontier.
    ///
    /// Any future proof guards combined with the result must only test atoms in `live`.
    pub fn forget_except(
        &mut self,
        node: PredicateResidualNode,
        live: &BTreeSet<PredicateResidualAtom>,
    ) -> Option<PredicateResidualNode> {
        self.forget_where(node, |atom| live.contains(&atom))
    }

    /// Existentially forgets atoms rejected by a live-frontier test.
    ///
    /// The test must retain every atom that any future proof guards can test.
    pub fn forget_where(
        &mut self,
        node: PredicateResidualNode,
        keep_atom: impl Fn(PredicateResidualAtom) -> bool,
    ) -> Option<PredicateResidualNode> {
        let PredicateResidualNode(node) = node;
        if node <= TRUE {
            return Some(PredicateResidualNode(node));
        }
        let committed = self.begin_operation();
        self.bdd.tables.scratch.op_memo.clear();
        self.bdd.tables.scratch.var_cache.clear();
        let root = self.bdd.forget_where(node, &keep_atom);
        self.finish_operation(committed, root, "forget")
    }

    fn begin_operation(&mut self) -> usize {
        self.bdd.remaining_work = MAX_BDD_WORK;
        self.bdd.node_budget = NodeBudget::Operation {
            remaining_nodes: MAX_BDD_NODES,
        };
        self.bdd.tables.scratch.nodes.len()
    }

    fn finish_operation(
        &mut self,
        committed: usize,
        root: Option<usize>,
        operation: &'static str,
    ) -> Option<PredicateResidualNode> {
        if root.is_none() {
            let _bound = tracing::debug_span!(
                target: "helm_schema_core::counters", "predicate_residual_operation_bound", operation
            )
            .entered();
        }
        // Operation caches may refer to IDs that compaction will remove or renumber.
        // Resetting them also makes the next operation pay its full proof cost.
        self.bdd.tables.scratch.apply_cache.clear();
        self.bdd.tables.scratch.negation_cache.clear();
        match &mut self.bdd.built {
            PredicateBuilds::Uncached => {}
            PredicateBuilds::Identity => self.bdd.tables.scratch.built_identity.clear(),
            PredicateBuilds::Structural(built) => built.clear(),
        }
        self.bdd
            .compact_operation(committed, root)
            .map(PredicateResidualNode)
    }
}

struct ResidualInventory<'input> {
    atoms: Vec<GuardAtom<'input>>,
    seen_fast: AHashSet<AtomIndexKey<'input>>,
    seen_other_ptrs: FastUsizeSet,
    depths: FastUsizeMap<usize>,
    remaining: usize,
}

impl<'input> ResidualInventory<'input> {
    fn visit(&mut self, predicate: &'input Predicate, depth_limit: usize) -> Option<usize> {
        self.remaining = self.remaining.checked_sub(1)?;
        if let Some(&depth) = self.depths.get(&predicate.node_id()) {
            return (depth <= depth_limit).then_some(depth);
        }
        let child_limit = depth_limit.checked_sub(1)?;
        let depth = match predicate.kind() {
            PredicateKind::Approximate { .. } => return None,
            PredicateKind::Guard(guard) => {
                let atom = GuardAtom::new(guard);
                atom.charge_predicate(&mut self.remaining)?;
                let is_new = match atom {
                    GuardAtom::Other(guard) => self
                        .seen_other_ptrs
                        .insert(std::ptr::from_ref(guard).addr()),
                    _ => self.seen_fast.insert(atom.index_key()),
                };
                if is_new {
                    self.atoms.push(atom);
                }
                1
            }
            PredicateKind::True | PredicateKind::False => 1,
            PredicateKind::Not(inner) => self.visit(inner, child_limit)? + 1,
            PredicateKind::And(children) | PredicateKind::Or(children) => {
                let mut max_depth = 0_usize;
                for child in children {
                    max_depth = max_depth.max(self.visit(child, child_limit)?);
                }
                max_depth + 1
            }
        };
        self.depths.insert(predicate.node_id(), depth);
        Some(depth)
    }
}

impl PredicateBdd<'_> {
    fn compact_operation(&mut self, committed: usize, root: Option<usize>) -> Option<usize> {
        let first_new = committed + 2;
        let Some(root) = root.filter(|root| *root >= first_new) else {
            self.discard_operation_nodes(committed);
            return root;
        };
        let new_count = self.tables.scratch.nodes.len().saturating_sub(committed);
        // 0 = unreachable, 1 = reachable, later overwritten with the compacted node id (>= 2).
        let mut state = vec![0_u32; new_count];
        let mut reachable_count = 0usize;
        let mut pending = vec![root];
        while let Some(id) = pending.pop() {
            let Some(offset) = id.checked_sub(first_new) else {
                continue;
            };
            let Some(slot) = state.get_mut(offset) else {
                continue;
            };
            if *slot != 0 {
                continue;
            }
            *slot = 1;
            reachable_count += 1;
            let Some(node) = self.node(id) else {
                self.discard_operation_nodes(committed);
                return None;
            };
            pending.extend([node.when_false as usize, node.when_true as usize]);
        }
        if reachable_count == new_count {
            return Some(root);
        }
        let new_nodes = self.tables.scratch.nodes.split_off(committed);
        for node in &new_nodes {
            if let Some(key) = pack_unique_node(
                node.variable as usize,
                node.when_false as usize,
                node.when_true as usize,
            ) {
                self.tables.scratch.unique_nodes.remove(key);
            }
        }
        // Allocation order places every new child before its parent.
        for (offset, node) in new_nodes.into_iter().enumerate() {
            if state.get(offset).copied().unwrap_or(0) == 0 {
                continue;
            }
            let BddNode {
                variable,
                when_false,
                when_true,
                depth,
            } = node;
            let remap = |child: usize, table: &[u32]| {
                child
                    .checked_sub(first_new)
                    .and_then(|child_offset| table.get(child_offset).copied())
                    .filter(|&mapped| mapped >= 2)
                    .map_or(child, |mapped| mapped as usize)
            };
            let when_false = remap(when_false as usize, &state);
            let when_true = remap(when_true as usize, &state);
            let node = BddNode {
                variable,
                when_false: u32::try_from(when_false).ok()?,
                when_true: u32::try_from(when_true).ok()?,
                depth,
            };
            let compacted = self.tables.scratch.nodes.len() + 2;
            let compacted_u32 = u32::try_from(compacted).ok()?;
            self.tables.scratch.nodes.push(node);
            let key = pack_unique_node(variable as usize, when_false, when_true)?;
            self.tables.scratch.unique_nodes.insert(key, compacted_u32);
            if let Some(slot) = state.get_mut(offset) {
                *slot = compacted_u32;
            }
        }
        root.checked_sub(first_new)
            .and_then(|offset| state.get(offset).copied())
            .filter(|&mapped| mapped >= 2)
            .map(|mapped| mapped as usize)
    }

    fn discard_operation_nodes(&mut self, committed: usize) {
        for node in self.tables.scratch.nodes.drain(committed..) {
            if let Some(key) = pack_unique_node(
                node.variable as usize,
                node.when_false as usize,
                node.when_true as usize,
            ) {
                self.tables.scratch.unique_nodes.remove(key);
            }
        }
    }

    fn forget_where(
        &mut self,
        root: usize,
        keep_atom: &impl Fn(PredicateResidualAtom) -> bool,
    ) -> Option<usize> {
        self.remaining_work = self.remaining_work.checked_sub(1)?;
        if root <= TRUE {
            return Some(root);
        }
        if let Some(projected) = self.tables.scratch.op_memo.get(root) {
            return Some(projected as usize);
        }
        let BddNode {
            variable,
            when_false,
            when_true,
            depth: _,
        } = self.node(root)?;
        let variable = variable as usize;
        let when_false = self.forget_where(when_false as usize, keep_atom)?;
        let when_true = self.forget_where(when_true as usize, keep_atom)?;
        let keep = if let Some(cached) = self.tables.scratch.var_cache.get(variable) {
            cached != 0
        } else {
            let keep = keep_atom(PredicateResidualAtom(variable));
            self.tables
                .scratch
                .var_cache
                .insert(variable, u32::from(keep));
            keep
        };
        let projected = if keep {
            self.make_node(variable, when_false, when_true)?
        } else {
            self.apply(BooleanOp::Or, when_false, when_true)?
        };
        self.tables
            .scratch
            .op_memo
            .insert(root, u32::try_from(projected).ok()?);
        Some(projected)
    }

    fn project_unresolved(
        &mut self,
        root: usize,
        member: Option<&crate::ValuesPath>,
    ) -> Option<usize> {
        if root <= TRUE {
            return Some(root);
        }
        if let Some(projected) = self.tables.scratch.op_memo.get(root) {
            return Some(projected as usize);
        }
        self.remaining_work = self.remaining_work.checked_sub(1)?;
        let node = self.node(root)?;
        let yes = self.project_unresolved(node.when_true as usize, member)?;
        let no = self.project_unresolved(node.when_false as usize, member)?;
        let variable = node.variable as usize;
        let known = if let Some(cached) = self.tables.scratch.var_cache.get(variable) {
            cached != 0
        } else {
            let atom = self.atoms.get(variable).copied()?;
            let known = atom
                .to_guard()
                .and_then(|guard| crate::ConditionalGuard::try_from(&guard).ok())
                .is_some_and(|guard| guard.scoped_requirement_encoding_cost(member).is_some());
            self.tables
                .scratch
                .var_cache
                .insert(variable, u32::from(known));
            known
        };
        let projected = if known {
            self.make_node(variable, no, yes)?
        } else {
            self.apply(BooleanOp::And, no, yes)?
        };
        self.tables
            .scratch
            .op_memo
            .insert(root, u32::try_from(projected).ok()?);
        Some(projected)
    }

    fn export_decisions(
        &mut self,
        root: usize,
        decisions: &mut Vec<crate::RequirementDecision>,
        var_tests: &mut AHashMap<usize, crate::ConditionalGuard>,
    ) -> Option<usize> {
        if root <= TRUE {
            return Some(root);
        }
        if let Some(exported) = self.tables.scratch.op_memo.get(root) {
            return Some(exported as usize);
        }
        self.remaining_work = self.remaining_work.checked_sub(1)?;
        let node = self.node(root)?;
        let when_true = self.export_decisions(node.when_true as usize, decisions, var_tests)?;
        let when_false = self.export_decisions(node.when_false as usize, decisions, var_tests)?;
        let variable = node.variable as usize;
        let test = if let Some(cached) = var_tests.get(&variable) {
            cached.clone()
        } else {
            let guard =
                crate::ConditionalGuard::try_from(&self.atoms.get(variable)?.to_guard()?).ok()?;
            var_tests.insert(variable, guard.clone());
            guard
        };
        let id = decisions.len() + 2;
        decisions.push(crate::RequirementDecision {
            test,
            when_true,
            when_false,
        });
        self.tables
            .scratch
            .op_memo
            .insert(root, u32::try_from(id).ok()?);
        Some(id)
    }
}

/// A bounded ordered BDD imported directly from runtime requirement guards.
pub struct RequirementBdd<'input, 'budget> {
    bdd: PredicateBdd<'input>,
    remaining: &'budget mut usize,
    initial_work: usize,
    member: Option<&'input crate::ValuesPath>,
}

impl<'input, 'budget> RequirementBdd<'input, 'budget> {
    /// Maximum charged work for one requirement cone, including its atom inventory.
    pub const WORK_BUDGET: usize = 65_536;

    /// Creates a requirement cone after charging its atom inventory.
    #[must_use]
    pub fn new(
        atoms: &'input [crate::RequirementAtom],
        remaining: &'budget mut usize,
    ) -> Option<Self> {
        let cost = atoms
            .len()
            .saturating_mul(2 + atoms.len().max(1).ilog2() as usize);
        let mut allowance = (*remaining).min(Self::WORK_BUDGET);
        let Some(next) = allowance.checked_sub(cost) else {
            *remaining = 0;
            return None;
        };
        let before = allowance;
        allowance = next;
        let inventory = atoms.iter().try_for_each(|atom| {
            atom.charge_inventory(&mut allowance, 2 + atoms.len().max(1).ilog2() as usize)
        });
        *remaining = remaining.saturating_sub(before - allowance);
        inventory?;
        let mut sorted_atoms: Vec<_> = atoms
            .iter()
            .map(|atom| match atom {
                crate::RequirementAtom::Value(guard) => GuardAtom::new(guard),
                crate::RequirementAtom::Choice(choice) => GuardAtom::Choice(choice),
            })
            .collect();
        sorted_atoms.sort_unstable();
        sorted_atoms.dedup();
        let tables = BddTables::take();
        let initial_work = allowance;
        Some(Self {
            bdd: PredicateBdd::from_sorted_atoms(
                sorted_atoms,
                tables,
                // Predicate inventory already identifies subgraphs by content. Import the
                // same canonical subgraphs regardless of the retained occurrence's sharing.
                PredicateBuilds::Structural(AHashMap::new()),
                NodeBudget::Arena {
                    charge_allocations: true,
                },
                initial_work,
            ),
            remaining,
            initial_work,
            member: None,
        })
    }

    /// Admits predicates at this bound member while projecting the cone.
    #[must_use]
    pub fn in_member_scope(mut self, member: &'input crate::ValuesPath) -> Self {
        self.member = Some(member);
        self
    }

    /// Imports an exact predicate; unknown-control markers cannot be imported here.
    pub fn predicate(&mut self, predicate: &'input Predicate) -> Option<crate::RequirementNode> {
        self.bdd.build(predicate).map(crate::RequirementNode)
    }

    /// Charges one runtime graph visit before importing its contents.
    pub fn charge_visit(&mut self) -> Option<()> {
        self.bdd.remaining_work = self.bdd.remaining_work.checked_sub(1)?;
        Some(())
    }

    /// Imports an inventoried atom without creating an intermediate predicate.
    pub fn atom(&mut self, atom: &crate::RequirementAtom) -> Option<crate::RequirementNode> {
        self.charge_visit()?;
        let atom = match atom {
            crate::RequirementAtom::Value(guard) => GuardAtom::new(guard),
            crate::RequirementAtom::Choice(choice) => GuardAtom::Choice(choice),
        };
        let variable = self.bdd.atom_index(atom)?;
        let node = self.bdd.make_node(variable, FALSE, TRUE)?;
        let node = if atom.is_positive() {
            node
        } else {
            self.bdd.negated(node)?
        };
        Some(crate::RequirementNode(node))
    }

    /// Imports one unresolved runtime decision by identity.
    pub fn choice(&mut self, choice: &crate::RequirementChoice) -> Option<crate::RequirementNode> {
        self.bdd.remaining_work = self.bdd.remaining_work.checked_sub(1)?;
        let variable = self.bdd.atom_index(GuardAtom::Choice(choice))?;
        self.bdd
            .make_node(variable, FALSE, TRUE)
            .map(crate::RequirementNode)
    }

    /// The constant false guard.
    #[must_use]
    pub fn never() -> crate::RequirementNode {
        crate::RequirementNode(FALSE)
    }

    /// The constant true guard.
    #[must_use]
    pub fn always() -> crate::RequirementNode {
        crate::RequirementNode(TRUE)
    }

    /// Evaluates a literal under a fixed value of the same BDD variable.
    /// Returns `None` when the literals denote different variables.
    #[must_use]
    pub fn cofactor_atom(guard: &Guard, atom: &Guard, taken: bool) -> Option<bool> {
        let guard = GuardAtom::new(guard);
        let atom = GuardAtom::new(atom);
        if guard.index_key() != atom.index_key() {
            return None;
        }
        Some(if guard.is_positive() == atom.is_positive() {
            taken
        } else {
            !taken
        })
    }

    /// Returns the positive representative of the literal's BDD variable.
    #[must_use]
    pub fn cofactor_variable(guard: &Guard) -> Guard {
        GuardAtom::new(guard)
            .to_guard()
            .unwrap_or_else(|| guard.clone())
    }

    /// Whether reduction proved this node false.
    #[must_use]
    pub fn is_never(node: crate::RequirementNode) -> bool {
        let crate::RequirementNode(node) = node;
        node == FALSE
    }

    /// Conjoins two nodes in this requirement cone.
    pub fn and(
        &mut self,
        left: crate::RequirementNode,
        right: crate::RequirementNode,
    ) -> Option<crate::RequirementNode> {
        let crate::RequirementNode(left) = left;
        let crate::RequirementNode(right) = right;
        self.bdd
            .apply(BooleanOp::And, left, right)
            .map(crate::RequirementNode)
    }

    /// Unions two occurrences of the same input preimage.
    pub fn or(
        &mut self,
        left: crate::RequirementNode,
        right: crate::RequirementNode,
    ) -> Option<crate::RequirementNode> {
        let crate::RequirementNode(left) = left;
        let crate::RequirementNode(right) = right;
        self.bdd
            .apply(BooleanOp::Or, left, right)
            .map(crate::RequirementNode)
    }

    /// Complements a node before universal projection.
    pub fn not(&mut self, node: crate::RequirementNode) -> Option<crate::RequirementNode> {
        let crate::RequirementNode(node) = node;
        self.bdd.negated(node).map(crate::RequirementNode)
    }

    /// Simplifies a node modulo mutually-exclusive atoms on the same values path.
    pub fn restrict_disjoint(&mut self, node: crate::RequirementNode) -> crate::RequirementNode {
        let crate::RequirementNode(node) = node;
        crate::RequirementNode(self.bdd.restrict_disjoint_atoms_in_place(node))
    }

    /// Universally eliminates unresolved tests in this same bounded cone.
    pub fn project(&mut self, node: crate::RequirementNode) -> Option<crate::RequirementNode> {
        let crate::RequirementNode(node) = node;
        if node <= TRUE {
            return Some(crate::RequirementNode(node));
        }
        let restricted = self.bdd.restrict_disjoint_atoms_in_place(node);
        if restricted <= TRUE {
            return Some(crate::RequirementNode(restricted));
        }
        self.bdd.tables.scratch.op_memo.clear();
        self.bdd.tables.scratch.var_cache.clear();
        self.bdd
            .project_unresolved(restricted, self.member)
            .map(crate::RequirementNode)
    }

    /// Projects unresolved atoms universally and exports only exact atom decisions.
    #[must_use]
    pub fn finish(mut self, root: crate::RequirementNode) -> Option<crate::ConditionalGuard> {
        let crate::RequirementNode(root) = root;
        let restricted = if root <= TRUE {
            root
        } else {
            self.bdd.restrict_disjoint_atoms_in_place(root)
        };
        let projected = if restricted <= TRUE {
            restricted
        } else {
            self.bdd.tables.scratch.op_memo.clear();
            self.bdd.tables.scratch.var_cache.clear();
            self.bdd.project_unresolved(restricted, self.member)?
        };
        let mut graph = crate::RequirementGuard {
            decisions: Vec::new(),
            root: FALSE,
            projection_exact: restricted == projected,
        };
        let root = projected;
        graph.root = if root <= TRUE {
            root
        } else {
            self.bdd.tables.scratch.op_memo.clear();
            let mut var_tests = AHashMap::new();
            self.bdd
                .export_decisions(root, &mut graph.decisions, &mut var_tests)?
        };
        graph.check_export_budget(&mut self.bdd.remaining_work, self.member)?;
        Some(crate::ConditionalGuard::Decision(std::sync::Arc::new(
            graph,
        )))
    }
}

impl Drop for RequirementBdd<'_, '_> {
    fn drop(&mut self) {
        *self.remaining = self
            .remaining
            .saturating_sub(self.initial_work.saturating_sub(self.bdd.remaining_work));
    }
}
