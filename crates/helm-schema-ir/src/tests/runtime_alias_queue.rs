use std::collections::BTreeSet;
use std::rc::Rc;

use color_eyre::eyre::{self, OptionExt as _};
use helm_schema_core::Predicate;
use test_util::prelude::sim_assert_eq;

use super::{ReachMode, ReachPending, reached_objects};
use crate::value::{
    Coverage, Datum, Field, FrozenTest, ObjectId, Reach, Remainder, State, TypeCoverage,
    UnknownValue, Value,
};

struct Branch {
    value: Value,
    map: ObjectId,
    test: Rc<FrozenTest>,
}

fn branch(state: &mut State, key: &str) -> eyre::Result<Branch> {
    let value = state.heap.map(Remainder::Closed);
    let map = state.map_target(&value).ok_or_eyre("branch map")?;
    let condition = Predicate::truthy_path(key);
    let test = state
        .heap
        .arena
        .decision(condition.clone(), condition.negated(), Coverage::Exact);
    let child = state.heap.map(Remainder::Closed);
    let choice = Value::select(Rc::clone(&test), child, Value::nil());
    assert!(state.heap.write(&map, "child", Field::Present(choice)));
    Ok(Branch { value, map, test })
}

fn alias(aliases: Reach) -> Value {
    Value::leaf(Datum::Unknown(UnknownValue {
        types: TypeCoverage::Unresolved,
        aliases,
    }))
}

#[test]
fn shared_aliases_queue_one_group_and_probe_in_stack_order() -> eyre::Result<()> {
    let mut state = State::new(Value::nil());
    let first = branch(&mut state, "first")?;
    let second = branch(&mut state, "second")?;
    let parent = state.heap.map(Remainder::Closed);
    let parent_id = state.map_target(&parent).ok_or_eyre("parent map")?;

    // Visiting the parent first puts the shared first map ahead of the second.
    let nested = Reach::objects(BTreeSet::from([first.map.clone(), parent_id.clone()]));
    assert!(
        state
            .heap
            .write(&parent_id, "back", Field::Present(alias(nested)))
    );
    let outer = Reach::objects(BTreeSet::from([first.map, second.map, parent_id]));
    let roots = [alias(outer.clone())];
    let probe = reached_objects(&roots, &mut state, ReachMode::ProbeWrite);
    assert!(probe.bounded);
    sim_assert_eq!(have: probe.objects.len(), want: 5);
    sim_assert_eq!(have: probe.undecided, want: vec![Rc::clone(&first.test), second.test]);
    let mut selected = state.fork(first.test, false);
    let read = reached_objects(&roots, &mut selected, ReachMode::ReadOnly);
    sim_assert_eq!(have: read.objects.len(), want: 4);

    let mut pending = ReachPending::default();
    for _ in 0..2 {
        assert!(pending.enqueue_aliases(&outer, ReachMode::ReadOnly));
    }
    sim_assert_eq!(have: pending.items.len(), want: 1);
    Ok(())
}

#[test]
fn shared_aliases_reenter_before_a_waiting_object() -> eyre::Result<()> {
    let mut state = State::new(Value::nil());
    let first = branch(&mut state, "first")?;
    let second = branch(&mut state, "second")?;
    let parent = state.heap.map(Remainder::Closed);
    let id = state.map_target(&parent).ok_or_eyre("parent map")?;
    let root = alias(Reach::objects(BTreeSet::from([first.map, id.clone()])));
    assert!(state.heap.write(&id, "a", Field::Present(root.clone())));
    assert!(state.heap.write(&id, "b", Field::Present(second.value)));

    let probe = reached_objects(&[root], &mut state, ReachMode::ProbeWrite);
    assert!(probe.bounded);
    sim_assert_eq!(have: probe.objects.len(), want: 5);
    sim_assert_eq!(have: probe.undecided, want: vec![first.test, second.test]);
    Ok(())
}
