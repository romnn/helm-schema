use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::fmt;
use std::hash::{BuildHasher, Hash, Hasher};
use std::ops::Deref;
use std::sync::Arc;

use crate::{Guard, GuardValue, ValuesPath};

// Small unfolded formulas bound direct walks without a visited-set allocation.
pub(crate) const DIRECT_WALK_NODES: usize = 32;

/// How an inexact predicate participates in later semantic projection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ApproximationRole {
    /// Ordinary control flow whose exact relation is unavailable.
    #[default]
    Control,
    /// A sound subset identifies when one candidate supplies an expression's
    /// returned value.
    OutputSelection,
    /// One outcome of an executed output decision whose input relation is unknown.
    OutputBranch,
    /// One side of an executed output decision, with a subset of the inputs that select it.
    ///
    /// The same marker with the other side is its opposite.
    OutputSide {
        /// Whether the decision holds on this side.
        taken: bool,
    },
}

/// Borrowed shape of a typed Boolean formula.
#[derive(Clone, Copy, Debug)]
pub enum PredicateKind<'a> {
    /// Formula that holds for every input.
    True,
    /// Formula that holds for no input.
    False,
    /// A control condition whose exact relation could not be lowered.
    ///
    /// The paths remain available for diagnostics and conservative attribution, but consumers
    /// must not turn this marker into a narrowing schema condition.
    Approximate {
        /// Stable description of the expression shape that could not be lowered.
        marker: &'a str,
        /// Values paths mentioned by the unlowerable expression.
        paths: &'a BTreeSet<ValuesPath>,
        /// How later projection can use this approximation.
        role: ApproximationRole,
        /// A predicate that IMPLIES the real condition (a sound subset).
        /// Usable only in POSITIVE polarity where firing less often is safe
        /// — a fail-arm's outer condition — never through a negation, which
        /// would invert the containment.
        sound_subset: Option<&'a Predicate>,
    },
    /// Exactly lowerable atomic guard.
    Guard(&'a Guard),
    /// Logical negation of a predicate.
    Not(&'a Predicate),
    /// Conjunction of every enclosed predicate.
    And(&'a [Predicate]),
    /// Disjunction of the enclosed predicates.
    Or(&'a [Predicate]),
}

/// Typed Boolean formula recovered from template control flow.
#[derive(Clone)]
pub struct Predicate(PredicateStorage);

#[derive(Clone)]
enum PredicateStorage {
    True,
    False,
    Shared(Arc<PredicateNode>),
}

struct PredicateNode {
    kind: PredicateNodeKind,
    structural_hash: u64,
    syntax_size: usize,
    contains_approximation: bool,
    /// True when an `And`/`Or` node's children are already strictly sorted under [`Predicate::cmp`].
    sorted_strict: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum PredicateNodeKind {
    Approximate {
        marker: String,
        paths: BTreeSet<ValuesPath>,
        role: ApproximationRole,
        sound_subset: Option<Predicate>,
    },
    Guard(Arc<Guard>),
    Not(Predicate),
    And(Vec<Predicate>),
    Or(Vec<Predicate>),
}

pub(crate) fn guard_syntax_size(guard: &Guard) -> usize {
    match guard {
        Guard::Or { paths } => paths.len().saturating_add(1),
        Guard::AnyOf { alternatives } => alternatives.iter().fold(1_usize, |size, guards| {
            guards.iter().fold(size.saturating_add(1), |size, guard| {
                size.saturating_add(guard_syntax_size(guard))
            })
        }),
        _ => 1,
    }
}

impl PredicateNode {
    fn new(kind: PredicateNodeKind, sorted_strict: bool) -> Self {
        let structural_hash = if let PredicateNodeKind::Guard(guard) = &kind
            && let Guard::MatchesValue { path, pattern } = guard.as_ref()
        {
            matches_value_guard_structural_hash(path, pattern, &kind)
        } else {
            compute_predicate_node_hash(&kind)
        };
        let contains_approximation = match &kind {
            PredicateNodeKind::Approximate { .. } => true,
            PredicateNodeKind::Guard(_) => false,
            PredicateNodeKind::Not(predicate) => predicate.contains_approximation(),
            PredicateNodeKind::And(predicates) | PredicateNodeKind::Or(predicates) => {
                predicates.iter().any(Predicate::contains_approximation)
            }
        };
        let syntax_size = match &kind {
            PredicateNodeKind::Approximate {
                marker: _,
                paths: _,
                role: _,
                sound_subset,
            } => sound_subset
                .as_ref()
                .map_or(1, |subset| subset.syntax_size().saturating_add(1)),
            PredicateNodeKind::Guard(guard) => guard_syntax_size(guard),
            PredicateNodeKind::Not(predicate) => predicate.syntax_size().saturating_add(1),
            PredicateNodeKind::And(predicates) | PredicateNodeKind::Or(predicates) => {
                predicates.iter().fold(1_usize, |size, predicate| {
                    size.saturating_add(predicate.syntax_size())
                })
            }
        };
        Self {
            kind,
            structural_hash,
            syntax_size,
            contains_approximation,
            sorted_strict,
        }
    }
}

const MAX_CACHED_PATTERN_HASHES: usize = 2_048;

type PatternHashCache = ahash::AHashMap<(ValuesPath, usize), (Arc<crate::ValuePattern>, u64)>;

thread_local! {
    static MATCHES_VALUE_HASHES: std::cell::RefCell<PatternHashCache> =
        std::cell::RefCell::default();
}

fn compute_predicate_node_hash(kind: &PredicateNodeKind) -> u64 {
    let mut hasher = ahash::RandomState::with_seeds(
        0x243f_6a88_85a3_08d3,
        0x1319_8a2e_0370_7344,
        0xa409_3822_299f_31d0,
        0x082e_fa98_ec4e_6c89,
    )
    .build_hasher();
    hash_predicate_node(kind, &mut hasher);
    hasher.finish()
}

fn matches_value_guard_structural_hash(
    path: &ValuesPath,
    pattern: &Arc<crate::ValuePattern>,
    kind: &PredicateNodeKind,
) -> u64 {
    let key = (path.clone(), Arc::as_ptr(pattern).addr());
    if let Some(hash) = MATCHES_VALUE_HASHES.with_borrow(|cache| {
        cache.get(&key).map(|(cached, hash)| {
            debug_assert!(Arc::ptr_eq(cached, pattern));
            *hash
        })
    }) {
        return hash;
    }
    let hash = compute_predicate_node_hash(kind);
    MATCHES_VALUE_HASHES.with_borrow_mut(|cache| {
        if cache.len() >= MAX_CACHED_PATTERN_HASHES {
            cache.clear();
        }
        cache.insert(key, (Arc::clone(pattern), hash));
    });
    hash
}

fn hash_predicate_node(kind: &PredicateNodeKind, hasher: &mut impl Hasher) {
    match kind {
        PredicateNodeKind::Approximate {
            marker,
            paths,
            role,
            sound_subset,
        } => {
            2_u8.hash(hasher);
            marker.hash(hasher);
            paths.hash(hasher);
            role.hash(hasher);
            sound_subset
                .as_ref()
                .map(Predicate::structural_hash)
                .hash(hasher);
        }
        PredicateNodeKind::Guard(guard) => {
            3_u8.hash(hasher);
            guard.hash(hasher);
        }
        PredicateNodeKind::Not(predicate) => {
            4_u8.hash(hasher);
            predicate.structural_hash().hash(hasher);
        }
        PredicateNodeKind::And(predicates) => {
            5_u8.hash(hasher);
            predicates.len().hash(hasher);
            for predicate in predicates {
                predicate.structural_hash().hash(hasher);
            }
        }
        PredicateNodeKind::Or(predicates) => {
            6_u8.hash(hasher);
            predicates.len().hash(hasher);
            for predicate in predicates {
                predicate.structural_hash().hash(hasher);
            }
        }
    }
}

impl Predicate {
    /// Formula that holds for every input.
    #[expect(
        non_upper_case_globals,
        reason = "preserves the former enum constructor API"
    )]
    pub const True: Self = Self(PredicateStorage::True);

    /// Formula that holds for no input.
    #[expect(
        non_upper_case_globals,
        reason = "preserves the former enum constructor API"
    )]
    pub const False: Self = Self(PredicateStorage::False);

    /// Creates a control condition whose exact relation could not be lowered.
    #[must_use]
    #[expect(non_snake_case, reason = "preserves the former enum constructor API")]
    pub fn Approximate(
        marker: String,
        paths: BTreeSet<ValuesPath>,
        role: ApproximationRole,
        sound_subset: Option<Box<Self>>,
    ) -> Self {
        Self::shared(PredicateNodeKind::Approximate {
            marker,
            paths,
            role,
            sound_subset: sound_subset.map(|predicate| *predicate),
        })
    }

    /// Creates an exactly lowerable atomic guard.
    #[must_use]
    #[expect(non_snake_case, reason = "preserves the former enum constructor API")]
    pub fn Guard(guard: Guard) -> Self {
        Self::shared(PredicateNodeKind::Guard(Arc::new(guard)))
    }

    /// Creates the logical negation of a predicate.
    #[must_use]
    #[expect(non_snake_case, reason = "preserves the former enum constructor API")]
    pub fn Not(inner: impl Into<Box<Self>>) -> Self {
        Self::shared(PredicateNodeKind::Not(*inner.into()))
    }

    /// Creates a conjunction of predicates without normalizing it.
    #[must_use]
    #[expect(non_snake_case, reason = "preserves the former enum constructor API")]
    pub fn And(predicates: Vec<Self>) -> Self {
        Self::shared(PredicateNodeKind::And(predicates))
    }

    /// Creates a disjunction of predicates without normalizing it.
    #[must_use]
    #[expect(non_snake_case, reason = "preserves the former enum constructor API")]
    pub fn Or(predicates: Vec<Self>) -> Self {
        Self::shared(PredicateNodeKind::Or(predicates))
    }

    /// Returns the formula's exhaustive borrowed shape.
    #[must_use]
    pub fn kind(&self) -> PredicateKind<'_> {
        match &self.0 {
            PredicateStorage::True => PredicateKind::True,
            PredicateStorage::False => PredicateKind::False,
            PredicateStorage::Shared(node) => match &node.kind {
                PredicateNodeKind::Approximate {
                    marker,
                    paths,
                    role,
                    sound_subset,
                } => PredicateKind::Approximate {
                    marker,
                    paths,
                    role: *role,
                    sound_subset: sound_subset.as_ref(),
                },
                PredicateNodeKind::Guard(guard) => PredicateKind::Guard(guard),
                PredicateNodeKind::Not(inner) => PredicateKind::Not(inner),
                PredicateNodeKind::And(predicates) => PredicateKind::And(predicates),
                PredicateNodeKind::Or(predicates) => PredicateKind::Or(predicates),
            },
        }
    }

    fn shared(kind: PredicateNodeKind) -> Self {
        Self(PredicateStorage::Shared(Arc::new(PredicateNode::new(
            kind, false,
        ))))
    }

    pub(crate) fn and_sorted(predicates: Vec<Self>) -> Self {
        Self(PredicateStorage::Shared(Arc::new(PredicateNode::new(
            PredicateNodeKind::And(predicates),
            true,
        ))))
    }

    pub(crate) fn or_sorted(predicates: Vec<Self>) -> Self {
        Self(PredicateStorage::Shared(Arc::new(PredicateNode::new(
            PredicateNodeKind::Or(predicates),
            true,
        ))))
    }

    pub(crate) fn all_sorted(mut predicates: Vec<Self>) -> Self {
        match predicates.len() {
            0 => Self::True,
            1 => predicates.pop().unwrap_or(Self::True),
            _ => Self::and_sorted(predicates),
        }
    }

    #[inline]
    pub(crate) fn has_sorted_children(&self) -> bool {
        match &self.0 {
            PredicateStorage::True | PredicateStorage::False => true,
            PredicateStorage::Shared(node) => node.sorted_strict,
        }
    }

    /// Identifies this shared node while a copy of the predicate is alive.
    #[must_use]
    pub fn node_id(&self) -> usize {
        match &self.0 {
            PredicateStorage::True => 0,
            PredicateStorage::False => 1,
            PredicateStorage::Shared(node) => Arc::as_ptr(node) as usize,
        }
    }

    /// Copies an atomic guard into a distinct node with identical cached metadata.
    pub(crate) fn fresh_guard_copy(&self) -> Option<Self> {
        let PredicateStorage::Shared(node) = &self.0 else {
            return None;
        };
        let PredicateNode {
            kind,
            structural_hash,
            syntax_size,
            contains_approximation,
            sorted_strict,
        } = node.as_ref();
        let PredicateNodeKind::Guard(guard) = kind else {
            return None;
        };
        Some(Self(PredicateStorage::Shared(Arc::new(PredicateNode {
            kind: PredicateNodeKind::Guard(Arc::clone(guard)),
            structural_hash: *structural_hash,
            syntax_size: *syntax_size,
            contains_approximation: *contains_approximation,
            sorted_strict: *sorted_strict,
        }))))
    }

    pub(crate) fn structural_hash(&self) -> u64 {
        match &self.0 {
            PredicateStorage::True => 0,
            PredicateStorage::False => 1,
            PredicateStorage::Shared(node) => node.structural_hash,
        }
    }
}

impl fmt::Debug for Predicate {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind() {
            PredicateKind::True => formatter.write_str("True"),
            PredicateKind::False => formatter.write_str("False"),
            PredicateKind::Approximate {
                marker,
                paths,
                role,
                sound_subset,
            } => formatter
                .debug_struct("Approximate")
                .field("marker", &marker)
                .field("paths", paths)
                .field("role", &role)
                .field("sound_subset", &sound_subset)
                .finish(),
            PredicateKind::Guard(guard) => formatter.debug_tuple("Guard").field(guard).finish(),
            PredicateKind::Not(inner) => formatter.debug_tuple("Not").field(inner).finish(),
            PredicateKind::And(predicates) => {
                formatter.debug_tuple("And").field(&predicates).finish()
            }
            PredicateKind::Or(predicates) => {
                formatter.debug_tuple("Or").field(&predicates).finish()
            }
        }
    }
}

#[inline]
fn quick_compound_eq(left_children: &[Predicate], right_children: &[Predicate]) -> Option<bool> {
    if left_children.len() != right_children.len() {
        return Some(false);
    }
    let mut all_same_ptr = true;
    for (left_child, right_child) in left_children.iter().zip(right_children) {
        if left_child.node_id() == right_child.node_id() {
            continue;
        }
        if left_child.structural_hash() != right_child.structural_hash()
            || left_child.syntax_size() != right_child.syntax_size()
        {
            return Some(false);
        }
        all_same_ptr = false;
    }
    all_same_ptr.then_some(true)
}

impl PartialEq for Predicate {
    fn eq(&self, other: &Self) -> bool {
        let (left, right) = match (&self.0, &other.0) {
            (PredicateStorage::True, PredicateStorage::True)
            | (PredicateStorage::False, PredicateStorage::False) => return true,
            (PredicateStorage::Shared(left), PredicateStorage::Shared(right)) => (left, right),
            _ => return false,
        };
        if Arc::ptr_eq(left, right) {
            return true;
        }
        if left.structural_hash != right.structural_hash || left.syntax_size != right.syntax_size {
            return false;
        }
        // Short unfolded trees cost less to compare directly than to memoize.
        if left.syntax_size <= DIRECT_WALK_NODES {
            if let (PredicateNodeKind::Guard(left_guard), PredicateNodeKind::Guard(right_guard)) =
                (&left.kind, &right.kind)
            {
                return Arc::ptr_eq(left_guard, right_guard) || left_guard == right_guard;
            }
            return left.kind == right.kind;
        }
        // Wrapper nodes rebuilt around the same shared children (e.g. `Predicate::all`)
        // match or reject in one linear scan without touching the DAG visited set.
        if std::mem::discriminant(&left.kind) == std::mem::discriminant(&right.kind)
            && matches!(
                left.kind,
                PredicateNodeKind::Not(_) | PredicateNodeKind::And(_) | PredicateNodeKind::Or(_)
            )
            && let Some(decided) = quick_compound_eq(self.children(), other.children())
        {
            return decided;
        }
        let mut visited = EqVisited::take();
        let mut pending = Vec::with_capacity(16);
        pending.push(PredicatePair {
            left: self,
            right: other,
        });
        while let Some(PredicatePair { left, right }) = pending.pop() {
            if left.node_id() == right.node_id() {
                continue;
            }
            if left.structural_hash() != right.structural_hash()
                || left.syntax_size() != right.syntax_size()
            {
                return false;
            }
            if !visited.entries.insert(NodePair {
                left: left.node_id(),
                right: right.node_id(),
            }) {
                continue;
            }
            match (left.kind(), right.kind()) {
                (PredicateKind::Guard(left), PredicateKind::Guard(right))
                    if crate::guard::guards_equal(left, right) => {}
                (PredicateKind::True, PredicateKind::True)
                | (PredicateKind::False, PredicateKind::False)
                | (PredicateKind::Not(_), PredicateKind::Not(_))
                | (PredicateKind::And(_), PredicateKind::And(_))
                | (PredicateKind::Or(_), PredicateKind::Or(_)) => {}
                (
                    PredicateKind::Approximate {
                        marker: left_marker,
                        paths: left_paths,
                        role: left_role,
                        sound_subset: _,
                    },
                    PredicateKind::Approximate {
                        marker: right_marker,
                        paths: right_paths,
                        role: right_role,
                        sound_subset: _,
                    },
                ) if left_marker == right_marker
                    && left_paths == right_paths
                    && left_role == right_role => {}
                _ => return false,
            }
            let (left, right) = (left.children(), right.children());
            if left.len() != right.len() {
                return false;
            }
            pending.extend(
                left.iter()
                    .zip(right)
                    .map(|(left, right)| PredicatePair { left, right }),
            );
        }
        true
    }
}

struct PredicatePair<'a> {
    left: &'a Predicate,
    right: &'a Predicate,
}

#[derive(PartialEq, Eq, Hash)]
struct NodePair {
    left: usize,
    right: usize,
}

const MAX_RETAINED_EQ_VISITED_CAPACITY: usize = 4_096;

thread_local! {
    static EQ_VISITED_SCRATCH: std::cell::RefCell<ahash::AHashSet<NodePair>> =
        std::cell::RefCell::default();
}

struct EqVisited {
    entries: ahash::AHashSet<NodePair>,
}

impl EqVisited {
    fn take() -> Self {
        let entries = EQ_VISITED_SCRATCH
            .try_with(|cell| {
                cell.try_borrow_mut()
                    .map(|mut scratch| std::mem::take(&mut *scratch))
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        Self { entries }
    }
}

impl Drop for EqVisited {
    fn drop(&mut self) {
        let mut entries = std::mem::take(&mut self.entries);
        entries.clear();
        if entries.capacity() > MAX_RETAINED_EQ_VISITED_CAPACITY {
            entries = ahash::AHashSet::new();
        }
        let _ = EQ_VISITED_SCRATCH.try_with(|cell| {
            if let Ok(mut scratch) = cell.try_borrow_mut() {
                *scratch = entries;
            }
        });
    }
}

#[derive(PartialEq, Eq, Hash)]
struct PathWalkKey {
    node: usize,
    optional: bool,
}

impl Eq for Predicate {}

impl AsRef<Self> for Predicate {
    fn as_ref(&self) -> &Self {
        self
    }
}

impl PartialOrd for Predicate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Predicate {
    fn cmp(&self, other: &Self) -> Ordering {
        let (left, right) = match (&self.0, &other.0) {
            (PredicateStorage::True, PredicateStorage::True)
            | (PredicateStorage::False, PredicateStorage::False) => return Ordering::Equal,
            (PredicateStorage::True, _) => return Ordering::Less,
            (_, PredicateStorage::True) => return Ordering::Greater,
            (PredicateStorage::False, _) => return Ordering::Less,
            (_, PredicateStorage::False) => return Ordering::Greater,
            (PredicateStorage::Shared(left), PredicateStorage::Shared(right)) => (left, right),
        };
        if Arc::ptr_eq(left, right) {
            return Ordering::Equal;
        }
        if left.structural_hash == right.structural_hash
            && left.syntax_size == right.syntax_size
            && left.syntax_size > DIRECT_WALK_NODES
            && self == other
        {
            return Ordering::Equal;
        }
        match (&left.kind, &right.kind) {
            (PredicateNodeKind::Guard(left_guard), PredicateNodeKind::Guard(right_guard)) => {
                if Arc::ptr_eq(left_guard, right_guard) {
                    Ordering::Equal
                } else {
                    crate::guard::guards_cmp(left_guard, right_guard)
                }
            }
            (PredicateNodeKind::Not(left), PredicateNodeKind::Not(right)) => left.cmp(right),
            (PredicateNodeKind::And(left), PredicateNodeKind::And(right))
            | (PredicateNodeKind::Or(left), PredicateNodeKind::Or(right)) => {
                for (left_item, right_item) in left.iter().zip(right.iter()) {
                    if left_item.node_id() == right_item.node_id() {
                        continue;
                    }
                    let ord = left_item.cmp(right_item);
                    if ord.is_ne() {
                        return ord;
                    }
                }
                left.len().cmp(&right.len())
            }
            (
                PredicateNodeKind::Approximate {
                    marker: left_marker,
                    paths: left_paths,
                    role: left_role,
                    sound_subset: left_subset,
                },
                PredicateNodeKind::Approximate {
                    marker: right_marker,
                    paths: right_paths,
                    role: right_role,
                    sound_subset: right_subset,
                },
            ) => left_marker
                .cmp(right_marker)
                .then_with(|| left_paths.cmp(right_paths))
                .then_with(|| left_role.cmp(right_role))
                .then_with(|| left_subset.cmp(right_subset)),
            (left_kind, right_kind) => {
                predicate_node_kind_rank(left_kind).cmp(&predicate_node_kind_rank(right_kind))
            }
        }
    }
}

impl Hash for Predicate {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.structural_hash().hash(state);
    }
}

#[inline]
const fn predicate_node_kind_rank(kind: &PredicateNodeKind) -> u8 {
    match kind {
        PredicateNodeKind::Approximate { .. } => 2,
        PredicateNodeKind::Guard(_) => 3,
        PredicateNodeKind::Not(_) => 4,
        PredicateNodeKind::And(_) => 5,
        PredicateNodeKind::Or(_) => 6,
    }
}

/// Canonical logical conjunction of typed predicates.
///
/// Construction flattens nested conjunctions, removes `True`, and stores the
/// remaining predicates in the same structural order used by [`Predicate`].
#[derive(Clone, Default)]
pub struct Conjunction(Vec<Predicate>);

impl Conjunction {
    /// Builds a canonical conjunction from predicate parts.
    #[must_use]
    pub fn new(predicates: impl IntoIterator<Item = Predicate>) -> Self {
        fn append(
            predicate: Predicate,
            out: &mut Vec<Predicate>,
            visited: &mut Option<ahash::AHashMap<usize, Predicate>>,
        ) {
            match predicate.kind() {
                PredicateKind::True => {}
                PredicateKind::And(items) => {
                    if predicate.syntax_size() > DIRECT_WALK_NODES
                        && visited
                            .get_or_insert_with(ahash::AHashMap::new)
                            .insert(predicate.node_id(), predicate.clone())
                            .is_some()
                    {
                        return;
                    }
                    for item in items.iter().cloned() {
                        append(item, out, visited);
                    }
                }
                _ => out.push(predicate),
            }
        }

        let mut canonical = Vec::new();
        // Retain nodes from lazy iterators so visited addresses cannot be reused.
        let mut visited = None;
        for predicate in predicates {
            append(predicate, &mut canonical, &mut visited);
        }
        if canonical.len() == 2 {
            let ord = match canonical.as_slice() {
                [first, second] => first.cmp(second),
                _ => Ordering::Less,
            };
            match ord {
                Ordering::Less => {}
                Ordering::Equal => {
                    canonical.pop();
                }
                Ordering::Greater => canonical.swap(0, 1),
            }
        } else if canonical.len() > 2 {
            canonical.sort_unstable();
            canonical.dedup();
        }
        Self(canonical)
    }

    /// Returns the canonical predicate slice.
    #[must_use]
    pub fn as_slice(&self) -> &[Predicate] {
        &self.0
    }

    /// Adds predicate parts and restores canonical form.
    pub fn extend(&mut self, predicates: impl IntoIterator<Item = Predicate>) {
        *self = Self::new(std::mem::take(&mut self.0).into_iter().chain(predicates));
    }

    /// Adds one predicate and restores canonical form.
    pub fn push(&mut self, predicate: Predicate) {
        match predicate.kind() {
            PredicateKind::True => {}
            PredicateKind::And(_) => self.extend([predicate]),
            _ => {
                if let Err(index) = self.0.binary_search(&predicate) {
                    self.0.insert(index, predicate);
                }
            }
        }
    }

    /// Prepends predicate parts and restores canonical form.
    pub fn prepend(&mut self, predicates: impl IntoIterator<Item = Predicate>) {
        *self = Self::new(predicates.into_iter().chain(std::mem::take(&mut self.0)));
    }

    /// Retains matching predicates while preserving canonical form.
    pub fn retain(&mut self, keep: impl FnMut(&Predicate) -> bool) {
        self.0.retain(keep);
    }

    /// Consumes the conjunction into its canonical predicate vector.
    #[must_use]
    pub fn into_vec(self) -> Vec<Predicate> {
        self.0
    }
}

impl fmt::Debug for Conjunction {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl PartialEq for Conjunction {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl Eq for Conjunction {}

impl PartialOrd for Conjunction {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Conjunction {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.cmp(&other.0)
    }
}

impl Hash for Conjunction {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

impl Deref for Conjunction {
    type Target = [Predicate];

    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl From<Vec<Predicate>> for Conjunction {
    fn from(predicates: Vec<Predicate>) -> Self {
        Self::new(predicates)
    }
}

impl PartialEq<Vec<Predicate>> for Conjunction {
    fn eq(&self, other: &Vec<Predicate>) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl PartialEq<Conjunction> for Vec<Predicate> {
    fn eq(&self, other: &Conjunction) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl FromIterator<Predicate> for Conjunction {
    fn from_iter<T: IntoIterator<Item = Predicate>>(iter: T) -> Self {
        Self::new(iter)
    }
}

impl IntoIterator for Conjunction {
    type Item = Predicate;
    type IntoIter = std::vec::IntoIter<Predicate>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl<'a> IntoIterator for &'a Conjunction {
    type Item = &'a Predicate;
    type IntoIter = std::slice::Iter<'a, Predicate>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl From<Guard> for Predicate {
    fn from(guard: Guard) -> Self {
        match guard {
            Guard::Not { path } => Self::Not(Box::new(Self::truthy_values_path(path))),
            Guard::Or { paths } => {
                Self::Or(paths.into_iter().map(Self::truthy_values_path).collect())
            }
            Guard::AnyOf { alternatives } => Self::Or(
                alternatives
                    .into_iter()
                    .map(|alternative| Self::all(alternative.into_iter().map(Self::from).collect()))
                    .collect(),
            ),
            Guard::NotTypeIs { path, schema_type } => {
                Self::Not(Box::new(Self::Guard(Guard::TypeIs { path, schema_type })))
            }
            guard => Self::Guard(guard),
        }
    }
}

impl Predicate {
    /// Creates an atomic truthiness predicate for a values path.
    pub fn truthy_path(path: impl Into<String>) -> Self {
        Self::truthy_values_path(ValuesPath::parse(&path.into()))
    }

    /// Creates the exact predicate for Sprig's `kindIs "invalid"` over a values path.
    pub fn invalid_kind_path(path: impl Into<String>) -> Self {
        let path = ValuesPath::parse(&path.into());
        Self::Or(vec![
            Self::from(Guard::Absent { path: path.clone() }),
            Self::from(Guard::Eq {
                path,
                value: GuardValue::Null,
            }),
        ])
    }

    /// Marks an unlowerable condition without inventing a relation between its paths.
    pub fn approximate(marker: impl Into<String>, paths: BTreeSet<String>) -> Self {
        Self::Approximate(
            marker.into(),
            paths
                .into_iter()
                .map(|path| ValuesPath::parse(&path))
                .collect(),
            ApproximationRole::Control,
            None,
        )
    }

    /// Marks an unlowerable condition that still admits a bounded sound
    /// strengthening: `guards` hold only in states where the real condition
    /// holds too.
    pub fn approximate_with_sound_subset(
        marker: impl Into<String>,
        paths: BTreeSet<String>,
        sound_subset: Vec<Guard>,
    ) -> Self {
        let sound_subset = match sound_subset.as_slice() {
            [] => None,
            _ => Some(Box::new(Self::all(
                sound_subset.into_iter().map(Self::from).collect(),
            ))),
        };
        Self::Approximate(
            marker.into(),
            paths
                .into_iter()
                .map(|path| ValuesPath::parse(&path))
                .collect(),
            ApproximationRole::Control,
            sound_subset,
        )
    }

    /// Marks an unlowerable condition with a typed predicate that implies it.
    #[must_use]
    pub fn approximate_with_sound_predicate(
        marker: impl Into<String>,
        paths: BTreeSet<String>,
        sound_subset: Self,
    ) -> Self {
        let sound_subset = (!matches!(sound_subset.kind(), PredicateKind::False)
            && !sound_subset.contains_approximation())
        .then(|| Box::new(sound_subset.normalize_boolean()));
        Self::Approximate(
            marker.into(),
            paths
                .into_iter()
                .map(|path| ValuesPath::parse(&path))
                .collect(),
            ApproximationRole::Control,
            sound_subset,
        )
    }

    /// Marks an inexact returned-value selection with a typed predicate that
    /// proves when the candidate supplies the result.
    #[must_use]
    pub fn approximate_output_selection(
        marker: impl Into<String>,
        paths: BTreeSet<String>,
        sound_subset: Self,
    ) -> Self {
        let sound_subset = (!matches!(sound_subset.kind(), PredicateKind::False)
            && !sound_subset.contains_approximation())
        .then(|| Box::new(sound_subset.normalize_boolean()));
        Self::Approximate(
            marker.into(),
            paths
                .into_iter()
                .map(|path| ValuesPath::parse(&path))
                .collect(),
            ApproximationRole::OutputSelection,
            sound_subset,
        )
    }

    /// Normalizes a conjunction, collapsing empty and singleton formulas.
    #[must_use]
    pub fn all(predicates: Vec<Self>) -> Self {
        match predicates.as_slice() {
            [] => Self::True,
            [predicate] => predicate.clone(),
            _ => Self::And(predicates),
        }
    }

    /// Returns the logical complement without retaining redundant double negation.
    #[must_use]
    pub fn negated(&self) -> Self {
        match self.kind() {
            PredicateKind::True => Self::False,
            PredicateKind::False => Self::True,
            PredicateKind::Not(inner) => inner.clone(),
            _ => Self::Not(Box::new(self.clone())),
        }
    }

    /// Canonicalizes an exact Boolean formula without distributive expansion.
    ///
    /// Opaque approximate predicates are returned unchanged. Exact formulas
    /// use a bounded decision diagram internally and fall back to the input
    /// formula if neither normal form stays bounded.
    #[must_use]
    #[tracing::instrument(skip_all, level = "debug")]
    pub fn normalize_boolean(self) -> Self {
        crate::predicate_bdd::normalize(self)
    }

    /// Reports whether this exact Boolean formula entails `consequent`.
    ///
    /// Opaque approximations never prove entailment. The bounded decision
    /// diagram may also abstain when either formula exceeds its limits.
    #[must_use]
    pub fn exactly_implies(&self, consequent: &Self) -> bool {
        crate::predicate_bdd::exact_implies(self, consequent)
    }

    /// Reports whether the predicate is the constant `true` or `false` formula.
    #[must_use]
    pub fn is_trivial(&self) -> bool {
        matches!(self.kind(), PredicateKind::True | PredicateKind::False)
    }

    /// Whether this predicate contains a condition that could not be lowered exactly.
    #[must_use]
    pub fn contains_approximation(&self) -> bool {
        match &self.0 {
            PredicateStorage::True | PredicateStorage::False => false,
            PredicateStorage::Shared(node) => node.contains_approximation,
        }
    }

    /// Counts syntax nodes, including repeated children and approximation subsets.
    ///
    /// The count saturates at [`usize::MAX`].
    /// Shared children contribute once per occurrence without unfolding their syntax.
    #[must_use]
    pub fn syntax_size(&self) -> usize {
        match &self.0 {
            PredicateStorage::True | PredicateStorage::False => 1,
            PredicateStorage::Shared(node) => node.syntax_size,
        }
    }

    pub(crate) fn children(&self) -> &[Self] {
        match self.kind() {
            PredicateKind::Approximate {
                marker: _,
                paths: _,
                role: _,
                sound_subset,
            } => sound_subset.map_or(&[], std::slice::from_ref),
            PredicateKind::Not(inner) => std::slice::from_ref(inner),
            PredicateKind::And(parts) | PredicateKind::Or(parts) => parts,
            PredicateKind::True | PredicateKind::False | PredicateKind::Guard(_) => &[],
        }
    }

    /// Counts distinct shared nodes and owned guard nodes, stopping after `limit` nodes.
    ///
    /// Returns `None` when the DAG exceeds the limit, including approximation subsets.
    #[must_use]
    pub fn dag_size(&self, limit: usize) -> Option<usize> {
        let mut visited = ahash::AHashSet::new();
        let mut pending = vec![self];
        let mut size = 0_usize;
        while let Some(predicate) = pending.pop() {
            if !visited.insert(predicate.node_id()) {
                continue;
            }
            size = size.saturating_add(match predicate.kind() {
                PredicateKind::Guard(_) => predicate.syntax_size(),
                _ => 1,
            });
            if size > limit {
                return None;
            }
            pending.extend(predicate.children());
        }
        Some(size)
    }

    /// Estimates node work using cached syntax size or a bounded DAG walk.
    ///
    /// The cached count certifies small inputs without allocating a visited set.
    /// It counts a shared node once per occurrence, so an allowance shared by several formulas
    /// has to be charged with [`Self::dag_size`] instead.
    #[must_use]
    pub fn node_work(&self, limit: usize) -> Option<usize> {
        if self.syntax_size() <= limit {
            Some(self.syntax_size())
        } else {
            self.dag_size(limit)
        }
    }

    /// Returns every values path referenced by the formula.
    #[must_use]
    pub fn value_paths(&self) -> BTreeSet<ValuesPath> {
        self.collect_paths_set(false)
    }

    /// Expands header predicates into the context-selection facts active in their bodies.
    #[must_use]
    pub fn with_context_predicates(self) -> Vec<Self> {
        self.context_predicates(&mut ahash::AHashSet::new())
    }

    fn context_predicates(self, visited: &mut ahash::AHashSet<usize>) -> Vec<Self> {
        if self.syntax_size() > DIRECT_WALK_NODES && !visited.insert(self.node_id()) {
            return Vec::new();
        }
        match self.kind() {
            PredicateKind::True => Vec::new(),
            PredicateKind::False => vec![Self::False],
            PredicateKind::Approximate { .. }
            | PredicateKind::Guard(
                Guard::Range { .. }
                | Guard::RangeKeyPrefix { .. }
                | Guard::RangeKeyEquals { .. }
                | Guard::RangeKeyMatches { .. }
                | Guard::Absent { .. }
                | Guard::With { .. }
                | Guard::Default { .. }
                | Guard::TypeIs { .. }
                | Guard::NotTypeIs { .. }
                | Guard::Not { .. }
                | Guard::Or { .. }
                | Guard::AnyOf { .. }
                | Guard::IntGt { .. }
                | Guard::IntLt { .. }
                | Guard::AtMostOneMember { .. }
                | Guard::MinMembers { .. }
                | Guard::HasKey { .. }
                | Guard::NotHasKey { .. }
                | Guard::ContainsEquals { .. }
                | Guard::ContainsMemberEquals { .. }
                | Guard::ContainsTruthyMember { .. }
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
                | Guard::Validity(_),
            ) => vec![self.clone()],
            PredicateKind::And(predicates) => predicates
                .iter()
                .cloned()
                .flat_map(|predicate| predicate.context_predicates(visited))
                .collect(),
            PredicateKind::Guard(Guard::Truthy { path }) => {
                vec![Self::from(Guard::With { path: path.clone() })]
            }
            PredicateKind::Or(predicates) => {
                let paths: Option<Vec<ValuesPath>> = predicates
                    .iter()
                    .map(|predicate| match predicate.kind() {
                        PredicateKind::Guard(Guard::Truthy { path }) => Some(path.clone()),
                        _ => None,
                    })
                    .collect();
                let Some(paths) = paths else {
                    return vec![self.clone()];
                };
                let mut out: Vec<Self> = paths
                    .iter()
                    .map(|path| Self::from(Guard::With { path: path.clone() }))
                    .collect();
                out.push(Self::Or(
                    paths.into_iter().map(Self::truthy_values_path).collect(),
                ));
                out
            }
            PredicateKind::Not(inner) => match inner.kind() {
                PredicateKind::Guard(Guard::Truthy { path }) => {
                    vec![Self::from(Guard::With { path: path.clone() }), self.clone()]
                }
                _ => vec![self.clone()],
            },
            PredicateKind::Guard(
                Guard::Eq { path, value: _ }
                | Guard::NotEq { path, value: _ }
                | Guard::MatchesPattern {
                    path,
                    pattern: _,
                    templated: _,
                }
                | Guard::NotMatchesPattern { path, pattern: _ },
            ) => vec![Self::from(Guard::With { path: path.clone() }), self.clone()],
        }
    }

    /// Returns values paths whose branch structure permits them to be absent.
    #[must_use]
    pub fn conditionally_optional_paths(&self) -> BTreeSet<ValuesPath> {
        self.collect_paths_set(true)
    }

    /// Projects this formula exactly into the contract guard vocabulary.
    /// `None` means exact guard spelling is unavailable within the output work bound.
    #[must_use]
    pub fn contract_guards(&self) -> Option<Vec<Guard>> {
        match self.project_contract_guards() {
            ContractGuards::Exact(guards) => Some(guards),
            ContractGuards::Unavailable | ContractGuards::Exhausted => None,
        }
    }

    fn project_contract_guards(&self) -> ContractGuards {
        let normalized;
        let predicate = if self.syntax_size() > MAX_CONTRACT_GUARDS {
            let Some(result) = crate::PredicateMemo::new()
                .normalize_bounded(self.clone(), &mut { MAX_CONTRACT_GUARDS * 4 })
            else {
                return ContractGuards::Exhausted;
            };
            normalized = result;
            &normalized
        } else {
            self
        };
        if predicate.syntax_size() > MAX_CONTRACT_GUARDS {
            return ContractGuards::Exhausted;
        }
        match flatten_contract_guards(predicate, false) {
            Some(guards) => ContractGuards::Exact(guards),
            None => ContractGuards::Unavailable,
        }
    }

    fn collect_paths_set(&self, optional: bool) -> BTreeSet<ValuesPath> {
        match &self.0 {
            PredicateStorage::True | PredicateStorage::False => return BTreeSet::new(),
            PredicateStorage::Shared(node) if node.syntax_size <= 4 => {
                let mut paths = BTreeSet::new();
                self.collect_paths_direct(optional, &mut paths);
                return paths;
            }
            PredicateStorage::Shared(_) => {}
        }
        let mut seen: ahash::AHashSet<&ValuesPath> = ahash::AHashSet::new();
        let mut visited: Option<ahash::AHashSet<PathWalkKey>> = None;
        self.collect_paths(optional, &mut seen, &mut visited);
        seen.into_iter().cloned().collect()
    }

    fn collect_paths_direct(&self, optional: bool, out: &mut BTreeSet<ValuesPath>) {
        match self.kind() {
            PredicateKind::True | PredicateKind::False => {}
            PredicateKind::Approximate { paths, .. } => {
                if !optional {
                    out.extend(paths.iter().cloned());
                }
            }
            PredicateKind::Guard(guard) => {
                if !optional || matches!(guard, Guard::NotEq { .. } | Guard::Absent { .. }) {
                    guard.visit_value_paths(&mut |path| {
                        out.insert(path.clone());
                    });
                }
            }
            PredicateKind::Not(inner) => {
                if optional && let PredicateKind::Guard(Guard::Truthy { path }) = inner.kind() {
                    out.insert(path.clone());
                } else {
                    inner.collect_paths_direct(optional, out);
                }
            }
            PredicateKind::And(parts) | PredicateKind::Or(parts) => {
                let optional = optional && matches!(self.kind(), PredicateKind::And(_));
                for part in parts {
                    part.collect_paths_direct(optional, out);
                }
            }
        }
    }

    fn collect_paths<'a>(
        &'a self,
        optional: bool,
        out: &mut ahash::AHashSet<&'a ValuesPath>,
        visited: &mut Option<ahash::AHashSet<PathWalkKey>>,
    ) {
        if self.syntax_size() > DIRECT_WALK_NODES
            && !visited
                .get_or_insert_with(ahash::AHashSet::new)
                .insert(PathWalkKey {
                    node: self.node_id(),
                    optional,
                })
        {
            return;
        }
        match self.kind() {
            PredicateKind::True | PredicateKind::False => {}
            PredicateKind::Approximate { paths, .. } => {
                if !optional {
                    for path in paths {
                        out.insert(path);
                    }
                }
            }
            PredicateKind::Guard(guard) => {
                if !optional || matches!(guard, Guard::NotEq { .. } | Guard::Absent { .. }) {
                    guard.visit_value_paths(&mut |path| {
                        out.insert(path);
                    });
                }
            }
            PredicateKind::Not(inner) => {
                if optional && let PredicateKind::Guard(Guard::Truthy { path }) = inner.kind() {
                    out.insert(path);
                } else {
                    inner.collect_paths(optional, out, visited);
                }
            }
            PredicateKind::And(parts) | PredicateKind::Or(parts) => {
                let optional = optional && matches!(self.kind(), PredicateKind::And(_));
                for part in parts {
                    part.collect_paths(optional, out, visited);
                }
            }
        }
    }

    /// Projects a predicate stack into a deduplicated guard conjunction.
    #[must_use]
    pub fn contract_guard_stack(predicates: &[Self]) -> Vec<Guard> {
        let mut guards = Vec::new();
        for predicate in predicates {
            let projected = match predicate.project_contract_guards() {
                ContractGuards::Exact(projected) => Some(projected),
                ContractGuards::Unavailable => None,
                // A failed export cannot activate a conditionally observed fact everywhere.
                ContractGuards::Exhausted => {
                    return vec![Guard::AnyOf {
                        alternatives: Vec::new(),
                    }];
                }
            };
            if let Some(projected) = projected {
                for guard in projected {
                    if !guards.contains(&guard) {
                        guards.push(guard);
                    }
                }
            }
        }
        guards
    }

    /// Reports whether two predicates share the same underlying node or constant.
    #[must_use]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (PredicateStorage::True, PredicateStorage::True)
            | (PredicateStorage::False, PredicateStorage::False) => true,
            (PredicateStorage::Shared(left), PredicateStorage::Shared(right)) => {
                Arc::ptr_eq(left, right)
            }
            (PredicateStorage::True, PredicateStorage::False | PredicateStorage::Shared(_))
            | (PredicateStorage::False, PredicateStorage::True | PredicateStorage::Shared(_))
            | (PredicateStorage::Shared(_), PredicateStorage::True | PredicateStorage::False) => {
                false
            }
        }
    }

    /// Rewrites every values path carried by this formula.
    #[must_use]
    pub fn map_value_paths<F>(self, map: &mut F) -> Self
    where
        F: FnMut(ValuesPath) -> ValuesPath,
    {
        self.map_paths_changed(map, None).0
    }
}

/// Predicate nodes one deterministic path mapping has rewritten, each held with its original so
/// the allocation address stays unique while the mapping runs.
#[derive(Default)]
pub struct PredicateMapping(ahash::AHashMap<usize, (Predicate, Predicate)>);

impl Predicate {
    /// Rewrites paths once per shared node for a deterministic path mapping.
    ///
    /// Unlike [`Self::map_value_paths`], repeated occurrences do not repeat callbacks.
    #[must_use]
    pub fn map_value_paths_shared<F>(self, map: &mut F) -> Self
    where
        F: FnMut(ValuesPath) -> ValuesPath,
    {
        let mut cache = PredicateMapping::default();
        self.map_paths_changed(map, Some(&mut cache)).0
    }

    /// Rewrites paths with a deterministic mapping, sharing rewritten nodes across calls via `cache`.
    #[must_use]
    pub fn map_value_paths_shared_in<F>(&self, map: &mut F, cache: &mut PredicateMapping) -> Self
    where
        F: FnMut(ValuesPath) -> ValuesPath,
    {
        self.map_paths_changed(map, Some(cache)).0
    }

    pub(crate) fn map_paths_changed<F>(
        &self,
        map: &mut F,
        mut cache: Option<&mut PredicateMapping>,
    ) -> (Self, bool)
    where
        F: FnMut(ValuesPath) -> ValuesPath,
    {
        match &self.0 {
            PredicateStorage::True => return (Self::True, false),
            PredicateStorage::False => return (Self::False, false),
            PredicateStorage::Shared(_) => {}
        }
        let node_id = self.node_id();
        if let Some((original, mapped)) = cache.as_deref().and_then(|cache| cache.0.get(&node_id)) {
            debug_assert!(original.ptr_eq(self));
            return (mapped.clone(), !mapped.ptr_eq(original));
        }
        let (mapped, changed) = match self.kind() {
            PredicateKind::True => (Self::True, false),
            PredicateKind::False => (Self::False, false),
            PredicateKind::Approximate {
                marker,
                paths,
                role,
                sound_subset,
            } => {
                let mut changed = false;
                let mapped_paths: BTreeSet<ValuesPath> = paths
                    .iter()
                    .map(|path| {
                        let (mapped, path_changed) =
                            crate::guard::map_values_path_changed(path.clone(), map);
                        changed |= path_changed;
                        mapped
                    })
                    .collect();
                let mapped_subset = sound_subset.map(|predicate| {
                    let (mapped, sub_changed) =
                        predicate.map_paths_changed(map, cache.as_deref_mut());
                    changed |= sub_changed;
                    Box::new(mapped)
                });
                if changed {
                    (
                        Self::Approximate(marker.to_owned(), mapped_paths, role, mapped_subset),
                        true,
                    )
                } else {
                    (self.clone(), false)
                }
            }
            PredicateKind::Guard(guard) => {
                let (mapped, changed) = guard.clone().map_value_paths_changed(map);
                if changed {
                    (Self::Guard(mapped), true)
                } else {
                    (self.clone(), false)
                }
            }
            PredicateKind::Not(inner) => {
                let (mapped, changed) = inner.map_paths_changed(map, cache.as_deref_mut());
                if changed {
                    (Self::Not(Box::new(mapped)), true)
                } else {
                    (self.clone(), false)
                }
            }
            PredicateKind::And(predicates) | PredicateKind::Or(predicates) => {
                let mut mapped_items: Option<Vec<Self>> = None;
                for (index, predicate) in predicates.iter().enumerate() {
                    let (mapped, child_changed) =
                        predicate.map_paths_changed(map, cache.as_deref_mut());
                    if child_changed {
                        let vec = mapped_items.get_or_insert_with(|| {
                            let mut prefix = Vec::with_capacity(predicates.len());
                            if let Some(unchanged) = predicates.get(..index) {
                                prefix.extend(unchanged.iter().cloned());
                            }
                            prefix
                        });
                        vec.push(mapped);
                    } else if let Some(vec) = &mut mapped_items {
                        vec.push(mapped);
                    }
                }
                match mapped_items {
                    Some(items) => (
                        if matches!(self.kind(), PredicateKind::And(_)) {
                            Self::And(items)
                        } else {
                            Self::Or(items)
                        },
                        true,
                    ),
                    None => (self.clone(), false),
                }
            }
        };
        if let Some(cache) = cache {
            cache.0.insert(node_id, (self.clone(), mapped.clone()));
        }
        (mapped, changed)
    }
}

impl Predicate {
    fn truthy_values_path(path: ValuesPath) -> Self {
        Self::Guard(Guard::Truthy { path })
    }
}

const MAX_CONTRACT_GUARDS: usize = 4_096;

enum ContractGuards {
    Exact(Vec<Guard>),
    Unavailable,
    Exhausted,
}

// The caller certifies the unfolded output size before this recursive export.
fn flatten_contract_guards(predicate: &Predicate, negated: bool) -> Option<Vec<Guard>> {
    match (predicate.kind(), negated) {
        (PredicateKind::True, false) => Some(Vec::new()),
        (PredicateKind::True | PredicateKind::False | PredicateKind::Approximate { .. }, true)
        | (PredicateKind::False | PredicateKind::Approximate { .. }, false) => None,
        (PredicateKind::Guard(guard), false) => Some(vec![guard.clone()]),
        (PredicateKind::Guard(Guard::Or { paths }), true) => Some(
            paths
                .iter()
                .map(|path| Guard::Not { path: path.clone() })
                .collect(),
        ),
        (PredicateKind::Guard(guard), true) => negated_guard(guard).map(|guard| vec![guard]),
        (PredicateKind::Not(inner), polarity) => flatten_contract_guards(inner, !polarity),
        (PredicateKind::And(predicates), false) | (PredicateKind::Or(predicates), true) => {
            predicates
                .iter()
                .map(|predicate| flatten_contract_guards(predicate, negated))
                .collect::<Option<Vec<_>>>()
                .map(|guards| guards.into_iter().flatten().collect())
        }
        (PredicateKind::Or(predicates), false) | (PredicateKind::And(predicates), true) => {
            predicates
                .iter()
                .map(|predicate| flatten_contract_guards(predicate, negated))
                .collect::<Option<Vec<_>>>()
                .map(alternatives_to_guards)
        }
    }
}
fn negated_guard(guard: &Guard) -> Option<Guard> {
    match guard {
        Guard::Truthy { path } | Guard::With { path } => Some(Guard::Not { path: path.clone() }),
        Guard::Not { path } => Some(Guard::Truthy { path: path.clone() }),
        Guard::Eq { path, value } => Some(Guard::NotEq {
            path: path.clone(),
            value: value.clone(),
        }),
        Guard::NotEq { path, value } => Some(Guard::Eq {
            path: path.clone(),
            value: value.clone(),
        }),
        Guard::TypeIs { path, schema_type } => Some(Guard::NotTypeIs {
            path: path.clone(),
            schema_type: schema_type.clone(),
        }),
        Guard::NotTypeIs { path, schema_type } => Some(Guard::TypeIs {
            path: path.clone(),
            schema_type: schema_type.clone(),
        }),
        Guard::HasKey { path, key } => Some(Guard::NotHasKey {
            path: path.clone(),
            key: key.clone(),
        }),
        Guard::NotHasKey { path, key } => Some(Guard::HasKey {
            path: path.clone(),
            key: key.clone(),
        }),
        Guard::Absent { .. }
        | Guard::MatchesPattern { .. }
        | Guard::MatchesValue {
            path: _,
            pattern: _,
        }
        | Guard::NotMatchesPattern { .. }
        | Guard::RangeKeyPrefix { .. }
        | Guard::RangeKeyEquals { .. }
        | Guard::RangeKeyMatches { .. }
        | Guard::Or { .. }
        | Guard::AnyOf { .. }
        | Guard::Range { .. }
        | Guard::Default { .. }
        | Guard::IntGt { .. }
        | Guard::IntLt { .. }
        | Guard::AtMostOneMember { .. }
        | Guard::MinMembers { .. }
        | Guard::ContainsEquals { .. }
        | Guard::ContainsMemberEquals { .. }
        | Guard::ContainsTruthyMember { .. }
        | Guard::CollectionPattern {
            path: _,
            domain: _,
            quantifier: _,
            pattern: _,
        }
        | Guard::Validity(_) => None,
    }
}

/// Normalize a disjunction of guard conjunctions into guard form: a single
/// alternative collapses to its conjunction, all-truthy alternatives become
/// the flat [`Guard::Or`], anything else the general [`Guard::AnyOf`].
fn alternatives_to_guards(mut alternatives: Vec<Vec<Guard>>) -> Vec<Guard> {
    for alternative in &mut alternatives {
        alternative.sort();
        alternative.dedup();
    }
    alternatives.sort();
    alternatives.dedup();

    if alternatives.len() == 1 {
        return alternatives.pop().unwrap_or_default();
    }

    if let Some(paths) = truthy_or_paths(&alternatives) {
        return vec![Guard::Or { paths }];
    }

    vec![Guard::AnyOf { alternatives }]
}

fn truthy_or_paths(alternatives: &[Vec<Guard>]) -> Option<Vec<ValuesPath>> {
    alternatives
        .iter()
        .map(|alternative| match alternative.as_slice() {
            [Guard::Truthy { path }] => Some(path.clone()),
            _ => None,
        })
        .collect()
}

#[cfg(test)]
#[path = "tests/predicate.rs"]
mod tests;
