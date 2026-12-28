//! Correlated choices whose comparison and restriction work belongs to one object.

use std::rc::Rc;

use ahash::{AHashMap, AHashSet};

use super::guard::{GuardWorkBudget, MemberGuards, RuntimeGuard};

use super::work::WorkBudget;
use super::{Arena, Field, FrozenTest, Leaf, Value, ValueNode};

/// Reuses the allocations for a fork's member queries. Each query owns its work limit.
pub(super) struct MemberJoin<'a> {
    pub(super) arena: &'a Arena,
    pub(super) decision: &'a Rc<FrozenTest>,
    pub(super) join_id: Option<super::SnapshotId>,
    pub(super) joined_unknown_writes: Option<u64>,
    pub(super) yes_heap: Option<&'a Rc<super::HeapVersion>>,
    pub(super) no_heap: Option<&'a Rc<super::HeapVersion>>,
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
            yes_heap: Some(yes),
            no_heap: Some(no),
            scratch: arena.member_scratch.take(),
        }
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
            let map = Value::leaf(super::Datum::Map {
                view: super::MapType::Interface,
                target: Some(object.clone()),
            });
            super::text_actions::string_contents(
                &super::FrozenValue::at(heap.version, map),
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
            (Some(stated), None) => stated.and(&read(self.no_heap, no, stated)?, memo),
            (None, Some(stated)) => stated.and(&read(self.yes_heap, yes, stated)?, memo),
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
    seen: AHashSet<MemberChoice>,
    guards: AHashMap<u64, Option<RuntimeGuard>>,
    visits: AHashMap<MemberChoice, Regions>,
}

fn literal_leaf(datum: &super::Datum, origin: &super::Origin) -> bool {
    matches!(
        datum,
        super::Datum::Scalar {
            go_type: _,
            content: Some(super::ScalarContent::Literal(_)),
        }
    ) && origin.identity.is_none()
        && origin.derivation.is_none()
        && origin.influences.is_empty()
}

fn member_fits(
    decision: &Rc<FrozenTest>,
    yes: &Field,
    no: &Field,
    work: &mut WorkBudget,
    literals_only: bool,
    scratch: &mut MemberScratch,
) -> bool {
    if literals_only
        && [yes, no].into_iter().any(|field| match field {
            Field::Unknown => true,
            Field::Present(value) => {
                matches!(value.node.as_ref(), ValueNode::Leaf(Leaf { datum, origin })
                    if !literal_leaf(datum, origin))
            }
            Field::Absent
            | Field::Select {
                decision: _,
                yes: _,
                no: _,
            } => false,
        })
    {
        return false;
    }
    let MemberScratch {
        seen,
        guards,
        visits: _,
    } = scratch;
    seen.clear();
    guards.clear();
    guards.insert(decision.id, decision.runtime.clone());
    if !visit_member(MemberNode::Field(no), seen, guards, work, literals_only)
        || !visit_member(MemberNode::Field(yes), seen, guards, work, literals_only)
    {
        return false;
    }
    let mut guard_work = GuardWorkBudget::new(128);
    guard_work.consume(guards.len()).is_ok()
        && guard_work.include(guards.values().flatten()).is_ok()
}

fn visit_member(
    node: MemberNode<'_>,
    seen: &mut AHashSet<MemberChoice>,
    guards: &mut AHashMap<u64, Option<RuntimeGuard>>,
    work: &mut WorkBudget,
    literals_only: bool,
) -> bool {
    let choice = match node {
        MemberNode::Field(field) => MemberChoice::Field(std::ptr::from_ref(field)),
        MemberNode::Value(value) => MemberChoice::Value(Rc::as_ptr(&value.node)),
    };
    if !seen.insert(choice) {
        return true;
    }
    if !work.charge(1) {
        return false;
    }
    let (decision, yes, no) = match node {
        MemberNode::Field(Field::Unknown) => return !literals_only,
        MemberNode::Field(Field::Absent) => return true,
        MemberNode::Field(Field::Present(value)) => {
            return visit_member(MemberNode::Value(value), seen, guards, work, literals_only);
        }
        MemberNode::Field(Field::Select { decision, yes, no }) => {
            (decision, MemberNode::Field(yes), MemberNode::Field(no))
        }
        MemberNode::Value(value) => match value.node.as_ref() {
            ValueNode::Leaf(Leaf { datum, origin }) => {
                return !literals_only || literal_leaf(datum, origin);
            }
            ValueNode::Select { decision, yes, no } => {
                (decision, MemberNode::Value(yes), MemberNode::Value(no))
            }
        },
    };
    guards
        .entry(decision.id)
        .or_insert_with(|| decision.runtime.clone());
    visit_member(no, seen, guards, work, literals_only)
        && visit_member(yes, seen, guards, work, literals_only)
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
        let (choice, decision, yes, no) = match node {
            MemberNode::Field(field @ Field::Select { decision, yes, no }) => (
                MemberChoice::Field(std::ptr::from_ref(field)),
                decision,
                MemberNode::Field(yes),
                MemberNode::Field(no),
            ),
            MemberNode::Field(Field::Present(value)) => {
                return self.region(MemberNode::Value(value));
            }
            MemberNode::Field(field @ (Field::Absent | Field::Unknown)) => {
                return self.leaf(field.clone());
            }
            MemberNode::Value(value) => match value.node.as_ref() {
                ValueNode::Select { decision, yes, no } => (
                    MemberChoice::Value(Rc::as_ptr(&value.node)),
                    decision,
                    MemberNode::Value(yes),
                    MemberNode::Value(no),
                ),
                ValueNode::Leaf(Leaf {
                    datum: _,
                    origin: _,
                }) => return self.leaf(Field::Present(value.clone())),
            },
        };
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
