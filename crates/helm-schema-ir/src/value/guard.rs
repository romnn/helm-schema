use std::cell::{Cell, OnceCell, RefCell};
use std::rc::{Rc, Weak};

use ahash::{AHashMap, AHashSet};
use helm_schema_core::{Conjunction, Predicate, PredicateKind};

use super::path::{Divergence, LinkKind, Path, PathLink};
use super::{Arena, Coverage, DecisionEdge, FrozenTest};

#[derive(Debug, PartialEq, Eq, Hash)]
pub(super) struct ExactDecisionKey {
    pub(super) when_true: Predicate,
    pub(super) when_false: Predicate,
}

/// Runtime choices remain distinct even when their input predicates are unknown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum RuntimeGuard {
    False,
    True,
    Branch(Rc<DecisionNode>),
}

#[derive(Debug)]
pub(super) struct DecisionNode {
    id: u64,
    test: Rc<FrozenTest>,
    yes: RuntimeGuard,
    no: RuntimeGuard,
    input_exact: bool,
    alias_free: bool,
    witnesses: u64,
    queries: Rc<GuardQueries>,
    retained_work: OnceCell<Box<RetainedGuardNodes>>,
    impossible: OnceCell<bool>,
}

impl Drop for DecisionNode {
    fn drop(&mut self) {
        self.queries.conjunctions_dirty.set(true);
        let mut current: Option<Rc<Self>> = None;
        let mut pending: Vec<Rc<Self>> = Vec::new();
        self.take_unique_children(&mut current, &mut pending);
        while let Some(node) = current.take().or_else(|| pending.pop()) {
            if let Ok(mut node) = Rc::try_unwrap(node) {
                node.take_unique_children(&mut current, &mut pending);
            }
        }
    }
}

impl DecisionNode {
    fn take_unique_children(
        &mut self,
        current: &mut Option<Rc<Self>>,
        pending: &mut Vec<Rc<Self>>,
    ) {
        let mut push_unique = |guard: RuntimeGuard| {
            if let RuntimeGuard::Branch(child) = guard
                && Rc::strong_count(&child) == 1
            {
                if current.is_none() {
                    *current = Some(child);
                } else {
                    pending.push(child);
                }
            }
        };
        if matches!(self.yes, RuntimeGuard::Branch(_)) {
            push_unique(std::mem::replace(&mut self.yes, RuntimeGuard::False));
        }
        if matches!(self.no, RuntimeGuard::Branch(_)) {
            push_unique(std::mem::replace(&mut self.no, RuntimeGuard::False));
        }
        if self.test.runtime.is_some()
            && Rc::strong_count(&self.test) == 1
            && let Some(guard) = Rc::make_mut(&mut self.test).runtime.take()
        {
            push_unique(guard);
        }
    }
}

impl PartialEq for DecisionNode {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}
impl Eq for DecisionNode {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Operation {
    And,
    Or,
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct NodeKey {
    decision: u64,
    yes: u64,
    no: u64,
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct ApplyKey {
    operation: Operation,
    left: u64,
    right: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct ChoiceKey {
    condition: u64,
    yes: u64,
    no: u64,
}

#[derive(Clone, Debug)]
struct Projection {
    necessary: Predicate,
    sufficient: Predicate,
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct ProjectionUnionKey {
    parts: Vec<Predicate>,
}

const MAX_PROJECTION_UNIONS: usize = 4_096;
const MAX_PROJECTION_WORK: usize = 4_096;

#[derive(Debug, PartialEq, Eq, Hash)]
struct DecisionEdgeKey {
    decision: u64,
    taken: bool,
}

const MAX_CONJUNCTIONS: usize = 16;

#[derive(Debug, PartialEq, Eq, Hash)]
struct AtomQuery {
    guard: u64,
    decision: u64,
    taken: bool,
    outcome: bool,
}

// Operand order matters when a bounded search exhausts before reaching a contradiction.
#[derive(Debug, PartialEq, Eq, Hash)]
struct CompatibilityQuery {
    left: u64,
    right: u64,
    left_outcome: bool,
    right_outcome: bool,
}

const MAX_GUARD_QUERIES: usize = 4_096;
const MAX_GUARD_MEMO_ENTRIES: usize = 32_768;
const MAX_WITNESS_EVALS: usize = 32_768;

// Node IDs never repeat within this context; proof results retain no execution handles.
// Every miss gets a fresh fixed allowance, so cached exhaustion and eviction preserve answers.
#[derive(Default)]
struct GuardQueries {
    atoms: RefCell<FastIntMap<AtomQuery, Option<bool>>>,
    compatibilities: RefCell<FastIntMap<CompatibilityQuery, Option<bool>>>,
    conjunctions_dirty: Cell<bool>,
    witness: RefCell<Witness>,
    /// The canonical forms that answer queries before the bounded proof search.
    canonical: RefCell<canonical::CanonicalGuards>,
}

mod canonical;

use canonical::FastIntMap;

// Up to 64 discovered concrete assignments to input decisions evaluated bit-parallel in this
// decision context.
#[derive(Default)]
struct Witness {
    active_mask: u64,
    next_slot: u8,
    input_bits: FastIntMap<u64, u64>,
    evaluations: FastIntMap<u64, (u64, u64)>,
}

#[derive(Clone, Copy)]
enum WitnessStep {
    Test(u64),
    AfterYes {
        need: u64,
        yes_mask: u64,
        no_mask: u64,
    },
}

enum WitnessFrame<'a> {
    Test(&'a DecisionNode, u64, WitnessStep),
    Combine {
        node_id: u64,
        need: u64,
        return_mask: u64,
        yes_mask: u64,
        no_mask: u64,
        yes_value: u64,
    },
    Cache {
        node_id: u64,
        need: u64,
        return_mask: u64,
    },
}

impl Witness {
    fn insert(&mut self, inputs: AHashSet<u64>) {
        let slot = usize::from(self.next_slot);
        self.next_slot = (self.next_slot + 1) & 63;
        let bit = 1_u64 << slot;
        if (self.active_mask & bit) != 0 {
            for mask in self.input_bits.values_mut() {
                *mask &= !bit;
            }
            if self.evaluations.len() > MAX_WITNESS_EVALS {
                self.evaluations.clear();
            } else {
                for (computed, value) in self.evaluations.values_mut() {
                    *computed &= !bit;
                    *value &= !bit;
                }
            }
        }
        self.active_mask |= bit;
        for id in inputs {
            *self.input_bits.entry(id).or_insert(0) |= bit;
        }
    }

    #[inline]
    fn input_bits(&self, id: u64) -> u64 {
        self.input_bits.get(&id).copied().unwrap_or(0)
    }

    fn dispatch_arms<'a>(
        node: &'a DecisionNode,
        return_mask: u64,
        need: u64,
        test_bits: u64,
        pending: &mut Vec<WitnessFrame<'a>>,
    ) -> (&'a RuntimeGuard, u64) {
        let yes_mask = need & test_bits;
        let no_mask = need & !test_bits;
        if no_mask == 0 {
            pending.push(WitnessFrame::Cache {
                node_id: node.id,
                need,
                return_mask,
            });
            (&node.yes, yes_mask)
        } else if yes_mask == 0 {
            pending.push(WitnessFrame::Cache {
                node_id: node.id,
                need,
                return_mask,
            });
            (&node.no, no_mask)
        } else {
            pending.push(WitnessFrame::Test(
                node,
                return_mask,
                WitnessStep::AfterYes {
                    need,
                    yes_mask,
                    no_mask,
                },
            ));
            (&node.yes, yes_mask)
        }
    }

    fn cache_eval(&mut self, node_id: u64, need: u64, bits: u64, return_mask: u64) -> u64 {
        let entry = self.evaluations.entry(node_id).or_insert((0, 0));
        entry.0 |= need;
        entry.1 = (entry.1 & !need) | (bits & need);
        entry.1 & return_mask
    }

    fn eval_guard(
        &mut self,
        root: &RuntimeGuard,
        context: &GuardQueries,
        mask: u64,
    ) -> Option<u64> {
        if mask == 0 {
            return Some(0);
        }
        match root {
            RuntimeGuard::False => return Some(0),
            RuntimeGuard::True => return Some(mask),
            RuntimeGuard::Branch(node) => {
                if !std::ptr::eq(node.queries.as_ref(), context) {
                    return None;
                }
                if let Some(&(computed, value)) = self.evaluations.get(&node.id)
                    && (computed & mask) == mask
                {
                    return Some(value & mask);
                }
            }
        }
        if self.evaluations.len() >= MAX_WITNESS_EVALS * 2 {
            self.evaluations.clear();
        }
        let mut pending: Vec<WitnessFrame<'_>> = Vec::new();
        let mut guard = root;
        let mut cur_mask = mask;
        'evaluate: loop {
            let mut value = match guard {
                RuntimeGuard::False => 0,
                RuntimeGuard::True => cur_mask,
                RuntimeGuard::Branch(node) => {
                    if !std::ptr::eq(node.queries.as_ref(), context) {
                        return None;
                    }
                    let (computed, cached_value) =
                        self.evaluations.get(&node.id).copied().unwrap_or((0, 0));
                    let need = cur_mask & !computed;
                    if need == 0 {
                        cached_value & cur_mask
                    } else if let Some(test) = &node.test.runtime {
                        pending.push(WitnessFrame::Test(node, cur_mask, WitnessStep::Test(need)));
                        guard = test;
                        cur_mask = need;
                        continue 'evaluate;
                    } else {
                        let test_bits = self.input_bits(node.test.id);
                        (guard, cur_mask) =
                            Self::dispatch_arms(node, cur_mask, need, test_bits, &mut pending);
                        continue 'evaluate;
                    }
                }
            };
            while let Some(frame) = pending.pop() {
                match frame {
                    WitnessFrame::Cache {
                        node_id,
                        need,
                        return_mask,
                    } => value = self.cache_eval(node_id, need, value, return_mask),
                    WitnessFrame::Combine {
                        node_id,
                        need,
                        return_mask,
                        yes_mask,
                        no_mask,
                        yes_value,
                    } => {
                        let combined = (yes_value & yes_mask) | (value & no_mask);
                        value = self.cache_eval(node_id, need, combined, return_mask);
                    }
                    WitnessFrame::Test(node, return_mask, WitnessStep::Test(need)) => {
                        (guard, cur_mask) =
                            Self::dispatch_arms(node, return_mask, need, value, &mut pending);
                        continue 'evaluate;
                    }
                    WitnessFrame::Test(
                        node,
                        return_mask,
                        WitnessStep::AfterYes {
                            need,
                            yes_mask,
                            no_mask,
                        },
                    ) => {
                        pending.push(WitnessFrame::Combine {
                            node_id: node.id,
                            need,
                            return_mask,
                            yes_mask,
                            no_mask,
                            yes_value: value,
                        });
                        guard = &node.no;
                        cur_mask = no_mask;
                        continue 'evaluate;
                    }
                }
            }
            return Some(value);
        }
    }

    fn evaluates_any_true(&mut self, root: &RuntimeGuard, context: &GuardQueries) -> bool {
        let active = self.active_mask;
        if active == 0 {
            return false;
        }
        if let RuntimeGuard::Branch(node) = root
            && std::ptr::eq(node.queries.as_ref(), context)
            && let Some(&(computed, value)) = self.evaluations.get(&node.id)
            && (computed & active & value) != 0
        {
            return true;
        }
        self.eval_guard(root, context, active)
            .is_some_and(|bits| bits != 0)
    }

    fn overlaps(
        &mut self,
        left: &RuntimeGuard,
        right: &RuntimeGuard,
        context: &GuardQueries,
    ) -> bool {
        let active = self.active_mask;
        if active == 0 {
            return false;
        }
        let Some(left_bits) = self.eval_guard(left, context, active) else {
            return false;
        };
        if left_bits == 0 {
            return false;
        }
        self.eval_guard(right, context, left_bits)
            .is_some_and(|right_bits| (left_bits & right_bits) != 0)
    }
}

impl std::fmt::Debug for GuardQueries {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GuardQueries")
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub(super) enum CachedGuard {
    False,
    True,
    Branch(Weak<DecisionNode>),
}

impl CachedGuard {
    pub(super) fn new(guard: &RuntimeGuard) -> Self {
        match guard {
            RuntimeGuard::False => Self::False,
            RuntimeGuard::True => Self::True,
            RuntimeGuard::Branch(node) => Self::Branch(Rc::downgrade(node)),
        }
    }

    pub(super) fn upgrade(&self) -> Option<RuntimeGuard> {
        match self {
            Self::False => Some(RuntimeGuard::False),
            Self::True => Some(RuntimeGuard::True),
            Self::Branch(node) => node.upgrade().map(RuntimeGuard::Branch),
        }
    }

    #[inline]
    fn is_live(&self) -> bool {
        match self {
            Self::False | Self::True => true,
            Self::Branch(node) => node.strong_count() != 0,
        }
    }
}

trait GuardWork {
    type Error;

    fn charge(&mut self) -> Result<(), Self::Error>;
}

struct ExactGuardWork;

impl GuardWork for ExactGuardWork {
    type Error = std::convert::Infallible;

    fn charge(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct GuardNodeRange {
    context: usize,
    first: u64,
    last: u64,
}

#[derive(Clone, Debug)]
struct RetainedGuardNodes {
    ranges: Vec<GuardNodeRange>,
    count: usize,
}

impl RetainedGuardNodes {
    fn new(mut ranges: Vec<GuardNodeRange>, limit: usize) -> Result<Self, super::BoundReason> {
        // Sorted, disjoint inclusive ranges compress long shared prefixes without losing holes.
        ranges.sort_unstable();
        ranges.dedup_by(|range, previous| {
            let adjacent =
                previous.context == range.context && range.first <= previous.last.saturating_add(1);
            if adjacent {
                previous.last = previous.last.max(range.last);
            }
            adjacent
        });
        let mut count = 0_usize;
        for range in &ranges {
            let length = usize::try_from(range.last - range.first + 1)
                .map_err(|_| super::BoundReason::BudgetNodes)?;
            count = count
                .checked_add(length)
                .ok_or(super::BoundReason::BudgetNodes)?;
            if count > limit {
                return Err(super::BoundReason::BudgetNodes);
            }
        }
        Ok(Self { ranges, count })
    }
}

impl RetainedGuardNodes {
    fn merge_sorted(
        left: &[GuardNodeRange],
        right: &[GuardNodeRange],
        limit: usize,
    ) -> Result<Self, super::BoundReason> {
        let mut merged: Vec<GuardNodeRange> = Vec::with_capacity(left.len() + right.len());
        let mut left_index = 0;
        let mut right_index = 0;
        let mut count = 0_usize;
        let mut push_range = |range: GuardNodeRange| -> Result<(), super::BoundReason> {
            if let Some(previous) = merged.last_mut()
                && previous.context == range.context
                && range.first <= previous.last.saturating_add(1)
            {
                let extended = range.last.saturating_sub(previous.last);
                if extended > 0 {
                    let added =
                        usize::try_from(extended).map_err(|_| super::BoundReason::BudgetNodes)?;
                    count = count
                        .checked_add(added)
                        .ok_or(super::BoundReason::BudgetNodes)?;
                    if count > limit {
                        return Err(super::BoundReason::BudgetNodes);
                    }
                    previous.last = range.last;
                }
            } else {
                let length = usize::try_from(range.last - range.first + 1)
                    .map_err(|_| super::BoundReason::BudgetNodes)?;
                count = count
                    .checked_add(length)
                    .ok_or(super::BoundReason::BudgetNodes)?;
                if count > limit {
                    return Err(super::BoundReason::BudgetNodes);
                }
                merged.push(range);
            }
            Ok(())
        };
        while let (Some(&left_range), Some(&right_range)) =
            (left.get(left_index), right.get(right_index))
        {
            if left_range <= right_range {
                push_range(left_range)?;
                left_index += 1;
            } else {
                push_range(right_range)?;
                right_index += 1;
            }
        }
        if let Some(rest) = left.get(left_index..) {
            for &range in rest {
                push_range(range)?;
            }
        }
        if let Some(rest) = right.get(right_index..) {
            for &range in rest {
                push_range(range)?;
            }
        }
        Ok(Self {
            ranges: merged,
            count,
        })
    }

    fn insert_single_in_place(
        &mut self,
        single: GuardNodeRange,
        limit: usize,
    ) -> Result<(), super::BoundReason> {
        if let Some(last) = self.ranges.last_mut()
            && last.context == single.context
        {
            if single.first <= last.last {
                if single.first >= last.first {
                    return if self.count <= limit {
                        Ok(())
                    } else {
                        Err(super::BoundReason::BudgetNodes)
                    };
                }
            } else if single.first == last.last.saturating_add(1) {
                let count = self
                    .count
                    .checked_add(1)
                    .ok_or(super::BoundReason::BudgetNodes)?;
                if count > limit {
                    return Err(super::BoundReason::BudgetNodes);
                }
                last.last = single.last;
                self.count = count;
                return Ok(());
            } else {
                let count = self
                    .count
                    .checked_add(1)
                    .ok_or(super::BoundReason::BudgetNodes)?;
                if count > limit {
                    return Err(super::BoundReason::BudgetNodes);
                }
                self.ranges.push(single);
                self.count = count;
                return Ok(());
            }
        }
        *self = Self::merge_sorted(&self.ranges, &[single], limit)?;
        Ok(())
    }

    fn insert_single(
        &self,
        single: GuardNodeRange,
        limit: usize,
    ) -> Result<Self, super::BoundReason> {
        if let Some(last) = self.ranges.last()
            && last.context == single.context
        {
            if single.first <= last.last {
                if single.first >= last.first {
                    return if self.count <= limit {
                        Ok(self.clone())
                    } else {
                        Err(super::BoundReason::BudgetNodes)
                    };
                }
            } else if single.first == last.last.saturating_add(1) {
                let count = self
                    .count
                    .checked_add(1)
                    .ok_or(super::BoundReason::BudgetNodes)?;
                if count > limit {
                    return Err(super::BoundReason::BudgetNodes);
                }
                let mut ranges = self.ranges.clone();
                if let Some(tail) = ranges.last_mut() {
                    tail.last = single.last;
                }
                return Ok(Self { ranges, count });
            } else {
                let count = self
                    .count
                    .checked_add(1)
                    .ok_or(super::BoundReason::BudgetNodes)?;
                if count > limit {
                    return Err(super::BoundReason::BudgetNodes);
                }
                let mut ranges = Vec::with_capacity(self.ranges.len() + 1);
                ranges.extend_from_slice(&self.ranges);
                ranges.push(single);
                return Ok(Self { ranges, count });
            }
        }
        Self::merge_sorted(&self.ranges, &[single], limit)
    }

    fn union_count(
        left: &[GuardNodeRange],
        right: &[GuardNodeRange],
        limit: usize,
    ) -> Result<usize, super::BoundReason> {
        let mut left_index = 0_usize;
        let mut right_index = 0_usize;
        let mut current: Option<GuardNodeRange> = None;
        let mut count = 0_usize;
        let mut advance = |range: GuardNodeRange| -> Result<(), super::BoundReason> {
            match current {
                Some(prev)
                    if prev.context == range.context
                        && range.first <= prev.last.saturating_add(1) =>
                {
                    current = Some(GuardNodeRange {
                        context: prev.context,
                        first: prev.first,
                        last: prev.last.max(range.last),
                    });
                }
                Some(prev) => {
                    let len = usize::try_from(prev.last - prev.first + 1)
                        .map_err(|_| super::BoundReason::BudgetNodes)?;
                    count = count
                        .checked_add(len)
                        .ok_or(super::BoundReason::BudgetNodes)?;
                    if count > limit {
                        return Err(super::BoundReason::BudgetNodes);
                    }
                    current = Some(range);
                }
                None => current = Some(range),
            }
            Ok(())
        };
        while let (Some(&left_range), Some(&right_range)) =
            (left.get(left_index), right.get(right_index))
        {
            if left_range <= right_range {
                advance(left_range)?;
                left_index += 1;
            } else {
                advance(right_range)?;
                right_index += 1;
            }
        }
        if let Some(rest) = left.get(left_index..) {
            for &range in rest {
                advance(range)?;
            }
        }
        if let Some(rest) = right.get(right_index..) {
            for &range in rest {
                advance(range)?;
            }
        }
        if let Some(prev) = current {
            let len = usize::try_from(prev.last - prev.first + 1)
                .map_err(|_| super::BoundReason::BudgetNodes)?;
            count = count
                .checked_add(len)
                .ok_or(super::BoundReason::BudgetNodes)?;
            if count > limit {
                return Err(super::BoundReason::BudgetNodes);
            }
        }
        Ok(count)
    }

    fn contains(&self, node: &DecisionNode) -> bool {
        let context = Rc::as_ptr(&node.queries) as usize;
        let index = self.ranges.partition_point(|range| {
            range.context < context || (range.context == context && range.last < node.id)
        });
        self.ranges
            .get(index)
            .is_some_and(|range| range.context == context && range.first <= node.id)
    }
}

impl DecisionNode {
    fn merge_certified_children(
        &self,
        certified_children: [Option<&RetainedGuardNodes>; 3],
        limit: usize,
    ) -> Result<RetainedGuardNodes, super::BoundReason> {
        let self_range = GuardNodeRange {
            context: Rc::as_ptr(&self.queries) as usize,
            first: self.id,
            last: self.id,
        };
        match certified_children {
            [None, _, _] => Ok(RetainedGuardNodes {
                ranges: vec![self_range],
                count: 1,
            }),
            [Some(first), None, _] => first.insert_single(self_range, limit),
            [Some(first), Some(second), None] => {
                let mut merged =
                    RetainedGuardNodes::merge_sorted(&first.ranges, &second.ranges, limit)?;
                merged.insert_single_in_place(self_range, limit)?;
                Ok(merged)
            }
            [Some(first), Some(second), Some(third)] => {
                let pair = RetainedGuardNodes::merge_sorted(&first.ranges, &second.ranges, limit)?;
                let mut merged =
                    RetainedGuardNodes::merge_sorted(&pair.ranges, &third.ranges, limit)?;
                merged.insert_single_in_place(self_range, limit)?;
                Ok(merged)
            }
        }
    }

    fn retained_nodes(&self, limit: usize) -> Result<&RetainedGuardNodes, super::BoundReason> {
        // Descendants are immutable and kept alive by their parent, so context-local IDs remain
        // valid for the certificate's lifetime, including when a graph crosses arena contexts.
        if let Some(nodes) = self.retained_work.get() {
            return if nodes.count <= limit {
                Ok(nodes)
            } else {
                Err(super::BoundReason::BudgetNodes)
            };
        }
        if limit == 0 {
            return Err(super::BoundReason::BudgetNodes);
        }
        // Newly constructed nodes whose immediate children are already certified merge in linear
        // time without allocating traversal sets or re-sorting ranges.
        let mut certified_children: [Option<&RetainedGuardNodes>; 3] = [None; 3];
        let mut child_count = 0_usize;
        let mut all_certified = true;
        for child in [&self.yes, &self.no]
            .into_iter()
            .chain(self.test.runtime.iter())
        {
            if let RuntimeGuard::Branch(child) = child {
                let Some(nodes) = child.retained_work.get() else {
                    all_certified = false;
                    break;
                };
                if nodes.count > limit {
                    return Err(super::BoundReason::BudgetNodes);
                }
                if let Some(slot) = certified_children.get_mut(child_count) {
                    *slot = Some(nodes);
                    child_count += 1;
                }
            }
        }
        if all_certified {
            let nodes = self.merge_certified_children(certified_children, limit)?;
            return Ok(self.retained_work.get_or_init(|| Box::new(nodes)));
        }
        // Certify requested roots only: a cold graph takes one walk, and a later root can union
        // certified descendants without constructing a transitive closure at every node.
        let mut pending = vec![self];
        let mut visited = AHashSet::new();
        let mut ranges = Vec::new();
        let mut cached = RetainedGuardNodes {
            ranges: Vec::new(),
            count: 0,
        };
        while let Some(node) = pending.pop() {
            if cached.contains(node) || !visited.insert(std::ptr::from_ref(node)) {
                continue;
            }
            if visited.len() > limit {
                return Err(super::BoundReason::BudgetNodes);
            }
            if let Some(nodes) = node.retained_work.get() {
                if nodes.count > limit {
                    return Err(super::BoundReason::BudgetNodes);
                }
                cached = if cached.ranges.is_empty() {
                    nodes.as_ref().clone()
                } else {
                    RetainedGuardNodes::merge_sorted(&cached.ranges, &nodes.ranges, limit)?
                };
                continue;
            }
            ranges.push(GuardNodeRange {
                context: Rc::as_ptr(&node.queries) as usize,
                first: node.id,
                last: node.id,
            });
            for child in [&node.yes, &node.no]
                .into_iter()
                .chain(node.test.runtime.iter())
            {
                if let RuntimeGuard::Branch(child) = child {
                    pending.push(child);
                }
            }
        }
        cached.ranges.extend(ranges);
        let nodes = RetainedGuardNodes::new(cached.ranges, limit)?;
        Ok(self.retained_work.get_or_init(|| Box::new(nodes)))
    }
}

pub(super) struct GuardWorkBudget {
    remaining: usize,
}

impl GuardWorkBudget {
    pub(super) fn new(limit: usize) -> Self {
        Self { remaining: limit }
    }

    pub(super) fn consume(&mut self, amount: usize) -> Result<(), super::BoundReason> {
        let Some(remaining) = self.remaining.checked_sub(amount) else {
            self.remaining = 0;
            return Err(super::BoundReason::BudgetNodes);
        };
        self.remaining = remaining;
        Ok(())
    }

    // Every call charges the full reachable union, even across repeated calls on this budget.
    // Certificates contain exactly the distinct nodes reached through yes, no and runtime-test
    // edges; unioning their sets preserves sharing without adding overlapping child counts.
    pub(super) fn include<'a>(
        &mut self,
        guards: impl IntoIterator<Item = &'a RuntimeGuard>,
    ) -> Result<usize, super::BoundReason> {
        let mut guards = guards.into_iter().filter_map(|guard| match guard {
            RuntimeGuard::Branch(node) => Some(node.as_ref()),
            RuntimeGuard::False | RuntimeGuard::True => None,
        });
        let Some(root) = guards.next() else {
            return Ok(0);
        };
        let result = (|| {
            let first = root.retained_nodes(self.remaining)?;
            let Some(second) = guards.next() else {
                return Ok(first.count);
            };
            let third = guards.next();
            if third.is_none() {
                if std::ptr::eq(root, second) {
                    return Ok(first.count);
                }
                let second_nodes = second.retained_nodes(self.remaining)?;
                return RetainedGuardNodes::union_count(
                    &first.ranges,
                    &second_nodes.ranges,
                    self.remaining,
                );
            }
            let mut ranges = first.ranges.clone();
            for node in std::iter::once(second).chain(third).chain(guards) {
                ranges.extend_from_slice(&node.retained_nodes(self.remaining)?.ranges);
                if ranges.len() > self.remaining.saturating_mul(2) {
                    ranges = RetainedGuardNodes::new(ranges, self.remaining)?.ranges;
                }
            }
            Ok(RetainedGuardNodes::new(ranges, self.remaining)?.count)
        })();
        match result {
            Ok(count) => {
                self.consume(count)?;
                Ok(count)
            }
            Err(reason) => {
                self.remaining = 0;
                Err(reason)
            }
        }
    }
}

impl GuardWork for GuardWorkBudget {
    type Error = super::BoundReason;

    fn charge(&mut self) -> Result<(), Self::Error> {
        self.consume(1)
    }
}

#[derive(Debug, Default)]
pub(super) struct DecisionStore {
    next_node: u64,
    collection_limit: usize,
    working: Vec<Rc<DecisionNode>>,
    nodes: FastIntMap<NodeKey, (u64, Weak<DecisionNode>)>,
    applications: FastIntMap<ApplyKey, CachedGuard>,
    choices: FastIntMap<ChoiceKey, CachedGuard>,
    negations: FastIntMap<u64, CachedGuard>,
    projections: FastIntMap<u64, Projection>,
    projection_unions: AHashMap<ProjectionUnionKey, Predicate>,
    tests: FastIntMap<u64, Weak<FrozenTest>>,
    conjunctions: Vec<(Vec<DecisionEdgeKey>, CachedGuard)>,
    queries: Rc<GuardQueries>,
}

#[derive(Clone, Copy)]
struct Goal<'a> {
    guard: &'a RuntimeGuard,
    value: bool,
}

enum GoalStep<'a> {
    Satisfied,
    Contradiction,
    Branch {
        node: &'a DecisionNode,
        yes: bool,
        no: bool,
        expanded: ExpandedSlot,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct GuardProofKey {
    context: usize,
    id: u64,
    value: bool,
}

#[derive(Clone, Copy)]
enum ExpandedSlot {
    Direct(usize),
    Overflow(GuardProofKey),
}

#[derive(Clone, Copy)]
enum BoundSlot {
    Direct(usize),
    Overflow(GuardProofKey),
}

struct ProofAlternative<'a> {
    pending_start: usize,
    checkpoint: usize,
    node: &'a DecisionNode,
    value: bool,
}

enum ProofChange {
    Expanded(ExpandedSlot),
    Bound(BoundSlot),
}

const DIRECT_SEARCH_LIMIT: usize = 1_048_576;

struct DirectGenSet {
    slots: Vec<u32>,
    generation: u32,
    len: usize,
}

impl Default for DirectGenSet {
    fn default() -> Self {
        Self {
            slots: Vec::new(),
            generation: 1,
            len: 0,
        }
    }
}

impl DirectGenSet {
    fn clear(&mut self) {
        if self.len == 0 {
            return;
        }
        self.len = 0;
        let (next, wrapped) = self.generation.overflowing_add(1);
        if wrapped || next == 0 {
            self.slots.fill(0);
            self.generation = 1;
        } else {
            self.generation = next;
        }
    }

    #[inline]
    fn insert(&mut self, index: usize) -> bool {
        if index >= self.slots.len() {
            let new_len = (index + 1)
                .next_power_of_two()
                .clamp(256, DIRECT_SEARCH_LIMIT * 2);
            self.slots.resize(new_len, 0);
        }
        let Some(slot) = self.slots.get_mut(index) else {
            return false;
        };
        if *slot == self.generation {
            return false;
        }
        *slot = self.generation;
        self.len += 1;
        true
    }

    #[inline]
    fn remove(&mut self, index: usize) {
        if let Some(slot) = self.slots.get_mut(index)
            && *slot == self.generation
        {
            *slot = 0;
            self.len -= 1;
        }
    }
}

struct DirectGenBindings {
    slots: Vec<u32>,
    generation: u32,
    len: usize,
}

impl Default for DirectGenBindings {
    fn default() -> Self {
        Self {
            slots: Vec::new(),
            generation: 1,
            len: 0,
        }
    }
}

impl DirectGenBindings {
    fn clear(&mut self) {
        if self.len == 0 {
            return;
        }
        self.len = 0;
        let next = self.generation.wrapping_add(1) & 0x7fff_ffff;
        if next == 0 {
            self.slots.fill(0);
            self.generation = 1;
        } else {
            self.generation = next;
        }
    }

    #[inline]
    fn get(&self, index: usize) -> Option<bool> {
        let slot = *self.slots.get(index)?;
        ((slot >> 1) == self.generation).then_some((slot & 1) != 0)
    }

    #[inline]
    fn insert(&mut self, index: usize, value: bool) -> bool {
        if index >= self.slots.len() {
            let new_len = (index + 1)
                .next_power_of_two()
                .clamp(256, DIRECT_SEARCH_LIMIT);
            self.slots.resize(new_len, 0);
        }
        let Some(slot) = self.slots.get_mut(index) else {
            return false;
        };
        let was_absent = (*slot >> 1) != self.generation;
        *slot = (self.generation << 1) | u32::from(value);
        if was_absent {
            self.len += 1;
        }
        was_absent
    }

    #[inline]
    fn remove(&mut self, index: usize) {
        if let Some(slot) = self.slots.get_mut(index)
            && (*slot >> 1) == self.generation
        {
            *slot = 0;
            self.len -= 1;
        }
    }
}

#[derive(Default)]
struct SearchTables {
    expanded_direct: DirectGenSet,
    expanded_overflow: AHashSet<GuardProofKey>,
    bindings_direct: DirectGenBindings,
    bindings_overflow: AHashMap<GuardProofKey, bool>,
    changes: Vec<ProofChange>,
    bound_direct_ids: Vec<u64>,
}

thread_local! {
    static SEARCH_SCRATCH: RefCell<SearchTables> = RefCell::default();
}

struct SearchScratchGuard {
    tables: SearchTables,
}

impl SearchScratchGuard {
    fn take() -> Self {
        let tables = SEARCH_SCRATCH
            .try_with(|cell| {
                cell.try_borrow_mut()
                    .map(|mut guard| std::mem::take(&mut *guard))
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        Self { tables }
    }
}

impl Drop for SearchScratchGuard {
    fn drop(&mut self) {
        let mut tables = std::mem::take(&mut self.tables);
        tables.expanded_direct.clear();
        if !tables.expanded_overflow.is_empty() {
            tables.expanded_overflow.clear();
        }
        tables.bindings_direct.clear();
        if !tables.bindings_overflow.is_empty() {
            tables.bindings_overflow.clear();
        }
        tables.changes.clear();
        tables.bound_direct_ids.clear();
        if tables.changes.capacity() > 16_384 {
            tables.changes = Vec::new();
        }
        if tables.bound_direct_ids.capacity() > 16_384 {
            tables.bound_direct_ids = Vec::new();
        }
        let _ = SEARCH_SCRATCH.try_with(|cell| {
            if let Ok(mut guard) = cell.try_borrow_mut() {
                *guard = tables;
            }
        });
    }
}

struct Search<'a> {
    primary_context: usize,
    track_direct_bindings: bool,
    pending: Vec<Goal<'a>>,
    scratch: SearchScratchGuard,
}

impl<'a> Search<'a> {
    fn new(primary_context: usize, track_direct_bindings: bool, pending: Vec<Goal<'a>>) -> Self {
        Self {
            primary_context,
            track_direct_bindings,
            pending,
            scratch: SearchScratchGuard::take(),
        }
    }

    #[inline]
    fn bindings_len(&self) -> usize {
        self.scratch.tables.bindings_direct.len + self.scratch.tables.bindings_overflow.len()
    }

    #[inline]
    fn expanded_len(&self) -> usize {
        self.scratch.tables.expanded_direct.len + self.scratch.tables.expanded_overflow.len()
    }

    #[inline]
    fn insert_binding(&mut self, context: usize, id: u64, taken: bool) -> Option<BoundSlot> {
        if context == self.primary_context
            && let Ok(index) = usize::try_from(id)
            && index < DIRECT_SEARCH_LIMIT
        {
            let inserted = self.scratch.tables.bindings_direct.insert(index, taken);
            if inserted {
                if self.track_direct_bindings {
                    self.scratch.tables.bound_direct_ids.push(id);
                }
                return Some(BoundSlot::Direct(index));
            }
            return None;
        }
        let key = GuardProofKey {
            context,
            id,
            value: false,
        };
        self.scratch
            .tables
            .bindings_overflow
            .insert(key, taken)
            .is_none()
            .then_some(BoundSlot::Overflow(key))
    }

    fn collect_true_bindings(&self, context: usize) -> AHashSet<u64> {
        let mut out = AHashSet::new();
        if context == self.primary_context {
            for &id in &self.scratch.tables.bound_direct_ids {
                if let Ok(index) = usize::try_from(id)
                    && self.scratch.tables.bindings_direct.get(index) == Some(true)
                {
                    out.insert(id);
                }
            }
        }
        for (&key, &taken) in &self.scratch.tables.bindings_overflow {
            if taken && key.context == context {
                out.insert(key.id);
            }
        }
        out
    }

    fn solve(
        &mut self,
        work: &mut GuardWorkBudget,
        fork_work: impl Fn(&Self) -> usize,
    ) -> Option<bool> {
        let mut alternatives: Vec<ProofAlternative<'a>> = Vec::new();
        let mut saved_pending: Vec<Goal<'a>> = Vec::new();
        loop {
            loop {
                let Some(goal) = self.pending.pop() else {
                    return Some(true);
                };
                work.consume(1).ok()?;
                let (node, yes, no, expanded) = match self.step(goal) {
                    GoalStep::Satisfied => continue,
                    GoalStep::Contradiction => break,
                    GoalStep::Branch {
                        node,
                        yes,
                        no,
                        expanded,
                    } => (node, yes, no, expanded),
                };
                if !alternatives.is_empty() {
                    self.scratch
                        .tables
                        .changes
                        .push(ProofChange::Expanded(expanded));
                }
                if !yes && !no {
                    break;
                }
                if yes && no {
                    work.consume(fork_work(self)).ok()?;
                    let pending_start = saved_pending.len();
                    saved_pending.extend_from_slice(&self.pending);
                    alternatives.push(ProofAlternative {
                        pending_start,
                        checkpoint: self.scratch.tables.changes.len(),
                        node,
                        value: goal.value,
                    });
                }
                if let Some(binding) = self.enter(node, goal.value, yes)
                    && !alternatives.is_empty()
                {
                    self.scratch
                        .tables
                        .changes
                        .push(ProofChange::Bound(binding));
                }
            }
            let Some(alternative) = alternatives.pop() else {
                return Some(false);
            };
            if let Some(binding) = self.restore(&alternative, &mut saved_pending)
                && !alternatives.is_empty()
            {
                self.scratch
                    .tables
                    .changes
                    .push(ProofChange::Bound(binding));
            }
        }
    }

    fn restore(
        &mut self,
        alternative: &ProofAlternative<'a>,
        saved_pending: &mut Vec<Goal<'a>>,
    ) -> Option<BoundSlot> {
        let ProofAlternative {
            pending_start,
            checkpoint,
            node,
            value,
        } = *alternative;
        self.pending.clear();
        self.pending.extend(saved_pending.drain(pending_start..));
        for change in self.scratch.tables.changes.drain(checkpoint..).rev() {
            match change {
                ProofChange::Expanded(ExpandedSlot::Direct(index)) => {
                    self.scratch.tables.expanded_direct.remove(index);
                }
                ProofChange::Expanded(ExpandedSlot::Overflow(key)) => {
                    self.scratch.tables.expanded_overflow.remove(&key);
                }
                ProofChange::Bound(BoundSlot::Direct(index)) => {
                    self.scratch.tables.bindings_direct.remove(index);
                }
                ProofChange::Bound(BoundSlot::Overflow(key)) => {
                    self.scratch.tables.bindings_overflow.remove(&key);
                }
            }
        }
        self.enter(node, value, false)
    }

    fn step(&mut self, Goal { guard, value }: Goal<'a>) -> GoalStep<'a> {
        let RuntimeGuard::Branch(node) = guard else {
            return if matches!(guard, RuntimeGuard::True) == value {
                GoalStep::Satisfied
            } else {
                GoalStep::Contradiction
            };
        };
        let context = Rc::as_ptr(&node.queries) as usize;
        let expanded = if context == self.primary_context
            && let Ok(id_index) = usize::try_from(node.id)
            && id_index < DIRECT_SEARCH_LIMIT
        {
            let index = (id_index << 1) | usize::from(value);
            if !self.scratch.tables.expanded_direct.insert(index) {
                return GoalStep::Satisfied;
            }
            ExpandedSlot::Direct(index)
        } else {
            let key = GuardProofKey {
                context,
                id: node.id,
                value,
            };
            if !self.scratch.tables.expanded_overflow.insert(key) {
                return GoalStep::Satisfied;
            }
            ExpandedSlot::Overflow(key)
        };
        let fixed = if node.test.runtime.is_none() {
            if context == self.primary_context
                && let Ok(index) = usize::try_from(node.test.id)
                && index < DIRECT_SEARCH_LIMIT
            {
                self.scratch.tables.bindings_direct.get(index)
            } else {
                let atom = GuardProofKey {
                    context,
                    id: node.test.id,
                    value: false,
                };
                self.scratch.tables.bindings_overflow.get(&atom).copied()
            }
        } else {
            None
        };
        let possible = |taken| {
            let arm = if taken { &node.yes } else { &node.no };
            fixed.is_none_or(|fixed| fixed == taken)
                && !matches!(
                    (arm, value),
                    (RuntimeGuard::False, true) | (RuntimeGuard::True, false)
                )
        };
        GoalStep::Branch {
            node,
            yes: possible(true),
            no: possible(false),
            expanded,
        }
    }

    fn enter(&mut self, node: &'a DecisionNode, value: bool, taken: bool) -> Option<BoundSlot> {
        let binding = if let Some(runtime) = &node.test.runtime {
            self.pending.push(Goal {
                guard: runtime,
                value: taken,
            });
            None
        } else {
            self.insert_binding(Rc::as_ptr(&node.queries) as usize, node.test.id, taken)
        };
        // A local contradiction can reject the branch before scanning ambient history.
        self.pending.push(Goal {
            guard: if taken { &node.yes } else { &node.no },
            value,
        });
        binding
    }
}

impl RuntimeGuard {
    fn witnesses(&self) -> u64 {
        match self {
            Self::False => 0,
            Self::True => u64::MAX,
            Self::Branch(node) => node.witnesses,
        }
    }

    fn is_alias_free(&self) -> bool {
        match self {
            Self::False | Self::True => true,
            Self::Branch(node) => node.alias_free,
        }
    }

    fn may_use_capability(&self) -> bool {
        let mut pending = vec![self];
        let mut visited = AHashSet::new();
        while let Some(guard) = pending.pop() {
            let Self::Branch(node) = guard else {
                continue;
            };
            if !visited.insert(Rc::as_ptr(node)) {
                continue;
            }
            if node.test.capability.is_some() || visited.len() > MAX_PROJECTION_WORK {
                return true;
            }
            pending.extend([&node.yes, &node.no]);
            pending.extend(node.test.runtime.iter());
        }
        false
    }

    pub(super) fn is_input_exact(&self) -> bool {
        match self {
            Self::False | Self::True => true,
            Self::Branch(node) => node.input_exact,
        }
    }

    pub(super) fn is_impossible(&self) -> bool {
        match self {
            Self::False => true,
            Self::True => false,
            Self::Branch(node) if node.alias_free || node.witnesses != 0 => false,
            Self::Branch(node) => *node.impossible.get_or_init(|| {
                let queries = &node.queries;
                if queries
                    .witness
                    .borrow_mut()
                    .evaluates_any_true(self, queries)
                {
                    return false;
                }
                if let Some(inputs) = self.find_witness(queries) {
                    queries.witness.borrow_mut().insert(inputs);
                    return false;
                }
                let possible = self.compatible(true, &Self::True, true);
                if possible == Some(true)
                    && let Some(inputs) = queries.canonical.borrow().witness(self)
                {
                    queries.witness.borrow_mut().insert(inputs);
                }
                possible == Some(false)
            }),
        }
    }

    fn find_witness(&self, context: &Rc<GuardQueries>) -> Option<AHashSet<u64>> {
        // Charge only the pending goals copied at a fork.
        // Only a concrete solution can settle the query here.
        let context = Rc::as_ptr(context) as usize;
        let mut search = Search::new(
            context,
            true,
            vec![Goal {
                guard: self,
                value: true,
            }],
        );
        if search.solve(&mut GuardWorkBudget::new(MAX_PROJECTION_WORK), |search| {
            search.pending.len() + 1
        }) != Some(true)
        {
            return None;
        }
        Some(search.collect_true_bindings(context))
    }

    pub(super) fn implies_test(&self, test: &FrozenTest) -> Option<bool> {
        let queries = match self {
            Self::Branch(node) => Some(&node.queries),
            Self::False | Self::True => None,
        };
        let mut pool_pair: Option<(u64, u64)> = None;
        let mut eval_pool = || -> Option<(u64, u64)> {
            if let Some(cached) = pool_pair {
                return Some(cached);
            }
            let queries = queries?;
            let mut witness = queries.witness.borrow_mut();
            let active = witness.active_mask;
            if active == 0 {
                return None;
            }
            let self_bits = witness.eval_guard(self, queries, active)?;
            if self_bits == 0 {
                return None;
            }
            let test_bits = match &test.runtime {
                Some(other) => witness.eval_guard(other, queries, self_bits)?,
                None => witness.input_bits(test.id) & self_bits,
            };
            let pair = (self_bits, test_bits);
            pool_pair = Some(pair);
            Some(pair)
        };
        implied_outcome(self.witnesses(), test.witnesses(), |outcome| {
            if let Some((self_bits, test_bits)) = eval_pool() {
                let matching = if outcome {
                    self_bits & test_bits
                } else {
                    self_bits & !test_bits
                };
                if matching != 0 {
                    return false;
                }
            }
            let compatible = match &test.runtime {
                Some(other) => self.compatible(true, other, outcome),
                None => self.possible_atom(test.id, outcome, true),
            };
            compatible == Some(false)
        })
    }

    pub(super) fn id(&self) -> u64 {
        match self {
            Self::False => 0,
            Self::True => 1,
            Self::Branch(node) => node.id,
        }
    }

    fn decision(&self) -> Option<&Rc<FrozenTest>> {
        match self {
            Self::False | Self::True => None,
            Self::Branch(node) => Some(&node.test),
        }
    }

    fn arm(&self, decision: u64, taken: bool) -> &Self {
        match self {
            Self::Branch(node) if node.test.id == decision => {
                if taken {
                    &node.yes
                } else {
                    &node.no
                }
            }
            Self::False | Self::True | Self::Branch(_) => self,
        }
    }

    fn possible_atom(&self, decision: u64, taken: bool, outcome: bool) -> Option<bool> {
        let Self::Branch(node) = self else {
            return Some(matches!(self, Self::True) == outcome);
        };
        let key = AtomQuery {
            guard: node.id,
            decision,
            taken,
            outcome,
        };
        if let Some(result) = node.queries.atoms.borrow().get(&key) {
            return *result;
        }
        let result = self.possible_atom_uncached(decision, taken, outcome);
        let mut cache = node.queries.atoms.borrow_mut();
        if cache.len() >= MAX_GUARD_QUERIES {
            cache.clear();
        }
        cache.insert(key, result);
        result
    }

    fn possible_atom_uncached(&self, decision: u64, taken: bool, outcome: bool) -> Option<bool> {
        let mut work = GuardWorkBudget::new(MAX_PROJECTION_WORK);
        if let Self::Branch(root) = self
            && root.alias_free
        {
            let mut pending = vec![self];
            let mut visited = AHashSet::new();
            loop {
                let Some(guard) = pending.pop() else {
                    return Some(false);
                };
                work.consume(1).ok()?;
                match guard {
                    Self::False if !outcome => return Some(true),
                    Self::True if outcome => return Some(true),
                    Self::False | Self::True => {}
                    Self::Branch(node) if !Rc::ptr_eq(&root.queries, &node.queries) => break,
                    Self::Branch(node) if !visited.insert(Rc::as_ptr(node)) => {}
                    Self::Branch(node) if node.test.id == decision => {
                        pending.push(if taken { &node.yes } else { &node.no });
                    }
                    Self::Branch(node) => pending.extend([&node.yes, &node.no]),
                }
            }
        }
        let atom = DecisionEdgeKey { decision, taken };
        if let Self::Branch(node) = self
            && let Some(result) = node.queries.canonical.borrow_mut().possible_atom(
                self,
                &atom,
                outcome,
                Rc::as_ptr(&node.queries),
            )
        {
            return Some(result);
        }
        self.satisfiable(&Self::True, outcome, true, Some(&atom), &mut work)
    }

    pub(super) fn overlaps(&self, other: &Self) -> bool {
        if self.witnesses() & other.witnesses() != 0 {
            return true;
        }
        match (self, other) {
            (Self::Branch(left), Self::Branch(right))
                if Rc::ptr_eq(&left.queries, &right.queries)
                    && left
                        .queries
                        .witness
                        .borrow_mut()
                        .overlaps(self, other, &left.queries) =>
            {
                return true;
            }
            (Self::Branch(node), Self::True) | (Self::True, Self::Branch(node))
                if node.queries.witness.borrow_mut().evaluates_any_true(
                    if matches!(self, Self::Branch(_)) {
                        self
                    } else {
                        other
                    },
                    &node.queries,
                ) =>
            {
                return true;
            }
            _ => {}
        }
        self.compatible(true, other, true).unwrap_or(true)
    }

    fn compatible(&self, outcome: bool, other: &Self, other_outcome: bool) -> Option<bool> {
        let _query = tracing::debug_span!(
            target: "helm_schema_ir::counters",
            "runtime_guard_compatibility"
        )
        .entered();
        let queries = match (self, other) {
            (Self::Branch(left), Self::Branch(right)) => {
                if !Rc::ptr_eq(&left.queries, &right.queries) {
                    return self.compatible_uncached(outcome, other, other_outcome);
                }
                &left.queries
            }
            (Self::Branch(node), Self::False | Self::True)
            | (Self::False | Self::True, Self::Branch(node)) => &node.queries,
            (Self::False | Self::True, Self::False | Self::True) => {
                return Some(
                    matches!(self, Self::True) == outcome
                        && matches!(other, Self::True) == other_outcome,
                );
            }
        };
        let key = CompatibilityQuery {
            left: self.id(),
            right: other.id(),
            left_outcome: outcome,
            right_outcome: other_outcome,
        };
        if let Some(result) = queries.compatibilities.borrow().get(&key) {
            return *result;
        }
        let result = self.compatible_uncached(outcome, other, other_outcome);
        let mut cache = queries.compatibilities.borrow_mut();
        if cache.len() >= MAX_GUARD_QUERIES {
            cache.clear();
        }
        cache.insert(key, result);
        result
    }

    fn compatible_uncached(
        &self,
        outcome: bool,
        other: &Self,
        other_outcome: bool,
    ) -> Option<bool> {
        let queries = match (self, other) {
            (Self::Branch(node), _) | (Self::False | Self::True, Self::Branch(node)) => {
                Some(&node.queries)
            }
            (Self::False | Self::True, Self::False | Self::True) => None,
        };
        let search = || {
            self.satisfiable(
                other,
                outcome,
                other_outcome,
                None,
                &mut GuardWorkBudget::new(MAX_PROJECTION_WORK),
            )
        };
        let Some(queries) = queries else {
            return search();
        };
        if let (Self::Branch(left), Self::Branch(right)) = (self, other)
            && !Rc::ptr_eq(&left.queries, &right.queries)
        {
            return search();
        }
        let mut canonical = queries.canonical.borrow_mut();
        let operands = [(self, outcome), (other, other_outcome)];
        let context = Rc::as_ptr(queries);
        if canonical.has_forms([self, other], context) {
            canonical.compatible(operands, context).or_else(search)
        } else {
            // A cold diagram can build both sides of a large runtime choice.
            // A short proof can settle the same query before either side is built.
            search().or_else(|| canonical.compatible(operands, context))
        }
    }

    #[tracing::instrument(skip_all, target = "helm_schema_ir::value::guard_proofs")]
    fn satisfiable<'a>(
        &'a self,
        other: &'a Self,
        outcome: bool,
        other_outcome: bool,
        binding: Option<&DecisionEdgeKey>,
        work: &mut GuardWorkBudget,
    ) -> Option<bool> {
        let primary_context = match (self, other) {
            (Self::Branch(node), _) | (_, Self::Branch(node)) => Rc::as_ptr(&node.queries) as usize,
            _ => 0,
        };
        let mut search = Search::new(
            primary_context,
            false,
            vec![
                Goal {
                    guard: self,
                    value: outcome,
                },
                Goal {
                    guard: other,
                    value: other_outcome,
                },
            ],
        );
        if let Some(binding) = binding {
            let context = match self {
                Self::Branch(node) => Rc::as_ptr(&node.queries) as usize,
                Self::False | Self::True => 0,
            };
            let _ = search.insert_binding(context, binding.decision, binding.taken);
        }
        // Preserve the work charged for a snapshot of the current proof.
        search.solve(work, |search| {
            search.pending.len() + search.bindings_len() + search.expanded_len() + 1
        })
    }
}

static WITNESS_HASHER: std::sync::OnceLock<ahash::RandomState> = std::sync::OnceLock::new();

impl FrozenTest {
    fn witnesses(&self) -> u64 {
        self.runtime.as_ref().map_or_else(
            || {
                WITNESS_HASHER
                    .get_or_init(|| ahash::RandomState::with_seeds(1, 2, 3, 4))
                    .hash_one(self.id)
            },
            RuntimeGuard::witnesses,
        )
    }

    pub(super) fn capability_guard(
        &self,
        taken: bool,
    ) -> Option<helm_schema_core::CapabilityGuard> {
        use helm_schema_core::CapabilityGuard;
        let CapabilityGuard::Has { api } = self.capability.as_ref()? else {
            return None;
        };
        Some(if taken {
            CapabilityGuard::Has { api: api.clone() }
        } else {
            CapabilityGuard::NotHas { api: api.clone() }
        })
    }

    pub(super) fn placement_capability(
        &self,
        taken: bool,
    ) -> Option<helm_schema_core::CapabilityGuard> {
        self.capability_guard(taken).or_else(|| {
            (self.coverage != Coverage::Exact
                && self
                    .runtime
                    .as_ref()
                    .is_some_and(RuntimeGuard::may_use_capability))
            .then(|| helm_schema_core::CapabilityGuard::Opaque {
                text: format!("executed output {} {taken}", self.id),
            })
        })
    }

    /// The independently proved conditions for selecting the true and false arms.
    pub(super) fn certified_guards(&self) -> Option<[&Predicate; 2]> {
        let certified = match self.coverage {
            Coverage::Exact | Coverage::CertifiedPartial => true,
            Coverage::Partial => {
                self.runtime.is_some()
                    && (self.when_true != Predicate::False || self.when_false != Predicate::False)
            }
        };
        (certified
            && !self.when_true.contains_approximation()
            && !self.when_false.contains_approximation())
        .then_some([&self.when_true, &self.when_false])
    }

    /// Whether this selects between joined paths that no input predicate tells apart: its sides
    /// differ only in the runtime path that reached them.
    pub(super) fn is_opaque_choice(&self) -> bool {
        self.runtime.is_some()
            && self.coverage != Coverage::Exact
            && self.when_true == Predicate::False
            && self.when_false == Predicate::False
    }

    pub(super) fn possible_predicate(&self, taken: bool) -> Predicate {
        if self.coverage == Coverage::Exact {
            if taken {
                self.when_true.clone()
            } else {
                self.when_false.clone()
            }
        } else if self.runtime.is_none() && self.coverage == Coverage::Partial {
            Predicate::True
        } else if taken {
            self.when_false.clone().negated()
        } else {
            self.when_true.clone().negated()
        }
    }

    pub(super) fn implies_outcome(&self, taken: bool, other: &Self) -> Option<bool> {
        if self.id == other.id {
            return Some(taken);
        }
        if self.runtime.is_none() && other.runtime.is_none() {
            return None;
        }
        let queries = match (&self.runtime, &other.runtime) {
            (Some(RuntimeGuard::Branch(left)), Some(RuntimeGuard::Branch(right))) => {
                Rc::ptr_eq(&left.queries, &right.queries).then_some(&left.queries)
            }
            (Some(RuntimeGuard::Branch(node)), _) | (_, Some(RuntimeGuard::Branch(node))) => {
                Some(&node.queries)
            }
            _ => None,
        };
        let mut pool_pair: Option<(u64, u64)> = None;
        let mut eval_pool = || -> Option<(u64, u64)> {
            if let Some(cached) = pool_pair {
                return Some(cached);
            }
            let queries = queries?;
            let mut witness = queries.witness.borrow_mut();
            let active = witness.active_mask;
            if active == 0 {
                return None;
            }
            let self_raw = match &self.runtime {
                Some(guard) => witness.eval_guard(guard, queries, active)?,
                None => witness.input_bits(self.id) & active,
            };
            let self_bits = if taken { self_raw } else { active & !self_raw };
            if self_bits == 0 {
                return None;
            }
            let other_bits = match &other.runtime {
                Some(guard) => witness.eval_guard(guard, queries, self_bits)?,
                None => witness.input_bits(other.id) & self_bits,
            };
            let pair = (self_bits, other_bits);
            pool_pair = Some(pair);
            Some(pair)
        };
        let witnesses = self.witnesses();
        let witnesses = if taken { witnesses } else { !witnesses };
        implied_outcome(witnesses, other.witnesses(), |outcome| {
            if let Some((self_bits, other_bits)) = eval_pool() {
                let matching = if outcome {
                    self_bits & other_bits
                } else {
                    self_bits & !other_bits
                };
                if matching != 0 {
                    return false;
                }
            }
            let compatible = match (&self.runtime, &other.runtime) {
                (Some(left), Some(right)) => left.compatible(taken, right, outcome),
                (Some(left), None) => left.possible_atom(other.id, outcome, taken),
                (None, Some(right)) => right.possible_atom(self.id, taken, outcome),
                (None, None) => Some(true),
            };
            compatible == Some(false)
        })
    }
}

fn implied_outcome(
    witnesses: u64,
    test: u64,
    mut incompatible: impl FnMut(bool) -> bool,
) -> Option<bool> {
    if witnesses & !test == 0 && incompatible(false) {
        Some(true)
    } else if witnesses & test == 0 && incompatible(true) {
        Some(false)
    } else {
        None
    }
}

#[inline]
fn is_live_id(bits: &[u64], id: u64) -> bool {
    let Ok(word_index) = usize::try_from(id >> 6) else {
        return false;
    };
    bits.get(word_index)
        .is_some_and(|&word| (word & (1_u64 << (id & 63))) != 0)
}

impl DecisionStore {
    #[tracing::instrument(
        skip_all,
        level = "debug",
        target = "helm_schema_ir::value::guard_storage"
    )]
    fn collect_unused(&mut self) {
        if self.nodes.len() < self.collection_limit.max(4096) {
            return;
        }
        // Only execution handles keep guards alive across collection.
        self.conjunctions.clear();
        self.working.clear();
        self.nodes.retain(|_, (_, node)| node.strong_count() != 0);
        let word_count = usize::try_from((self.next_node + 2) >> 6).unwrap_or(0) + 1;
        let mut live = vec![0_u64; word_count];
        if let Some(first) = live.first_mut() {
            *first = 0b11;
        }
        for &(id, _) in self.nodes.values() {
            if let Ok(word_index) = usize::try_from(id >> 6)
                && let Some(word) = live.get_mut(word_index)
            {
                *word |= 1_u64 << (id & 63);
            }
        }
        self.applications.retain(|key, result| {
            is_live_id(&live, key.left) && is_live_id(&live, key.right) && result.is_live()
        });
        self.choices.retain(|key, result| {
            is_live_id(&live, key.condition)
                && is_live_id(&live, key.yes)
                && is_live_id(&live, key.no)
                && result.is_live()
        });
        self.negations
            .retain(|&guard, result| is_live_id(&live, guard) && result.is_live());
        self.projections.retain(|&key, _| is_live_id(&live, key));
        self.tests
            .retain(|&key, test| is_live_id(&live, key) && test.strong_count() != 0);
        self.collection_limit = self.nodes.len().saturating_mul(2).max(4096);
    }

    fn select(
        &mut self,
        test: Rc<FrozenTest>,
        yes: RuntimeGuard,
        no: RuntimeGuard,
    ) -> RuntimeGuard {
        match self.select_with_work(test, yes, no, &mut ExactGuardWork) {
            Ok(guard) => guard,
            Err(never) => match never {},
        }
    }

    fn select_with_work<W: GuardWork>(
        &mut self,
        test: Rc<FrozenTest>,
        yes: RuntimeGuard,
        no: RuntimeGuard,
        work: &mut W,
    ) -> Result<RuntimeGuard, W::Error> {
        if yes == no {
            return Ok(yes);
        }
        let key = NodeKey {
            decision: test.id,
            yes: yes.id(),
            no: no.id(),
        };
        if let Some(node) = self.nodes.get(&key).and_then(|(_, node)| node.upgrade()) {
            return Ok(RuntimeGuard::Branch(node));
        }
        work.charge()?;
        let _node = tracing::debug_span!(target: "helm_schema_ir::counters", "runtime_guard_node")
            .entered();
        let id = self.next_node + 2;
        self.next_node += 1;
        let input_exact = test.runtime.as_ref().map_or(
            test.coverage == Coverage::Exact,
            RuntimeGuard::is_input_exact,
        ) && yes.is_input_exact()
            && no.is_input_exact();
        let alias_free = test.runtime.is_none() && yes.is_alias_free() && no.is_alias_free();
        // Each bit is the result under one fixed assignment of all input decisions.
        // A set bit proves feasibility, while zero leaves the ordinary proof in charge.
        let test_witnesses = test.witnesses();
        let witnesses = (test_witnesses & yes.witnesses()) | (!test_witnesses & no.witnesses());
        let node = Rc::new(DecisionNode {
            id,
            test,
            yes,
            no,
            input_exact,
            alias_free,
            witnesses,
            queries: Rc::clone(&self.queries),
            retained_work: OnceCell::new(),
            impossible: OnceCell::new(),
        });
        // Keep intermediate results reusable until collection, including throughout recursive apply.
        self.working.push(Rc::clone(&node));
        self.nodes.insert(key, (id, Rc::downgrade(&node)));
        Ok(RuntimeGuard::Branch(node))
    }

    fn negate(
        &mut self,
        guard: &RuntimeGuard,
        next_decision: &Cell<u64>,
        work: &mut GuardWorkBudget,
    ) -> RuntimeGuard {
        match guard {
            RuntimeGuard::False => return RuntimeGuard::True,
            RuntimeGuard::True => return RuntimeGuard::False,
            RuntimeGuard::Branch(_) => {}
        }
        if !guard.is_alias_free() {
            work.remaining = 0;
        }
        if let Ok(guard) = self.negate_with_work(guard, work) {
            return guard;
        }
        let result = self.deferred_choice(
            guard.clone(),
            RuntimeGuard::False,
            RuntimeGuard::True,
            next_decision,
        );
        self.negations.insert(guard.id(), CachedGuard::new(&result));
        self.negations.insert(result.id(), CachedGuard::new(guard));
        result
    }

    fn negate_with_work<W: GuardWork>(
        &mut self,
        guard: &RuntimeGuard,
        work: &mut W,
    ) -> Result<RuntimeGuard, W::Error> {
        if let Some(negated) = self
            .negations
            .get(&guard.id())
            .and_then(CachedGuard::upgrade)
        {
            return Ok(negated);
        }
        work.charge()?;
        let result = match guard {
            RuntimeGuard::False => RuntimeGuard::True,
            RuntimeGuard::True => RuntimeGuard::False,
            RuntimeGuard::Branch(node) => {
                let yes = self.negate_with_work(&node.yes, work)?;
                let no = self.negate_with_work(&node.no, work)?;
                self.select_with_work(Rc::clone(&node.test), yes, no, work)?
            }
        };
        self.negations.insert(guard.id(), CachedGuard::new(&result));
        self.negations.insert(result.id(), CachedGuard::new(guard));
        Ok(result)
    }

    fn apply(
        &mut self,
        operation: Operation,
        left: &RuntimeGuard,
        right: &RuntimeGuard,
        next_decision: &Cell<u64>,
        work: &mut GuardWorkBudget,
    ) -> RuntimeGuard {
        if !left.is_alias_free() || !right.is_alias_free() {
            work.remaining = 0;
        }
        if let Ok(guard) = self.apply_with_work(operation, left, right, work) {
            return guard;
        }
        let result = match operation {
            Operation::And => self.deferred_choice(
                left.clone(),
                right.clone(),
                RuntimeGuard::False,
                next_decision,
            ),
            Operation::Or => self.deferred_choice(
                left.clone(),
                RuntimeGuard::True,
                right.clone(),
                next_decision,
            ),
        };
        self.cache_application(
            ApplyKey {
                operation,
                left: left.id().min(right.id()),
                right: left.id().max(right.id()),
            },
            &result,
        );
        result
    }

    fn cache_application(&mut self, key: ApplyKey, result: &RuntimeGuard) {
        if self.applications.len() >= MAX_GUARD_MEMO_ENTRIES {
            self.applications.clear();
            self.queries.conjunctions_dirty.set(true);
        }
        self.applications.insert(key, CachedGuard::new(result));
    }

    #[tracing::instrument(
        skip_all,
        level = "debug",
        target = "helm_schema_ir::counters",
        name = "guard_bound"
    )]
    fn deferred_choice(
        &mut self,
        condition: RuntimeGuard,
        yes: RuntimeGuard,
        no: RuntimeGuard,
        next_decision: &Cell<u64>,
    ) -> RuntimeGuard {
        tracing::debug!(target: "helm_schema_ir::value::guard_boundary", "defer exhausted runtime guard construction");
        let id = next_decision.get();
        next_decision.set(id + 1);
        let test = Rc::new(FrozenTest {
            id,
            when_true: Predicate::False,
            when_false: Predicate::False,
            coverage: Coverage::Partial,
            capability: None,
            runtime: Some(condition),
        });
        self.select(test, yes, no)
    }

    fn choice(
        &mut self,
        condition: &RuntimeGuard,
        yes: &RuntimeGuard,
        no: &RuntimeGuard,
        next_decision: &Cell<u64>,
        work: &mut GuardWorkBudget,
    ) -> RuntimeGuard {
        if [condition, yes, no]
            .into_iter()
            .any(|guard| !guard.is_alias_free())
        {
            work.remaining = 0;
        }
        if let Ok(guard) = self.choice_with_work(condition, yes, no, work) {
            return guard;
        }
        let result =
            self.deferred_choice(condition.clone(), yes.clone(), no.clone(), next_decision);
        self.choices.insert(
            ChoiceKey {
                condition: condition.id(),
                yes: yes.id(),
                no: no.id(),
            },
            CachedGuard::new(&result),
        );
        result
    }

    fn apply_with_work<W: GuardWork>(
        &mut self,
        operation: Operation,
        left: &RuntimeGuard,
        right: &RuntimeGuard,
        work: &mut W,
    ) -> Result<RuntimeGuard, W::Error> {
        let (left_node, right_node) = match (operation, left, right) {
            (Operation::And, RuntimeGuard::False, _) | (Operation::And, _, RuntimeGuard::False) => {
                return Ok(RuntimeGuard::False);
            }
            (Operation::Or, RuntimeGuard::True, _) | (Operation::Or, _, RuntimeGuard::True) => {
                return Ok(RuntimeGuard::True);
            }
            (Operation::And, RuntimeGuard::True, other)
            | (Operation::And, other, RuntimeGuard::True)
            | (Operation::Or, RuntimeGuard::False, other)
            | (Operation::Or, other, RuntimeGuard::False) => return Ok(other.clone()),
            (_, RuntimeGuard::Branch(left_node), RuntimeGuard::Branch(right_node)) => {
                if left_node.id == right_node.id {
                    return Ok(left.clone());
                }
                (left_node, right_node)
            }
        };
        let (min_id, max_id) = if left_node.id < right_node.id {
            (left_node.id, right_node.id)
        } else {
            (right_node.id, left_node.id)
        };
        let key = ApplyKey {
            operation,
            left: min_id,
            right: max_id,
        };
        if let Some(result) = self.applications.get(&key).and_then(CachedGuard::upgrade) {
            return Ok(result);
        }
        work.charge()?;
        // New decisions sort first, keeping independent appended conditions shallow to update.
        let (test, left_yes, right_yes, left_no, right_no) =
            match left_node.test.id.cmp(&right_node.test.id) {
                std::cmp::Ordering::Greater => {
                    (&left_node.test, &left_node.yes, right, &left_node.no, right)
                }
                std::cmp::Ordering::Less => (
                    &right_node.test,
                    left,
                    &right_node.yes,
                    left,
                    &right_node.no,
                ),
                std::cmp::Ordering::Equal => (
                    &right_node.test,
                    &left_node.yes,
                    &right_node.yes,
                    &left_node.no,
                    &right_node.no,
                ),
            };
        let yes = self.apply_with_work(operation, left_yes, right_yes, work)?;
        let no = self.apply_with_work(operation, left_no, right_no, work)?;
        let result = self.select_with_work(Rc::clone(test), yes, no, work)?;
        self.cache_application(key, &result);
        Ok(result)
    }

    fn choice_with_work<W: GuardWork>(
        &mut self,
        condition: &RuntimeGuard,
        yes: &RuntimeGuard,
        no: &RuntimeGuard,
        work: &mut W,
    ) -> Result<RuntimeGuard, W::Error> {
        let mut results: Option<FastIntMap<ChoiceKey, RuntimeGuard>> = None;
        self.choice_query(condition, yes, no, work, &mut results)
    }

    fn choice_query<W: GuardWork>(
        &mut self,
        condition: &RuntimeGuard,
        yes: &RuntimeGuard,
        no: &RuntimeGuard,
        work: &mut W,
        results: &mut Option<FastIntMap<ChoiceKey, RuntimeGuard>>,
    ) -> Result<RuntimeGuard, W::Error> {
        if matches!(condition, RuntimeGuard::False) {
            return Ok(no.clone());
        }
        if matches!(condition, RuntimeGuard::True) || yes == no {
            return Ok(yes.clone());
        }
        if matches!(no, RuntimeGuard::False) {
            return self.apply_with_work(Operation::And, condition, yes, work);
        }
        if matches!(yes, RuntimeGuard::True) {
            return self.apply_with_work(Operation::Or, condition, no, work);
        }
        if matches!(yes, RuntimeGuard::False) && matches!(no, RuntimeGuard::True) {
            return self.negate_with_work(condition, work);
        }
        let key = ChoiceKey {
            condition: condition.id(),
            yes: yes.id(),
            no: no.id(),
        };
        if let Some(local) = results.as_ref()
            && let Some(result) = local.get(&key)
        {
            return Ok(result.clone());
        }
        if let Some(result) = self.choices.get(&key).and_then(CachedGuard::upgrade) {
            if let Some(local) = results.as_mut() {
                local.insert(key, result.clone());
            }
            return Ok(result);
        }
        work.charge()?;
        let mut top = condition.decision();
        if let Some(yes_test) = yes.decision()
            && top.is_none_or(|current| yes_test.id >= current.id)
        {
            top = Some(yes_test);
        }
        if let Some(no_test) = no.decision()
            && top.is_none_or(|current| no_test.id >= current.id)
        {
            top = Some(no_test);
        }
        let Some(test) = top else {
            return Ok(RuntimeGuard::False);
        };
        if results.is_none() {
            *results = Some(FastIntMap::default());
        }
        let selected_yes = self.choice_query(
            condition.arm(test.id, true),
            yes.arm(test.id, true),
            no.arm(test.id, true),
            work,
            results,
        )?;
        let selected_no = self.choice_query(
            condition.arm(test.id, false),
            yes.arm(test.id, false),
            no.arm(test.id, false),
            work,
            results,
        )?;
        let result = self.select_with_work(Rc::clone(test), selected_yes, selected_no, work)?;
        // Constant results can add cache entries without growing the node interner.
        // Keep query-local results independent of eviction, so one query never loses its work.
        if self.choices.len() >= MAX_GUARD_MEMO_ENTRIES {
            self.choices.clear();
        }
        self.choices.insert(key, CachedGuard::new(&result));
        if let Some(local) = results.as_mut() {
            local.insert(key, result.clone());
        }
        Ok(result)
    }

    fn edge(
        &mut self,
        edge: &DecisionEdge,
        next_decision: &Cell<u64>,
        work: &mut GuardWorkBudget,
    ) -> RuntimeGuard {
        let guard = if let Some(guard) = &edge.test.runtime {
            guard.clone()
        } else if let Some(taken) = edge.test.constant_outcome() {
            if taken {
                RuntimeGuard::True
            } else {
                RuntimeGuard::False
            }
        } else {
            self.select(
                Rc::clone(&edge.test),
                RuntimeGuard::True,
                RuntimeGuard::False,
            )
        };
        if edge.taken {
            guard
        } else {
            self.negate(&guard, next_decision, work)
        }
    }

    fn conjunction(&mut self, edges: &[DecisionEdge], next_decision: &Cell<u64>) -> RuntimeGuard {
        // A cached path can skip component work only while those cache entries survive.
        if self.queries.conjunctions_dirty.replace(false) {
            self.conjunctions.clear();
        }
        if edges.len() < 2 {
            return self.conjunction_uncached(edges, next_decision);
        }
        if let Some(result) =
            self.conjunctions
                .iter()
                .rev()
                .find(|(key, _)| {
                    key.len() == edges.len()
                        && key.iter().zip(edges).all(|(key, edge)| {
                            key.decision == edge.test.id && key.taken == edge.taken
                        })
                })
                .and_then(|(_, result)| result.upgrade())
        {
            return result;
        }
        let result = self.conjunction_uncached(edges, next_decision);
        // Capture only while every component cache hit remains valid; keep results weak.
        if !self.queries.conjunctions_dirty.get() {
            if self.conjunctions.len() >= MAX_CONJUNCTIONS {
                self.conjunctions.clear();
            }
            let key = edges
                .iter()
                .map(|DecisionEdge { test, taken }| DecisionEdgeKey {
                    decision: test.id,
                    taken: *taken,
                })
                .collect();
            self.conjunctions.push((key, CachedGuard::new(&result)));
        }
        result
    }

    fn conjunction_uncached(
        &mut self,
        edges: &[DecisionEdge],
        next_decision: &Cell<u64>,
    ) -> RuntimeGuard {
        let mut result = RuntimeGuard::True;
        let mut work = GuardWorkBudget::new(MAX_PROJECTION_WORK);
        for edge in edges {
            let next = self.edge(edge, next_decision, &mut work);
            result = self.apply(Operation::And, &result, &next, next_decision, &mut work);
        }
        result
    }

    fn project(
        &mut self,
        guard: &RuntimeGuard,
        memo: &helm_schema_core::PredicateMemo,
    ) -> Projection {
        let mut remaining = MAX_PROJECTION_WORK;
        let Projection {
            necessary,
            sufficient,
        } = self.project_with_work(guard, &mut remaining);
        let exact = necessary == sufficient;
        let necessary = normalize_projection(necessary, memo, &mut remaining);
        let sufficient = if exact {
            necessary.clone().unwrap_or(Predicate::False)
        } else {
            normalize_projection(sufficient, memo, &mut remaining).unwrap_or(Predicate::False)
        };
        let result = Projection {
            necessary: necessary.unwrap_or(Predicate::True),
            sufficient,
        };
        // A completed bounded query remains a sound answer even when it widened.
        self.projections.insert(guard.id(), result.clone());
        result
    }

    #[tracing::instrument(skip_all)]
    fn project_with_work(&mut self, guard: &RuntimeGuard, remaining: &mut usize) -> Projection {
        let key = guard.id();
        if let Some(projection) = self.projections.get(&key) {
            return projection.clone();
        }
        if matches!(guard, RuntimeGuard::Branch(_)) {
            let Some(next) = remaining.checked_sub(1) else {
                tracing::debug!(reason = ?super::BoundReason::BudgetPredicate, "widen exhausted runtime guard projection");
                return Projection {
                    necessary: Predicate::True,
                    sufficient: Predicate::False,
                };
            };
            *remaining = next;
        }
        let result = match guard {
            RuntimeGuard::False => Projection {
                necessary: Predicate::False,
                sufficient: Predicate::False,
            },
            RuntimeGuard::True => Projection {
                necessary: Predicate::True,
                sufficient: Predicate::True,
            },
            RuntimeGuard::Branch(node) => {
                let yes = self.project_with_work(&node.yes, remaining);
                // A partial arm with both outcomes possible absorbs the sibling's input proofs.
                if node.test.coverage == Coverage::Partial
                    && yes.necessary == Predicate::True
                    && yes.sufficient == Predicate::False
                {
                    if *remaining > 0 {
                        self.projections.insert(key, yes.clone());
                    }
                    return yes;
                }
                let no = self.project_with_work(&node.no, remaining);
                match node.test.coverage {
                    Coverage::Exact => {
                        let exact =
                            yes.necessary == yes.sufficient && no.necessary == no.sufficient;
                        let necessary = self.project_union_with_work(
                            vec![
                                Predicate::all(vec![node.test.when_true.clone(), yes.necessary]),
                                Predicate::all(vec![node.test.when_false.clone(), no.necessary]),
                            ],
                            remaining,
                        );
                        // An exact decision partitions its domain. Adding both child proofs
                        // again is redundant and doubles expressions after normalization caps.
                        let sufficient = if exact {
                            necessary.clone().unwrap_or(Predicate::False)
                        } else {
                            self.project_union_with_work(
                                vec![
                                    Predicate::all(vec![
                                        node.test.when_true.clone(),
                                        yes.sufficient,
                                    ]),
                                    Predicate::all(vec![
                                        node.test.when_false.clone(),
                                        no.sufficient,
                                    ]),
                                ],
                                remaining,
                            )
                            .unwrap_or(Predicate::False)
                        };
                        Projection {
                            necessary: necessary.unwrap_or(Predicate::True),
                            sufficient,
                        }
                    }
                    Coverage::Partial | Coverage::CertifiedPartial => {
                        self.project_partial(node, yes, no, remaining)
                    }
                }
            }
        };
        if *remaining > 0 {
            self.projections.insert(key, result.clone());
        }
        result
    }

    fn project_partial(
        &mut self,
        node: &DecisionNode,
        yes: Projection,
        no: Projection,
        remaining: &mut usize,
    ) -> Projection {
        // Certificates are optional precision; retain their local syntax ceiling as well.
        const MAX_CERTIFICATE_SYNTAX: usize = 64;
        let fallback = Projection {
            necessary: self
                .project_union_with_work(
                    vec![yes.necessary.clone(), no.necessary.clone()],
                    remaining,
                )
                .unwrap_or(Predicate::True),
            sufficient: charged_projection(
                Predicate::all(vec![yes.sufficient.clone(), no.sufficient.clone()]),
                remaining,
            )
            .map(fold_conjunction_constants)
            .unwrap_or(Predicate::False),
        };
        if node.test.coverage != Coverage::CertifiedPartial {
            return fallback;
        }
        // Charge certificate traversal before inspecting or composing its predicates.
        if charged_projection(
            Predicate::all(vec![
                node.test.when_true.clone(),
                node.test.when_false.clone(),
            ]),
            remaining,
        )
        .is_none()
            || node.test.when_true.contains_approximation()
            || node.test.when_false.contains_approximation()
        {
            return fallback;
        }
        let necessary = self.project_union_with_work(
            vec![
                Predicate::all(vec![node.test.when_false.negated(), yes.necessary]),
                Predicate::all(vec![node.test.when_true.negated(), no.necessary]),
            ],
            remaining,
        );
        let sufficient = self.project_union_with_work(
            vec![
                Predicate::all(vec![node.test.when_true.clone(), yes.sufficient.clone()]),
                Predicate::all(vec![node.test.when_false.clone(), no.sufficient.clone()]),
                Predicate::all(vec![yes.sufficient, no.sufficient]),
            ],
            remaining,
        );
        match (
            necessary.filter(|predicate| predicate.syntax_size() <= MAX_CERTIFICATE_SYNTAX),
            sufficient.filter(|predicate| predicate.syntax_size() <= MAX_CERTIFICATE_SYNTAX),
        ) {
            (Some(necessary), Some(sufficient)) => Projection {
                necessary,
                sufficient,
            },
            (Some(_) | None, None) | (None, Some(_)) => fallback,
        }
    }

    // Frozen formulas retain neither runtime guards nor heaps.
    // Exhaustion belongs to the current query, so only successful projections are cached.
    fn project_union_with_work(
        &mut self,
        parts: Vec<Predicate>,
        remaining: &mut usize,
    ) -> Option<Predicate> {
        let key = ProjectionUnionKey { parts };
        if let Some(result) = self.projection_unions.get(&key) {
            return Some(result.clone());
        }
        let result = project_union(key.parts.clone(), remaining)?;
        if self.projection_unions.len() >= MAX_PROJECTION_UNIONS {
            self.projection_unions.clear();
        }
        self.projection_unions.insert(key, result.clone());
        Some(result)
    }
}

fn normalize_projection(
    predicate: Predicate,
    memo: &helm_schema_core::PredicateMemo,
    remaining: &mut usize,
) -> Option<Predicate> {
    // Normalization may exhaust its allowance without invalidating the constructed proof.
    let normalized = memo
        .normalize_bounded(predicate.clone(), remaining)
        .unwrap_or(predicate);
    (normalized.syntax_size() <= MAX_PROJECTION_WORK).then_some(normalized)
}

fn charged_projection(predicate: Predicate, remaining: &mut usize) -> Option<Predicate> {
    let Some(size) = predicate.node_work(*remaining) else {
        *remaining = 0;
        tracing::debug!(reason = ?super::BoundReason::BudgetPredicate, "widen guard projection");
        return None;
    };
    *remaining -= size;
    Some(predicate)
}

fn project_union(mut parts: Vec<Predicate>, remaining: &mut usize) -> Option<Predicate> {
    charged_projection(Predicate::Or(parts.clone()), remaining)?;
    parts = parts
        .into_iter()
        .map(fold_conjunction_constants)
        .filter(|part| part != &Predicate::False)
        .collect();
    match parts.as_slice() {
        [] => return Some(Predicate::False),
        [part] => return Some(part.clone()),
        _ => {}
    }
    let terms: Vec<std::collections::BTreeSet<_>> = parts
        .iter()
        .map(|part| match part.kind() {
            PredicateKind::And(parts) => parts.iter().cloned().collect(),
            PredicateKind::True
            | PredicateKind::False
            | PredicateKind::Guard(_)
            | PredicateKind::Not(_)
            | PredicateKind::Or(_)
            | PredicateKind::Approximate { .. } => std::collections::BTreeSet::from([part.clone()]),
        })
        .collect();
    let Some(first) = terms.first() else {
        return Some(Predicate::False);
    };
    let common = terms.iter().skip(1).fold(first.clone(), |common, term| {
        common.intersection(term).cloned().collect()
    });
    if common.is_empty() {
        return Some(Predicate::Or(parts));
    }
    // Retain the shared prefix in the DAG; normalize only the complete query.
    let suffix = Predicate::Or(
        terms
            .iter()
            .map(|term| Predicate::all(term.difference(&common).cloned().collect()))
            .collect(),
    );
    Some(fold_conjunction_constants(Predicate::all(
        common.into_iter().chain([suffix]).collect(),
    )))
}

fn fold_conjunction_constants(predicate: Predicate) -> Predicate {
    let PredicateKind::And(parts) = predicate.kind() else {
        return predicate;
    };
    let parts = Conjunction::new(parts.iter().cloned()).into_vec();
    if parts.contains(&Predicate::False) {
        Predicate::False
    } else {
        Predicate::all(parts)
    }
}

impl Arena {
    /// Joins two continuations' paths at their fork point (ADR 0072 §2).
    ///
    /// Reachability returns to the fork point when the two tails cover it; otherwise the
    /// disjunction of their branches is the joined branch. The disjunction of the whole tails is
    /// the joined survival, which refines feasibility only. Analysis validity is not on the path
    /// ([`super::validity`]).
    /// Each view joins as `ITE(decision, left, right)`: the union of the tails when they are
    /// disjoint, and each source path gated by an independent choice when they overlap.
    #[tracing::instrument(skip_all)]
    pub(super) fn join_paths(&self, left: &Path, right: &Path) -> super::state::ContinuationJoin {
        let Divergence {
            common,
            left: left_tail,
            right: right_tail,
        } = left.diverge(right);
        if let ([left], [right]) = (left_tail.as_slice(), right_tail.as_slice())
            && left.kind() == LinkKind::Branch
            && right.kind() == LinkKind::Branch
            && left.edge().taken != right.edge().taken
            && Rc::ptr_eq(&left.edge().test, &right.edge().test)
        {
            return super::state::ContinuationJoin {
                decision: Rc::clone(&left.edge().test),
                active: common,
                taken: left.edge().taken,
            };
        }
        let mut store = self.guards.borrow_mut();
        let (decision, taken) = self.join_decision(&mut store, &left_tail, &right_tail);
        let mut work = GuardWorkBudget::new(MAX_PROJECTION_WORK);
        let selector = store.edge(
            &DecisionEdge {
                test: Rc::clone(&decision),
                taken,
            },
            &self.next_decision,
            &mut work,
        );
        let mut join = |kept: fn(LinkKind) -> bool| {
            let [left, right] = [&left_tail, &right_tail]
                .map(|tail| store.conjunction(&tail_edges(tail, kept), &self.next_decision));
            store.choice(&selector, &left, &right, &self.next_decision, &mut work)
        };
        let reach = join(|kind| kind == LinkKind::Branch);
        let survival = left_tail
            .iter()
            .chain(&right_tail)
            .any(|link| link.kind() == LinkKind::Survival)
            .then(|| join(|_| true));
        let mut active = common;
        for (guard, kind) in [
            (Some(reach), LinkKind::Branch),
            (survival, LinkKind::Survival),
        ] {
            let Some(guard) = guard else {
                continue;
            };
            let known = self.path_guard_in(&mut store, &active);
            let test = self.guard_test(&mut store, guard);
            if test.constant_outcome() != Some(true) && known.implies_test(&test) != Some(true) {
                active.push(DecisionEdge { test, taken: true }, kind);
            }
        }
        super::state::ContinuationJoin {
            decision,
            active,
            taken,
        }
    }

    /// The test that selects the left tail's values at a join: an opposite first edge, the left
    /// tail itself when the tails are disjoint, or an independent choice when they overlap.
    /// Which continuation a document takes depends on its branches and survivals only.
    fn join_decision(
        &self,
        store: &mut DecisionStore,
        left_tail: &[&PathLink],
        right_tail: &[&PathLink],
    ) -> (Rc<FrozenTest>, bool) {
        let left_edges = tail_edges(left_tail, |_| true);
        let right_edges = tail_edges(right_tail, |_| true);
        if let Some((left, _)) = left_edges
            .first()
            .zip(right_edges.first())
            .filter(|(left, right)| left.test == right.test && left.taken != right.taken)
        {
            return (Rc::clone(&left.test), left.taken);
        }
        let left_guard = store.conjunction(&left_edges, &self.next_decision);
        let right_guard = store.conjunction(&right_edges, &self.next_decision);
        let disjoint = store
            .apply(
                Operation::And,
                &left_guard,
                &right_guard,
                &self.next_decision,
                &mut GuardWorkBudget::new(MAX_PROJECTION_WORK),
            )
            .is_impossible();
        if disjoint {
            (self.guard_test(store, left_guard), true)
        } else {
            // Overlapping abstract paths can carry different outcomes for the same input.
            // Keep both using an independent runtime choice, gated by each source path.
            (
                self.decision(Predicate::False, Predicate::False, Coverage::Partial),
                true,
            )
        }
    }

    pub(super) fn choose_test(
        &self,
        decision: Rc<FrozenTest>,
        yes: Rc<FrozenTest>,
        no: Rc<FrozenTest>,
    ) -> Rc<FrozenTest> {
        // Selecting true/false is the original test, including its independently known subsets.
        if yes.constant_outcome() == Some(true) && no.constant_outcome() == Some(false) {
            return decision;
        }
        let mut store = self.guards.borrow_mut();
        let condition = store.edge(
            &DecisionEdge {
                test: decision,
                taken: true,
            },
            &self.next_decision,
            &mut GuardWorkBudget::new(MAX_PROJECTION_WORK),
        );
        let yes = store.edge(
            &DecisionEdge {
                test: yes,
                taken: true,
            },
            &self.next_decision,
            &mut GuardWorkBudget::new(MAX_PROJECTION_WORK),
        );
        let no = store.edge(
            &DecisionEdge {
                test: no,
                taken: true,
            },
            &self.next_decision,
            &mut GuardWorkBudget::new(MAX_PROJECTION_WORK),
        );
        let runtime = store.choice(
            &condition,
            &yes,
            &no,
            &self.next_decision,
            &mut GuardWorkBudget::new(MAX_PROJECTION_WORK),
        );
        self.guard_test(&mut store, runtime)
    }

    pub(super) fn runtime_path(&self, edges: &[DecisionEdge]) -> RuntimeGuard {
        self.guards
            .borrow_mut()
            .conjunction(edges, &self.next_decision)
    }

    #[tracing::instrument(
        skip_all,
        level = "debug",
        target = "helm_schema_ir::value::guard_storage",
        fields(nodes = store.nodes.len(), applications = store.applications.len(), projections = store.projections.len(), tests = store.tests.len())
    )]
    fn guard_test(&self, store: &mut DecisionStore, runtime: RuntimeGuard) -> Rc<FrozenTest> {
        store.collect_unused();
        let key = runtime.id();
        if let Some(test) = store.tests.get(&key).and_then(Weak::upgrade) {
            return test;
        }
        let Projection {
            necessary,
            sufficient,
        } = store.project(&runtime, &self.predicate_memo);
        self.intern_guard_test(store, runtime, &necessary, sufficient)
    }

    fn intern_guard_test(
        &self,
        store: &mut DecisionStore,
        runtime: RuntimeGuard,
        necessary: &Predicate,
        sufficient: Predicate,
    ) -> Rc<FrozenTest> {
        let key = runtime.id();
        let coverage = if *necessary == sufficient {
            Coverage::Exact
        } else {
            Coverage::Partial
        };
        let id = self.next_decision.get();
        self.next_decision.set(id + 1);
        let test = Rc::new(FrozenTest {
            id,
            when_true: sufficient,
            when_false: necessary.negated(),
            coverage,
            capability: None,
            runtime: Some(runtime),
        });
        store.tests.insert(key, Rc::downgrade(&test));
        test
    }
}

fn tail_edges(tail: &[&PathLink], kept: impl Fn(LinkKind) -> bool) -> Vec<DecisionEdge> {
    tail.iter()
        .filter(|link| kept(link.kind()))
        .map(|link| link.edge().clone())
        .collect()
}

impl Arena {
    /// Conjoins one edge to a guard, under its own allowance (ADR 0072 §10).
    pub(super) fn conjoin_edge(&self, guard: &RuntimeGuard, edge: &DecisionEdge) -> RuntimeGuard {
        let mut store = self.guards.borrow_mut();
        Self::conjoin_edge_in(&mut store, guard, edge, &self.next_decision)
    }

    pub(super) fn conjoin_edge_in(
        store: &mut DecisionStore,
        guard: &RuntimeGuard,
        edge: &DecisionEdge,
        next_decision: &Cell<u64>,
    ) -> RuntimeGuard {
        let mut work = GuardWorkBudget::new(MAX_PROJECTION_WORK);
        let next = store.edge(edge, next_decision, &mut work);
        store.apply(Operation::And, guard, &next, next_decision, &mut work)
    }

    pub(super) fn complement_runtime_guard(&self, guard: &RuntimeGuard) -> RuntimeGuard {
        self.guards.borrow_mut().negate(
            guard,
            &self.next_decision,
            &mut GuardWorkBudget::new(MAX_PROJECTION_WORK),
        )
    }

    pub(super) fn select_runtime_guard(
        &self,
        condition: &RuntimeGuard,
        yes: &RuntimeGuard,
        no: &RuntimeGuard,
    ) -> RuntimeGuard {
        self.guards.borrow_mut().choice(
            condition,
            yes,
            no,
            &self.next_decision,
            &mut GuardWorkBudget::new(MAX_PROJECTION_WORK),
        )
    }

    pub(super) fn select_runtime_guard_bounded(
        &self,
        condition: &RuntimeGuard,
        yes: &RuntimeGuard,
        no: &RuntimeGuard,
        work: &mut GuardWorkBudget,
    ) -> Result<RuntimeGuard, super::BoundReason> {
        let result = self
            .guards
            .borrow_mut()
            .choice_with_work(condition, yes, no, work)?;
        work.include([&result])?;
        Ok(result)
    }

    pub(super) fn union_runtime_guards(
        &self,
        left: &RuntimeGuard,
        right: &RuntimeGuard,
    ) -> RuntimeGuard {
        self.guards.borrow_mut().apply(
            Operation::Or,
            left,
            right,
            &self.next_decision,
            &mut GuardWorkBudget::new(MAX_PROJECTION_WORK),
        )
    }

    pub(super) fn intersect_runtime_guards(
        &self,
        left: &RuntimeGuard,
        right: &RuntimeGuard,
    ) -> RuntimeGuard {
        self.guards.borrow_mut().apply(
            Operation::And,
            left,
            right,
            &self.next_decision,
            &mut GuardWorkBudget::new(MAX_PROJECTION_WORK),
        )
    }

    pub(super) fn budget_test(&self, guard: RuntimeGuard) -> Rc<FrozenTest> {
        self.guard_test(&mut self.guards.borrow_mut(), guard)
    }
}

#[cfg(test)]
#[path = "../tests/runtime_budget_work.rs"]
mod tests;

impl RuntimeGuard {
    pub(super) fn freeze_requirement(
        &self,
        scope: &super::consumption::RequirementScope,
        remaining: &mut usize,
        memo: &mut AHashMap<(bool, u64), super::consumption::FrozenRequirementEntry>,
    ) -> Option<std::sync::Arc<super::consumption::FrozenRequirementGuard>> {
        self.freeze_requirement_at_depth(scope, remaining, memo, 128)
            .map(|entry| entry.guard)
    }

    fn freeze_requirement_at_depth(
        &self,
        scope: &super::consumption::RequirementScope,
        remaining: &mut usize,
        memo: &mut AHashMap<(bool, u64), super::consumption::FrozenRequirementEntry>,
        depth: usize,
    ) -> Option<super::consumption::FrozenRequirementEntry> {
        use super::consumption::{FrozenRequirementEntry, FrozenRequirementGuard};
        let initial = *remaining;
        if let Self::Branch(node) = self
            && let Some(frozen) = memo.get(&(true, node.id))
        {
            return frozen.charged(remaining, depth);
        }
        let child_depth = depth.checked_sub(1)?;
        *remaining = remaining.checked_sub(1)?;
        let (guard, height) = match self {
            Self::False => (FrozenRequirementGuard::False, 1),
            Self::True => (FrozenRequirementGuard::True, 1),
            Self::Branch(node) => {
                let test = if let Some(test) = memo.get(&(false, node.test.id)) {
                    test.charged(remaining, child_depth)?
                } else {
                    let before_test = *remaining;
                    let test = if let Some(runtime) = &node.test.runtime {
                        runtime.freeze_requirement_at_depth(scope, remaining, memo, child_depth)?
                    } else {
                        if child_depth == 0 {
                            return None;
                        }
                        *remaining = remaining.checked_sub(1)?;
                        let guard = if node.test.coverage == Coverage::Exact {
                            let cost = node
                                .test
                                .when_true
                                .node_work(super::consumption::MAX_REQUIREMENT_FREEZE_WORK)?;
                            *remaining = remaining.checked_sub(cost)?;
                            if node.test.when_true.contains_approximation() {
                                return None;
                            }
                            FrozenRequirementGuard::Predicate(node.test.when_true.clone())
                        } else {
                            FrozenRequirementGuard::Choice(super::consumption::FrozenChoice {
                                scope: scope.clone(),
                                decision: node.test.id,
                            })
                        };
                        FrozenRequirementEntry {
                            guard: std::sync::Arc::new(guard),
                            work: before_test - *remaining,
                            depth: 1,
                        }
                    };
                    memo.insert((false, node.test.id), test.clone());
                    test
                };
                let yes =
                    node.yes
                        .freeze_requirement_at_depth(scope, remaining, memo, child_depth)?;
                let no =
                    node.no
                        .freeze_requirement_at_depth(scope, remaining, memo, child_depth)?;
                let height = 1 + test.depth.max(yes.depth).max(no.depth);
                (
                    FrozenRequirementGuard::Select {
                        test: test.guard,
                        yes: yes.guard,
                        no: no.guard,
                    },
                    height,
                )
            }
        };
        let entry = FrozenRequirementEntry {
            guard: std::sync::Arc::new(guard),
            work: initial - *remaining,
            depth: height,
        };
        if let Self::Branch(node) = self {
            memo.insert((true, node.id), entry.clone());
        }
        Some(entry)
    }
}

pub(super) struct MemberGuards<'a> {
    arena: &'a super::Arena,
    store: std::cell::RefMut<'a, DecisionStore>,
    work: GuardWorkBudget,
}

impl super::Arena {
    pub(super) fn member_guards(&self) -> MemberGuards<'_> {
        MemberGuards {
            arena: self,
            store: self.guards.borrow_mut(),
            work: GuardWorkBudget::new(128),
        }
    }
}

impl MemberGuards<'_> {
    pub(super) fn select(
        &mut self,
        test: &Rc<FrozenTest>,
        yes: [RuntimeGuard; 2],
        no: [RuntimeGuard; 2],
    ) -> Option<[RuntimeGuard; 2]> {
        if yes == no {
            return Some(yes);
        }
        self.work.consume(1).ok()?;
        let selector = self.store.edge(
            &DecisionEdge {
                test: Rc::clone(test),
                taken: true,
            },
            &self.arena.next_decision,
            &mut self.work,
        );
        if !selector.is_alias_free() {
            return None;
        }
        let [yes_first, yes_second] = yes;
        let [no_first, no_second] = no;
        Some([
            self.store
                .choice_with_work(&selector, &yes_first, &no_first, &mut self.work)
                .ok()?,
            self.store
                .choice_with_work(&selector, &yes_second, &no_second, &mut self.work)
                .ok()?,
        ])
    }

    pub(super) fn test(&mut self, yes: RuntimeGuard, no: &RuntimeGuard) -> Option<Rc<FrozenTest>> {
        let overlap = self
            .store
            .apply_with_work(Operation::And, &yes, no, &mut self.work)
            .ok()?;
        if !overlap.is_impossible() {
            return None;
        }
        self.work.include([&yes, no]).ok()?;
        let key = yes.id();
        if let Some(test) = self.store.tests.get(&key).and_then(Weak::upgrade) {
            test.certified_guards()?;
            return Some(test);
        }
        let Projection {
            necessary,
            sufficient,
        } = self.store.project_with_work(&yes, &mut self.work.remaining);
        charged_projection(
            Predicate::all(vec![necessary.clone(), sufficient.clone()]),
            &mut self.work.remaining,
        )?;
        let test = self
            .arena
            .intern_guard_test(&mut self.store, yes, &necessary, sufficient);
        test.certified_guards()?;
        Some(test)
    }
}
