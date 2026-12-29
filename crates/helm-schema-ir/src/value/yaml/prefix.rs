//! The running prefix of a placed document: where every earlier token kept its slot.
//!
//! The prefix grows by one condition per token, and every later placement and failure is claimed
//! under it. Its conditions are assumptions of the analysis and not template branches (ADR 0072
//! §2), so a manifest states each of them once in the validity chain and its claims refer to the
//! chain's head. Conditions over a bound range member stay spelled out: they share their binder
//! with the claims inside that range, which no document-level definition can express.

use std::collections::BTreeSet;

use helm_schema_core::{Guard, Predicate, PredicateKind, PredicateMemo, Validity, ValuesPath};

use super::super::Arena;
use super::super::validity::predicate_about_one_round;

/// `prefix ∧ survival`, stated in `chain` where one is given.
pub(super) fn extend(
    prefix: &Predicate,
    survival: Predicate,
    chain: Option<&Arena>,
    memo: &PredicateMemo,
) -> Predicate {
    let Some(arena) = chain.filter(|_| {
        *prefix != Predicate::False
            && survival != Predicate::False
            && !predicate_about_one_round(&survival)
    }) else {
        return memo.normalize(Predicate::all(vec![prefix.clone(), survival]));
    };
    let mut head = None;
    let mut spelled = Vec::new();
    for part in conjuncts(prefix) {
        match part.kind() {
            PredicateKind::Guard(Guard::Validity(node)) if head.is_none() => head = Some(node),
            PredicateKind::True => {}
            _ => spelled.push(part.clone()),
        }
    }
    let head = arena.state_conditions(head, conjuncts(&survival));
    spelled.insert(0, Predicate::from(Guard::Validity(head)));
    Predicate::all(spelled)
}

/// The conditions of two prefixes of one document side by side.
pub(super) fn both(left: &Predicate, right: &Predicate) -> Predicate {
    Predicate::all([conjuncts(left), conjuncts(right)].concat())
}

/// Whether `prefix` entails `consequent`, asking only the conditions that read its inputs.
pub(super) fn implies(prefix: &Predicate, consequent: &Predicate, memo: &PredicateMemo) -> bool {
    if *consequent == Predicate::True || prefix == consequent {
        return true;
    }
    if *consequent == Predicate::False {
        return *prefix == Predicate::False;
    }
    if conjuncts(prefix).iter().any(|part| part == consequent)
        || chained(prefix).any(|(condition, _)| condition == consequent)
    {
        return true;
    }
    let inputs = consequent.value_paths();
    let mut relevant = chained_about(prefix, &inputs);
    relevant.extend(
        conjuncts(prefix)
            .iter()
            .filter(|part| !part.value_paths().is_disjoint(&inputs))
            .cloned(),
    );
    !relevant.is_empty() && memo.exactly_implies(&Predicate::all(relevant), consequent)
}

/// The chained conditions of `prefix` that read one of `inputs`. A claim about those inputs
/// restates them, because it cannot simplify against what the chain's head hides.
pub(super) fn chained_about(prefix: &Predicate, inputs: &BTreeSet<ValuesPath>) -> Vec<Predicate> {
    chained(prefix)
        .filter(|(_, paths)| !paths.is_disjoint(inputs))
        .map(|(condition, _)| condition.clone())
        .collect()
}

/// Every chained condition of `prefix`, with the inputs it reads.
pub(super) fn chained(
    prefix: &Predicate,
) -> impl Iterator<Item = (&Predicate, &BTreeSet<ValuesPath>)> {
    conjuncts(prefix)
        .iter()
        .filter_map(|part| match part.kind() {
            PredicateKind::Guard(Guard::Validity(head)) => Some(head),
            _ => None,
        })
        .flat_map(Validity::ancestry)
        .flat_map(Validity::atoms)
        .filter_map(|atom| Some((atom.ok()?, atom.value_paths_ref())))
}

fn conjuncts(predicate: &Predicate) -> &[Predicate] {
    match predicate.kind() {
        PredicateKind::And(parts) => parts,
        _ => std::slice::from_ref(predicate),
    }
}

#[cfg(test)]
#[path = "../../tests/runtime_running_prefix.rs"]
mod tests;
