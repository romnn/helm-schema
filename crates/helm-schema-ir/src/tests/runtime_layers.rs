//! Reads of one member through the layers of a map (`value/layers.rs`).

use std::rc::Rc;

use color_eyre::eyre::{self, OptionExt as _};
use helm_schema_core::{Predicate, ValuesPath};
use test_util::prelude::sim_assert_eq;

use super::{Base, Layers, MemberRead, Original};
use crate::value::{Coverage, Field, Remainder, State, Value, ValueNode};

/// Replaces `choice` by `next` at the same address, unless something still reserves that address.
fn successor<Choice>(mut choice: Rc<Choice>, next: Choice) -> Rc<Choice> {
    match Rc::get_mut(&mut choice) {
        Some(slot) => {
            *slot = next;
            choice
        }
        None => Rc::new(next),
    }
}

/// A read derives layers, drops them and derives others.
/// The later ones are read themselves, even where an allocator would reuse the address.
#[test]
fn dropped_layers_never_answer_for_their_successors() -> eyre::Result<()> {
    let mut state = State::new(Value::nil());
    let map = state.heap.map(Remainder::Closed);
    let object = state.map_target(&map).ok_or_eyre("map missing")?;
    let heap = Rc::clone(&state.heap.version);
    let path = ValuesPath::parse("settings");
    let mut query = MemberRead::new(Some("member"));
    let allowance = query.work.remaining;

    let closed = Rc::new(Layers::new(Base::Plain(Original::Closed), Vec::new()));
    sim_assert_eq!(
        have: state.resolve_layers_at(&object, &heap, Some(&path), &closed, &mut query, 0),
        want: Field::Absent
    );
    let input = successor(
        closed,
        Layers::new(Base::Plain(Original::Input), Vec::new()),
    );
    sim_assert_eq!(
        have: state.resolve_layers_at(&object, &heap, Some(&path), &input, &mut query, 0),
        want: Field::Present(Value::input(ValuesPath::parse("settings.member")))
    );
    // Each of the two costs a visit of its own.
    sim_assert_eq!(have: query.work.remaining, want: allowance - 2);
    Ok(())
}

/// The same holds for the branched values a read derives.
#[test]
fn dropped_values_never_answer_for_their_successors() {
    let mut state = State::new(Value::nil());
    let heap = Rc::clone(&state.heap.version);
    let decision = state
        .heap
        .arena
        .decision(Predicate::False, Predicate::False, Coverage::Partial);
    let choice = |yes: &str, no: &str| ValueNode::Select {
        decision: Rc::clone(&decision),
        yes: Value::input(ValuesPath::parse(yes)),
        no: Value::input(ValuesPath::parse(no)),
    };
    let member = |yes: &str, no: &str| {
        Field::select(
            Rc::clone(&decision),
            Field::Present(Value::input(ValuesPath::parse(yes))),
            Field::Present(Value::input(ValuesPath::parse(no))),
        )
    };
    let mut query = MemberRead::new(Some("member"));

    let first = Value {
        node: Rc::new(choice("a", "b")),
    };
    sim_assert_eq!(
        have: state.member_of(&heap, &first, &mut query, 0),
        want: member("a.member", "b.member")
    );
    let second = Value {
        node: successor(first.node, choice("c", "d")),
    };
    sim_assert_eq!(
        have: state.member_of(&heap, &second, &mut query, 0),
        want: member("c.member", "d.member")
    );
}

#[test]
fn a_merge_reaches_the_same_copy_child_before_and_after_its_first_read() -> eyre::Result<()> {
    for read_first in [false, true] {
        let mut state = State::new(Value::nil());
        let receiver = state.heap.map(Remainder::Closed);
        let id = state.map_target(&receiver).ok_or_eyre("receiver missing")?;
        let source = state.decoded_input_map(&ValuesPath::parse("source"));
        let overlay = state.decoded_input_map(&ValuesPath::parse("overlay"));
        let source_id = state.map_target(&source).ok_or_eyre("source missing")?;
        let read = |state: &mut State| {
            let _ = state.layered_field(&source_id, "child", &[]);
            state
                .allocated_children(&source_id)
                .into_iter()
                .find(|(key, _)| key == "child")
                .map(|(_, child)| child)
                .ok_or_eyre("child missing")
        };
        assert!(state.merge_into(&id, &source, true, 0, &Rc::default()));
        let before = if read_first {
            let child = read(&mut state)?;
            Some((child, Rc::clone(&state.heap.version)))
        } else {
            None
        };
        assert!(state.merge_into(&id, &overlay, true, 0, &Rc::default()));
        let child = read(&mut state)?;
        let member = |state: &mut State, heap: &Rc<crate::value::HeapVersion>| {
            state.object_member_at(heap, &child, &mut MemberRead::new(Some("value")), 0)
        };
        let after = Rc::clone(&state.heap.version);
        let written = super::field_as_value(member(&mut state, &after)).ok_or_eyre("no value")?;
        let replacement = ValuesPath::parse("overlay.child.value");
        assert!(written.inputs().contains(&replacement));
        if let Some((original, heap)) = before {
            sim_assert_eq!(have: &child, want: &original);
            let captured =
                super::field_as_value(member(&mut state, &heap)).ok_or_eyre("no value")?;
            assert!(!captured.inputs().contains(&replacement));
        }
    }
    Ok(())
}

#[test]
fn a_skipped_reset_keeps_the_earlier_merge() -> eyre::Result<()> {
    let mut state = State::new(Value::nil());
    let receiver = state.heap.map(Remainder::Closed);
    let id = state.map_target(&receiver).ok_or_eyre("no receiver")?;
    let source = state.decoded_input_map(&ValuesPath::parse("patch"));
    assert!(state.merge_into(&id, &source, true, 0, &Rc::default()));
    let reset = state.input_decision(helm_schema_core::Guard::Truthy {
        path: ValuesPath::parse("reset"),
    });
    let mut yes = state.fork(Rc::clone(&reset), true);
    let no = state.fork(Rc::clone(&reset), false);
    assert!(yes.widen_single_object(&id, &Value::input(ValuesPath::parse("key"))));
    state.heap.join(&reset, &yes.heap, &no.heap)?;

    let kept = state
        .layered_field(&id, "port", &[(Rc::clone(&reset), false)])
        .and_then(super::field_as_value)
        .ok_or_eyre("no inherited port")?;
    assert!(kept.inputs().contains(&ValuesPath::parse("patch.port")));
    sim_assert_eq!(have: state.layered_field(&id, "port", &[(reset, true)]), want: Some(Field::Unknown));
    Ok(())
}
