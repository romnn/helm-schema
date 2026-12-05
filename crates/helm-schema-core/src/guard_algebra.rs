use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::hash::Hash;

use crate::{ConditionalGuard, GuardConjunction, GuardPrefix, ValuesPath};

/// Reports whether two conditional guards are exact logical complements.
#[must_use]
pub(crate) fn guards_are_complementary(left: &ConditionalGuard, right: &ConditionalGuard) -> bool {
    match (left, right) {
        (ConditionalGuard::Truthy { path }, negated)
        | (negated, ConditionalGuard::Truthy { path }) => {
            negated_truthy_path(negated) == Some(path)
        }
        _ => false,
    }
}

fn negated_truthy_path(guard: &ConditionalGuard) -> Option<&ValuesPath> {
    let ConditionalGuard::Not(inner) = guard else {
        return None;
    };
    match inner.as_ref() {
        ConditionalGuard::Truthy { path } => Some(path),
        _ => None,
    }
}

fn key_is_strict_subset_by<T: Ord>(subset: &[T], superset: &[T]) -> bool {
    subset.len() < superset.len()
        && subset
            .iter()
            .all(|item| superset.binary_search(item).is_ok())
}

fn resolve_complementary_keys_by<T: Clone + Ord>(
    left: &[T],
    right: &[T],
    are_complementary: impl Fn(&T, &T) -> bool,
) -> Option<Vec<T>> {
    if left.len() != right.len() {
        return None;
    }

    let mut left_extra = None;
    let mut right_extra = None;
    let mut left_items = left.iter().peekable();
    let mut right_items = right.iter().peekable();
    while let (Some(left), Some(right)) = (left_items.peek(), right_items.peek()) {
        match left.cmp(right) {
            Ordering::Equal => {
                left_items.next();
                right_items.next();
            }
            Ordering::Less => {
                if left_extra.replace(left_items.next()?).is_some() {
                    return None;
                }
            }
            Ordering::Greater => {
                if right_extra.replace(right_items.next()?).is_some() {
                    return None;
                }
            }
        }
    }
    for item in left_items {
        if left_extra.replace(item).is_some() {
            return None;
        }
    }
    for item in right_items {
        if right_extra.replace(item).is_some() {
            return None;
        }
    }

    let (Some(left_extra), Some(right_extra)) = (left_extra, right_extra) else {
        return None;
    };
    if !are_complementary(left_extra, right_extra) {
        return None;
    }
    Some(
        left.iter()
            .filter(|item| *item != left_extra)
            .cloned()
            .collect(),
    )
}

fn minimize_two_keys<T: Clone + Ord>(
    mut keys: Vec<Vec<T>>,
    are_complementary: impl Copy + Fn(&T, &T) -> bool,
) -> Vec<Vec<T>> {
    if keys.len() != 2 {
        return keys;
    }
    if keys.get(1) < keys.first() {
        keys.swap(0, 1);
    }
    let [left, right] = keys.as_slice() else {
        return keys;
    };
    if left == right || key_is_strict_subset_by(left, right) {
        keys.truncate(1);
        return keys;
    }
    if key_is_strict_subset_by(right, left) {
        keys.swap_remove(0);
        return keys;
    }
    if let Some(resolved) = resolve_complementary_keys_by(left, right, are_complementary) {
        return vec![resolved];
    }
    keys
}

fn u32_rank_mask(key: &[u32]) -> Option<u128> {
    let mut mask = 0_u128;
    for &rank in key {
        mask |= 1_u128.checked_shl(rank)?;
    }
    Some(mask)
}

/// Minimizes a disjunction whose literals are already dense `u32` ranks in exact
/// `Predicate::cmp` order (`0..atom_count` positive, `atom_count..2*atom_count` negative).
pub(crate) fn minimize_ranked_u32_disjunction(
    keys: Vec<Vec<u32>>,
    atom_count: u32,
) -> Vec<Vec<u32>> {
    debug_assert!(keys.iter().all(|key| {
        key.windows(2)
            .all(|pair| matches!(pair, [left, right] if left < right))
    }));
    if keys.len() <= 1 {
        return keys;
    }
    let are_complementary = |left: &u32, right: &u32| left.abs_diff(*right) == atom_count;
    if keys.len() == 2 {
        return minimize_two_keys(keys, are_complementary);
    }
    minimize_ranked_disjunction(keys, are_complementary, u32_rank_mask)
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum GuardPtrKey<'a> {
    Decision(usize),
    Not(usize),
    AllOf(usize),
    AnyOf(usize),
    MatchesValue(&'a ValuesPath, usize),
}

impl<'a> GuardPtrKey<'a> {
    fn of(guard: &'a ConditionalGuard) -> Option<Self> {
        match guard {
            ConditionalGuard::Decision(graph) => {
                Some(Self::Decision(std::sync::Arc::as_ptr(graph).addr()))
            }
            ConditionalGuard::Not(inner) => Some(Self::Not(std::sync::Arc::as_ptr(inner).addr())),
            ConditionalGuard::AllOf(guards) => {
                Some(Self::AllOf(std::sync::Arc::as_ptr(guards).addr()))
            }
            ConditionalGuard::AnyOf(guards) => {
                Some(Self::AnyOf(std::sync::Arc::as_ptr(guards).addr()))
            }
            ConditionalGuard::MatchesValue { path, pattern } => Some(Self::MatchesValue(
                path,
                std::sync::Arc::as_ptr(pattern).addr(),
            )),
            _ => None,
        }
    }
}

/// Minimizes a disjunction of sorted, deduplicated [`ConditionalGuard`] rows while caching
/// canonical IDs by shared `Arc` pointer to avoid repeated deep tree hashing.
pub(crate) fn minimize_conditional_guard_disjunction(
    keys: Vec<Vec<ConditionalGuard>>,
) -> Vec<Vec<ConditionalGuard>> {
    debug_assert!(keys.iter().all(|key| {
        key.windows(2)
            .all(|pair| matches!(pair, [left, right] if left < right))
    }));
    if keys.len() <= 1 {
        return keys;
    }
    if keys.len() == 2 {
        return minimize_two_keys(keys, guards_are_complementary);
    }
    let mut ids: ahash::AHashMap<&ConditionalGuard, usize> = ahash::AHashMap::with_capacity(64);
    let mut ptr_ids: ahash::AHashMap<GuardPtrKey<'_>, usize> = ahash::AHashMap::with_capacity(32);
    let mut distinct: Vec<(&ConditionalGuard, usize)> = Vec::new();
    let indexed: Vec<Vec<(usize, &ConditionalGuard)>> = keys
        .iter()
        .map(|key| {
            key.iter()
                .map(|value| {
                    let ptr_key = GuardPtrKey::of(value);
                    let id = if let Some(ptr_key) = ptr_key
                        && let Some(&existing) = ptr_ids.get(&ptr_key)
                    {
                        existing
                    } else if let Some(&existing) = ids.get(value) {
                        if let Some(ptr_key) = ptr_key {
                            ptr_ids.insert(ptr_key, existing);
                        }
                        existing
                    } else {
                        let next_id = distinct.len();
                        distinct.push((value, next_id));
                        ids.insert(value, next_id);
                        if let Some(ptr_key) = ptr_key {
                            ptr_ids.insert(ptr_key, next_id);
                        }
                        next_id
                    };
                    (id, value)
                })
                .collect()
        })
        .collect();
    distinct.sort_unstable_by_key(|&(value, _)| value);
    let mut remap = vec![0_usize; distinct.len()];
    for (rank, (_, original_id)) in distinct.into_iter().enumerate() {
        if let Some(slot) = remap.get_mut(original_id) {
            *slot = rank;
        }
    }
    let ranked = indexed
        .into_iter()
        .map(|key| {
            key.into_iter()
                .map(|(id, value)| {
                    Some(RankedLiteral {
                        rank: *remap.get(id)?,
                        value,
                    })
                })
                .collect::<Option<Vec<_>>>()
        })
        .collect::<Option<Vec<_>>>();
    let Some(ranked) = ranked else {
        return minimize_ranked_disjunction(keys, guards_are_complementary, |_| None);
    };
    minimize_ranked_disjunction(
        ranked,
        |left, right| guards_are_complementary(left.value, right.value),
        rank_mask,
    )
    .into_iter()
    .map(|key| {
        key.into_iter()
            .map(|RankedLiteral { rank: _, value }| value.clone())
            .collect()
    })
    .collect()
}

#[tracing::instrument(skip_all, level = "debug", fields(alternatives = keys.len(), ranks = tracing::field::Empty, masked = tracing::field::Empty))]
pub(crate) fn minimize_disjunction_by<T: Clone + Ord + Hash>(
    keys: Vec<Vec<T>>,
    are_complementary: impl Copy + Fn(&T, &T) -> bool,
) -> Vec<Vec<T>> {
    debug_assert!(keys.iter().all(|key| {
        key.windows(2)
            .all(|pair| matches!(pair, [left, right] if left < right))
    }));
    if keys.len() <= 1 {
        return keys;
    }
    if keys.len() == 2 {
        return minimize_two_keys(keys, are_complementary);
    }
    let mut ids: ahash::AHashMap<&T, usize> = ahash::AHashMap::with_capacity(64);
    let mut distinct: Vec<(&T, usize)> = Vec::new();
    let indexed: Vec<Vec<(usize, &T)>> = keys
        .iter()
        .map(|key| {
            key.iter()
                .map(|value| {
                    let id = if let Some(&existing) = ids.get(value) {
                        existing
                    } else {
                        let next_id = distinct.len();
                        distinct.push((value, next_id));
                        ids.insert(value, next_id);
                        next_id
                    };
                    (id, value)
                })
                .collect()
        })
        .collect();
    distinct.sort_unstable_by_key(|&(value, _)| value);
    let mut remap = vec![0_usize; distinct.len()];
    for (rank, (_, original_id)) in distinct.into_iter().enumerate() {
        if let Some(slot) = remap.get_mut(original_id) {
            *slot = rank;
        }
    }
    if tracing::enabled!(tracing::Level::DEBUG) {
        tracing::Span::current().record("ranks", remap.len());
    }
    let ranked = indexed
        .into_iter()
        .map(|key| {
            key.into_iter()
                .map(|(id, value)| {
                    Some(RankedLiteral {
                        rank: *remap.get(id)?,
                        value,
                    })
                })
                .collect::<Option<Vec<_>>>()
        })
        .collect::<Option<Vec<_>>>();
    let Some(ranked) = ranked else {
        return minimize_ranked_disjunction(keys, are_complementary, |_| None);
    };
    minimize_ranked_disjunction(
        ranked,
        |left, right| are_complementary(left.value, right.value),
        rank_mask,
    )
    .into_iter()
    .map(|key| {
        key.into_iter()
            .map(|RankedLiteral { rank: _, value }| T::clone(value))
            .collect()
    })
    .collect()
}

// Ranks encode full literal order; values keep each original row's predicate nodes.
#[derive(Clone)]
struct RankedLiteral<T> {
    rank: usize,
    value: T,
}

impl<T> PartialEq for RankedLiteral<T> {
    fn eq(&self, other: &Self) -> bool {
        self.rank == other.rank
    }
}

impl<T> Eq for RankedLiteral<T> {}

impl<T> Hash for RankedLiteral<T> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.rank.hash(state);
    }
}

impl<T> PartialOrd for RankedLiteral<T> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<T> Ord for RankedLiteral<T> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.rank.cmp(&other.rank)
    }
}

fn rank_mask<T>(key: &[RankedLiteral<T>]) -> Option<u128> {
    let mut mask = 0_u128;
    for RankedLiteral { rank, value: _ } in key {
        let shift = u32::try_from(*rank).ok()?;
        mask |= 1_u128.checked_shl(shift)?;
    }
    Some(mask)
}

#[derive(Clone)]
struct Disjunct<T> {
    literals: Vec<T>,
    mask: Option<u128>,
}

impl<T> Disjunct<T> {
    fn new(literals: Vec<T>, mask: impl Fn(&[T]) -> Option<u128>) -> Self {
        Self {
            mask: mask(&literals),
            literals,
        }
    }
}

struct RowSlot<T> {
    row: Disjunct<T>,
    alive: bool,
    whole: u64,
    literal_hashes: Vec<u64>,
}

struct ResolutionIndex<T> {
    hash_state: ahash::RandomState,
    slots: Vec<RowSlot<T>>,
    live: ahash::AHashMap<Vec<T>, usize>,
    pending: BTreeSet<Vec<T>>,
    postings: ahash::AHashMap<(usize, u64), Vec<usize>>,
}

impl<T: Clone + Ord + Hash> ResolutionIndex<T> {
    fn new(initial: Vec<Disjunct<T>>) -> Self {
        let mut index = Self {
            hash_state: ahash::RandomState::new(),
            slots: Vec::with_capacity(initial.len()),
            live: ahash::AHashMap::with_capacity(initial.len()),
            pending: BTreeSet::new(),
            postings: ahash::AHashMap::new(),
        };
        for row in initial {
            index.insert_initial(row);
        }
        index
    }

    fn insert_initial(&mut self, row: Disjunct<T>) {
        let len = row.literals.len();
        let literal_hashes = row
            .literals
            .iter()
            .map(|literal| self.hash_state.hash_one(literal))
            .collect::<Vec<_>>();
        let whole = literal_hashes.iter().fold(0, |acc, hash| acc ^ hash);
        let id = self.slots.len();
        for hash in &literal_hashes {
            self.postings
                .entry((len, whole ^ hash))
                .or_default()
                .push(id);
        }
        self.live.insert(row.literals.clone(), id);
        self.pending.insert(row.literals.clone());
        self.slots.push(RowSlot {
            row,
            alive: true,
            whole,
            literal_hashes,
        });
    }

    fn find_partner(
        &self,
        left_id: usize,
        are_complementary: impl Fn(&T, &T) -> bool,
        candidates: &mut Vec<usize>,
    ) -> Option<(usize, Vec<T>)> {
        let left_slot = self.slots.get(left_id)?;
        let len = left_slot.row.literals.len();
        if !left_slot.alive || len == 0 {
            return None;
        }
        candidates.clear();
        for &hash in &left_slot.literal_hashes {
            if let Some(posting) = self.postings.get(&(len, left_slot.whole ^ hash)) {
                for &other_id in posting {
                    if other_id != left_id
                        && let Some(other) = self.slots.get(other_id)
                        && other.alive
                        && other.row.literals > left_slot.row.literals
                    {
                        candidates.push(other_id);
                    }
                }
            }
        }
        candidates.sort_unstable_by(|&a, &b| {
            let left = self.slots.get(a).map(|slot| &slot.row.literals);
            let right = self.slots.get(b).map(|slot| &slot.row.literals);
            left.cmp(&right)
        });
        candidates.dedup();
        for &right_id in candidates.iter() {
            let Some(right_slot) = self.slots.get(right_id) else {
                continue;
            };
            if matches!((left_slot.row.mask, right_slot.row.mask), (Some(left), Some(right))
                if (left ^ right).count_ones() != 2)
            {
                continue;
            }
            if let Some(common) = resolve_complementary_keys_by(
                &left_slot.row.literals,
                &right_slot.row.literals,
                &are_complementary,
            ) {
                return Some((right_id, common));
            }
        }
        None
    }

    fn record_resolution(
        &mut self,
        left_id: usize,
        left_literals: &[T],
        right_id: usize,
        common: Vec<T>,
        mask: impl Fn(&[T]) -> Option<u128>,
    ) {
        if let Some(slot) = self.slots.get_mut(left_id) {
            slot.alive = false;
        }
        self.live.remove(left_literals);
        if let Some(right_slot) = self.slots.get_mut(right_id) {
            right_slot.alive = false;
            self.live.remove(&right_slot.row.literals);
        }
        if self.live.contains_key(&common) {
            return;
        }
        let new_len = common.len();
        let literal_hashes = common
            .iter()
            .map(|literal| self.hash_state.hash_one(literal))
            .collect::<Vec<_>>();
        let whole = literal_hashes.iter().fold(0, |acc, hash| acc ^ hash);
        let new_id = self.slots.len();
        // Any surviving row sharing `new_len - 1` literals and sorting before `common`
        // may now have `common` as a complementary partner.
        for &hash in &literal_hashes {
            let posting = self.postings.entry((new_len, whole ^ hash)).or_default();
            if posting.len() > 32 {
                posting.retain(|&id| self.slots.get(id).is_some_and(|slot| slot.alive));
            }
            for &other_id in posting.iter() {
                if let Some(other) = self.slots.get(other_id)
                    && other.alive
                    && other.row.literals < common
                {
                    self.pending.insert(other.row.literals.clone());
                }
            }
            posting.push(new_id);
        }
        self.live.insert(common.clone(), new_id);
        self.pending.insert(common.clone());
        self.slots.push(RowSlot {
            row: Disjunct::new(common, mask),
            alive: true,
            whole,
            literal_hashes,
        });
    }
}

fn minimize_ranked_disjunction<T: Clone + Ord + Hash>(
    keys: Vec<Vec<T>>,
    are_complementary: impl Copy + Fn(&T, &T) -> bool,
    mask: impl Copy + Fn(&[T]) -> Option<u128>,
) -> Vec<Vec<T>> {
    debug_assert!(keys.iter().all(|key| {
        key.windows(2)
            .all(|pair| matches!(pair, [left, right] if left < right))
    }));
    let mut initial = keys
        .into_iter()
        .map(|key| Disjunct::new(key, mask))
        .collect::<Vec<_>>();
    initial.sort_by(|left, right| left.literals.cmp(&right.literals));
    initial.dedup_by(|left, right| left.literals == right.literals);
    if tracing::enabled!(tracing::Level::DEBUG) {
        tracing::Span::current().record(
            "masked",
            initial.iter().filter(|row| row.mask.is_some()).count(),
        );
    }

    // Incrementally maintain leave-one-out postings and a sorted set of unchecked rows
    // so each resolution touches only its O(L) neighbors instead of re-indexing all N rows.
    let mut index = ResolutionIndex::new(initial);
    let mut candidates = Vec::new();
    while let Some(left_literals) = index.pending.pop_first() {
        let Some(&left_id) = index.live.get(&left_literals) else {
            continue;
        };
        if let Some((right_id, common)) =
            index.find_partner(left_id, are_complementary, &mut candidates)
        {
            index.record_resolution(left_id, &left_literals, right_id, common, mask);
        }
    }

    let mut survivors = index
        .live
        .into_values()
        .filter_map(|id| index.slots.get(id).map(|slot| slot.row.clone()))
        .collect::<Vec<_>>();
    survivors.sort_by(|left, right| left.literals.cmp(&right.literals));
    let absorbed = subsumed_disjuncts(&survivors);
    survivors
        .into_iter()
        .zip(absorbed)
        .filter_map(|(row, absorbed)| (!absorbed).then_some(row.literals))
        .collect()
}

fn subsumed_disjuncts<T: Ord + Hash>(keys: &[Disjunct<T>]) -> Vec<bool> {
    let mut absorbed = vec![false; keys.len()];
    let Some(first) = keys.first() else {
        return absorbed;
    };
    if first.literals.is_empty() {
        if let Some((_, tail)) = absorbed.split_first_mut() {
            tail.fill(true);
        }
        return absorbed;
    }
    if keys
        .iter()
        .all(|row| row.literals.len() == first.literals.len())
    {
        return absorbed;
    }

    let mut counts = ahash::AHashMap::<&T, usize>::new();
    for literal in keys.iter().flat_map(|row| &row.literals) {
        *counts.entry(literal).or_default() += 1;
    }
    let mut by_size = keys.iter().enumerate().collect::<Vec<_>>();
    by_size.sort_by_key(|(_, row)| row.literals.len());
    let mut postings = ahash::AHashMap::<&T, Vec<&Disjunct<T>>>::new();
    for (index, candidate) in by_size {
        let found_subset = candidate
            .literals
            .iter()
            .filter_map(|literal| postings.get(literal))
            .flatten()
            .any(|other| {
                other.literals.len() < candidate.literals.len()
                    && match (other.mask, candidate.mask) {
                        (Some(subset), Some(superset)) => subset & superset == subset,
                        _ => key_is_strict_subset_by(&other.literals, &candidate.literals),
                    }
            });
        if let Some(slot) = absorbed.get_mut(index) {
            *slot = found_subset;
        }
        // A retained term can subsume only rows that contain its least common literal.
        if !found_subset
            && let Some(pivot) = candidate
                .literals
                .iter()
                .min_by_key(|literal| counts.get(*literal))
        {
            postings.entry(pivot).or_default().push(candidate);
        }
    }
    absorbed
}

fn truthy_literal(guard: &ConditionalGuard) -> Option<(&ValuesPath, bool)> {
    if let ConditionalGuard::Truthy { path } = guard {
        Some((path, true))
    } else {
        negated_truthy_path(guard).map(|path| (path, false))
    }
}

struct SharedResolution {
    left: usize,
    right: usize,
    common: GuardConjunction,
}

#[expect(
    clippy::mutable_key_type,
    reason = "the prefix cache only memoizes a canonical view of immutable conjunction guards"
)]
fn find_shared_resolution(
    rows: &[GuardConjunction],
    eligible: &BTreeSet<GuardConjunction>,
    resolvable: &BTreeSet<ValuesPath>,
) -> Option<SharedResolution> {
    for row in eligible {
        let Ok(left) = rows.binary_search(row) else {
            continue;
        };
        let mut first = None;
        for guard in row {
            let Some((path, positive)) = truthy_literal(guard) else {
                continue;
            };
            if !resolvable.contains(path) {
                continue;
            }
            let positive_guard = ConditionalGuard::Truthy { path: path.clone() };
            let complement = if positive {
                ConditionalGuard::Not(std::sync::Arc::new(positive_guard))
            } else {
                positive_guard
            };
            let mut candidate = row.without(guard);
            candidate.push(complement);
            candidate.canonicalize();
            if candidate.len() != row.len() {
                continue;
            }
            let Ok(right) = rows.binary_search(&candidate) else {
                continue;
            };
            if right > left
                && first
                    .as_ref()
                    .is_none_or(|old: &SharedResolution| right < old.right)
            {
                first = Some(SharedResolution {
                    left,
                    right,
                    common: row.without(guard),
                });
            }
        }
        if first.is_some() {
            return first;
        }
    }
    None
}

/// Preserves the existing first complementary pair while keeping branch prefixes shared.
#[tracing::instrument(skip_all, fields(alternatives = rows.len(), retained = tracing::field::Empty))]
pub(crate) fn minimize_shared_guard_disjunction(
    mut rows: Vec<GuardConjunction>,
) -> Vec<GuardConjunction> {
    for row in &mut rows {
        row.canonicalize();
    }
    rows.sort();
    rows.dedup();
    let mut positive = BTreeSet::new();
    let mut negative = BTreeSet::new();
    for guard in rows.iter().flat_map(GuardConjunction::iter) {
        if let Some((path, taken)) = truthy_literal(guard) {
            if taken {
                positive.insert(path.clone());
            } else {
                negative.insert(path.clone());
            }
        }
    }
    // Resolution only removes literals, so a missing complement cannot appear later.
    let resolvable = positive
        .intersection(&negative)
        .cloned()
        .collect::<BTreeSet<_>>();
    let eligible_row = |row: &GuardConjunction| {
        row.iter()
            .any(|guard| truthy_literal(guard).is_some_and(|(path, _)| resolvable.contains(path)))
    };
    #[expect(
        clippy::mutable_key_type,
        reason = "the prefix cache only memoizes a canonical view of immutable conjunction guards"
    )]
    let mut eligible = if resolvable.is_empty() {
        BTreeSet::new()
    } else {
        rows.iter()
            .filter(|row| eligible_row(row))
            .cloned()
            .collect()
    };
    while let Some(SharedResolution {
        left,
        right,
        common,
    }) = find_shared_resolution(&rows, &eligible, &resolvable)
    {
        if let Some(row) = rows.get(right) {
            eligible.remove(row);
        }
        rows.remove(right);
        if let Some(row) = rows.get(left) {
            eligible.remove(row);
        }
        rows.remove(left);
        if let Err(index) = rows.binary_search(&common) {
            if eligible_row(&common) {
                eligible.insert(common.clone());
            }
            rows.insert(index, common);
        }
    }
    let retained = shared_absorption(&rows).unwrap_or_else(|| {
        rows.iter()
            .map(|row| {
                !rows
                    .iter()
                    .any(|subset| subset.len() < row.len() && subset.is_subset_of(row))
            })
            .collect()
    });
    let rows = rows
        .into_iter()
        .zip(retained)
        .filter_map(|(row, keep)| keep.then_some(row))
        .collect::<Vec<_>>();
    tracing::Span::current().record("retained", rows.len());
    rows
}

#[derive(Default)]
struct ExtraGuardNode<'a> {
    terminal: bool,
    children: BTreeMap<&'a ConditionalGuard, usize>,
}

struct ExtraGuardIndex<'a> {
    nodes: Vec<ExtraGuardNode<'a>>,
}

impl<'a> ExtraGuardIndex<'a> {
    fn new() -> Self {
        Self {
            nodes: vec![ExtraGuardNode::default()],
        }
    }

    fn insert(&mut self, guards: &'a [ConditionalGuard]) -> Option<()> {
        let mut current = 0;
        for guard in guards {
            let child = self.nodes.get(current)?.children.get(guard).copied();
            current = if let Some(child) = child {
                child
            } else {
                let child = self.nodes.len();
                self.nodes.push(ExtraGuardNode::default());
                self.nodes.get_mut(current)?.children.insert(guard, child);
                child
            };
        }
        self.nodes.get_mut(current)?.terminal = true;
        Some(())
    }

    fn has_strict_subset(&self, guards: &[&ConditionalGuard]) -> Option<bool> {
        struct Search {
            node: usize,
            start: usize,
            chosen: usize,
        }
        let mut pending = vec![Search {
            node: 0,
            start: 0,
            chosen: 0,
        }];
        while let Some(Search {
            node,
            start,
            chosen,
        }) = pending.pop()
        {
            let node = self.nodes.get(node)?;
            if node.terminal && chosen < guards.len() {
                return Some(true);
            }
            if chosen + 1 >= guards.len() {
                continue;
            }
            for (index, guard) in guards.iter().enumerate().skip(start) {
                if let Some(child) = node.children.get(guard) {
                    pending.push(Search {
                        node: *child,
                        start: index + 1,
                        chosen: chosen + 1,
                    });
                }
            }
        }
        Some(false)
    }
}

struct PrefixRows<'a> {
    prefix: std::sync::Arc<Vec<ConditionalGuard>>,
    rows: Vec<usize>,
    extras: ExtraGuardIndex<'a>,
    min_extra: usize,
    max_extra: usize,
}

// Every row is its prefix union its extras, so only extras need a subset index.
// Prefix differences are shared by all rows in a group rather than recomputed per pair.
fn shared_absorption(rows: &[GuardConjunction]) -> Option<Vec<bool>> {
    let width = rows.first()?.len();
    if rows.iter().all(|row| row.len() == width) {
        return Some(vec![true; rows.len()]);
    }
    #[expect(
        clippy::mutable_key_type,
        reason = "prefix ordering reads immutable guards and ignores the cached canonical view"
    )]
    let mut groups = BTreeMap::<GuardPrefix, PrefixRows<'_>>::new();
    for (index, row) in rows.iter().enumerate() {
        let (prefix, extras) = row.canonical_components()?;
        let group = groups.entry(prefix.clone()).or_insert_with(|| PrefixRows {
            prefix: prefix.canonical(),
            rows: Vec::new(),
            extras: ExtraGuardIndex::new(),
            min_extra: usize::MAX,
            max_extra: 0,
        });
        group.rows.push(index);
        group.extras.insert(extras)?;
        group.min_extra = group.min_extra.min(extras.len());
        group.max_extra = group.max_extra.max(extras.len());
    }
    let mut by_width = BTreeMap::<usize, Vec<&PrefixRows<'_>>>::new();
    for group in groups.values() {
        by_width
            .entry(group.prefix.len() + group.min_extra)
            .or_default()
            .push(group);
    }
    let mut retained = vec![true; rows.len()];
    for target in groups.values() {
        let sources = by_width
            .range(..target.prefix.len() + target.max_extra)
            .flat_map(|(_, groups)| groups.iter().copied())
            .filter_map(|source| {
                let missing = source
                    .prefix
                    .iter()
                    .filter(|guard| target.prefix.binary_search(guard).is_err())
                    .collect::<Vec<_>>();
                (missing.len() <= target.max_extra).then_some((source, missing))
            })
            .collect::<Vec<_>>();
        for index in &target.rows {
            let row = rows.get(*index)?;
            let (_, target_extras) = row.canonical_components()?;
            for (source, missing) in &sources {
                let Some(available_len) = row.len().checked_sub(source.prefix.len()) else {
                    continue;
                };
                if source.min_extra >= available_len
                    || missing
                        .iter()
                        .any(|guard| target_extras.binary_search(guard).is_err())
                {
                    continue;
                }
                let available = if std::ptr::eq(*source, target) {
                    target_extras.iter().collect::<Vec<_>>()
                } else {
                    row.iter()
                        .filter(|guard| source.prefix.binary_search(guard).is_err())
                        .collect::<Vec<_>>()
                };
                if source.extras.has_strict_subset(&available)? {
                    *retained.get_mut(*index)? = false;
                    break;
                }
            }
        }
    }
    Some(retained)
}
