//! The canonical form of runtime guards: one hash-consed, reduced, ordered decision diagram per
//! decision context over its input decisions (seams P2).
//!
//! A runtime guard may test another runtime guard (a join test, a deferred construction, an abort
//! continuation). Its canonical form composes every such test into the diagram of its holder, so
//! the form depends only on which input decisions the guard admits. Two guards are then
//! compatible exactly when the conjunction of their forms reaches true, which is a walk over the
//! two forms instead of a search through the nested tests.
//!
//! Every form and query runs under its own fixed allowance.
//! Completed recursive results retain the exact work of their cold DAG walk.
//! Shared hits account for that work, preserving overlaps already charged by the current proof.
//! Earlier queries and eviction cannot move an exhaustion boundary; an exhausted composition
//! publishes no result.

use std::{
    cell::{Cell, RefCell, RefMut},
    collections::HashMap,
    hash::{BuildHasherDefault, Hasher},
    rc::Rc,
};

use ahash::AHashSet;

use super::RuntimeGuard;

/// Fast non-cryptographic hasher with `SplitMix64` avalanche for dense integer/tuple BDD keys.
#[derive(Default)]
pub(in crate::value) struct FastIntHasher(u64);

impl Hasher for FastIntHasher {
    #[inline]
    fn finish(&self) -> u64 {
        let mut h = self.0;
        h ^= h >> 30;
        h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        h ^ (h >> 27)
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    }

    #[inline]
    fn write_u8(&mut self, value: u8) {
        self.0 = (self.0.rotate_left(5) ^ u64::from(value)).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    #[inline]
    fn write_u32(&mut self, value: u32) {
        self.0 = (self.0.rotate_left(5) ^ u64::from(value)).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    #[inline]
    fn write_u64(&mut self, value: u64) {
        self.0 = (self.0.rotate_left(5) ^ value).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }

    #[inline]
    fn write_usize(&mut self, value: usize) {
        self.0 = (self.0.rotate_left(5) ^ (value as u64)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
}

pub(in crate::value) type FastIntMap<K, V> = HashMap<K, V, BuildHasherDefault<FastIntHasher>>;

/// Steps one form construction or one compatibility walk may take.
const MAX_CANONICAL_WORK: usize = 16_384;
/// Storage bound for a memo generation.
const MAX_CANONICAL_GENERATION: usize = 1 << 19;
/// Live certificate span bound before clearing expanded certificates (completed values stay).
const MAX_CANONICAL_CERTIFICATES: usize = 1 << 17;
/// Diagram nodes a context keeps before it starts over (answers do not depend on the tables).
/// Unit tests start over far more often, so every query is checked against fresh tables.
const MAX_CANONICAL_NODES: usize = if cfg!(test) {
    64
} else {
    MAX_CANONICAL_GENERATION
};

const FALSE: u32 = 0;
const TRUE: u32 = 1;

#[inline]
fn mix_triple(a: u32, b: u32, c: u32) -> u64 {
    let ab = (u64::from(a) << 32) | u64::from(b);
    let mut h =
        ab.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ u64::from(c).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 30;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

#[inline]
fn mix_form_node(decision: u64, no: u32, yes: u32) -> u64 {
    let mut h = decision.wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ ((u64::from(no) << 32) | u64::from(yes)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 30;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

/// Lossless `[u32; 3]` key encoding for compact flat proof-memo tables.
trait MemoKey: Copy {
    fn to_triple(self) -> [u32; 3];

    #[cfg(test)]
    fn from_triple(triple: [u32; 3]) -> Self;
}

impl MemoKey for [u32; 3] {
    #[inline]
    fn to_triple(self) -> [u32; 3] {
        self
    }

    #[cfg(test)]
    fn from_triple(triple: [u32; 3]) -> Self {
        triple
    }
}

/// Compact 16-byte-per-slot linear-probing table mapping `MemoKey` to non-zero `u32` (`WorkId + 1`).
#[derive(Clone)]
struct FlatTripleWorkTable<K> {
    slots: Vec<[u32; 4]>,
    len: usize,
    _marker: std::marker::PhantomData<K>,
}

impl<K> Default for FlatTripleWorkTable<K> {
    fn default() -> Self {
        Self {
            slots: Vec::new(),
            len: 0,
            _marker: std::marker::PhantomData,
        }
    }
}

impl<K: MemoKey> FlatTripleWorkTable<K> {
    #[inline]
    fn get(&self, key: K) -> Option<u32> {
        if self.len == 0 {
            return None;
        }
        let [k0, k1, k2] = key.to_triple();
        let mask = self.slots.len() - 1;
        let mut index = usize::try_from(mix_triple(k0, k1, k2) & (mask as u64)).unwrap_or(0);
        loop {
            let &[s0, s1, s2, val] = self.slots.get(index)?;
            if val == 0 {
                return None;
            }
            if s0 == k0 && s1 == k1 && s2 == k2 {
                return Some(val);
            }
            index = (index + 1) & mask;
        }
    }

    #[cold]
    #[inline(never)]
    fn grow(&mut self) {
        let new_len = if self.slots.is_empty() {
            64
        } else {
            self.slots.len() * 2
        };
        let mask = new_len - 1;
        let mut next = vec![[0; 4]; new_len];
        for &[k0, k1, k2, val] in &self.slots {
            if val == 0 {
                continue;
            }
            let mut index = usize::try_from(mix_triple(k0, k1, k2) & (mask as u64)).unwrap_or(0);
            while let Some(target) = next.get_mut(index) {
                if target[3] == 0 {
                    *target = [k0, k1, k2, val];
                    break;
                }
                index = (index + 1) & mask;
            }
        }
        self.slots = next;
    }

    #[inline]
    fn get_or_insert_with(&mut self, key: K, make_val: impl FnOnce() -> u32) -> u32 {
        if self.slots.is_empty() || (self.len + 1) * 2 > self.slots.len() {
            self.grow();
        }
        let [k0, k1, k2] = key.to_triple();
        let mask = self.slots.len() - 1;
        let mut index = usize::try_from(mix_triple(k0, k1, k2) & (mask as u64)).unwrap_or(0);
        loop {
            let Some(slot) = self.slots.get_mut(index) else {
                return make_val();
            };
            let [s0, s1, s2, existing] = *slot;
            if existing == 0 {
                let value = make_val();
                *slot = [k0, k1, k2, value];
                self.len += 1;
                return value;
            }
            if s0 == k0 && s1 == k1 && s2 == k2 {
                return existing;
            }
            index = (index + 1) & mask;
        }
    }

    fn clear(&mut self) {
        if self.slots.len() > 65_536 {
            self.slots = Vec::new();
        } else {
            self.slots.fill([0; 4]);
        }
        self.len = 0;
    }

    #[cfg(test)]
    fn iter(&self) -> impl Iterator<Item = (K, WorkId)> + '_ {
        self.slots
            .iter()
            .filter(|slot| slot[3] != 0)
            .map(|&[s0, s1, s2, val]| (K::from_triple([s0, s1, s2]), WorkId(val - 1)))
    }
}

#[derive(Clone, Copy, Default)]
struct FormNodeSlot {
    decision: u64,
    no: u32,
    yes: u32,
    form: u32,
}

/// Flat open-addressing unique table for [`FormNode`] (`form == 0` marks an empty slot).
#[derive(Clone, Default)]
struct FlatFormNodeTable {
    slots: Vec<FormNodeSlot>,
    len: usize,
}

impl FlatFormNodeTable {
    #[cold]
    #[inline(never)]
    fn grow(&mut self) {
        let new_len = if self.slots.is_empty() {
            64
        } else {
            self.slots.len() * 2
        };
        let mask = new_len - 1;
        let mut next = vec![FormNodeSlot::default(); new_len];
        for &slot in &self.slots {
            if slot.form == 0 {
                continue;
            }
            let mut index =
                usize::try_from(mix_form_node(slot.decision, slot.no, slot.yes) & (mask as u64))
                    .unwrap_or(0);
            while let Some(target) = next.get_mut(index) {
                if target.form == 0 {
                    *target = slot;
                    break;
                }
                index = (index + 1) & mask;
            }
        }
        self.slots = next;
    }

    #[inline]
    fn get_or_insert_with(&mut self, node: FormNode, make_form: impl FnOnce() -> u32) -> u32 {
        if self.slots.is_empty() || (self.len + 1) * 2 > self.slots.len() {
            self.grow();
        }
        let mask = self.slots.len() - 1;
        let mut index =
            usize::try_from(mix_form_node(node.decision, node.no, node.yes) & (mask as u64))
                .unwrap_or(0);
        loop {
            let Some(slot) = self.slots.get_mut(index) else {
                return make_form();
            };
            if slot.form == 0 {
                let form = make_form();
                *slot = FormNodeSlot {
                    decision: node.decision,
                    no: node.no,
                    yes: node.yes,
                    form,
                };
                self.len += 1;
                return form;
            }
            if slot.decision == node.decision && slot.no == node.no && slot.yes == node.yes {
                return slot.form;
            }
            index = (index + 1) & mask;
        }
    }

    fn clear(&mut self) {
        if self.slots.len() > 65_536 {
            self.slots = Vec::new();
        } else {
            self.slots.fill(FormNodeSlot::default());
        }
        self.len = 0;
    }

    #[cfg(test)]
    fn contains_key(&self, node: &FormNode) -> bool {
        if self.len == 0 {
            return false;
        }
        let mask = self.slots.len() - 1;
        let mut index =
            usize::try_from(mix_form_node(node.decision, node.no, node.yes) & (mask as u64))
                .unwrap_or(0);
        loop {
            let Some(slot) = self.slots.get(index) else {
                return false;
            };
            if slot.form == 0 {
                return false;
            }
            if slot.decision == node.decision && slot.no == node.no && slot.yes == node.yes {
                return true;
            }
            index = (index + 1) & mask;
        }
    }

    #[cfg(test)]
    fn iter(&self) -> impl Iterator<Item = (FormNode, u32)> + '_ {
        self.slots.iter().filter(|slot| slot.form != 0).map(|slot| {
            (
                FormNode {
                    decision: slot.decision,
                    no: slot.no,
                    yes: slot.yes,
                },
                slot.form,
            )
        })
    }
}

/// One internal node: the input decision it tests (larger decisions nearer the root, the order
/// the decision store builds in) and its two cofactors.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct FormNode {
    decision: u64,
    no: u32,
    yes: u32,
}

thread_local! {
    static NEXT_CANONICAL_GENERATION: Cell<u64> = const { Cell::new(1) };
}

fn next_canonical_generation() -> u64 {
    NEXT_CANONICAL_GENERATION.with(|next| {
        let generation = next.get();
        let following = generation.wrapping_add(1);
        next.set(if following == 0 { 1 } else { following });
        generation
    })
}

/// A runtime guard node's canonical form, kept on the node so it dies with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FormSlot {
    Unformed,
    /// The node's construction ran out of its allowance; this belongs to the immutable node.
    Exhausted,
    /// A form id, valid only within the table generation that built it.
    Formed {
        generation: u64,
        form: u32,
    },
}

pub(super) struct CanonicalGuards {
    nodes: Vec<FormNode>,
    unique: FlatFormNodeTable,
    /// Distinct table generation; a node's form id from any other table or generation has expired.
    generation: u64,
    /// Completed constructions and their cold charges, keyed by operand forms.
    /// Form ids name one diagram within a generation, and `start_query` clears both tables.
    composed: ProofMemo<[u32; 3], u32>,
    /// Completed ordered compatibility searches and their full cold charges.
    compatible: ProofMemo<[Polar; 2], bool>,
    /// Eviction capacity, independent of the proof allowance.
    memo_capacity: usize,
    /// Reusable traversal stacks for iterative ITE and compatibility proofs.
    ite_pending: Vec<IteFrame>,
    joint_pending: Vec<JointFrame>,
}

/// Identities survive result eviction, so overlapping certificates still name the same work.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct WorkId(u32);

impl WorkId {
    fn index(self) -> usize {
        usize::try_from(self.0).unwrap_or(usize::MAX)
    }

    fn ordinal(self) -> u32 {
        self.0
    }
}

#[derive(Clone, Copy)]
struct WorkSpan {
    first: WorkId,
    last: WorkId,
}

impl WorkSpan {
    fn count(self) -> usize {
        usize::try_from(self.last.ordinal() - self.first.ordinal() + 1).unwrap_or(usize::MAX)
    }

    fn touches(self, other: Self) -> bool {
        self.first.ordinal() <= other.last.ordinal().saturating_add(1)
            && other.first.ordinal() <= self.last.ordinal().saturating_add(1)
    }

    fn union(self, other: Self) -> Self {
        Self {
            first: self.first.min(other.first),
            last: self.last.max(other.last),
        }
    }
}

/// Persistent radix sets share unchanged subtrees across completed cold work certificates.
#[derive(Clone, Default)]
enum WorkSet {
    #[default]
    Empty,
    Span(WorkSpan),
    Bits {
        base: u32,
        bits: u32,
    },
    Branch(Rc<WorkBranch>),
}

/// Counts physical radix allocations across shared certificates and query scratch.
#[derive(Default)]
struct WorkStorage {
    live: Cell<usize>,
    next_query: Cell<u64>,
    // Each proof borrows the scratch words for one epoch.
    marks: RefCell<Vec<MarkedWord>>,
}

#[derive(Clone, Copy, Default)]
struct MarkedWord {
    epoch: u64,
    bits: u32,
}

struct WorkBranch {
    storage: Rc<WorkStorage>,
    // A completed include has marked every identity below this branch.
    included_in: Cell<u64>,
    left: WorkSet,
    right: WorkSet,
    bounds: WorkSpan,
    count: usize,
}

impl Drop for WorkBranch {
    fn drop(&mut self) {
        self.storage.live.set(self.storage.live.get() - 1);
    }
}

struct WorkSplit {
    low: WorkSet,
    high: WorkSet,
    reuse: Option<Rc<WorkBranch>>,
}

impl WorkSet {
    fn count(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Span(span) => span.count(),
            Self::Bits { base: _, bits } => {
                usize::try_from(bits.count_ones()).unwrap_or(usize::MAX)
            }
            Self::Branch(branch) => branch.count,
        }
    }

    fn bounds(&self) -> Option<WorkSpan> {
        match self {
            Self::Empty => None,
            Self::Span(span) => Some(*span),
            Self::Bits { base, bits } => Some(WorkSpan {
                first: WorkId(*base + bits.trailing_zeros()),
                last: WorkId(*base + 31 - bits.leading_zeros()),
            }),
            Self::Branch(branch) => Some(branch.bounds),
        }
    }

    #[cfg(test)]
    fn contains(&self, id: WorkId) -> bool {
        match self {
            Self::Empty => false,
            Self::Span(span) => span.first <= id && id <= span.last,
            Self::Bits { base, bits } => {
                id.ordinal() & !31 == *base && bits & (1 << (id.ordinal() & 31)) != 0
            }
            Self::Branch(branch) => {
                if id < branch.bounds.first || id > branch.bounds.last {
                    return false;
                }
                if branch.left.bounds().is_some_and(|bounds| id <= bounds.last) {
                    branch.left.contains(id)
                } else {
                    branch.right.contains(id)
                }
            }
        }
    }

    fn word(base: u32, bits: u32) -> Self {
        if bits == 0 {
            return Self::Empty;
        }
        let bounds = WorkSpan {
            first: WorkId(base + bits.trailing_zeros()),
            last: WorkId(base + 31 - bits.leading_zeros()),
        };
        if usize::try_from(bits.count_ones()).unwrap_or_default() == bounds.count() {
            Self::Span(bounds)
        } else {
            Self::Bits { base, bits }
        }
    }

    fn bits(&self) -> u32 {
        match self {
            Self::Empty => 0,
            Self::Span(span) => {
                (u32::MAX << (span.first.ordinal() & 31))
                    & (u32::MAX >> (31 - (span.last.ordinal() & 31)))
            }
            Self::Bits { base: _, bits } => *bits,
            Self::Branch(branch) => branch.left.bits() | branch.right.bits(),
        }
    }

    fn split(&self, pivot: WorkId) -> (Self, Self) {
        let Some(bounds) = self.bounds() else {
            return (Self::Empty, Self::Empty);
        };
        if bounds.last < pivot {
            return (self.clone(), Self::Empty);
        }
        if bounds.first >= pivot {
            return (Self::Empty, self.clone());
        }
        match self {
            Self::Empty => (Self::Empty, Self::Empty),
            Self::Span(span) => (
                Self::Span(WorkSpan {
                    first: span.first,
                    last: WorkId(pivot.ordinal() - 1),
                }),
                Self::Span(WorkSpan {
                    first: pivot,
                    last: span.last,
                }),
            ),
            Self::Bits { base, bits } => {
                let lower = u32::MAX >> (32 - (pivot.ordinal() - *base));
                (
                    Self::word(*base, bits & lower),
                    Self::word(*base, bits & !lower),
                )
            }
            // A crossing branch has the same highest differing bit as this union's root.
            Self::Branch(branch) => (branch.left.clone(), branch.right.clone()),
        }
    }

    fn split_owned(self, pivot: WorkId) -> WorkSplit {
        let Some(bounds) = self.bounds() else {
            return WorkSplit {
                low: Self::Empty,
                high: Self::Empty,
                reuse: None,
            };
        };
        if bounds.last < pivot {
            return WorkSplit {
                low: self,
                high: Self::Empty,
                reuse: None,
            };
        }
        if bounds.first >= pivot {
            return WorkSplit {
                low: Self::Empty,
                high: self,
                reuse: None,
            };
        }
        match self {
            Self::Branch(mut branch) => {
                if let Some(parts) = Rc::get_mut(&mut branch) {
                    let low = std::mem::take(&mut parts.left);
                    let high = std::mem::take(&mut parts.right);
                    WorkSplit {
                        low,
                        high,
                        reuse: Some(branch),
                    }
                } else {
                    WorkSplit {
                        low: branch.left.clone(),
                        high: branch.right.clone(),
                        reuse: None,
                    }
                }
            }
            work @ (Self::Empty | Self::Span(_) | Self::Bits { base: _, bits: _ }) => {
                let (low, high) = work.split(pivot);
                WorkSplit {
                    low,
                    high,
                    reuse: None,
                }
            }
        }
    }

    fn union(self, other: &Self, storage: &Rc<WorkStorage>, allowance: &mut usize) -> Option<Self> {
        let Some(left) = self.bounds() else {
            return Some(other.clone());
        };
        let Some(right) = other.bounds() else {
            return Some(self);
        };
        match (&self, other) {
            (Self::Branch(left), Self::Branch(right)) if Rc::ptr_eq(left, right) => {
                return Some(self);
            }
            (
                Self::Span(_),
                Self::Empty | Self::Span(_) | Self::Bits { base: _, bits: _ } | Self::Branch(_),
            ) if left.first <= right.first && left.last >= right.last => {
                return Some(self);
            }
            (
                Self::Empty | Self::Span(_) | Self::Bits { base: _, bits: _ } | Self::Branch(_),
                Self::Span(_),
            ) if right.first <= left.first && right.last >= left.last => {
                return Some(other.clone());
            }
            (Self::Span(_), Self::Span(_)) if left.touches(right) => {
                return Some(Self::Span(left.union(right)));
            }
            (
                Self::Empty | Self::Span(_) | Self::Bits { base: _, bits: _ } | Self::Branch(_),
                Self::Empty | Self::Span(_) | Self::Bits { base: _, bits: _ } | Self::Branch(_),
            ) => {}
        }
        let bounds = left.union(right);
        if bounds.first.ordinal() >> 5 == bounds.last.ordinal() >> 5 {
            return Some(Self::word(
                bounds.first.ordinal() & !31,
                self.bits() | other.bits(),
            ));
        }
        let bit = (bounds.first.ordinal() ^ bounds.last.ordinal()).ilog2();
        let pivot = WorkId((bounds.last.ordinal() >> bit) << bit);
        let WorkSplit { low, high, reuse } = self.split_owned(pivot);
        let (right_low, right_high) = other.split(pivot);
        let low = low.union(&right_low, storage, allowance)?;
        let high = high.union(&right_high, storage, allowance)?;
        if let (Self::Span(low), Self::Span(high)) = (&low, &high)
            && low.touches(*high)
        {
            return Some(Self::Span(low.union(*high)));
        }
        let count = low.count() + high.count();
        if let Some(mut reuse) = reuse
            && let Some(slot) = Rc::get_mut(&mut reuse)
        {
            // Preserve the allocation's registration while replacing its uniquely owned children.
            slot.left = low;
            slot.right = high;
            slot.bounds = bounds;
            slot.count = count;
            slot.included_in.set(0);
            return Some(Self::Branch(reuse));
        }
        *allowance = allowance.checked_sub(1)?;
        storage.live.set(storage.live.get() + 1);
        Some(Self::Branch(Rc::new(WorkBranch {
            storage: Rc::clone(storage),
            included_in: Cell::new(0),
            count,
            left: low,
            right: high,
            bounds,
        })))
    }

    fn compose<'a>(
        id: WorkId,
        children: impl IntoIterator<Item = &'a Self>,
        storage: &Rc<WorkStorage>,
        allowance: &mut usize,
    ) -> Option<Self> {
        let mut work = Self::Span(WorkSpan {
            first: id,
            last: id,
        });
        for child in children {
            work = work.union(child, storage, allowance)?;
        }
        Some(work)
    }
}

const NO_WORK_CHILD: u32 = u32::MAX;

/// The exact work DAG remains available when an expanded certificate is not retained.
///
/// Kept `Copy` and compact (`16` bytes) so `ProofMemo::entries` avoids per-entry `Drop` glue
/// and `WorkSet` overhead on the common fast path.
#[derive(Clone, Copy)]
struct WorkNode {
    children: [u32; 2],
    cold: Option<std::num::NonZeroU32>,
    /// Sound tree-unfolding upper bound on the distinct cold work reachable from this node.
    upper_bound: u32,
}

impl WorkNode {
    #[inline]
    fn pack_children(children: [Option<WorkId>; 2]) -> [u32; 2] {
        [
            children[0].map_or(NO_WORK_CHILD, WorkId::ordinal),
            children[1].map_or(NO_WORK_CHILD, WorkId::ordinal),
        ]
    }

    #[inline]
    fn children(self) -> [Option<WorkId>; 2] {
        let [first, second] = self.children;
        [
            (first != NO_WORK_CHILD).then_some(WorkId(first)),
            (second != NO_WORK_CHILD).then_some(WorkId(second)),
        ]
    }

    #[inline]
    fn cold_count(self) -> Option<usize> {
        self.cold
            .and_then(|count| usize::try_from(count.get()).ok())
    }
}

fn check_fast_root_hit<T>(work: &WorkNode, value: T, allowance: usize) -> FastOutcome<T> {
    if let Some(count) = work.cold_count() {
        return if count <= allowance {
            FastOutcome::Done(value)
        } else {
            FastOutcome::Exhausted
        };
    }
    if usize::try_from(work.upper_bound).is_ok_and(|bound| bound <= allowance) {
        FastOutcome::Done(value)
    } else {
        FastOutcome::NeedsExact
    }
}

struct IteFrame {
    id: WorkId,
    decision: u64,
    low: [u32; 3],
    high: Option<Completed<u32>>,
}

struct JointFrame {
    id: WorkId,
    low: [Polar; 2],
    high: Option<Completed<bool>>,
}

enum FastOutcome<T> {
    Done(T),
    Exhausted,
    NeedsExact,
}

#[derive(Clone, Copy)]
struct Completed<T> {
    value: T,
    id: Option<WorkId>,
}

impl<T> Completed<T> {
    fn terminal(value: T) -> Self {
        Self { value, id: None }
    }
}

#[derive(Clone, Copy)]
enum WorkEntry<T> {
    Pending,
    Complete { value: Option<T>, work: WorkNode },
}

impl<T: Copy> WorkEntry<T> {
    fn work(&self) -> Option<&WorkNode> {
        match self {
            Self::Pending => None,
            Self::Complete { value: _, work } => Some(work),
        }
    }

    fn value(&self) -> Option<T> {
        match self {
            Self::Pending => None,
            Self::Complete { value, work: _ } => *value,
        }
    }
}

struct ProofQuery<'marks, T> {
    epoch: u64,
    remaining: usize,
    marks: RefMut<'marks, Vec<MarkedWord>>,
    visited_count: usize,
    root: Option<WorkId>,
    certificates: usize,
    /// Query-local values survive persistent eviction without retaining duplicate certificates.
    retained: FastIntMap<WorkId, T>,
}

impl<'marks, T: Copy> ProofQuery<'marks, T> {
    fn new(remaining: usize, certificates: usize, storage: &'marks WorkStorage) -> Self {
        let epoch = storage.next_query.get() + 1;
        storage.next_query.set(epoch);
        let marks = storage.marks.borrow_mut();
        Self {
            epoch,
            remaining,
            marks,
            visited_count: 0,
            root: None,
            certificates,
            retained: FastIntMap::default(),
        }
    }

    fn contains(&self, id: WorkId) -> bool {
        let word = WorkId(id.ordinal() >> 5).index();
        self.marks.get(word).is_some_and(|word| {
            word.epoch == self.epoch && word.bits & (1 << (id.ordinal() & 31)) != 0
        })
    }

    fn include_word(&mut self, word: u32, bits: u32) -> Option<()> {
        let index = WorkId(word).index();
        if index >= self.marks.len() {
            self.marks
                .resize(index.checked_add(1)?, MarkedWord::default());
        }
        let slot = self.marks.get_mut(index)?;
        let marked = slot.epoch == self.epoch;
        let previous = if marked { slot.bits } else { 0 };
        let missing = bits & !previous;
        if missing == 0 {
            return Some(());
        }
        let added = usize::try_from(missing.count_ones()).ok()?;
        let Some(remaining) = self.remaining.checked_sub(added) else {
            self.remaining = 0;
            return None;
        };
        if marked {
            slot.bits |= bits;
        } else {
            *slot = MarkedWord {
                epoch: self.epoch,
                bits,
            };
        }
        self.remaining = remaining;
        self.visited_count += added;
        Some(())
    }

    fn include_set(&mut self, work: &WorkSet) -> Option<()> {
        match work {
            WorkSet::Empty => Some(()),
            WorkSet::Bits { base, bits } => self.include_word(base >> 5, *bits),
            WorkSet::Span(WorkSpan { first, last }) => {
                let first = first.ordinal();
                let last = last.ordinal();
                let first_word = first >> 5;
                let last_word = last >> 5;
                let lower = u32::MAX << (first & 31);
                let upper = u32::MAX >> (31 - (last & 31));
                if first_word == last_word {
                    return self.include_word(first_word, lower & upper);
                }
                self.include_word(first_word, lower)?;
                for word in first_word + 1..last_word {
                    self.include_word(word, u32::MAX)?;
                }
                self.include_word(last_word, upper)
            }
            WorkSet::Branch(branch) => {
                if branch.included_in.get() != self.epoch {
                    self.include_set(&branch.left)?;
                    self.include_set(&branch.right)?;
                    branch.included_in.set(self.epoch);
                }
                Some(())
            }
        }
    }

    fn visit(&mut self, id: WorkId) -> Option<()> {
        self.include_word(id.ordinal() >> 5, 1 << (id.ordinal() & 31))
    }

    fn include(
        &mut self,
        root: WorkId,
        entries: &[WorkEntry<T>],
        certificates: &FastIntMap<WorkId, WorkSet>,
    ) -> Option<()> {
        let mut pending = Vec::new();
        let mut id = root;
        loop {
            if !self.contains(id) {
                let work = entries.get(id.index())?.work()?;
                if !certificates.is_empty()
                    && let Some(fast) = certificates.get(&id)
                {
                    self.include_set(fast)?;
                } else {
                    self.visit(id)?;
                    // Follow one child directly and retain only the other arm of a fork.
                    match work.children() {
                        [Some(left), Some(right)] => {
                            pending.push(left);
                            id = right;
                            continue;
                        }
                        [Some(child), None] | [None, Some(child)] => {
                            id = child;
                            continue;
                        }
                        [None, None] => {}
                    }
                }
            }
            let Some(next) = pending.pop() else {
                return Some(());
            };
            id = next;
        }
    }
}

struct Prepared<T> {
    id: WorkId,
    value: Option<T>,
}

/// Direct work dependencies survive value eviction; expanded certificates are bounded accelerators.
struct ProofMemo<K, T> {
    keys: FlatTripleWorkTable<K>,
    entries: Vec<WorkEntry<T>>,
    completed: Vec<WorkId>,
    /// Expanded radix certificates populated only along exact work audits.
    certificates: FastIntMap<WorkId, WorkSet>,
    storage: Rc<WorkStorage>,
    certificate_allowance: usize,
}

impl<K, T> Default for ProofMemo<K, T> {
    fn default() -> Self {
        Self {
            keys: FlatTripleWorkTable::default(),
            entries: Vec::new(),
            completed: Vec::new(),
            certificates: FastIntMap::default(),
            storage: Rc::default(),
            certificate_allowance: MAX_CANONICAL_WORK * 64,
        }
    }
}

impl<K: MemoKey, T: Copy> ProofMemo<K, T> {
    #[inline]
    fn get(&self, key: &K) -> Option<&WorkEntry<T>> {
        let raw = self.keys.get(*key)?;
        let entry = self.entries.get(WorkId(raw - 1).index())?;
        entry.value()?;
        Some(entry)
    }

    #[inline]
    fn prepare(&mut self, key: K) -> Option<Prepared<T>> {
        let next_raw = u32::try_from(self.entries.len()).ok()?.checked_add(1)?;
        let entries = &mut self.entries;
        let raw = self.keys.get_or_insert_with(key, || {
            entries.push(WorkEntry::Pending);
            next_raw
        });
        let id = WorkId(raw - 1);
        Some(Prepared {
            id,
            value: self.entries.get(id.index())?.value(),
        })
    }

    fn certificate(
        &self,
        id: WorkId,
        children: [Option<WorkId>; 2],
        query: &mut ProofQuery<'_, T>,
    ) -> Option<WorkSet> {
        let mut sets = [None, None];
        for (slot, child) in sets.iter_mut().zip(children) {
            if let Some(child) = child {
                *slot = Some(self.certificates.get(&child)?);
            }
        }
        WorkSet::compose(
            id,
            sets.into_iter().flatten(),
            &self.storage,
            &mut query.certificates,
        )
    }

    fn child_upper_bound(&self, child: Option<WorkId>) -> u32 {
        child
            .and_then(|id| self.entries.get(id.index())?.work())
            .map_or(0, |work| work.upper_bound)
    }

    fn upper_bound_for(
        &self,
        [first, second]: [Option<WorkId>; 2],
        cold: Option<std::num::NonZeroU32>,
    ) -> u32 {
        let tree_bound = 1_u32
            .saturating_add(self.child_upper_bound(first))
            .saturating_add(self.child_upper_bound(second));
        match cold {
            Some(exact) => exact.get().min(tree_bound),
            None => tree_bound,
        }
    }

    fn store_fast(
        &mut self,
        id: WorkId,
        value: T,
        mut children: [Option<WorkId>; 2],
    ) -> Option<()> {
        let [first, second] = children;
        if first == second {
            children = [first, None];
        }
        let previous = self.entries.get(id.index())?.work();
        let cold = previous.and_then(|work| work.cold).or_else(|| {
            let count = match children {
                [None, None] => 1_u32,
                [Some(child), None] | [None, Some(child)] => self
                    .entries
                    .get(child.index())?
                    .work()?
                    .cold?
                    .get()
                    .checked_add(1)?,
                [Some(_), Some(_)] => return None,
            };
            std::num::NonZeroU32::new(count)
        });
        let upper_bound = self.upper_bound_for(children, cold);
        let work = WorkNode {
            children: WorkNode::pack_children(children),
            cold,
            upper_bound,
        };
        *self.entries.get_mut(id.index())? = WorkEntry::Complete {
            value: Some(value),
            work,
        };
        self.completed.push(id);
        Some(())
    }

    fn store(
        &mut self,
        id: WorkId,
        value: T,
        mut children: [Option<WorkId>; 2],
        capacity: usize,
        query: &mut ProofQuery<'_, T>,
    ) -> Option<()> {
        let [first, second] = children;
        if first == second {
            children = [first, None];
        }
        let previous = self.entries.get(id.index())?.work();
        let cold = previous.and_then(|work| work.cold);
        let fast = self.certificate(id, children, query);
        let cold = if query.root == Some(id) {
            u32::try_from(query.visited_count)
                .ok()
                .and_then(std::num::NonZeroU32::new)
        } else {
            cold.or_else(|| {
                fast.as_ref()
                    .and_then(|work| u32::try_from(work.count()).ok())
                    .and_then(std::num::NonZeroU32::new)
            })
            .or_else(|| {
                // A root cannot occur below itself in the ordered work DAG.
                let count = match children {
                    [None, None] => 1_u32,
                    [Some(child), None] | [None, Some(child)] => self
                        .entries
                        .get(child.index())?
                        .work()?
                        .cold?
                        .get()
                        .checked_add(1)?,
                    [Some(_), Some(_)] => return None,
                };
                std::num::NonZeroU32::new(count)
            })
        };
        let upper_bound = self.upper_bound_for(children, cold);
        let work = WorkNode {
            children: WorkNode::pack_children(children),
            cold,
            upper_bound,
        };
        if capacity == 0 {
            *self.entries.get_mut(id.index())? = WorkEntry::Complete { value: None, work };
            if let Some(fast) = fast {
                self.certificates.insert(id, fast);
            } else if !self.certificates.is_empty() {
                self.certificates.remove(&id);
            }
            query.retained.insert(id, value);
            return Some(());
        }
        if self.completed.len() >= capacity {
            for previous in self.completed.drain(..) {
                if let Some(WorkEntry::Complete { value, work: _ }) =
                    self.entries.get_mut(previous.index())
                    && let Some(value) = value.take()
                    && query.contains(previous)
                {
                    query.retained.insert(previous, value);
                }
                if !self.certificates.is_empty() {
                    self.certificates.remove(&previous);
                }
            }
        }
        *self.entries.get_mut(id.index())? = WorkEntry::Complete {
            value: Some(value),
            work,
        };
        if let Some(fast) = fast {
            self.certificates.insert(id, fast);
        } else if !self.certificates.is_empty() {
            self.certificates.remove(&id);
        }
        self.completed.push(id);
        Some(())
    }

    fn record_cold(&mut self, id: Option<WorkId>, charge: usize) {
        if let Some(id) = id
            && let Some(WorkEntry::Complete { value: _, work }) = self.entries.get_mut(id.index())
            && let Ok(exact) = u32::try_from(charge)
        {
            work.cold = std::num::NonZeroU32::new(exact);
            work.upper_bound = work.upper_bound.min(exact);
        }
    }

    fn clear(&mut self) {
        self.keys.clear();
        self.entries.clear();
        self.completed.clear();
        if !self.certificates.is_empty() {
            self.certificates.clear();
        }
    }

    fn clear_certificates(&mut self) {
        // Certificate pressure must not discard completed values or their direct work DAG.
        self.certificates.clear();
    }

    fn start_query(&mut self, identities: usize) {
        if self.entries.len() >= identities {
            self.clear();
        } else if self.storage.live.get() >= MAX_CANONICAL_CERTIFICATES {
            self.clear_certificates();
        }
    }
}

impl Default for CanonicalGuards {
    fn default() -> Self {
        Self {
            nodes: Vec::new(),
            unique: FlatFormNodeTable::default(),
            generation: next_canonical_generation(),
            composed: ProofMemo::default(),
            compatible: ProofMemo::default(),
            memo_capacity: usize::MAX,
            ite_pending: Vec::new(),
            joint_pending: Vec::new(),
        }
    }
}

/// A form read at one outcome: the documents where the guard evaluates to `value`.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Polar {
    form: u32,
    value: bool,
}

impl MemoKey for [Polar; 2] {
    #[inline]
    fn to_triple(self) -> [u32; 3] {
        let [left, right] = self;
        [
            left.form,
            right.form,
            u32::from(left.value) | (u32::from(right.value) << 1),
        ]
    }

    #[cfg(test)]
    fn from_triple([left_form, right_form, flags]: [u32; 3]) -> Self {
        [
            Polar {
                form: left_form,
                value: flags & 1 != 0,
            },
            Polar {
                form: right_form,
                value: flags & 2 != 0,
            },
        ]
    }
}

impl CanonicalGuards {
    fn node(&self, form: u32) -> Option<FormNode> {
        let index = usize::try_from(form.checked_sub(2)?).ok()?;
        self.nodes.get(index).copied()
    }

    #[cfg(test)]
    fn top(&self, form: u32) -> Option<u64> {
        self.node(form).map(|node| node.decision)
    }

    #[cfg(test)]
    fn cofactors(&self, form: u32, decision: u64) -> (u32, u32) {
        match self.node(form) {
            Some(node) if node.decision == decision => (node.no, node.yes),
            Some(_) | None => (form, form),
        }
    }

    fn make(&mut self, decision: u64, no: u32, yes: u32) -> u32 {
        if no == yes {
            return no;
        }
        let node = FormNode { decision, no, yes };
        let nodes = &mut self.nodes;
        self.unique.get_or_insert_with(node, || {
            let form = u32::try_from(nodes.len() + 2).unwrap_or(u32::MAX);
            nodes.push(node);
            form
        })
    }

    fn terminal_ite([test, yes, no]: [u32; 3]) -> Option<u32> {
        match (test, yes, no) {
            (TRUE, _, _) => Some(yes),
            (FALSE, _, _) => Some(no),
            _ if yes == no => Some(yes),
            (_, TRUE, FALSE) => Some(test),
            _ => None,
        }
    }

    fn terminal_joint(left: Polar, right: Polar) -> Option<bool> {
        // A reduced internal node takes both values.
        for (constant, other) in [(left, right), (right, left)] {
            if constant.form <= TRUE {
                let possible = (constant.form == TRUE) == constant.value
                    && (other.form > TRUE || (other.form == TRUE) == other.value);
                return Some(possible);
            }
        }
        if left.form == right.form {
            return Some(left.value == right.value);
        }
        None
    }

    fn ite_bounded(&mut self, operands: [u32; 3], allowance: usize) -> Option<u32> {
        if let Some(value) = Self::terminal_ite(operands) {
            return Some(value);
        }
        self.composed.start_query(MAX_CANONICAL_GENERATION);
        if self.memo_capacity == usize::MAX {
            match self.ite_fast(operands, allowance) {
                FastOutcome::Done(value) => return Some(value),
                FastOutcome::Exhausted => return None,
                FastOutcome::NeedsExact => {}
            }
        } else if let Some(entry) = self.composed.get(&operands)
            && let Some(work) = entry.work()
        {
            if let Some(count) = work.cold_count() {
                return (count <= allowance).then(|| entry.value()).flatten();
            }
            if usize::try_from(work.upper_bound).is_ok_and(|bound| bound <= allowance) {
                return entry.value();
            }
        }
        self.ite_exact(operands, &mut { allowance })
    }

    fn restore_ite_pending(&mut self, mut pending: Vec<IteFrame>) {
        pending.clear();
        if pending.capacity() <= 4_096 {
            self.ite_pending = pending;
        }
    }

    fn restore_joint_pending(&mut self, mut pending: Vec<JointFrame>) {
        pending.clear();
        if pending.capacity() <= 4_096 {
            self.joint_pending = pending;
        }
    }

    fn ite_fast(&mut self, operands: [u32; 3], allowance: usize) -> FastOutcome<u32> {
        let mut pending = std::mem::take(&mut self.ite_pending);
        pending.clear();
        let outcome = self.ite_fast_with_stack(operands, allowance, &mut pending);
        self.restore_ite_pending(pending);
        outcome
    }

    fn ite_fast_with_stack(
        &mut self,
        mut operands: [u32; 3],
        allowance: usize,
        pending: &mut Vec<IteFrame>,
    ) -> FastOutcome<u32> {
        let mut used_upper: usize = 0;
        loop {
            let mut completed = if let Some(value) = Self::terminal_ite(operands) {
                Completed::terminal(value)
            } else {
                let Some(Prepared { id, value }) = self.composed.prepare(operands) else {
                    return FastOutcome::NeedsExact;
                };
                if let Some(value) = value {
                    let Some(work) = self
                        .composed
                        .entries
                        .get(id.index())
                        .and_then(WorkEntry::work)
                    else {
                        return FastOutcome::NeedsExact;
                    };
                    if pending.is_empty() {
                        return check_fast_root_hit(work, value, allowance);
                    }
                    let bound = usize::try_from(work.upper_bound).unwrap_or(usize::MAX);
                    used_upper = used_upper.saturating_add(bound);
                    if used_upper > allowance {
                        return FastOutcome::NeedsExact;
                    }
                    Completed {
                        value,
                        id: Some(id),
                    }
                } else {
                    used_upper = used_upper.saturating_add(1);
                    if used_upper > allowance {
                        return FastOutcome::NeedsExact;
                    }
                    let nodes = operands.map(|form| self.node(form));
                    let Some(decision) = nodes.iter().flatten().map(|node| node.decision).max()
                    else {
                        return FastOutcome::NeedsExact;
                    };
                    let cofactors = |form, node: Option<FormNode>| match node {
                        Some(node) if node.decision == decision => (node.no, node.yes),
                        Some(_) | None => (form, form),
                    };
                    let [test, yes, no] = operands;
                    let [test_node, yes_node, no_node] = nodes;
                    let (test_no, test_yes) = cofactors(test, test_node);
                    let (yes_no, yes_yes) = cofactors(yes, yes_node);
                    let (no_no, no_yes) = cofactors(no, no_node);
                    let low = [test_no, yes_no, no_no];
                    let high = [test_yes, yes_yes, no_yes];
                    if let Some((no, yes)) = Self::terminal_ite(low).zip(Self::terminal_ite(high)) {
                        let value = self.make(decision, no, yes);
                        if self.composed.store_fast(id, value, [None, None]).is_none() {
                            return FastOutcome::NeedsExact;
                        }
                        Completed {
                            value,
                            id: Some(id),
                        }
                    } else {
                        pending.push(IteFrame {
                            id,
                            decision,
                            low,
                            high: None,
                        });
                        operands = high;
                        continue;
                    }
                }
            };
            loop {
                let Some(mut frame) = pending.pop() else {
                    return FastOutcome::Done(completed.value);
                };
                let Some(high) = frame.high else {
                    frame.high = Some(completed);
                    operands = frame.low;
                    pending.push(frame);
                    break;
                };
                let value = self.make(frame.decision, completed.value, high.value);
                if self
                    .composed
                    .store_fast(frame.id, value, [high.id, completed.id])
                    .is_none()
                {
                    return FastOutcome::NeedsExact;
                }
                completed = Completed {
                    value,
                    id: Some(frame.id),
                };
            }
        }
    }

    #[cfg(test)]
    fn ite(&mut self, operands: [u32; 3], work: &mut usize) -> Option<u32> {
        if let Some(value) = Self::terminal_ite(operands) {
            return Some(value);
        }
        self.composed.start_query(MAX_CANONICAL_GENERATION);
        if let Some(entry) = self.composed.get(&operands)
            && let Some(count) = entry.work()?.cold_count()
        {
            let value = entry.value()?;
            let Some(remaining) = work.checked_sub(count) else {
                *work = 0;
                return None;
            };
            *work = remaining;
            return Some(value);
        }
        self.ite_exact(operands, work)
    }

    fn ite_exact(&mut self, operands: [u32; 3], work: &mut usize) -> Option<u32> {
        let allowance = *work;
        let storage = Rc::clone(&self.composed.storage);
        let mut query = ProofQuery::new(*work, self.composed.certificate_allowance, &storage);
        let mut pending = std::mem::take(&mut self.ite_pending);
        pending.clear();
        let result = self.ite_inner(operands, &mut query, &mut pending);
        self.restore_ite_pending(pending);
        *work = query.remaining;
        if let Some(completed) = result {
            self.composed
                .record_cold(completed.id, allowance - query.remaining);
        }
        result.map(|completed| completed.value)
    }

    fn ite_inner(
        &mut self,
        mut operands: [u32; 3],
        query: &mut ProofQuery<'_, u32>,
        pending: &mut Vec<IteFrame>,
    ) -> Option<Completed<u32>> {
        // The logical allowance also bounds this stack, independently of the thread stack.
        loop {
            let mut completed = if let Some(value) = Self::terminal_ite(operands) {
                Completed::terminal(value)
            } else {
                let Prepared { id, value } = self.composed.prepare(operands)?;
                if let Some(value) = value {
                    query.include(id, &self.composed.entries, &self.composed.certificates)?;
                    Completed {
                        value,
                        id: Some(id),
                    }
                } else if !query.retained.is_empty()
                    && let Some(&value) = query.retained.get(&id)
                {
                    Completed {
                        value,
                        id: Some(id),
                    }
                } else {
                    query.root.get_or_insert(id);
                    query.visit(id)?;
                    let nodes = operands.map(|form| self.node(form));
                    let decision = nodes.iter().flatten().map(|node| node.decision).max()?;
                    let cofactors = |form, node: Option<FormNode>| match node {
                        Some(node) if node.decision == decision => (node.no, node.yes),
                        Some(_) | None => (form, form),
                    };
                    let [test, yes, no] = operands;
                    let [test_node, yes_node, no_node] = nodes;
                    let (test_no, test_yes) = cofactors(test, test_node);
                    let (yes_no, yes_yes) = cofactors(yes, yes_node);
                    let (no_no, no_yes) = cofactors(no, no_node);
                    let low = [test_no, yes_no, no_no];
                    let high = [test_yes, yes_yes, no_yes];
                    if let Some((no, yes)) = Self::terminal_ite(low).zip(Self::terminal_ite(high)) {
                        let value = self.make(decision, no, yes);
                        self.composed
                            .store(id, value, [None, None], self.memo_capacity, query)?;
                        Completed {
                            value,
                            id: Some(id),
                        }
                    } else {
                        pending.push(IteFrame {
                            id,
                            decision,
                            low,
                            high: None,
                        });
                        operands = high;
                        continue;
                    }
                }
            };
            loop {
                let Some(mut frame) = pending.pop() else {
                    return Some(completed);
                };
                let Some(high) = frame.high else {
                    frame.high = Some(completed);
                    operands = frame.low;
                    pending.push(frame);
                    break;
                };
                let value = self.make(frame.decision, completed.value, high.value);
                self.composed.store(
                    frame.id,
                    value,
                    [high.id, completed.id],
                    self.memo_capacity,
                    query,
                )?;
                completed = Completed {
                    value,
                    id: Some(frame.id),
                };
            }
        }
    }

    /// Whether some assignment of the input decisions gives `left` and `right` their values,
    /// using the sound upper-bound fast path before falling back to an exact work audit.
    fn joint_bounded(&mut self, left: Polar, right: Polar, allowance: usize) -> Option<bool> {
        if let Some(value) = Self::terminal_joint(left, right) {
            return Some(value);
        }
        self.compatible.start_query(super::MAX_GUARD_MEMO_ENTRIES);
        if self.memo_capacity == usize::MAX {
            match self.joint_fast(left, right, allowance) {
                FastOutcome::Done(value) => return Some(value),
                FastOutcome::Exhausted => return None,
                FastOutcome::NeedsExact => {}
            }
        } else if let Some(entry) = self.compatible.get(&[left, right])
            && let Some(work) = entry.work()
        {
            if let Some(count) = work.cold_count() {
                return (count <= allowance).then(|| entry.value()).flatten();
            }
            if usize::try_from(work.upper_bound).is_ok_and(|bound| bound <= allowance) {
                return entry.value();
            }
        }
        self.joint_exact(left, right, &mut { allowance })
    }

    fn joint_fast(&mut self, left: Polar, right: Polar, allowance: usize) -> FastOutcome<bool> {
        let mut pending = std::mem::take(&mut self.joint_pending);
        pending.clear();
        let outcome = self.joint_fast_with_stack(left, right, allowance, &mut pending);
        self.restore_joint_pending(pending);
        outcome
    }

    fn joint_fast_with_stack(
        &mut self,
        mut left: Polar,
        mut right: Polar,
        allowance: usize,
        pending: &mut Vec<JointFrame>,
    ) -> FastOutcome<bool> {
        let mut used_upper: usize = 0;
        loop {
            let mut completed = if let Some(value) = Self::terminal_joint(left, right) {
                Completed::terminal(value)
            } else {
                let Some(Prepared { id, value }) = self.compatible.prepare([left, right]) else {
                    return FastOutcome::NeedsExact;
                };
                if let Some(value) = value {
                    let Some(work) = self
                        .compatible
                        .entries
                        .get(id.index())
                        .and_then(WorkEntry::work)
                    else {
                        return FastOutcome::NeedsExact;
                    };
                    if pending.is_empty() {
                        return check_fast_root_hit(work, value, allowance);
                    }
                    let bound = usize::try_from(work.upper_bound).unwrap_or(usize::MAX);
                    used_upper = used_upper.saturating_add(bound);
                    if used_upper > allowance {
                        return FastOutcome::NeedsExact;
                    }
                    Completed {
                        value,
                        id: Some(id),
                    }
                } else {
                    used_upper = used_upper.saturating_add(1);
                    if used_upper > allowance {
                        return FastOutcome::NeedsExact;
                    }
                    let Some(left_node) = self.node(left.form) else {
                        return FastOutcome::NeedsExact;
                    };
                    let Some(right_node) = self.node(right.form) else {
                        return FastOutcome::NeedsExact;
                    };
                    let decision = left_node.decision.max(right_node.decision);
                    let (left_no, left_yes) = if left_node.decision == decision {
                        (left_node.no, left_node.yes)
                    } else {
                        (left.form, left.form)
                    };
                    let (right_no, right_yes) = if right_node.decision == decision {
                        (right_node.no, right_node.yes)
                    } else {
                        (right.form, right.form)
                    };
                    pending.push(JointFrame {
                        id,
                        low: [
                            Polar {
                                form: left_no,
                                value: left.value,
                            },
                            Polar {
                                form: right_no,
                                value: right.value,
                            },
                        ],
                        high: None,
                    });
                    left.form = left_yes;
                    right.form = right_yes;
                    continue;
                }
            };
            loop {
                let Some(mut frame) = pending.pop() else {
                    return FastOutcome::Done(completed.value);
                };
                let children = if let Some(high) = frame.high {
                    [high.id, completed.id]
                } else if completed.value {
                    [completed.id, None]
                } else {
                    frame.high = Some(completed);
                    [left, right] = frame.low;
                    pending.push(frame);
                    break;
                };
                if self
                    .compatible
                    .store_fast(frame.id, completed.value, children)
                    .is_none()
                {
                    return FastOutcome::NeedsExact;
                }
                completed.id = Some(frame.id);
            }
        }
    }

    /// Whether some assignment of the input decisions gives `left` and `right` their values.
    #[cfg(test)]
    fn joint(&mut self, left: Polar, right: Polar, work: &mut usize) -> Option<bool> {
        if let Some(value) = Self::terminal_joint(left, right) {
            return Some(value);
        }
        self.compatible.start_query(super::MAX_GUARD_MEMO_ENTRIES);
        if let Some(entry) = self.compatible.get(&[left, right])
            && let Some(count) = entry.work()?.cold_count()
        {
            let value = entry.value()?;
            let Some(remaining) = work.checked_sub(count) else {
                *work = 0;
                return None;
            };
            *work = remaining;
            return Some(value);
        }
        self.joint_exact(left, right, work)
    }

    fn joint_exact(&mut self, left: Polar, right: Polar, work: &mut usize) -> Option<bool> {
        let allowance = *work;
        let storage = Rc::clone(&self.compatible.storage);
        let mut query = ProofQuery::new(*work, self.compatible.certificate_allowance, &storage);
        let mut pending = std::mem::take(&mut self.joint_pending);
        pending.clear();
        let result = self.joint_inner(left, right, &mut query, &mut pending);
        self.restore_joint_pending(pending);
        *work = query.remaining;
        if let Some(completed) = result {
            self.compatible
                .record_cold(completed.id, allowance - query.remaining);
        }
        result.map(|completed| completed.value)
    }

    fn joint_inner(
        &mut self,
        mut left: Polar,
        mut right: Polar,
        query: &mut ProofQuery<'_, bool>,
        pending: &mut Vec<JointFrame>,
    ) -> Option<Completed<bool>> {
        loop {
            let mut completed = if let Some(value) = Self::terminal_joint(left, right) {
                Completed::terminal(value)
            } else {
                let Prepared { id, value } = self.compatible.prepare([left, right])?;
                if let Some(value) = value {
                    query.include(id, &self.compatible.entries, &self.compatible.certificates)?;
                    Completed {
                        value,
                        id: Some(id),
                    }
                } else if !query.retained.is_empty()
                    && let Some(&value) = query.retained.get(&id)
                {
                    Completed {
                        value,
                        id: Some(id),
                    }
                } else {
                    query.root.get_or_insert(id);
                    query.visit(id)?;
                    let left_node = self.node(left.form)?;
                    let right_node = self.node(right.form)?;
                    let decision = left_node.decision.max(right_node.decision);
                    let (left_no, left_yes) = if left_node.decision == decision {
                        (left_node.no, left_node.yes)
                    } else {
                        (left.form, left.form)
                    };
                    let (right_no, right_yes) = if right_node.decision == decision {
                        (right_node.no, right_node.yes)
                    } else {
                        (right.form, right.form)
                    };
                    pending.push(JointFrame {
                        id,
                        low: [
                            Polar {
                                form: left_no,
                                value: left.value,
                            },
                            Polar {
                                form: right_no,
                                value: right.value,
                            },
                        ],
                        high: None,
                    });
                    left.form = left_yes;
                    right.form = right_yes;
                    continue;
                }
            };
            loop {
                let Some(mut frame) = pending.pop() else {
                    return Some(completed);
                };
                let children = if let Some(high) = frame.high {
                    [high.id, completed.id]
                } else if completed.value {
                    [completed.id, None]
                } else {
                    frame.high = Some(completed);
                    [left, right] = frame.low;
                    pending.push(frame);
                    break;
                };
                self.compatible.store(
                    frame.id,
                    completed.value,
                    children,
                    self.memo_capacity.min(super::MAX_GUARD_MEMO_ENTRIES),
                    query,
                )?;
                completed.id = Some(frame.id);
            }
        }
    }

    /// The canonical form of `guard`, composing every runtime test it holds; `None` when a
    /// node belongs to another context or a construction exhausts its allowance.
    fn form(&mut self, guard: &RuntimeGuard, context: *const super::GuardQueries) -> Option<u32> {
        let RuntimeGuard::Branch(root) = guard else {
            return self.known(guard);
        };
        if !std::ptr::eq(std::rc::Rc::as_ptr(&root.queries), context) {
            return None;
        }
        match self.recorded(root) {
            FormSlot::Formed { form, .. } => return Some(form),
            FormSlot::Exhausted => return None,
            FormSlot::Unformed => {}
        }
        let mut pending = vec![(guard, 0usize, [None; 3])];
        let mut last_form = None;
        'form: while let Some((guard, start, mut resolved)) = pending.pop() {
            let RuntimeGuard::Branch(node) = guard else {
                continue;
            };
            if !std::ptr::eq(Rc::as_ptr(&node.queries), context) {
                return None;
            }
            if !matches!(self.recorded(node), FormSlot::Unformed) {
                continue;
            }
            let parts = [Some(&node.no), Some(&node.yes), node.test.runtime.as_ref()];
            for (position, part) in parts.into_iter().enumerate().skip(start) {
                match part {
                    None => {}
                    Some(RuntimeGuard::False) => {
                        if let Some(slot) = resolved.get_mut(position) {
                            *slot = Some(FALSE);
                        }
                    }
                    Some(RuntimeGuard::True) => {
                        if let Some(slot) = resolved.get_mut(position) {
                            *slot = Some(TRUE);
                        }
                    }
                    Some(part @ RuntimeGuard::Branch(child)) => {
                        if !std::ptr::eq(Rc::as_ptr(&child.queries), context) {
                            return None;
                        }
                        match self.recorded(child) {
                            FormSlot::Formed { form, .. } => {
                                if let Some(slot) = resolved.get_mut(position) {
                                    *slot = Some(form);
                                }
                            }
                            FormSlot::Exhausted => {
                                self.record(node, None);
                                if pending.is_empty() {
                                    last_form = None;
                                }
                                continue 'form;
                            }
                            FormSlot::Unformed => {
                                pending.push((guard, position, resolved));
                                pending.push((part, 0, [None; 3]));
                                continue 'form;
                            }
                        }
                    }
                }
            }
            let [no_form, yes_form, test_form] = resolved;
            let form = self.compose_resolved(node.test.id, [test_form, yes_form, no_form]);
            if form.is_none() {
                let _bound =
                    tracing::debug_span!(target: "helm_schema_ir::counters", "canonical_bound")
                        .entered();
            }
            self.record(node, form);
            if pending.is_empty() {
                last_form = form;
            }
        }
        last_form
    }

    /// The form of a node from its parts' resolved forms: its test (`None` means an input
    /// decision that is its own variable), then its two arms.
    fn compose_resolved(&mut self, decision: u64, parts: [Option<u32>; 3]) -> Option<u32> {
        if let [None, Some(yes), Some(no)] = parts {
            let test = self.make(decision, FALSE, TRUE);
            let operands = [test, yes, no];
            if let Some(value) = Self::terminal_ite(operands) {
                return Some(value);
            }
            if self.memo_capacity == usize::MAX {
                let yes_node = self.node(yes);
                let no_node = self.node(no);
                if yes_node.is_none_or(|node| node.decision <= decision)
                    && no_node.is_none_or(|node| node.decision <= decision)
                {
                    self.composed.start_query(MAX_CANONICAL_GENERATION);
                    if let Some(Prepared { id, value }) = self.composed.prepare(operands) {
                        if let Some(value) = value {
                            return Some(value);
                        }
                        let yes_hi = yes_node
                            .filter(|node| node.decision == decision)
                            .map_or(yes, |node| node.yes);
                        let no_lo = no_node
                            .filter(|node| node.decision == decision)
                            .map_or(no, |node| node.no);
                        let result = self.make(decision, no_lo, yes_hi);
                        if self.composed.store_fast(id, result, [None, None]).is_some() {
                            return Some(result);
                        }
                    }
                }
            }
            return self.ite_bounded(operands, MAX_CANONICAL_WORK);
        }
        let [test_form, yes_form, no_form] = parts;
        let test = test_form.unwrap_or_else(|| self.make(decision, FALSE, TRUE));
        let yes = yes_form?;
        let no = no_form?;
        self.ite_bounded([test, yes, no], MAX_CANONICAL_WORK)
    }

    /// The form of a node from its parts' forms: its test (an input decision is its own
    /// variable), then its two arms.
    #[cfg(test)]
    fn compose(&mut self, decision: u64, parts: [Option<&RuntimeGuard>; 3]) -> Option<u32> {
        let [test_part, yes_part, no_part] = parts;
        let test_form = match test_part {
            Some(part) => Some(self.known(part)?),
            None => None,
        };
        let yes_form = match yes_part {
            Some(part) => Some(self.known(part)?),
            None => None,
        };
        let no_form = match no_part {
            Some(part) => Some(self.known(part)?),
            None => None,
        };
        self.compose_resolved(decision, [test_form, yes_form, no_form])
    }

    /// Starts the tables over when they are full. Called once per query, before any of its
    /// forms is built, so no form a query compares can name a node of cleared tables.
    fn start_query(&mut self) {
        if self.nodes.len() >= MAX_CANONICAL_NODES {
            self.nodes.clear();
            self.unique.clear();
            // Exhaustion belongs to the immutable runtime node; only form IDs expire.
            self.generation = next_canonical_generation();
            self.composed.clear();
            self.compatible.clear();
        }
    }

    fn known(&self, guard: &RuntimeGuard) -> Option<u32> {
        match guard {
            RuntimeGuard::False => Some(FALSE),
            RuntimeGuard::True => Some(TRUE),
            RuntimeGuard::Branch(node) => match self.recorded(node) {
                FormSlot::Formed { form, .. } => Some(form),
                FormSlot::Unformed | FormSlot::Exhausted => None,
            },
        }
    }

    /// The node's form slot in this generation (`FormSlot::Unformed` when stale or unset).
    fn recorded(&self, node: &super::DecisionNode) -> FormSlot {
        match node.canonical_form.get() {
            FormSlot::Formed { generation, form } if generation == self.generation => {
                FormSlot::Formed { generation, form }
            }
            FormSlot::Exhausted => FormSlot::Exhausted,
            FormSlot::Unformed | FormSlot::Formed { .. } => FormSlot::Unformed,
        }
    }

    fn record(&self, node: &super::DecisionNode, form: Option<u32>) {
        node.canonical_form
            .set(form.map_or(FormSlot::Exhausted, |form| FormSlot::Formed {
                generation: self.generation,
                form,
            }));
    }

    /// A concrete assignment making the already composed guard true.
    pub(super) fn witness(&self, guard: &RuntimeGuard) -> Option<AHashSet<u64>> {
        let mut form = self.known(guard)?;
        if form == FALSE {
            return None;
        }
        let mut inputs = AHashSet::new();
        while let Some(node) = self.node(form) {
            form = if node.no == FALSE {
                inputs.insert(node.decision);
                node.yes
            } else {
                node.no
            };
        }
        Some(inputs)
    }

    pub(super) fn has_forms(
        &self,
        guards: [&RuntimeGuard; 2],
        context: *const super::GuardQueries,
    ) -> bool {
        guards.into_iter().all(|guard| match guard {
            RuntimeGuard::False | RuntimeGuard::True => true,
            RuntimeGuard::Branch(node) => {
                std::ptr::eq(Rc::as_ptr(&node.queries), context)
                    && !matches!(self.recorded(node), FormSlot::Unformed)
            }
        })
    }

    /// Whether `left` can evaluate to `left_value` while `right` evaluates to `right_value`;
    /// `None` when either form or the walk exhausts its allowance.
    pub(super) fn compatible(
        &mut self,
        [(left, left_value), (right, right_value)]: [(&RuntimeGuard, bool); 2],
        context: *const super::GuardQueries,
    ) -> Option<bool> {
        self.start_query();
        let left = self.form(left, context)?;
        let right = self.form(right, context)?;
        self.joint_bounded(
            Polar {
                form: left,
                value: left_value,
            },
            Polar {
                form: right,
                value: right_value,
            },
            MAX_CANONICAL_WORK,
        )
    }

    /// Whether `guard` can evaluate to `value` while the input decision `atom` takes its arm.
    pub(super) fn possible_atom(
        &mut self,
        guard: &RuntimeGuard,
        atom: &super::DecisionEdgeKey,
        value: bool,
        context: *const super::GuardQueries,
    ) -> Option<bool> {
        self.start_query();
        let form = self.form(guard, context)?;
        if form <= TRUE {
            return Some((form == TRUE) == value);
        }
        if let Some(node) = self.node(form) {
            if node.decision < atom.decision {
                // Reduced internal nodes take both truth values and are independent of higher variables.
                return Some(true);
            }
            if node.decision == atom.decision {
                let arm = if atom.taken { node.yes } else { node.no };
                return Some(arm > TRUE || (arm == TRUE) == value);
            }
        }
        let decision = self.make(atom.decision, FALSE, TRUE);
        self.joint_bounded(
            Polar { form, value },
            Polar {
                form: decision,
                value: atom.taken,
            },
            MAX_CANONICAL_WORK,
        )
    }
}

#[cfg(test)]
#[path = "../../tests/runtime_canonical_histories.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/runtime_canonical_guards.rs"]
mod guard_tests;
