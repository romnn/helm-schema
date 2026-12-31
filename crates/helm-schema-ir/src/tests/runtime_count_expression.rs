use std::rc::Rc;

use color_eyre::eyre::{self, OptionExt as _};
use helm_schema_core::Predicate;
use test_util::prelude::sim_assert_eq;

use super::{
    BranchCounts, CountExpression, CountExpressionKind, CountState, CountThreshold,
    OUTPUT_EVENT_LIMIT, TextBuffer, TextPart,
};
use crate::value::guard::RuntimeGuard;
use crate::value::helpers::tests::{count_crossings, run_capture};
use crate::value::{Arena, Coverage, DecisionEdge, FrozenTest, State, Value};

fn precise<T>(result: Result<T, crate::value::BoundReason>) -> eyre::Result<T> {
    result.map_err(|reason| eyre::eyre!("count query exhausted: {reason:?}"))
}

fn guard_holds(guard: &RuntimeGuard, assignment: &RuntimeGuard, arena: &Arena) -> bool {
    !arena
        .intersect_runtime_guards(guard, assignment)
        .is_impossible()
}

fn concrete_count(expression: &CountExpression, assignment: &RuntimeGuard, arena: &Arena) -> usize {
    match &expression.kind {
        CountExpressionKind::Constant(count) => *count,
        CountExpressionKind::Increment { source, delta } => {
            concrete_count(source, assignment, arena)
                .saturating_add(*delta)
                .min(OUTPUT_EVENT_LIMIT + 1)
        }
        CountExpressionKind::Select { condition, yes, no } => concrete_count(
            if guard_holds(condition, assignment, arena) {
                yes
            } else {
                no
            },
            assignment,
            arena,
        ),
    }
}

fn conditional_cost(
    source: &BranchCounts,
    decision: &Rc<FrozenTest>,
    yes_cost: usize,
    no_cost: usize,
    arena: &Arena,
) -> BranchCounts {
    let yes_domain = arena.runtime_path(&[DecisionEdge {
        test: Rc::clone(decision),
        taken: true,
    }]);
    let no_domain = arena.runtime_path(&[DecisionEdge {
        test: Rc::clone(decision),
        taken: false,
    }]);
    let mut yes = source.restrict(&yes_domain, arena);
    let mut no = source.restrict(&no_domain, arena);
    for _ in 0..yes_cost {
        yes.increment();
    }
    for _ in 0..no_cost {
        no.increment();
    }
    BranchCounts::selected(decision, &yes, &no, arena)
}

fn check_counts(
    counts: &BranchCounts,
    expected: &[usize; 8],
    domains: [bool; 8],
    tests: &[Rc<FrozenTest>; 3],
    arena: &Arena,
) -> eyre::Result<()> {
    let count_state = counts.state.borrow();
    let CountState::Exact(expression) = &*count_state else {
        return Err(eyre::eyre!("exact count expression missing"));
    };
    let expression = Rc::clone(expression);
    drop(count_state);
    for mask in 0..8 {
        let edges = tests
            .iter()
            .enumerate()
            .map(|(index, test)| DecisionEdge {
                test: Rc::clone(test),
                taken: mask & (1 << index) != 0,
            })
            .collect::<Vec<_>>();
        let assignment = arena.runtime_path(&edges);
        let want = expected.get(mask).ok_or_eyre("expected count missing")?;
        let active = *domains.get(mask).ok_or_eyre("expected domain missing")?;
        sim_assert_eq!(have: guard_holds(&counts.domain, &assignment, arena), want: active);
        if active {
            sim_assert_eq!(have: concrete_count(&expression, &assignment, arena), want: *want);
            assert!(expression.minimum <= *want && *want <= expression.maximum);
        }
        for threshold in [
            0,
            1,
            2,
            OUTPUT_EVENT_LIMIT - 1,
            OUTPUT_EVENT_LIMIT,
            OUTPUT_EVENT_LIMIT + 1,
            OUTPUT_EVENT_LIMIT + 2,
        ] {
            sim_assert_eq!(have: guard_holds(&precise(counts.below(threshold, arena))?, &assignment, arena), want: active && *want < threshold, "mask={mask}, threshold={threshold}");
        }
        sim_assert_eq!(have: guard_holds(&counts.overflow(arena), &assignment, arena), want: active && *want == OUTPUT_EVENT_LIMIT + 1);
    }
    Ok(())
}

#[test]
fn count_thresholds_preserve_nested_costs_saturation_reset_and_restriction() -> eyre::Result<()> {
    let state = State::new(Value::nil());
    let tests = ["a", "b", "c"].map(|path| {
        let condition = Predicate::truthy_path(path);
        state
            .heap
            .arena
            .decision(condition.clone(), condition.negated(), Coverage::Exact)
    });
    let [a, b, c] = &tests;
    let base = OUTPUT_EVENT_LIMIT - 2;
    let mut counts = BranchCounts::constant_on(base, RuntimeGuard::True);
    counts = conditional_cost(&counts, a, 2, 0, &state.heap.arena);
    counts = conditional_cost(&counts, b, 3, 0, &state.heap.arena);
    counts = conditional_cost(&counts, c, 5, 1, &state.heap.arena);
    let expected = std::array::from_fn(|mask| {
        (base
            + if mask & 1 != 0 { 2 } else { 0 }
            + if mask & 2 != 0 { 3 } else { 0 }
            + if mask & 4 != 0 { 5 } else { 1 })
        .min(OUTPUT_EVENT_LIMIT + 1)
    });
    check_counts(&counts, &expected, [true; 8], &tests, &state.heap.arena)?;
    let overflow = counts.overflow(&state.heap.arena);
    counts.reset_overflow(overflow);
    let reset = expected.map(|count| {
        if count == OUTPUT_EVENT_LIMIT + 1 {
            1
        } else {
            count
        }
    });
    check_counts(&counts, &reset, [true; 8], &tests, &state.heap.arena)?;
    assert!(counts.definitely_below(OUTPUT_EVENT_LIMIT + 1));
    let selected = state.heap.arena.runtime_path(&[DecisionEdge {
        test: Rc::clone(a),
        taken: true,
    }]);
    let restricted = counts.restrict(&selected, &state.heap.arena);
    let domains = std::array::from_fn(|mask| mask & 1 != 0);
    check_counts(&restricted, &reset, domains, &tests, &state.heap.arena)?;
    let empty = restricted.restrict(&RuntimeGuard::False, &state.heap.arena);
    assert!(empty.is_empty());
    let zero = BranchCounts::default();
    assert!(!zero.is_empty());
    sim_assert_eq!(have: precise(zero.below(1, &state.heap.arena))?, want: RuntimeGuard::True);
    sim_assert_eq!(have: precise(empty.below(1, &state.heap.arena))?, want: RuntimeGuard::False);
    Ok(())
}

#[test]
fn a_count_too_costly_to_split_keeps_the_count_of_its_largest_branch() -> eyre::Result<()> {
    let mut state = State::new(Value::nil());
    let condition = Predicate::truthy_path("choice");
    let decision =
        state
            .heap
            .arena
            .decision(condition.clone(), condition.negated(), Coverage::Exact);
    let low = BranchCounts::constant_on(OUTPUT_EVENT_LIMIT - 1, RuntimeGuard::True);
    let high = BranchCounts::constant_on(OUTPUT_EVENT_LIMIT + 1, RuntimeGuard::True);
    let mut counts = BranchCounts::selected(&decision, &low, &high, &state.heap.arena);
    let independent = counts.clone();
    let mut query = CountThreshold::new(0, 32768);
    assert!(
        counts
            .below_with(OUTPUT_EVENT_LIMIT, &state.heap.arena, &mut query)
            .is_err()
    );
    assert!(counts.is_full());
    assert!(!independent.is_full());
    sim_assert_eq!(have: precise(counts.below(OUTPUT_EVENT_LIMIT, &state.heap.arena))?, want: RuntimeGuard::False);
    counts.increment();
    assert!(counts.is_full());
    let restricted = counts.restrict(&RuntimeGuard::True, &state.heap.arena);
    assert!(restricted.is_full());
    let merged = BranchCounts::selected(&decision, &restricted, &low, &state.heap.arena);
    assert!(!merged.is_full());
    assert!(merged.overflow_under(&RuntimeGuard::True, &state.heap.arena));

    let mut output = TextBuffer::default();
    output.bytes("prior");
    let counter = output.counter.as_mut().ok_or_eyre("counter missing")?;
    counter.counts = counts.clone();
    output.bytes("suffix");
    assert!(matches!(
        output.parts.iter().collect::<Vec<_>>().as_slice(),
        [
            crate::value::OutputNode {
                occurrences: _,
                part: TextPart::Bytes(_)
            },
            crate::value::OutputNode {
                occurrences: _,
                part: TextPart::Unknown(_)
            }
        ]
    ));
    assert!(output.exact_text().is_none());
    let reset = &output
        .counter
        .as_ref()
        .ok_or_eyre("counter missing")?
        .counts;
    assert!(reset.definitely_below(2));

    state.observation_count = counts.clone();
    assert!(state.reserve_observation().is_empty());
    assert!(state.output_widened);
    state.invocation_count = counts;
    assert!(state.reserve_invocation().is_empty());
    assert!(!state.invocation_records_complete);
    assert!(!state.invocations_complete());
    sim_assert_eq!(have: precise(BranchCounts::default().below(OUTPUT_EVENT_LIMIT, &state.heap.arena))?, want: RuntimeGuard::True);
    Ok(())
}

#[test]
fn a_small_count_too_costly_to_split_still_has_room() {
    let mut state = State::new(Value::nil());
    let condition = Predicate::truthy_path("choice");
    let decision =
        state
            .heap
            .arena
            .decision(condition.clone(), condition.negated(), Coverage::Exact);
    let [low, high] = [1, 3].map(|count| BranchCounts::constant_on(count, RuntimeGuard::True));
    let counts = BranchCounts::selected(&decision, &low, &high, &state.heap.arena);
    counts.forget_branches();
    assert!(counts.definitely_below(4));
    assert!(counts.definitely_at_least(3));
    state.observation_count = counts.clone();
    sim_assert_eq!(have: state.reserve_observation().len(), want: 1);
    assert!(!state.output_widened);
    state.invocation_count = counts;
    sim_assert_eq!(have: state.reserve_invocation().len(), want: 1);
    assert!(state.invocations_complete());
}

#[test]
fn guard_work_exhaustion_does_not_publish_a_threshold_or_poison_a_clone() {
    let state = State::new(Value::nil());
    let tests = ["a", "b"].map(|path| {
        let condition = Predicate::truthy_path(path);
        state
            .heap
            .arena
            .decision(condition.clone(), condition.negated(), Coverage::Exact)
    });
    let [a, b] = &tests;
    let counts = BranchCounts::constant_on(OUTPUT_EVENT_LIMIT - 2, RuntimeGuard::True);
    let counts = conditional_cost(&counts, a, 1, 0, &state.heap.arena);
    let counts = conditional_cost(&counts, b, 2, 0, &state.heap.arena);
    let independent = counts.clone();
    let mut query = CountThreshold::new(4096, 0);
    assert!(
        counts
            .below_with(OUTPUT_EVENT_LIMIT, &state.heap.arena, &mut query)
            .is_err()
    );
    assert!(counts.is_full());
    assert!(!independent.is_full());
    assert!(
        independent
            .below(OUTPUT_EVENT_LIMIT, &state.heap.arena)
            .is_ok()
    );
}

#[test]
fn fully_admitted_domain_preserves_the_exact_ambient_guard() -> eyre::Result<()> {
    use helm_schema_core::{Guard, ValuesPath};

    let mut state = State::new(Value::nil());
    let arena = Rc::clone(&state.heap.arena);
    let predicate = Predicate::all(
        (0..300)
            .map(|index| {
                Predicate::from(Guard::Truthy {
                    path: ValuesPath::parse(&format!("choice{index}")),
                })
            })
            .collect::<Vec<_>>(),
    );
    let decision = arena.decision(predicate.clone(), predicate.negated(), Coverage::Exact);
    let counts = BranchCounts::selected(
        &decision,
        &BranchCounts::constant_on(1, RuntimeGuard::True),
        &BranchCounts::constant_on(OUTPUT_EVENT_LIMIT, RuntimeGuard::True),
        &arena,
    );
    state.active.push_branch(DecisionEdge {
        test: Rc::clone(&decision),
        taken: true,
    });
    let active = arena.path_guard(&state.active);
    let admitted = counts.restrict(&active, &arena);
    let (slots, rejected) = state.reserve_count(&admitted, 17);

    // The live arm has room even though the global count bounds include a full sibling.
    // Its existing control guard does not need a bounded budget projection.
    sim_assert_eq!(have: rejected, want: false);
    sim_assert_eq!(have: slots.len(), want: 1);
    let slot = slots.first().ok_or_eyre("missing admitted observation")?;
    sim_assert_eq!(have: slot.condition.exact(), want: true);
    sim_assert_eq!(have: slot.condition.predicate().normalize_boolean(), want: state.path_predicate().normalize_boolean());
    sim_assert_eq!(have: slot.ordinal, want: 17);

    state.active = vec![DecisionEdge {
        test: decision,
        taken: false,
    }]
    .into();
    let active = arena.path_guard(&state.active);
    let full = counts.restrict(&active, &arena);
    let (slots, rejected) = state.reserve_count(&full, 18);
    sim_assert_eq!(have: slots.len(), want: 0);
    sim_assert_eq!(have: rejected, want: true);
    Ok(())
}

#[test]
fn every_counter_carry_preserves_both_live_branches() -> eyre::Result<()> {
    let arena = Arena::default();
    let tests = ["choice", "unused_b", "unused_c"].map(|path| {
        let condition = Predicate::truthy_path(path);
        arena.decision(condition.clone(), condition.negated(), Coverage::Exact)
    });
    let [choice, _, _] = &tests;
    let limit = OUTPUT_EVENT_LIMIT + 1;
    for initial in [0, 1, 2, limit / 2, limit - 2, limit - 1, limit] {
        let yes = BranchCounts::constant_on(initial, RuntimeGuard::True);
        let no = BranchCounts::constant_on(limit - initial, RuntimeGuard::True);
        let mut counts = BranchCounts::selected(choice, &yes, &no, &arena);
        for increments in 0..3 {
            let expected = std::array::from_fn(|mask| {
                let count = if mask & 1 != 0 {
                    initial
                } else {
                    limit - initial
                };
                (count + increments).min(limit)
            });
            check_counts(&counts, &expected, [true; 8], &tests, &arena)?;
            counts.increment();
        }
    }
    Ok(())
}

fn collect_guard_scratch(arena: &Arena, phase: &str) {
    for index in 0..4096 {
        let predicate = Predicate::truthy_path(format!("{phase}{index}"));
        let test = arena.decision(predicate.clone(), predicate.negated(), Coverage::Exact);
        let _ = arena.runtime_path(&[DecisionEdge { test, taken: true }]);
    }
    let _ = arena.budget_test(RuntimeGuard::True);
}

#[test]
fn threshold_memo_does_not_retain_derived_guards() -> eyre::Result<()> {
    let arena = Arena::default();
    let [a, b] = ["a", "b"].map(|path| {
        let condition = Predicate::truthy_path(path);
        let test = arena.decision(condition.clone(), condition.negated(), Coverage::Exact);
        arena.runtime_path(&[DecisionEdge { test, taken: true }])
    });
    let inner = CountExpression::selected(
        b,
        &CountExpression::constant(0),
        &CountExpression::constant(1),
    );
    let outer = CountExpression::selected(a.clone(), &inner, &CountExpression::constant(2));
    let first = precise(CountThreshold::default().below(&outer, 1, &arena))?;
    let RuntimeGuard::Branch(node) = &first else {
        eyre::bail!("compound threshold missing");
    };
    let replaced = Rc::downgrade(node);
    drop(first);
    // The next threshold is just `a`; its graph does not need the old `a and b` result.
    let second = precise(CountThreshold::default().below(&outer, 2, &arena))?;
    sim_assert_eq!(have: second.id(), want: a.id());
    collect_guard_scratch(&arena, "replace");
    assert!(replaced.upgrade().is_none());

    let result = precise(CountThreshold::default().below(&outer, 1, &arena))?;
    let RuntimeGuard::Branch(node) = &result else {
        eyre::bail!("recreated compound threshold missing");
    };
    let cached = Rc::downgrade(node);
    drop(result);
    collect_guard_scratch(&arena, "retain");
    assert!(cached.upgrade().is_none());
    let recomputed = precise(CountThreshold::default().below(&outer, 1, &arena))?;
    sim_assert_eq!(
        have: arena.budget_test(recomputed).when_true.clone().normalize_boolean(),
        want: Predicate::all(vec![Predicate::truthy_path("a"), Predicate::truthy_path("b")]).normalize_boolean()
    );
    let increment = CountExpression::increment(&outer);
    precise(CountThreshold::default().below(&increment, 2, &arena))?;
    assert!(increment.threshold.borrow().is_none());
    drop(increment);
    drop(outer);
    drop(inner);
    collect_guard_scratch(&arena, "drop");
    assert!(cached.upgrade().is_none());
    Ok(())
}

#[test]
fn cancelling_thresholds_remain_exact_and_release_internal_memo_results() -> eyre::Result<()> {
    for branches in [8, 16, 32] {
        let arena = Arena::default();
        let mut condition = RuntimeGuard::False;
        for index in 0..branches {
            let predicate = Predicate::truthy_path(format!("branch{index}"));
            let test = arena.decision(predicate.clone(), predicate.negated(), Coverage::Exact);
            let atom = arena.runtime_path(&[DecisionEdge { test, taken: true }]);
            condition = arena.union_runtime_guards(&condition, &atom);
        }
        let child = CountExpression::selected(
            condition.clone(),
            &CountExpression::constant(1),
            &CountExpression::constant(0),
        );
        let root =
            CountExpression::selected(condition.clone(), &child, &CountExpression::constant(1));
        // The inner threshold is large, but the outer correlated choice cancels it completely.
        sim_assert_eq!(have: precise(CountThreshold::default().below(&root, 1, &arena))?, want: RuntimeGuard::False);
        let retained = child.threshold.borrow();
        let result = retained
            .as_ref()
            .ok_or_eyre("inner threshold memo missing")?;
        let guard = result
            .guard
            .upgrade()
            .ok_or_eyre("inner threshold guard missing")?;
        let RuntimeGuard::Branch(node) = &guard else {
            eyre::bail!("inner threshold graph missing");
        };
        let weak = Rc::downgrade(node);
        drop(guard);
        drop(retained);
        // A cancelled query must release its derived guards while the count DAG stays live.
        collect_guard_scratch(&arena, "cancel");
        assert!(weak.upgrade().is_none());
        let recomputed = precise(CountThreshold::default().below(&child, 1, &arena))?;
        sim_assert_eq!(have: arena.union_runtime_guards(&recomputed, &condition), want: RuntimeGuard::True);
        sim_assert_eq!(have: arena.intersect_runtime_guards(&recomputed, &condition), want: RuntimeGuard::False);
        sim_assert_eq!(have: precise(CountThreshold::default().below(&root, 1, &arena))?, want: RuntimeGuard::False);
    }
    Ok(())
}

#[test]
fn saturated_increments_release_the_count_history() {
    let arena = Arena::default();
    let predicate = Predicate::truthy_path("saturation");
    let condition = arena.runtime_path(&[DecisionEdge {
        test: arena.decision(predicate.clone(), predicate.negated(), Coverage::Exact),
        taken: true,
    }]);
    let source = CountExpression::selected(
        condition,
        &CountExpression::constant(OUTPUT_EVENT_LIMIT),
        &CountExpression::constant(OUTPUT_EVENT_LIMIT + 1),
    );
    let history = Rc::downgrade(&source);
    let incremented = CountExpression::increment(&source);
    drop(source);
    assert!(history.upgrade().is_none());
    sim_assert_eq!(have: incremented.minimum, want: OUTPUT_EVENT_LIMIT + 1);
    sim_assert_eq!(have: incremented.maximum, want: OUTPUT_EVENT_LIMIT + 1);
}

#[test]
fn unreachable_counts_release_history_before_certification() {
    let arena = Arena::default();
    let predicate = Predicate::truthy_path("unreachable");
    let condition = arena.runtime_path(&[DecisionEdge {
        test: arena.decision(predicate.clone(), predicate.negated(), Coverage::Exact),
        taken: true,
    }]);
    let mut expression = CountExpression::constant(0);
    for index in 0..4200 {
        expression = CountExpression::selected(
            condition.clone(),
            &expression,
            &CountExpression::constant(index % 2),
        );
    }
    let history = Rc::downgrade(&expression);
    let counts = BranchCounts::with_state(CountState::Exact(expression), RuntimeGuard::False);
    assert!(counts.is_empty());
    assert!(history.upgrade().is_none());
}

#[test]
fn count_storage_has_a_structural_bound_below_the_event_limit() -> eyre::Result<()> {
    let arena = Arena::default();
    let choices = ["left", "right"].map(|path| {
        let predicate = Predicate::truthy_path(path);
        arena.decision(predicate.clone(), predicate.negated(), Coverage::Exact)
    });
    let mut count = BranchCounts::constant_on(0, RuntimeGuard::True);
    for index in 0..4200 {
        let [left, right] = &choices;
        let decision = if index % 2 == 0 { left } else { right };
        count = BranchCounts::selected(
            decision,
            &count,
            &BranchCounts::constant_on(index % 2, RuntimeGuard::True),
            &arena,
        );
    }
    // Every execution emits at most one event, however the branches are told apart.
    assert!(count.definitely_below(2));
    assert!(count.overflow(&arena).is_impossible());

    // Both parsed bodies enter the helper with the same count.
    let mut state = State::new(Value::nil());
    state
        .output
        .counter
        .as_mut()
        .ok_or_eyre("counter missing")?
        .counts = count;
    let (counted, crossings) = count_crossings(|| {
        run_capture("{{ range 0 }}{{ end }}suffix", &Value::nil(), state.clone())
    });
    sim_assert_eq!(have: counted?.exact_text(), want: Some("suffix".to_owned()));
    sim_assert_eq!(have: crossings, want: 0);

    let (bounded, crossings) = count_crossings(|| run_capture("suffix", &Value::nil(), state));
    let bounded = bounded?;
    assert!(bounded.counter.is_none());
    sim_assert_eq!(have: bounded.exact_text(), want: Some("suffix".to_owned()));
    sim_assert_eq!(have: crossings, want: 0);
    Ok(())
}

#[test]
fn count_query_exhaustion_records_one_text_crossing() -> eyre::Result<()> {
    let state = State::new(Value::nil());
    let arena = &state.heap.arena;
    let mut expression = CountExpression::constant(0);
    // Sharing keeps the stored expression small, but a threshold query visits
    // the same subtree under many different remaining counts.
    let step = (OUTPUT_EVENT_LIMIT / 128).max(1);
    for index in 0..256 {
        let predicate = Predicate::truthy_path(format!("term{index}"));
        let test = arena.decision(predicate.clone(), predicate.negated(), Coverage::Exact);
        let condition = arena.runtime_path(&[DecisionEdge { test, taken: true }]);
        let incremented = CountExpression::add(&expression, step);
        expression = CountExpression::selected(condition, &incremented, &expression);
    }
    let counts = BranchCounts::with_state(CountState::Exact(expression), RuntimeGuard::True);
    let mut after_increment = counts.clone();
    after_increment.increment();
    assert!(!after_increment.definitely_below(OUTPUT_EVENT_LIMIT + 1));
    assert!(!after_increment.definitely_at_least(OUTPUT_EVENT_LIMIT + 1));

    let mut output = TextBuffer::default();
    let counter = output.counter.as_mut().ok_or_eyre("counter missing")?;
    counter.counts = counts;
    counter.arena = Some(Rc::clone(arena));
    let ((), crossings) = count_crossings(|| output.bytes("suffix"));
    assert!(matches!(
        output.parts.single().map(crate::value::OutputNode::content),
        Some(TextPart::Unknown(_))
    ));
    sim_assert_eq!(have: crossings, want: 1);
    Ok(())
}

#[test]
fn unrestricted_reservations_release_obsolete_count_domains() -> eyre::Result<()> {
    let state = State::new(Value::nil());
    let arena = Rc::clone(&state.heap.arena);
    let [left, right] = ["left", "right"].map(|path| {
        let predicate = Predicate::truthy_path(path);
        let test = arena.decision(predicate.clone(), predicate.negated(), Coverage::Exact);
        arena.runtime_path(&[DecisionEdge { test, taken: true }])
    });
    let domain = arena.intersect_runtime_guards(&left, &right);
    let RuntimeGuard::Branch(node) = &domain else {
        eyre::bail!("compound count domain missing");
    };
    let obsolete = Rc::downgrade(node);
    let counts = BranchCounts::constant_on(0, domain);
    let (slots, rejected) = state.reserve_count(&counts, 0);
    assert!(!rejected);
    drop(counts);

    // An unrestricted record needs its ambient path, not an obsolete counter snapshot.
    collect_guard_scratch(&arena, "unrestricted");
    assert!(obsolete.upgrade().is_none());
    let slot = slots
        .first()
        .ok_or_eyre("unrestricted reservation missing")?;
    sim_assert_eq!(have: slot.condition.predicate(), want: Predicate::True);
    assert!(slot.condition.exact());
    Ok(())
}

#[test]
fn reservations_freeze_admission_under_irrelevant_domain_extensions() -> eyre::Result<()> {
    let mut state = State::new(Value::nil());
    let arena = Rc::clone(&state.heap.arena);
    let room = Predicate::truthy_path("room");
    let decision = arena.decision(room.clone(), room.negated(), Coverage::Exact);
    let ambient = Predicate::truthy_path("unrelated");
    state.active.push_branch(DecisionEdge {
        test: arena.decision(ambient.clone(), ambient.negated(), Coverage::Exact),
        taken: true,
    });
    let counts = BranchCounts::selected(
        &decision,
        &BranchCounts::constant_on(OUTPUT_EVENT_LIMIT - 1, RuntimeGuard::True),
        &BranchCounts::constant_on(OUTPUT_EVENT_LIMIT, RuntimeGuard::True),
        &arena,
    );
    let domain = arena.path_guard(&state.active);
    let counts = counts.restrict(&domain, &arena);
    let (slots, rejected) = state.reserve_count(&counts, 3);
    assert!(rejected);
    let slot = slots.first().ok_or_eyre("missing partial reservation")?;
    sim_assert_eq!(have: slot.condition.predicate().normalize_boolean(), want: Predicate::all(vec![ambient.clone(), room]).normalize_boolean());
    let (all, rejected) =
        state.reserve_count(&BranchCounts::default().restrict(&domain, &arena), 4);
    assert!(!rejected);
    let all = all.first().ok_or_eyre("missing ambient reservation")?;
    state.active.clear();
    sim_assert_eq!(have: all.condition.predicate(), want: ambient);
    sim_assert_eq!(have: state.path_predicate(), want: Predicate::True);
    Ok(())
}

#[test]
fn admission_keeps_correlations_between_partial_domain_and_threshold() -> eyre::Result<()> {
    let mut state = State::new(Value::nil());
    let arena = Rc::clone(&state.heap.arena);
    let opaque = arena.decision(Predicate::False, Predicate::False, Coverage::Partial);
    let input = Predicate::truthy_path("input");
    let exact = arena.decision(input.clone(), input.negated(), Coverage::Exact);
    let opaque_guard = arena.runtime_path(&[DecisionEdge {
        test: Rc::clone(&opaque),
        taken: true,
    }]);
    let input_guard = arena.runtime_path(&[DecisionEdge {
        test: Rc::clone(&exact),
        taken: true,
    }]);
    let domain = arena.union_runtime_guards(&opaque_guard, &input_guard);
    state.active.push_branch(DecisionEdge {
        test: arena.budget_test(domain.clone()),
        taken: true,
    });
    let under_opaque = BranchCounts::selected(
        &exact,
        &BranchCounts::constant_on(OUTPUT_EVENT_LIMIT - 1, RuntimeGuard::True),
        &BranchCounts::constant_on(OUTPUT_EVENT_LIMIT, RuntimeGuard::True),
        &arena,
    );
    let counts = BranchCounts::selected(
        &opaque,
        &under_opaque,
        &BranchCounts::constant_on(OUTPUT_EVENT_LIMIT - 1, RuntimeGuard::True),
        &arena,
    )
    .restrict(&domain, &arena);
    let (slots, rejected) = state.reserve_count(&counts, 5);
    assert!(rejected);
    let slot = slots.first().ok_or_eyre("missing correlated reservation")?;
    // (opaque OR input) AND (NOT opaque OR input) is input, even with opaque coverage.
    sim_assert_eq!(have: slot.condition.predicate().normalize_boolean(), want: input);
    assert!(slot.condition.exact());
    Ok(())
}

#[test]
fn reservations_preserve_joined_127_128_129_boundaries() {
    let mut state = State::new(Value::nil());
    let arena = Rc::clone(&state.heap.arena);
    let branch = Predicate::truthy_path("branch");
    let choice = arena.decision(branch.clone(), branch.negated(), Coverage::Exact);
    let ambient = Predicate::truthy_path("ambient");
    state.active.push_branch(DecisionEdge {
        test: arena.decision(ambient.clone(), ambient.negated(), Coverage::Exact),
        taken: true,
    });
    let domain = arena.path_guard(&state.active);
    for yes in [
        OUTPUT_EVENT_LIMIT - 1,
        OUTPUT_EVENT_LIMIT,
        OUTPUT_EVENT_LIMIT + 1,
    ] {
        for no in [
            OUTPUT_EVENT_LIMIT - 1,
            OUTPUT_EVENT_LIMIT,
            OUTPUT_EVENT_LIMIT + 1,
        ] {
            let counts = BranchCounts::selected(
                &choice,
                &BranchCounts::constant_on(yes, RuntimeGuard::True),
                &BranchCounts::constant_on(no, RuntimeGuard::True),
                &arena,
            )
            .restrict(&domain, &arena);
            let (slots, rejected) = state.reserve_count(&counts, 19);
            sim_assert_eq!(have: rejected, want: yes >= OUTPUT_EVENT_LIMIT || no >= OUTPUT_EVENT_LIMIT);
            let actual = Predicate::Or(
                slots
                    .iter()
                    .map(|slot| slot.condition.predicate())
                    .collect(),
            )
            .normalize_boolean();
            let expected = Predicate::all(vec![
                ambient.clone(),
                Predicate::Or(vec![
                    if yes < OUTPUT_EVENT_LIMIT {
                        branch.clone()
                    } else {
                        Predicate::False
                    },
                    if no < OUTPUT_EVENT_LIMIT {
                        branch.negated()
                    } else {
                        Predicate::False
                    },
                ]),
            ])
            .normalize_boolean();
            sim_assert_eq!(have: actual, want: expected, "yes={yes}, no={no}");
        }
    }
}

#[test]
fn bounded_partial_projection_keeps_the_ambient_restriction() -> eyre::Result<()> {
    let mut state = State::new(Value::nil());
    let arena = Rc::clone(&state.heap.arena);
    let large = Predicate::all(
        (0..5000)
            .map(|index| Predicate::truthy_path(format!("part{index}")))
            .collect::<Vec<_>>(),
    );
    let choice = arena.decision(large.clone(), large.negated(), Coverage::Exact);
    let ambient = Predicate::truthy_path("ambient");
    state.active.push_branch(DecisionEdge {
        test: arena.decision(ambient.clone(), ambient.negated(), Coverage::Exact),
        taken: true,
    });
    let counts = BranchCounts::selected(
        &choice,
        &BranchCounts::constant_on(OUTPUT_EVENT_LIMIT - 1, RuntimeGuard::True),
        &BranchCounts::constant_on(OUTPUT_EVENT_LIMIT, RuntimeGuard::True),
        &arena,
    )
    .restrict(&arena.path_guard(&state.active), &arena);
    let (slots, _) = state.reserve_count(&counts, 20);
    let slot = slots.first().ok_or_eyre("bounded reservation missing")?;
    assert!(!slot.condition.exact());
    sim_assert_eq!(have: slot.condition.predicate().normalize_boolean(), want: ambient);
    Ok(())
}

impl BranchCounts {
    fn below_with(
        &self,
        threshold: usize,
        arena: &Arena,
        query: &mut CountThreshold,
    ) -> Result<RuntimeGuard, crate::value::BoundReason> {
        let expression = match &*self.state.borrow() {
            CountState::Empty => return Ok(RuntimeGuard::False),
            CountState::Exact(expression) => std::rc::Rc::clone(expression),
        };
        let result = query
            .below(&expression, threshold, arena)
            .and_then(|selected| {
                query.select(&selected, &self.domain, &RuntimeGuard::False, arena)
            });
        if result.is_err() {
            self.forget_branches();
        }
        result
    }

    fn below(
        &self,
        threshold: usize,
        arena: &Arena,
    ) -> Result<RuntimeGuard, crate::value::BoundReason> {
        self.below_with(threshold, arena, &mut CountThreshold::default())
    }
}

#[test]
fn full_counts_do_not_force_the_active_runtime_guard() {
    let mut state = State::new(Value::nil());
    state.active = crate::value::path::Path::from(
        (0..64)
            .map(|index| {
                let predicate = Predicate::truthy_path(format!("active{index}"));
                DecisionEdge {
                    test: state.heap.arena.decision(
                        predicate.clone(),
                        predicate.negated(),
                        Coverage::Exact,
                    ),
                    taken: true,
                }
            })
            .collect::<Vec<_>>(),
    );
    let full = BranchCounts::constant_on(OUTPUT_EVENT_LIMIT + 1, RuntimeGuard::True);
    state.observation_count = full.clone();
    state.invocation_count = full;
    let before = state.heap.arena.created_runtime_nodes();
    assert!(state.reserve_observation().is_empty());
    assert!(state.reserve_invocation().is_empty());
    assert!(state.output_widened);
    assert!(!state.invocation_records_complete);
    sim_assert_eq!(have: state.heap.arena.created_runtime_nodes(), want: before);
}

#[test]
fn retained_work_certificates_charge_cached_graphs_and_increment_history() -> eyre::Result<()> {
    let state = State::new(Value::nil());
    let predicate = Predicate::truthy_path("choice");
    let test = state
        .heap
        .arena
        .decision(predicate.clone(), predicate.negated(), Coverage::Exact);
    let condition = state
        .heap
        .arena
        .runtime_path(&[DecisionEdge { test, taken: true }]);
    let expression = CountExpression::selected(
        condition,
        &CountExpression::constant(0),
        &CountExpression::constant(1),
    );
    precise(CountThreshold::default().retain(&expression))?;
    let work = expression
        .retained_work
        .get()
        .ok_or_eyre("certificate missing")?;
    sim_assert_eq!(have: work.count_nodes, want: 3);
    sim_assert_eq!(have: work.guard_nodes, want: 1);
    let incremented = CountExpression::increment(&expression);
    let inherited = incremented
        .retained_work
        .get()
        .ok_or_eyre("increment certificate missing")?;
    sim_assert_eq!(have: inherited.count_nodes, want: 4);
    sim_assert_eq!(have: inherited.guard_nodes, want: 1);
    let coalesced = CountExpression::increment(&incremented);
    let coalesced_work = coalesced
        .retained_work
        .get()
        .ok_or_eyre("coalesced increment certificate missing")?;
    sim_assert_eq!(have: coalesced_work.count_nodes, want: 4);
    sim_assert_eq!(have: coalesced_work.guard_nodes, want: 1);
    assert!(CountThreshold::new(3, 1).retain(&incremented).is_err());
    assert!(CountThreshold::new(4, 0).retain(&incremented).is_err());
    precise(CountThreshold::new(4, 1).retain(&incremented))?;
    precise(CountThreshold::new(4, 1).retain(&coalesced))?;
    Ok(())
}

#[test]
fn sealed_files_release_counters_and_preserve_invocation_completeness() {
    use crate::analysis_db::IrAnalysisDb;
    use helm_schema_ast::DefineIndex;

    let cases = [
        (
            r#"{{ define "x" }}x{{ end }}{{ include "x" . }}{{ include "x" . }}"#,
            true,
        ),
        (
            r#"{{ define "x" }}x{{ end }}{{ range 32 }}{{ range 32 }}{{ include "x" . }}{{ include "x" . }}{{ include "x" . }}{{ include "x" . }}{{ include "x" . }}{{ end }}{{ end }}"#,
            false,
        ),
    ];
    for (source, complete) in cases {
        let db = IrAnalysisDb::new(&DefineIndex::new());
        crate::value::session::execute_files(
            vec![db.parsed_source(source, None, "gotpl")],
            &db,
            |_, execution| {
                assert!(!execution.exits.is_empty());
                for exit in execution.exits {
                    let state = exit.state;
                    sim_assert_eq!(have: state.invocations_complete(), want: complete);
                    assert!(state.output.counter.is_none());
                    for counts in [state.observation_count, state.invocation_count] {
                        assert!(counts.definitely_below(1));
                    }
                }
            },
        );
    }
}
