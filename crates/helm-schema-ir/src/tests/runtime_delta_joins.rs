use std::rc::Rc;

use color_eyre::eyre::{self, OptionExt as _};
use helm_schema_core::{Guard, GuardValue, Predicate, ValuesPath};
use helm_schema_syntax::Span;
use test_util::prelude::sim_assert_eq;

use crate::value::state::ContinuationJoin;
use crate::value::{AbortReason, Coverage, Exit, Flow, FrozenTest, LoopId, Normal, State, Value};

fn decision(state: &State) -> Rc<FrozenTest> {
    let condition = Predicate::from(Guard::Truthy {
        path: ValuesPath::parse("branch"),
    });
    state
        .heap
        .arena
        .decision(condition.clone(), condition.negated(), Coverage::Exact)
}

fn join(yes: &State, no: &State, decision: &Rc<FrozenTest>) -> eyre::Result<State> {
    State::join_branches(
        &ContinuationJoin {
            decision: Rc::clone(decision),
            active: crate::value::path::Path::default(),
            taken: true,
        },
        yes,
        no,
    )
    .ok_or_eyre("compatible branch deltas must join")
}

#[test]
fn unchanged_branch_join_reuses_every_frame_and_history_prefix() -> eyre::Result<()> {
    let mut parent = State::new(Value::nil());
    for depth in 0..8 {
        parent.enter_scope(None);
        parent.bind(format!("v{depth}"), Value::literal(GuardValue::Int(depth)));
    }
    for ordinal in 0..64 {
        parent.emit_bytes(Span::new(ordinal, ordinal + 1), None, "prefix");
    }
    let test = decision(&parent);
    let yes = parent.fork(Rc::clone(&test), true);
    let no = parent.fork(Rc::clone(&test), false);
    let joined = join(&yes, &no, &test)?;
    // The shared parent contributes no copied frame or observation payload.
    assert!(
        joined
            .frames
            .iter()
            .zip(&parent.frames)
            .all(|(joined, parent)| Rc::ptr_eq(joined, parent))
    );
    assert!(
        joined
            .text_sites
            .iter()
            .zip(parent.text_sites.iter())
            .all(|(joined, parent)| std::ptr::eq(joined, parent))
    );
    sim_assert_eq!(have: joined.text_sites.len(), want: 64);
    Ok(())
}

#[test]
fn changed_binding_joins_under_its_original_decision_and_preserves_other_frames() -> eyre::Result<()>
{
    let mut parent = State::new(Value::nil());
    parent.bind("changed".to_owned(), Value::string("parent"));
    parent.enter_scope(None);
    parent.bind("untouched".to_owned(), Value::string("shared"));
    let test = decision(&parent);
    let mut yes = parent.fork(Rc::clone(&test), true);
    let mut no = parent.fork(Rc::clone(&test), false);
    assert!(yes.assign("changed", Value::string("yes")));
    assert!(no.assign("changed", Value::string("no")));
    let joined = join(&yes, &no, &test)?;
    let inner = joined.frames.last().ok_or_eyre("joined inner frame")?;
    assert!(Rc::ptr_eq(
        inner,
        parent.frames.last().ok_or_eyre("parent inner frame")?
    ));
    let changed = joined.read_local("changed").ok_or_eyre("joined binding")?;
    for (taken, expected) in [(true, "yes"), (false, "no")] {
        sim_assert_eq!(have: changed.under(&test, taken).constant().cloned(), want: Some(GuardValue::String(expected.to_owned())));
    }
    Ok(())
}

#[test]
fn observation_deltas_follow_the_inherited_prefix_in_branch_order() -> eyre::Result<()> {
    let mut parent = State::new(Value::nil());
    parent.emit_bytes(Span::new(0, 1), None, "prefix");
    let test = decision(&parent);
    let mut yes = parent.fork(Rc::clone(&test), true);
    let mut no = parent.fork(Rc::clone(&test), false);
    yes.emit_bytes(Span::new(2, 3), None, "yes");
    no.emit_bytes(Span::new(4, 5), None, "no");
    let joined = join(&yes, &no, &test)?;
    sim_assert_eq!(have: joined.text_sites.iter().map(|site| site.bytes.as_str()).collect::<Vec<_>>(), want: vec!["prefix", "yes", "no"]);
    for (taken, expected) in [(true, "prefixyes"), (false, "prefixno")] {
        sim_assert_eq!(have: joined.output.as_value().under(&test, taken).constant().cloned(), want: Some(GuardValue::String(expected.to_owned())));
    }
    Ok(())
}

#[test]
fn continuation_keys_follow_names_but_not_declaration_order_or_values() {
    let parent = State::new(Value::nil());
    let test = decision(&parent);
    let mut yes = parent.fork(Rc::clone(&test), true);
    let mut no = parent.fork(Rc::clone(&test), false);
    yes.bind("a".to_owned(), Value::string("a"));
    yes.bind("b".to_owned(), Value::string("b"));
    no.bind("b".to_owned(), Value::string("other b"));
    no.bind("a".to_owned(), Value::string("other a"));
    assert!(yes.continuation_key() == no.continuation_key());
    no.bind("another".to_owned(), Value::nil());
    assert!(yes.continuation_key() != no.continuation_key());
    no.enter_scope(None);
    no.bind("local".to_owned(), Value::nil());
    assert!(no.leave_scope());
    assert!(yes.continuation_key() != no.continuation_key());
}

#[test]
fn keyed_normal_join_keeps_terminal_flows_and_their_order() -> eyre::Result<()> {
    let parent = State::new(Value::nil());
    let test = decision(&parent);
    let loop_id = LoopId {
        call: 42,
        ordinal: 7,
    };
    let exits = crate::value::control::reconverge(vec![
        Exit {
            state: parent.fork(Rc::clone(&test), true),
            flow: Flow::Normal(Normal {
                value: Value::string("yes"),
            }),
        },
        Exit {
            state: parent.clone(),
            flow: Flow::Abort(AbortReason::Fail),
        },
        Exit {
            state: parent.fork(Rc::clone(&test), false),
            flow: Flow::Normal(Normal {
                value: Value::string("no"),
            }),
        },
        Exit {
            state: parent.clone(),
            flow: Flow::Break(loop_id),
        },
        Exit {
            state: parent,
            flow: Flow::Continue(loop_id),
        },
    ]);
    let labels = exits
        .iter()
        .map(|exit| match exit.flow {
            Flow::Normal(_) => "normal",
            Flow::Abort(_) => "abort",
            Flow::Break(_) => "break",
            Flow::Continue(_) => "continue",
        })
        .collect::<Vec<_>>();
    sim_assert_eq!(have: labels, want: vec!["abort", "normal", "break", "continue"]);
    let value = exits
        .iter()
        .find_map(|exit| match &exit.flow {
            Flow::Normal(value) => Some(&value.value),
            Flow::Abort(_) | Flow::Break(_) | Flow::Continue(_) => None,
        })
        .ok_or_eyre("joined normal")?;
    for (taken, expected) in [(true, "yes"), (false, "no")] {
        sim_assert_eq!(have: value.under(&test, taken).constant().cloned(), want: Some(GuardValue::String(expected.to_owned())));
    }
    Ok(())
}

#[test]
fn shared_values_do_not_multiply_the_join_size() {
    use crate::value::heap_select::{value_join_fits, value_join_fits_with_budget};
    use crate::value::work::WorkBudget;

    let state = State::new(Value::nil());
    let select = |name: String, yes, no| {
        let condition = Predicate::truthy_path(name);
        let test =
            state
                .heap
                .arena
                .decision(condition.clone(), condition.negated(), Coverage::Exact);
        Value::select(test, yes, no)
    };
    let mut shared = Value::string("original");
    for i in 0..7 {
        let left = select(format!("left{i}"), Value::string("a"), shared.clone());
        let right = select(format!("right{i}"), Value::string("b"), shared);
        shared = select(format!("side{i}"), left, right);
    }
    assert!(value_join_fits(&shared, &Value::nil()));

    // Each level adds three choices and two strings. Count the original and nil once each.
    let nodes = 2 + 7 * 5;
    let mut budget = WorkBudget::new(nodes * 4);
    assert!(value_join_fits_with_budget(
        &shared,
        &Value::nil(),
        &mut budget
    ));
    sim_assert_eq!(have: budget.remaining, want: 0);

    let mut distinct = Value::string("original");
    for i in 1..127 {
        distinct = select(format!("pick{i}"), Value::string(&i.to_string()), distinct);
    }
    let unlimited = || WorkBudget::new(usize::MAX);
    assert!(value_join_fits_with_budget(
        &distinct,
        &Value::nil(),
        &mut unlimited()
    ));
    let one_more = select("extra".to_owned(), Value::string("last"), distinct);
    assert!(!value_join_fits_with_budget(
        &one_more,
        &Value::nil(),
        &mut unlimited()
    ));
    // A joined value shares its arms, so it does not store their leaves again.
    assert!(value_join_fits(&one_more, &Value::nil()));
}

#[test]
fn swapping_two_values_bounds_the_paths_through_shared_choices() {
    use crate::value::ValueNode;
    use crate::value::heap_select::{value_join_fits, value_join_fits_with_budget};
    use crate::value::state::join_frame_value;
    use crate::value::work::WorkBudget;

    let state = State::new(Value::nil());
    let mut left = Value::string("left");
    let mut right = Value::string("right");
    for i in 0..30 {
        let condition = Predicate::truthy_path(format!("swap{i}"));
        let test =
            state
                .heap
                .arena
                .decision(condition.clone(), condition.negated(), Coverage::Exact);
        if i == 9 {
            // Two leaves and two choices per earlier swap give 1,024 paths.
            let work = (2 + 2 * i) * 4;
            assert!(value_join_fits_with_budget(
                &left,
                &right,
                &mut WorkBudget::new(work)
            ));
            assert!(!value_join_fits_with_budget(
                &left,
                &right,
                &mut WorkBudget::new(work - 1)
            ));
        }
        if i == 10 {
            let calls = std::cell::Cell::new(0);
            let unchanged = left.restricted(&|_| {
                calls.set(calls.get() + 1);
                None
            });
            sim_assert_eq!(have: calls.get(), want: 10);
            assert!(Rc::ptr_eq(&left.node, &unchanged.node));

            // Fixing the earliest swap rebuilds every parent. The nine remaining
            // levels still share their children, with 19 nodes plus nil.
            let first = Predicate::truthy_path("swap0");
            let changed = left.restricted(&|test| (test.when_true == first).then_some(true));
            let mut work = WorkBudget::new(20 * 4);
            assert!(value_join_fits_with_budget(
                &changed,
                &Value::nil(),
                &mut work
            ));
            sim_assert_eq!(have: work.remaining, want: 0);
            assert!(!value_join_fits(&left, &Value::nil()));
            assert!(!value_join_fits(&left, &right));
        }
        let join = |yes, no| {
            join_frame_value(
                Rc::clone(&test),
                yes,
                no,
                &state.heap,
                &state.heap,
                &mut std::collections::BTreeSet::new(),
            )
        };
        (left, right) = (join(&left, &right), join(&right, &left));
        if i == 9 {
            assert!(matches!(left.node.as_ref(), ValueNode::Select { .. }));
        } else if i == 10 {
            assert!(matches!(left.node.as_ref(), ValueNode::Leaf(_)));
        }
    }
    assert!(matches!(left.node.as_ref(), ValueNode::Leaf(_)));
}

#[test]
fn rotating_three_field_states_bounds_get_has_key_and_len() -> eyre::Result<()> {
    use crate::value::heap_select::value_join_fits;
    use crate::value::{Field, Remainder};

    let mut state = State::new(Value::nil());
    let first = state.heap.map(Remainder::Closed);
    let second = state.heap.map(Remainder::Closed);
    let third = state.heap.map(Remainder::Closed);
    let a = state.map_target(&first).ok_or_eyre("first map")?;
    let b = state.map_target(&second).ok_or_eyre("second map")?;
    let c = state.map_target(&third).ok_or_eyre("third map")?;
    for (id, number) in [(&b, 1), (&c, 2)] {
        assert!(state.heap.write(
            id,
            "k",
            Field::Present(Value::literal(GuardValue::Int(number)))
        ));
    }
    for i in 1..=25 {
        let condition = Predicate::truthy_path(format!("rotate{i}"));
        let test =
            state
                .heap
                .arena
                .decision(condition.clone(), condition.negated(), Coverage::Exact);
        let mut yes = state.fork(Rc::clone(&test), true);
        let no = state.fork(Rc::clone(&test), false);
        for (to, from) in [(&a, &b), (&b, &c), (&c, &a)] {
            let field = state.heap.version.field(from, "k");
            assert!(yes.heap.write(to, "k", field));
        }
        state = join(&yes, &no, &test)?;
        if i == 10 {
            // Neither an unrelated write nor a constant decision adds paths to k.
            let field = state.heap.version.field(&a, "k");
            let other = state.heap.version.field(&b, "k");
            let arena = &state.heap.arena;
            let constant = arena.decision(Predicate::False, Predicate::True, Coverage::Exact);
            for (decision, left) in [(&test, &field), (&constant, &other)] {
                let kept = crate::value::heap_select::bounded_field(arena, decision, left, &field)
                    .ok_or_eyre("unchanged field exceeded the join bound")?;
                assert!(kept.shares_storage(&field));
            }
            let got = state.get_field(&first, "k");
            sim_assert_eq!(have: got.restricted(&|_| Some(true)), want: Value::literal(GuardValue::Int(1)));
            sim_assert_eq!(have: got.restricted(&|_| Some(false)), want: Value::string(""));
        }
        if i == 11 {
            // Three distinct arms cannot be reduced to a two-way partition.
            let Field::Select { decision, .. } = state.heap.version.field(&a, "k") else {
                eyre::bail!("lost the distinction between absent and present");
            };
            sim_assert_eq!(have: decision.coverage, want: Coverage::Partial);
        }
    }

    let got = state.get_field(&first, "k");
    let present = state.field_presence(&first, "k");
    let length = state.map_length(&first).ok_or_eyre("lost the closed map")?;
    for value in [got, present, length] {
        assert!(value.constant().is_none());
        assert!(value_join_fits(&value, &Value::nil()));
    }
    Ok(())
}
