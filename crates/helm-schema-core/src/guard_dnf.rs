use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, LazyLock};

use ahash::AHashMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::guard_algebra::minimize_disjunction_by;
use crate::{ApproximationRole, ConditionalGuard, Conjunction, Guard, Predicate, PredicateKind};

#[derive(Default)]
struct DnfHasher(u64);

impl Hasher for DnfHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        }
    }

    #[inline]
    fn write_u64(&mut self, value: u64) {
        self.0 = (self.0 ^ value).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        self.0 ^= self.0 >> 32;
    }

    #[inline]
    fn write_usize(&mut self, value: usize) {
        self.write_u64(u64::try_from(value).unwrap_or(u64::MAX));
    }
}

fn hash_disjuncts(disjuncts: &BTreeSet<BTreeSet<Predicate>>) -> u64 {
    let mut hasher = DnfHasher(0x517c_c1b7_2722_0a95);
    hasher.write_usize(disjuncts.len());
    for conjunction in disjuncts {
        hasher.write_usize(conjunction.len());
        for predicate in conjunction {
            predicate.hash(&mut hasher);
        }
    }
    hasher.finish()
}

#[derive(Clone, Debug)]
struct GuardDnfInner {
    disjuncts: BTreeSet<BTreeSet<Predicate>>,
    hash: u64,
}

impl GuardDnfInner {
    fn new(disjuncts: BTreeSet<BTreeSet<Predicate>>) -> Self {
        let hash = hash_disjuncts(&disjuncts);
        Self { disjuncts, hash }
    }
}

static UNCONDITIONAL_DNF: LazyLock<Arc<GuardDnfInner>> =
    LazyLock::new(|| Arc::new(GuardDnfInner::new(BTreeSet::from([BTreeSet::new()]))));

static NEVER_DNF: LazyLock<Arc<GuardDnfInner>> =
    LazyLock::new(|| Arc::new(GuardDnfInner::new(BTreeSet::new())));

/// Disjunction of conjunctions of typed predicates.
///
/// Construction removes impossible conjunctions and normalizes exact
/// complementary resolution, absorption, and deduplication.
#[derive(Clone, Debug)]
pub struct GuardDnf(Arc<GuardDnfInner>);

impl PartialEq for GuardDnf {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
            || (self.0.hash == other.0.hash && self.0.disjuncts == other.0.disjuncts)
    }
}

impl Eq for GuardDnf {}

impl Hash for GuardDnf {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(self.0.hash);
    }
}

impl PartialOrd for GuardDnf {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for GuardDnf {
    fn cmp(&self, other: &Self) -> Ordering {
        if Arc::ptr_eq(&self.0, &other.0) {
            Ordering::Equal
        } else {
            self.0.disjuncts.cmp(&other.0.disjuncts)
        }
    }
}

impl Default for GuardDnf {
    fn default() -> Self {
        Self::unconditional()
    }
}

impl GuardDnf {
    /// Returns the formula that accepts every input.
    #[must_use]
    pub fn unconditional() -> Self {
        Self(Arc::clone(&UNCONDITIONAL_DNF))
    }

    /// Returns the formula that accepts no input.
    #[must_use]
    pub fn never() -> Self {
        Self(Arc::clone(&NEVER_DNF))
    }

    /// Builds a normalized DNF from one predicate conjunction.
    #[must_use]
    pub fn from_conjunction(predicates: impl IntoIterator<Item = Predicate>) -> Self {
        Self::from_disjunction([predicates])
    }

    /// Builds a normalized DNF from one guard conjunction.
    #[must_use]
    pub fn from_guards(guards: impl IntoIterator<Item = Guard>) -> Self {
        Self::from_conjunction(guards.into_iter().map(Predicate::from))
    }

    /// Builds a normalized DNF from guard conjunction alternatives.
    #[must_use]
    pub fn from_guard_disjunction(
        conjunctions: impl IntoIterator<Item = impl IntoIterator<Item = Guard>>,
    ) -> Self {
        Self::from_disjunction(
            conjunctions
                .into_iter()
                .map(|guards| guards.into_iter().map(Predicate::from)),
        )
    }

    /// Canonicalizes a disjunction of conditional-guard conjunctions.
    #[must_use]
    #[tracing::instrument(skip_all, fields(alternatives = tracing::field::Empty))]
    pub fn normalize_conditional_guard_disjunction(
        conjunctions: impl IntoIterator<Item = impl IntoIterator<Item = ConditionalGuard>>,
    ) -> Vec<Vec<ConditionalGuard>> {
        let keys = conjunctions
            .into_iter()
            .map(|conjunction| {
                let mut key = conjunction.into_iter().collect::<Vec<_>>();
                key.sort();
                key.dedup();
                key
            })
            .collect::<Vec<_>>();
        tracing::Span::current().record("alternatives", keys.len());
        crate::guard_algebra::minimize_conditional_guard_disjunction(keys)
    }

    /// Normalizes guard rows while retaining shared branch prefixes.
    ///
    /// Each input row is canonicalized, including its nested Boolean guards.
    #[must_use]
    pub fn normalize_shared_conditional_guard_disjunction(
        conjunctions: impl IntoIterator<Item = crate::GuardConjunction>,
    ) -> Vec<crate::GuardConjunction> {
        crate::guard_algebra::minimize_shared_guard_disjunction(conjunctions.into_iter().collect())
    }

    /// Builds and minimizes a DNF from predicate conjunction alternatives.
    #[tracing::instrument(skip_all, level = "debug")]
    #[must_use]
    pub fn from_disjunction(
        conjunctions: impl IntoIterator<Item = impl IntoIterator<Item = Predicate>>,
    ) -> Self {
        Self::from_keys(normalize_disjunction(conjunctions))
    }

    /// Unions conditions that were normalized before their evidence was grouped.
    #[must_use]
    pub fn union_all<'a>(conditions: impl IntoIterator<Item = &'a Self>) -> Self {
        let mut conditions = conditions.into_iter();
        let Some(first) = conditions.next() else {
            return Self::never();
        };
        let Some(second) = conditions.next() else {
            return first.clone();
        };
        let keys = [first, second]
            .into_iter()
            .chain(conditions)
            .flat_map(|condition| condition.0.disjuncts.iter())
            .map(|term| term.iter().cloned().collect())
            .collect();
        Self::from_keys(minimize_predicate_disjunction(keys))
    }

    fn from_keys(keys: Vec<Vec<Predicate>>) -> Self {
        if keys.is_empty() {
            return Self::never();
        }
        if keys.len() == 1 && keys.first().is_some_and(Vec::is_empty) {
            return Self::unconditional();
        }
        let disjuncts: BTreeSet<BTreeSet<Predicate>> = keys
            .into_iter()
            .map(|key| key.into_iter().collect())
            .collect();
        Self(Arc::new(GuardDnfInner::new(disjuncts)))
    }

    /// Reports whether the formula accepts every input.
    #[must_use]
    pub fn is_unconditional(&self) -> bool {
        self.0.disjuncts.first().is_some_and(BTreeSet::is_empty)
    }

    /// Reports whether the formula accepts no input.
    #[must_use]
    pub fn is_never(&self) -> bool {
        self.0.disjuncts.is_empty()
    }

    /// Returns normalized predicate conjunctions in stable order.
    #[must_use]
    pub fn disjuncts(&self) -> &BTreeSet<BTreeSet<Predicate>> {
        &self.0.disjuncts
    }

    /// Projects each predicate conjunction into serializable contract guards.
    #[must_use]
    pub fn guard_conjunctions(&self) -> Vec<Vec<Guard>> {
        let mut seen = BTreeSet::new();
        let mut projected = Vec::new();
        for conjunction in &self.0.disjuncts {
            // Approximate predicates remain in the in-memory DNF consumed by
            // schema inference, where they force abstention. The serialized
            // inspection format cannot represent them, but it can retain the
            // exact ambient guards that still explain where the row lives.
            let mut guards =
                Predicate::contract_guard_stack(&conjunction.iter().cloned().collect::<Vec<_>>());
            Guard::canonicalize_all(&mut guards);
            if seen.insert(guards.clone()) {
                projected.push(guards);
            }
        }
        projected
    }

    /// Returns the sole projected guard conjunction, if exactly one exists.
    #[must_use]
    pub fn single_guard_conjunction(&self) -> Option<Vec<Guard>> {
        let [guards] = self.guard_conjunctions().try_into().ok()?;
        Some(guards)
    }

    /// Returns the conjunction of this formula and `other`.
    #[must_use]
    pub fn conjoined(&self, other: &Self) -> Self {
        Self::from_disjunction(self.0.disjuncts.iter().flat_map(|left| {
            other.0.disjuncts.iter().map(|right| {
                left.iter()
                    .chain(right)
                    .cloned()
                    .collect::<Vec<Predicate>>()
            })
        }))
    }

    /// Conjoins this formula with one guard conjunction.
    #[must_use]
    pub fn conjoined_with_guards(&self, guards: impl IntoIterator<Item = Guard>) -> Self {
        self.conjoined(&Self::from_guards(guards))
    }

    /// Union conditions after their evidence payloads are known to be equal,
    /// re-normalizing so duplicate and subsumed disjuncts are absorbed.
    pub fn union_absorbing(&mut self, other: Self) {
        if Arc::ptr_eq(&self.0, &other.0) || other.is_never() || self.is_unconditional() {
            return;
        }
        if self.is_never() {
            *self = other;
            return;
        }
        if other.is_unconditional() {
            *self = Self::unconditional();
            return;
        }
        if other.0.disjuncts.len() == 1
            && let Some(incoming) = other.0.disjuncts.first()
            && !incoming.iter().any(Predicate::contains_approximation)
            && !self
                .0
                .disjuncts
                .iter()
                .any(|existing| conjunctions_resolve_complementary(existing, incoming))
        {
            if self
                .0
                .disjuncts
                .iter()
                .any(|existing| existing.is_subset(incoming))
            {
                return;
            }
            let incoming = incoming.clone();
            let inner = Arc::make_mut(&mut self.0);
            inner
                .disjuncts
                .retain(|existing| !incoming.is_subset(existing));
            inner.disjuncts.insert(incoming);
            inner.hash = hash_disjuncts(&inner.disjuncts);
            return;
        }
        let other_disjuncts = Arc::unwrap_or_clone(other.0).disjuncts;
        let current = std::mem::replace(&mut self.0, Arc::clone(&NEVER_DNF));
        let keys = Arc::unwrap_or_clone(current)
            .disjuncts
            .into_iter()
            .chain(other_disjuncts)
            .filter_map(|conjunction| {
                // Resolution only removes literals. A smaller conjunction can fit a
                // previously exhausted implication proof for an approximation.
                if conjunction.iter().any(|predicate| {
                    matches!(
                        predicate.kind(),
                        PredicateKind::Approximate {
                            sound_subset: Some(_),
                            ..
                        }
                    )
                }) {
                    normalize_conjunction(conjunction)
                } else {
                    Some(conjunction.into_iter().collect())
                }
            })
            .collect::<Vec<_>>();
        *self = Self::from_keys(minimize_predicate_disjunction(keys));
    }

    /// Rewrites every values path and re-normalizes the formula.
    pub fn map_value_paths<F>(&mut self, map: &mut F)
    where
        F: FnMut(crate::ValuesPath) -> crate::ValuesPath,
    {
        self.map_paths(map, false, None);
    }

    /// Rewrites paths with a deterministic mapping, visiting shared predicate nodes once.
    pub fn map_value_paths_shared<F>(&mut self, map: &mut F)
    where
        F: FnMut(crate::ValuesPath) -> crate::ValuesPath,
    {
        let mut cache = crate::PredicateMapping::default();
        self.map_paths(map, true, Some(&mut cache));
    }

    /// Rewrites paths with a deterministic mapping, sharing rewritten predicates across calls via `cache`.
    pub fn map_value_paths_shared_in<F>(&mut self, map: &mut F, cache: &mut crate::PredicateMapping)
    where
        F: FnMut(crate::ValuesPath) -> crate::ValuesPath,
    {
        self.map_paths(map, true, Some(cache));
    }

    fn map_paths<F>(
        &mut self,
        map: &mut F,
        shared: bool,
        mut cache: Option<&mut crate::PredicateMapping>,
    ) where
        F: FnMut(crate::ValuesPath) -> crate::ValuesPath,
    {
        if self.is_never() || self.is_unconditional() {
            return;
        }
        let mut local_cache;
        let mut active_cache = if shared {
            if let Some(existing) = cache.take() {
                Some(existing)
            } else {
                local_cache = crate::PredicateMapping::default();
                Some(&mut local_cache)
            }
        } else {
            None
        };
        let mut mapped_disjuncts: Option<Vec<Vec<Predicate>>> = None;
        for (conj_index, conjunction) in self.0.disjuncts.iter().enumerate() {
            let mut mapped_conj: Option<Vec<Predicate>> = None;
            for (pred_index, predicate) in conjunction.iter().enumerate() {
                let (mapped, changed) = match active_cache.as_deref_mut() {
                    Some(mapping) => {
                        let mapped = predicate.map_value_paths_shared_in(map, mapping);
                        let changed = !mapped.ptr_eq(predicate);
                        (mapped, changed)
                    }
                    None => predicate.map_paths_changed(map, None),
                };
                if changed {
                    let vec = mapped_conj.get_or_insert_with(|| {
                        let mut prefix = Vec::with_capacity(conjunction.len());
                        prefix.extend(conjunction.iter().take(pred_index).cloned());
                        prefix
                    });
                    vec.push(mapped);
                } else if let Some(vec) = &mut mapped_conj {
                    vec.push(mapped);
                }
            }
            if let Some(conj) = mapped_conj {
                let disj = mapped_disjuncts.get_or_insert_with(|| {
                    let mut prefix = Vec::with_capacity(self.0.disjuncts.len());
                    for prev in self.0.disjuncts.iter().take(conj_index) {
                        prefix.push(prev.iter().cloned().collect());
                    }
                    prefix
                });
                disj.push(conj);
            } else if let Some(disj) = &mut mapped_disjuncts {
                disj.push(conjunction.iter().cloned().collect());
            }
        }
        if let Some(disjuncts) = mapped_disjuncts {
            *self = Self::from_disjunction(disjuncts);
        }
    }
}

fn conjunctions_resolve_complementary(
    left: &BTreeSet<Predicate>,
    right: &BTreeSet<Predicate>,
) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut left_difference = left.difference(right);
    let Some(left_extra) = left_difference.next() else {
        return false;
    };
    if left_difference.next().is_some() {
        return false;
    }
    let mut right_difference = right.difference(left);
    let Some(right_extra) = right_difference.next() else {
        return false;
    };
    right_difference.next().is_none() && predicates_are_complementary(left_extra, right_extra)
}

impl Serialize for GuardDnf {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        self.guard_conjunctions().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for GuardDnf {
    /// Reconstructs only the public guard projection written by `Serialize`.
    /// Opaque predicate details are deliberately not a round-trip wire format.
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let conjunctions = Vec::<Vec<Guard>>::deserialize(deserializer)?;
        Ok(Self::from_guard_disjunction(conjunctions))
    }
}

// The minimizer preserves sorted, unique literals and rows, including their original nodes.
pub(crate) fn normalize_disjunction(
    conjunctions: impl IntoIterator<Item = impl IntoIterator<Item = Predicate>>,
) -> Vec<Vec<Predicate>> {
    let (disjunction, _) = normalize_disjunction_reporting_drops(conjunctions);
    disjunction
}

pub(crate) fn normalize_disjunction_reporting_drops(
    conjunctions: impl IntoIterator<Item = impl IntoIterator<Item = Predicate>>,
) -> (Vec<Vec<Predicate>>, bool) {
    let mut dropped_any = false;
    let keys = conjunctions
        .into_iter()
        .filter_map(|conjunction| {
            let normalized = normalize_conjunction(conjunction);
            if normalized.is_none() {
                dropped_any = true;
            }
            normalized
        })
        .collect::<Vec<_>>();
    (minimize_predicate_disjunction(keys), dropped_any)
}

fn is_subset_sorted(subset: &[Predicate], superset: &[Predicate]) -> bool {
    subset.len() <= superset.len()
        && subset
            .iter()
            .all(|item| superset.binary_search(item).is_ok())
}

fn minimize_predicate_disjunction(keys: Vec<Vec<Predicate>>) -> Vec<Vec<Predicate>> {
    const MAX_ROUNDS: usize = 8;
    const MAX_CONSENSUS_DISJUNCTS: usize = 64;

    let mut minimized = minimize_disjunction_by(keys, predicates_are_complementary);
    if minimized.len() < 2
        || !minimized
            .iter()
            .flatten()
            .any(Predicate::contains_approximation)
    {
        return minimized;
    }
    // Consensus over complementary approximate literals
    // (`(A ∧ X) ∨ (¬A ∧ Y) ≡ (A ∧ X) ∨ (¬A ∧ Y) ∨ (X ∧ Y)`):
    // logically equivalent, and recovers exact guards that hold regardless of an inexact branch.
    for _ in 0..MAX_ROUNDS {
        let literals: BTreeSet<&Predicate> = minimized
            .iter()
            .flatten()
            .filter(|literal| literal.contains_approximation())
            .collect();
        let mut opposites = Vec::new();
        for choice in literals
            .iter()
            .copied()
            .filter(|literal| is_output_choice(literal))
        {
            for opposite in literals.iter().copied() {
                if predicates_are_complementary(choice, opposite) {
                    opposites.push((choice.clone(), opposite.clone()));
                }
            }
        }
        if opposites.is_empty() {
            break;
        }
        let mut added = Vec::new();
        'outer: for (choice, opposite) in &opposites {
            let pos_rows: Vec<&Vec<Predicate>> = minimized
                .iter()
                .filter(|row| row.binary_search(choice).is_ok())
                .collect();
            let neg_rows: Vec<&Vec<Predicate>> = minimized
                .iter()
                .filter(|row| row.binary_search(opposite).is_ok())
                .collect();
            for pos in &pos_rows {
                for neg in &neg_rows {
                    let combined = pos
                        .iter()
                        .filter(|lit| *lit != choice)
                        .chain(neg.iter().filter(|lit| *lit != opposite))
                        .cloned();
                    let Some(resolved) = normalize_conjunction(combined) else {
                        continue;
                    };
                    let already_covered = minimized
                        .iter()
                        .chain(added.iter())
                        .any(|existing| is_subset_sorted(existing, &resolved));
                    if !already_covered {
                        added.push(resolved);
                        if minimized.len() + added.len() >= MAX_CONSENSUS_DISJUNCTS {
                            break 'outer;
                        }
                    }
                }
            }
        }
        if added.is_empty() {
            break;
        }
        minimized.extend(added);
        minimized = minimize_disjunction_by(minimized, predicates_are_complementary);
    }
    minimized
}

#[tracing::instrument(skip_all, level = "debug")]
fn normalize_conjunction(
    predicates: impl IntoIterator<Item = Predicate>,
) -> Option<Vec<Predicate>> {
    let predicates = Conjunction::new(predicates).into_vec();
    // `Conjunction::new` returns strictly sorted, deduplicated predicates with
    // `True` and nested `And` already eliminated, so a `Vec` preserves canonical order.
    let mut normalized: Vec<Predicate> = Vec::with_capacity(predicates.len());
    let mut typed_or_eq_guards: Vec<usize> = Vec::new();
    let mut negated: AHashMap<Predicate, Predicate> = AHashMap::new();
    let mut paths: AHashMap<crate::ValuesPath, Vec<usize>> = AHashMap::new();
    let indexed = predicates.len() >= 32;
    let mut has_or = false;
    let mut has_approx_subset = false;
    for predicate in predicates {
        match predicate.kind() {
            PredicateKind::False => return None,
            PredicateKind::Or(predicates) if disjunction_is_tautology(predicates) => continue,
            _ => {}
        }
        let contradictory = predicate_contradicts_normalized(
            &predicate,
            &normalized,
            &typed_or_eq_guards,
            &negated,
            &paths,
            indexed,
        );
        if contradictory {
            return None;
        }
        let next_index = normalized.len();
        match predicate.kind() {
            PredicateKind::Guard(guard) if guard_can_contradict_guard(guard) => {
                if indexed {
                    for path in guard.value_paths() {
                        paths.entry(path).or_default().push(next_index);
                    }
                } else {
                    typed_or_eq_guards.push(next_index);
                }
            }
            PredicateKind::Not(inner) => {
                // Only `And`/`Or` or nested `Not` can sort after `Not(inner)`.
                if matches!(
                    inner.kind(),
                    PredicateKind::Not(_) | PredicateKind::And(_) | PredicateKind::Or(_)
                ) {
                    negated.insert(inner.clone(), predicate.clone());
                }
            }
            PredicateKind::Or(_) => {
                has_or = true;
            }
            PredicateKind::Approximate {
                sound_subset: Some(_),
                ..
            } => {
                has_approx_subset = true;
            }
            _ => {}
        }
        normalized.push(predicate);
    }
    if has_or {
        let absorbed: Vec<Predicate> = normalized
            .iter()
            .filter(|predicate| match predicate.kind() {
                PredicateKind::Or(alternatives) => alternatives
                    .iter()
                    .any(|alternative| normalized.binary_search(alternative).is_ok()),
                _ => false,
            })
            .cloned()
            .collect();
        if !absorbed.is_empty() {
            normalized.retain(|predicate| absorbed.binary_search(predicate).is_err());
        }
    }
    if has_approx_subset {
        drop_implied_approximations(&mut normalized);
    }
    Some(normalized)
}

fn guard_can_contradict_guard(guard: &Guard) -> bool {
    matches!(
        guard,
        Guard::Eq { .. }
            | Guard::NotEq { .. }
            | Guard::MatchesPattern { .. }
            | Guard::TypeIs { .. }
    )
}

fn predicate_contradicts_normalized(
    predicate: &Predicate,
    normalized: &[Predicate],
    typed_or_eq_guards: &[usize],
    negated: &AHashMap<Predicate, Predicate>,
    paths: &AHashMap<crate::ValuesPath, Vec<usize>>,
    indexed: bool,
) -> bool {
    // Contradictions require structural complements (`Not`) or guards from
    // `{Eq, NotEq, MatchesPattern, TypeIs}` on a shared values path.
    // Because `predicates` is sorted by `predicate_kind_rank` (`Guard` < `Not` < `Or`),
    // a `Guard` never sees a `Not` before it, and only typed/eq guards can contradict
    // earlier guards.
    match predicate.kind() {
        PredicateKind::Guard(guard) => {
            if !guard_can_contradict_guard(guard) {
                return false;
            }
            if indexed {
                guard.value_paths().iter().any(|path| {
                    paths.get(path).is_some_and(|indices| {
                        indices.iter().any(|&index| {
                            normalized
                                .get(index)
                                .is_some_and(|other| predicates_are_contradictory(predicate, other))
                        })
                    })
                })
            } else {
                typed_or_eq_guards.iter().any(|&index| {
                    normalized
                        .get(index)
                        .is_some_and(|other| predicates_are_contradictory(predicate, other))
                })
            }
        }
        PredicateKind::Not(inner) => {
            normalized
                .binary_search(inner)
                .ok()
                .and_then(|index| normalized.get(index))
                .is_some_and(|other| predicates_are_contradictory(predicate, other))
                || negated
                    .get(predicate)
                    .is_some_and(|other| predicates_are_contradictory(predicate, other))
        }
        _ => negated
            .get(predicate)
            .is_some_and(|other| predicates_are_contradictory(predicate, other)),
    }
}

fn drop_implied_approximations(predicates: &mut Vec<Predicate>) {
    let exact = Predicate::all(
        predicates
            .iter()
            .filter(|predicate| !predicate.contains_approximation())
            .cloned()
            .collect(),
    );
    predicates.retain(|predicate| {
        let PredicateKind::Approximate {
            sound_subset: Some(sound_subset),
            ..
        } = predicate.kind()
        else {
            return true;
        };
        !crate::predicate_bdd::exact_implies(&exact, sound_subset)
    });
}

fn disjunction_is_tautology(predicates: &[Predicate]) -> bool {
    predicates.iter().any(|predicate| {
        predicates
            .iter()
            .any(|other| predicates_are_complementary(predicate, other))
    })
}

fn predicates_are_contradictory(left: &Predicate, right: &Predicate) -> bool {
    if predicates_are_complementary(left, right) {
        return true;
    }

    if matches!(
        (left.kind(), right.kind()),
        (
            PredicateKind::Guard(Guard::Eq {
                path: left_path,
                value: left_value,
            }),
            PredicateKind::Guard(Guard::NotEq {
                path: right_path,
                value: right_value,
            })
        ) | (
            PredicateKind::Guard(Guard::NotEq {
                path: left_path,
                value: left_value,
            }),
            PredicateKind::Guard(Guard::Eq {
                path: right_path,
                value: right_value,
            })
        ) if left_path == right_path && left_value == right_value
    ) {
        return true;
    }

    match (left.kind(), right.kind()) {
        (
            PredicateKind::Guard(Guard::Eq {
                path: left_path,
                value: left_value,
            }),
            PredicateKind::Guard(Guard::Eq {
                path: right_path,
                value: right_value,
            }),
        ) => left_path == right_path && left_value.excludes(right_value),
        (
            PredicateKind::Guard(Guard::MatchesPattern {
                path: pattern_path, ..
            }),
            PredicateKind::Guard(Guard::Eq {
                path: value_path,
                value,
            }),
        )
        | (
            PredicateKind::Guard(Guard::Eq {
                path: value_path,
                value,
            }),
            PredicateKind::Guard(Guard::MatchesPattern {
                path: pattern_path, ..
            }),
        ) => pattern_path == value_path && !matches!(value, crate::GuardValue::String(_)),
        (
            PredicateKind::Guard(Guard::TypeIs {
                path: type_path,
                schema_type,
            }),
            PredicateKind::Guard(Guard::Eq {
                path: value_path,
                value,
            }),
        )
        | (
            PredicateKind::Guard(Guard::Eq {
                path: value_path,
                value,
            }),
            PredicateKind::Guard(Guard::TypeIs {
                path: type_path,
                schema_type,
            }),
        ) => type_path == value_path && value.excludes_type(schema_type),
        _ => false,
    }
}

/// Whether `predicate` is the positive side of an executed output decision, which holds or not
/// wherever the decision runs.
fn is_output_choice(predicate: &Predicate) -> bool {
    matches!(
        predicate.kind(),
        PredicateKind::Approximate {
            marker: _,
            paths: _,
            role: ApproximationRole::OutputBranch,
            sound_subset: None,
        } | PredicateKind::Approximate {
            marker: _,
            paths: _,
            role: ApproximationRole::OutputSide { taken: true },
            sound_subset: _,
        }
    )
}

fn predicates_are_complementary(left: &Predicate, right: &Predicate) -> bool {
    if let (
        PredicateKind::Approximate {
            marker: left_marker,
            paths: _,
            role: ApproximationRole::OutputSide { taken: left_taken },
            sound_subset: _,
        },
        PredicateKind::Approximate {
            marker: right_marker,
            paths: _,
            role: ApproximationRole::OutputSide { taken: right_taken },
            sound_subset: _,
        },
    ) = (left.kind(), right.kind())
    {
        return left_marker == right_marker && left_taken != right_taken;
    }
    if let PredicateKind::Not(negated) = right.kind() {
        return left == negated;
    }
    matches!(left.kind(), PredicateKind::Not(negated) if negated == right)
}

#[cfg(test)]
#[path = "tests/guard_dnf.rs"]
mod tests;
