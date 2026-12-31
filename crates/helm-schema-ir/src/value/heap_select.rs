//! Correlated choices whose comparison and restriction work belongs to one object.

use std::rc::Rc;

use ahash::AHashMap;

use super::guard::{GuardWorkBudget, MemberGuards, RuntimeGuard};

use super::work::WorkBudget;
use super::{Arena, Field, FrozenTest, Leaf, Value, ValueNode};

/// Reuses the allocations for a fork's member queries. Each query owns its work limit.
pub(super) struct MemberJoin<'a> {
    pub(super) arena: &'a Arena,
    pub(super) decision: &'a Rc<FrozenTest>,
    pub(super) join_id: Option<super::SnapshotId>,
    pub(super) joined_unknown_writes: Option<u64>,
    pub(super) yes_heap: Option<Rc<super::HeapVersion>>,
    pub(super) no_heap: Option<Rc<super::HeapVersion>>,
    reader: Option<Box<super::State>>,
    scratch: MemberScratch,
}

impl<'a> MemberJoin<'a> {
    pub(super) fn new(arena: &'a Arena, decision: &'a Rc<FrozenTest>) -> Self {
        Self {
            arena,
            decision,
            join_id: None,
            joined_unknown_writes: None,
            yes_heap: None,
            no_heap: None,
            reader: None,
            scratch: arena.member_scratch.take(),
        }
    }

    pub(super) fn with_heaps(
        arena: &'a Arena,
        decision: &'a Rc<FrozenTest>,
        join_id: super::SnapshotId,
        yes: &'a Rc<super::HeapVersion>,
        no: &'a Rc<super::HeapVersion>,
    ) -> Self {
        Self {
            arena,
            decision,
            join_id: Some(join_id),
            joined_unknown_writes: Some(yes.unknown_writes.max(no.unknown_writes)),
            yes_heap: Some(Rc::clone(yes)),
            no_heap: Some(Rc::clone(no)),
            reader: None,
            scratch: arena.member_scratch.take(),
        }
    }

    /// A branch with no override reads its own frozen map. Only layered reads
    /// can materialize children of a deep copy.
    pub(super) fn inherited(
        &mut self,
        taken: bool,
        object: &super::ObjectId,
        remainder: &super::Remainder,
        path: Option<&helm_schema_core::ValuesPath>,
        key: &str,
        budget: &mut WorkBudget,
    ) -> Field {
        use super::Remainder;
        match remainder {
            Remainder::Closed => Field::Absent,
            Remainder::Input => {
                path.map_or(Field::Unknown, |path| self.arena.input_slot(path, key))
            }
            Remainder::Decoded { decoder, source } => {
                super::heap::decoded_missing_field(object, *decoder, source, self.arena)
            }
            Remainder::Open | Remainder::Unknown { inputs: _ } => Field::Unknown,
            Remainder::Layered(_) => {
                let branch = if taken {
                    &mut self.yes_heap
                } else {
                    &mut self.no_heap
                };
                let Some(heap) = branch else {
                    return Field::Unknown;
                };
                let Some(arena) = heap.arena.upgrade() else {
                    return Field::Unknown;
                };
                let state = self.reader.get_or_insert_with(|| {
                    Box::new(super::State::with_heap(
                        Value::invalid(),
                        super::Heap {
                            arena,
                            version: Rc::clone(heap),
                        },
                    ))
                });
                state.heap.version = Rc::clone(heap);
                let field =
                    state.effective_slot(&super::FrozenValue::map_at(heap, object), key, budget);
                *heap = Rc::clone(&state.heap.version);
                field
            }
        }
    }

    /// The copies that reading an inherited member named on either branch.
    pub(super) fn named_copies(
        &self,
        yes: &Rc<super::HeapVersion>,
        no: &Rc<super::HeapVersion>,
    ) -> Vec<super::ObjectId> {
        [(&self.yes_heap, yes), (&self.no_heap, no)]
            .into_iter()
            .filter_map(|(read, original)| Some((read.as_ref()?, original)))
            .filter(|(read, original)| !Rc::ptr_eq(read, original))
            .flat_map(|(read, original)| {
                super::heap_store::Store::one_sided_identities(&read.store, &original.store).0
            })
            .collect()
    }

    /// What holds of the strings of `object` in both arms, where at least one arm states it.
    pub(super) fn strings(
        &self,
        object: &super::ObjectId,
        yes: &super::ObjectVersion,
        no: &super::ObjectVersion,
    ) -> Option<Rc<super::string_contents::StringContents>> {
        let memo = &self.arena.predicate_memo;
        let read = |heap: Option<&Rc<super::HeapVersion>>,
                    version: &super::ObjectVersion,
                    stated: &super::string_contents::StringContents| {
            let heap = heap?;
            let mut heap = super::Heap {
                version: Rc::clone(heap),
                arena: heap.arena.upgrade()?,
            };
            // A copy comes into being at its first use: an arm that never used it still has the
            // contents it copied.
            if !heap.version.has_allocated_object(object) {
                heap.install(object.clone(), version.clone());
            }
            super::text_actions::string_contents(
                &super::FrozenValue::map_at(&heap.version, object),
                &self.arena.input_objects.borrow(),
                memo,
                stated
                    .read_only
                    .as_ref()
                    .map(|contents| Rc::clone(&contents.defaults)),
            )
        };
        let joined = match (yes.strings.as_deref(), no.strings.as_deref()) {
            (Some(yes), Some(no)) => yes.and(no, memo),
            (Some(stated), None) => stated.and(&read(self.no_heap.as_ref(), no, stated)?, memo),
            (None, Some(stated)) => stated.and(&read(self.yes_heap.as_ref(), yes, stated)?, memo),
            (None, None) => None,
        }?;
        Some(Rc::new(joined))
    }

    pub(super) fn member(&mut self, yes: &Field, no: &Field) -> Option<Field> {
        let result = bounded_field_with(self.arena, self.decision, yes, no, &mut self.scratch);
        self.scratch.guards.clear();
        self.scratch.visits.clear();
        result
    }
}

impl Drop for MemberJoin<'_> {
    fn drop(&mut self) {
        self.arena
            .member_scratch
            .replace(std::mem::take(&mut self.scratch));
    }
}

pub(super) fn field(
    decision: &Rc<FrozenTest>,
    yes: Field,
    no: Field,
    budget: &mut WorkBudget,
) -> Option<Field> {
    if let Some(taken) = decision.constant_outcome() {
        return Some(if taken { yes } else { no });
    }
    if super::heap_equality::fields(&yes, &no, budget)? {
        return Some(yes);
    }
    Some(match (yes, no) {
        (Field::Present(yes), Field::Present(no)) => {
            Field::Present(value(decision, &yes, &no, budget)?)
        }
        (yes, no) => Field::Select {
            decision: Rc::clone(decision),
            yes: Rc::new(yes),
            no: Rc::new(no),
        },
    })
}

pub(super) fn value(
    decision: &Rc<FrozenTest>,
    yes: &Value,
    no: &Value,
    budget: &mut WorkBudget,
) -> Option<Value> {
    if let Some(taken) = decision.constant_outcome() {
        return restricted(
            if taken { yes } else { no },
            &|test| decision.implies_outcome(taken, test),
            budget,
        );
    }
    let yes = restricted(yes, &|test| decision.implies_outcome(true, test), budget)?;
    let no = restricted(no, &|test| decision.implies_outcome(false, test), budget)?;
    choice(decision, yes, no, budget)
}

/// Keeps already-specialized arms; restricting text again would recurse.
pub(super) fn choice(
    decision: &Rc<FrozenTest>,
    yes: Value,
    no: Value,
    budget: &mut WorkBudget,
) -> Option<Value> {
    if super::heap_equality::values(&yes, &no, budget)? {
        return Some(yes);
    }
    Some(Value {
        node: Rc::new(ValueNode::Select {
            decision: Rc::clone(decision),
            yes,
            no,
        }),
    })
}

pub(super) fn restricted(
    value: &Value,
    outcome: &dyn Fn(&FrozenTest) -> Option<bool>,
    budget: &mut WorkBudget,
) -> Option<Value> {
    if !budget.charge(1) {
        return None;
    }
    match value.node.as_ref() {
        ValueNode::Leaf(Leaf {
            datum: super::Datum::Text(text),
            origin: _,
        }) => text.projected_with_budget(value, outcome, budget),
        ValueNode::Leaf(_) => Some(value.clone()),
        ValueNode::Select { decision, yes, no } => {
            if let Some(taken) = outcome(decision) {
                return restricted(if taken { yes } else { no }, outcome, budget);
            }
            let selected_yes = restricted(
                yes,
                &|test| outcome(test).or_else(|| decision.implies_outcome(true, test)),
                budget,
            )?;
            let selected_no = restricted(
                no,
                &|test| outcome(test).or_else(|| decision.implies_outcome(false, test)),
                budget,
            )?;
            if Rc::ptr_eq(&yes.node, &selected_yes.node) && Rc::ptr_eq(&no.node, &selected_no.node)
            {
                return Some(value.clone());
            }
            choice(decision, selected_yes, selected_no, budget)
        }
    }
}

const MEMBER_WORK: usize = 64;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum MemberChoice {
    Field(*const Field),
    Value(*const ValueNode),
}

#[derive(Clone, Copy)]
enum MemberNode<'a> {
    Field(&'a Field),
    Value(&'a Value),
}

#[derive(Debug, Default)]
pub(super) struct MemberScratch {
    paths: AHashMap<MemberChoice, usize>,
    guards: AHashMap<u64, Option<RuntimeGuard>>,
    visits: AHashMap<MemberChoice, Regions>,
}

pub(super) const MAX_JOIN_LEAVES: usize = 128;
const MAX_JOIN_PATHS: usize = 1024;

impl<'a> MemberNode<'a> {
    fn key(self) -> MemberChoice {
        match self {
            Self::Field(field) => MemberChoice::Field(std::ptr::from_ref(field)),
            Self::Value(value) => MemberChoice::Value(Rc::as_ptr(&value.node)),
        }
    }

    fn literal_leaf(self) -> bool {
        let Self::Value(value) = self else {
            return !matches!(self, Self::Field(Field::Unknown));
        };
        matches!(
            value.node.as_ref(),
            ValueNode::Leaf(Leaf {
                datum: super::Datum::Scalar { content: Some(super::ScalarContent::Literal(_)), .. },
                origin,
            }) if origin.identity.is_none() && origin.derivation.is_none() && origin.influences.is_empty()
        )
    }

    fn arms(self) -> Option<(&'a Rc<FrozenTest>, Self, Self)> {
        match self {
            Self::Field(Field::Select { decision, yes, no }) => {
                Some((decision, Self::Field(yes), Self::Field(no)))
            }
            Self::Value(value) => match value.node.as_ref() {
                ValueNode::Select { decision, yes, no } => {
                    Some((decision, Self::Value(yes), Self::Value(no)))
                }
                ValueNode::Leaf(_) => None,
            },
            Self::Field(_) => None,
        }
    }
}

/// Each distinct node costs storage once. Every path to it costs a reader a visit.
/// Save the path count added between entering and leaving each node.
fn paths_fit<'a>(
    roots: impl IntoIterator<Item = MemberNode<'a>>,
    paths: &mut AHashMap<MemberChoice, usize>,
    mut visit: impl FnMut(MemberNode<'a>) -> bool,
) -> bool {
    paths.clear();
    let mut pending: Vec<_> = roots.into_iter().map(|root| (root, None)).collect();
    let mut total = 0;
    while let Some((node, start)) = pending.pop() {
        let key = node.key();
        if let Some(before) = start {
            paths.insert(key, total - before);
        } else if let Some(&count) = paths.get(&key) {
            total += count;
        } else if !visit(node) {
            return false;
        } else if let Some((_, yes, no)) = node.arms() {
            pending.extend([(node, Some(total)), (yes, None), (no, None)]);
        } else if let MemberNode::Field(Field::Present(value)) = node {
            pending.extend([(node, Some(total)), (MemberNode::Value(value), None)]);
        } else {
            paths.insert(key, 1);
            total += 1;
        }
        if total > MAX_JOIN_PATHS {
            return false;
        }
    }
    true
}

/// Whether `field` keeps at most `limit` alternatives. Choices that share one count it once.
pub(super) fn alternatives_fit(field: &Field, limit: usize) -> bool {
    let mut leaves = 0;
    paths_fit([MemberNode::Field(field)], &mut AHashMap::new(), |node| {
        let wraps = matches!(node, MemberNode::Field(Field::Present(_)));
        if !wraps && node.arms().is_none() {
            leaves += 1;
        }
        leaves <= limit
    })
}

/// Whether readers can visit every path of the choice between `yes` and `no`. The choice shares
/// both, so it stores one node however many leaves they have.
pub(super) fn value_join_fits(yes: &Value, no: &Value) -> bool {
    Rc::ptr_eq(&yes.node, &no.node)
        || paths_fit(
            [yes, no].map(MemberNode::Value),
            &mut AHashMap::new(),
            |_| true,
        )
}

pub(super) fn value_join_fits_with_budget(yes: &Value, no: &Value, work: &mut WorkBudget) -> bool {
    if Rc::ptr_eq(&yes.node, &no.node) {
        return true;
    }
    let mut leaves = 0;
    paths_fit(
        [yes, no].map(MemberNode::Value),
        &mut AHashMap::new(),
        |node| {
            if node.arms().is_none() {
                leaves += 1;
            }
            work.charge(4) && leaves <= MAX_JOIN_LEAVES
        },
    )
}

fn member_fits(
    decision: &Rc<FrozenTest>,
    yes: &Field,
    no: &Field,
    work: &mut WorkBudget,
    literals_only: bool,
    scratch: &mut MemberScratch,
) -> bool {
    let MemberScratch { paths, guards, .. } = scratch;
    guards.clear();
    guards.insert(decision.id, decision.runtime.clone());
    let fits = paths_fit([yes, no].map(MemberNode::Field), paths, |node| {
        if !work.charge(1) {
            return false;
        }
        if let Some((test, _, _)) = node.arms() {
            guards
                .entry(test.id)
                .or_insert_with(|| test.runtime.clone());
        } else if literals_only {
            return node.literal_leaf();
        }
        true
    });
    let mut guard_work = GuardWorkBudget::new(128);
    fits && guard_work.consume(guards.len()).is_ok()
        && guard_work.include(guards.values().flatten()).is_ok()
}

type Regions = [RuntimeGuard; 2];

struct MemberPartition<'a, 'scratch> {
    guards: MemberGuards<'a>,
    work: WorkBudget,
    arms: [Option<Field>; 2],
    visits: &'scratch mut AHashMap<MemberChoice, Regions>,
}

impl MemberPartition<'_, '_> {
    fn region(&mut self, node: MemberNode<'_>) -> Option<Regions> {
        let Some((decision, yes, no)) = node.arms() else {
            return match node {
                MemberNode::Field(Field::Present(value)) => self.region(MemberNode::Value(value)),
                MemberNode::Field(field) => self.leaf(field.clone()),
                MemberNode::Value(value) => self.leaf(Field::Present(value.clone())),
            };
        };
        let choice = node.key();
        if let Some(regions) = self.visits.get(&choice) {
            return Some(regions.clone());
        }
        if !self.work.charge(1) {
            return None;
        }
        let regions = if let Some(taken) = decision.constant_outcome() {
            self.region(if taken { yes } else { no })?
        } else {
            let yes = self.region(yes)?;
            let no = self.region(no)?;
            self.guards.select(decision, yes, no)?
        };
        self.visits.insert(choice, regions.clone());
        Some(regions)
    }

    fn leaf(&mut self, field: Field) -> Option<Regions> {
        for (slot, region) in self.arms.iter_mut().zip([
            [RuntimeGuard::True, RuntimeGuard::False],
            [RuntimeGuard::False, RuntimeGuard::True],
        ]) {
            if let Some(known) = slot {
                if super::heap_equality::fields(known, &field, &mut self.work)? {
                    return Some(region);
                }
            } else {
                *slot = Some(field);
                return Some(region);
            }
        }
        None
    }
}

pub(super) fn bounded_field(
    arena: &super::Arena,
    decision: &Rc<FrozenTest>,
    yes: &Field,
    no: &Field,
) -> Option<Field> {
    // The work budget counts the roots of the two storage arms separately.
    let yes = yes.clone();
    let no = no.clone();
    MemberJoin::new(arena, decision).member(&yes, &no)
}

fn bounded_field_with(
    arena: &Arena,
    decision: &Rc<FrozenTest>,
    yes: &Field,
    no: &Field,
    scratch: &mut MemberScratch,
) -> Option<Field> {
    // A field both arms left alone needs no join, however many paths it already holds.
    if yes.shares_storage(no) {
        return Some(yes.clone());
    }
    if let Some(taken) = decision.constant_outcome() {
        return Some(if taken { yes.clone() } else { no.clone() });
    }
    let is_choice = |field: &Field| match field {
        Field::Select {
            decision: _,
            yes: _,
            no: _,
        } => true,
        Field::Present(value) => matches!(value.node.as_ref(), ValueNode::Select { .. }),
        Field::Absent | Field::Unknown => false,
    };
    if !is_choice(yes) && !is_choice(no) {
        return field(decision, yes.clone(), no.clone(), &mut WorkBudget::new(256));
    }
    // Keep closed literal expressions as choices so later comparisons can still select a mode.
    let mut literal_work = WorkBudget::new(256);
    if member_fits(decision, yes, no, &mut literal_work, true, scratch) {
        return field(decision, yes.clone(), no.clone(), &mut literal_work);
    }

    partition_field(arena, decision, yes, no, &mut scratch.visits).or_else(|| {
        let mut work = WorkBudget::new(256);
        if member_fits(decision, yes, no, &mut work, false, scratch) {
            field(decision, yes.clone(), no.clone(), &mut work)
        } else {
            None
        }
    })
}

fn partition_field(
    arena: &super::Arena,
    decision: &Rc<FrozenTest>,
    yes: &Field,
    no: &Field,
    visits: &mut AHashMap<MemberChoice, Regions>,
) -> Option<Field> {
    let mut partition = MemberPartition {
        guards: arena.member_guards(),
        work: WorkBudget::new(MEMBER_WORK),
        arms: [None, None],
        visits,
    };
    let regions = if let Some(taken) = decision.constant_outcome() {
        partition.region(MemberNode::Field(if taken { yes } else { no }))?
    } else {
        let yes = partition.region(MemberNode::Field(yes))?;
        let no = partition.region(MemberNode::Field(no))?;
        partition.guards.select(decision, yes, no)?
    };
    let [first, second] = regions;
    let [first_value, second_value] = partition.arms;
    if second.is_impossible() {
        return first_value;
    }
    if first.is_impossible() {
        return second_value;
    }
    let decision = partition.guards.test(first, &second)?;
    Some(Field::Select {
        decision,
        yes: Rc::new(first_value?),
        no: Rc::new(second_value?),
    })
}
