//! Reads of one member through the layers of a map (`value/layers.rs`).

use std::rc::Rc;

use color_eyre::eyre::{self, OptionExt as _};
use helm_schema_core::{Predicate, ValuesPath};
use test_util::prelude::sim_assert_eq;

use super::{Base, Layers, MemberRead};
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

    let closed = Rc::new(Layers::new(Base::Closed, Vec::new()));
    sim_assert_eq!(
        have: state.resolve_layers_at(&object, &heap, Some(&path), &closed, &mut query, 0),
        want: Field::Absent
    );
    let input = successor(closed, Layers::new(Base::Input, Vec::new()));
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
