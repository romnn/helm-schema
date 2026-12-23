use std::collections::BTreeSet;

use color_eyre::eyre::{self, OptionExt as _};
use helm_schema_core::{Guard, Predicate, PredicateKind, PredicateMemo, Validity, ValuesPath};
use test_util::prelude::sim_assert_eq;

use super::{chained, chained_about, extend, implies};
use crate::value::Arena;

fn truthy(path: &str) -> Predicate {
    Predicate::from(Guard::Truthy {
        path: ValuesPath::parse(path),
    })
}

/// The prefix after each of `conditions`.
fn prefixes(conditions: &[Predicate], arena: &Arena, memo: &PredicateMemo) -> Vec<Predicate> {
    let mut prefix = Predicate::True;
    conditions
        .iter()
        .map(|condition| {
            prefix = extend(&prefix, condition.clone(), Some(arena), memo);
            prefix.clone()
        })
        .collect()
}

fn head(prefix: &Predicate) -> Option<&Validity> {
    match prefix.kind() {
        PredicateKind::Guard(Guard::Validity(head)) => Some(head),
        _ => None,
    }
}

#[test]
fn a_longer_prefix_refers_to_the_shorter_one() -> eyre::Result<()> {
    let arena = Arena::default();
    let conditions = [truthy("a"), truthy("b"), truthy("c")];
    let prefixes = prefixes(&conditions, &arena, &PredicateMemo::new());
    let heads = prefixes
        .iter()
        .map(head)
        .collect::<Option<Vec<_>>>()
        .ok_or_eyre("a chained prefix is one reference")?;
    sim_assert_eq!(have: heads.len(), want: 3);
    for (shorter, longer) in heads.iter().zip(heads.iter().skip(1)) {
        sim_assert_eq!(have: longer.anchor(), want: Some(*shorter));
        sim_assert_eq!(have: longer.atoms().len(), want: 1);
    }
    Ok(())
}

/// The contract document writes every guard as an object, so a prefix shows the key of its head.
#[test]
fn a_chained_prefix_is_written_as_an_object() -> eyre::Result<()> {
    let arena = Arena::default();
    let prefixes = prefixes(&[truthy("a")], &arena, &PredicateMemo::new());
    let head = prefixes.last().and_then(head).ok_or_eyre("one reference")?;
    sim_assert_eq!(
        have: serde_json::to_value(Guard::Validity(head.clone()))?,
        want: serde_json::json!({"type": "validity", "validity": head})
    );
    Ok(())
}

#[test]
fn a_chained_prefix_still_answers_about_its_conditions() -> eyre::Result<()> {
    let arena = Arena::default();
    let memo = PredicateMemo::new();
    let own = Predicate::Or(vec![truthy("a").negated(), truthy("b")]);
    let prefixes = prefixes(&[own.clone(), truthy("c")], &arena, &memo);
    let prefix = prefixes.last().ok_or_eyre("two conditions")?;
    sim_assert_eq!(have: chained(prefix).count(), want: 2);
    let inputs = BTreeSet::from([ValuesPath::parse("b")]);
    sim_assert_eq!(have: chained_about(prefix, &inputs), want: vec![own.clone()]);
    assert!(implies(prefix, &own, &memo));
    assert!(implies(prefix, &truthy("c"), &memo));
    assert!(!implies(prefix, &truthy("b"), &memo));
    Ok(())
}

#[test]
fn a_condition_over_a_range_member_stays_spelled_out() -> eyre::Result<()> {
    let arena = Arena::default();
    let member = truthy("items.*.on");
    let prefixes = prefixes(
        &[truthy("a"), member.clone()],
        &arena,
        &PredicateMemo::new(),
    );
    let prefix = prefixes.last().ok_or_eyre("two conditions")?;
    let PredicateKind::And(parts) = prefix.kind() else {
        eyre::bail!("a member condition stands beside the chain, got {prefix:?}");
    };
    assert!(parts.contains(&member));
    sim_assert_eq!(have: parts.iter().filter_map(head).count(), want: 1);
    Ok(())
}
