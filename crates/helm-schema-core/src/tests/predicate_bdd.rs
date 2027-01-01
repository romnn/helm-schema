use std::collections::{BTreeMap, BTreeSet};

use color_eyre::eyre::{self, OptionExt as _};
use test_util::prelude::sim_assert_eq;

use super::{
    FALSE, MAX_BDD_NODES, PredicateBdd, PredicateMemo, PredicateResidualNode, PredicateResiduals,
    TRUE, exact_implies_uncached, memo_sizes, normalize_literal_conjunction, normalize_uncached,
    simplify_structure,
};
use crate::{
    ApproximationRole, CollectionDomain, CollectionQuantifier, Guard, GuardValue, Predicate,
    PredicateKind, ValuePattern, ValuesPath,
};

fn guard(index: usize) -> Predicate {
    Predicate::from(Guard::Truthy {
        path: ValuesPath::from_segments([format!("value-{index}")]),
    })
}

#[test]
fn predicate_residuals_preserve_live_counterexamples() -> eyre::Result<()> {
    let left = guard(0);
    let right = guard(1);
    let activation = Predicate::And(vec![left.clone(), right.clone()]);
    let mut session = PredicateResiduals::new([&right, &activation, &left]);
    let live = session.atoms(&right).ok_or_eyre("missing live atom")?;
    let left_node = session.import(&left).ok_or_eyre("missing left literal")?;
    let right_node = session.import(&right).ok_or_eyre("missing right literal")?;
    let activation_node = session
        .import(&activation)
        .ok_or_eyre("missing activation")?;
    let counterexample = session
        .not(activation_node)
        .ok_or_eyre("cannot negate activation")?;
    let selected = session
        .and(counterexample, left_node)
        .ok_or_eyre("cannot constrain activation")?;
    let projected = session
        .forget_except(selected, &live)
        .ok_or_eyre("cannot forget left atom")?;
    let negative_right = session
        .not(right_node)
        .ok_or_eyre("cannot negate right atom")?;
    sim_assert_eq!(have: projected, want: negative_right);
    sim_assert_eq!(have: session.atom_count(), want: 2);
    let ordinals = live
        .iter()
        .copied()
        .map(super::PredicateResidualAtom::ordinal)
        .collect::<BTreeSet<_>>();
    sim_assert_eq!(
        have: session.forget_where(selected, |atom| ordinals.contains(&atom.ordinal())),
        want: Some(negative_right),
    );
    sim_assert_eq!(have: session.and(projected, right_node), want: Some(PredicateResidualNode::FALSE));
    assert!(activation.exactly_implies(&right));
    Ok(())
}

#[test]
fn residual_inventory_supports_large_literal_equality() -> eyre::Result<()> {
    let literal = Guard::Eq {
        path: ValuesPath::parse("flag"),
        value: GuardValue::String("x".repeat(8193)),
    };
    let premise = Predicate::from(literal.clone());
    let activation = Predicate::from(literal);
    assert!(premise.exactly_implies(&activation));

    let mut session = PredicateResiduals::new([&premise, &activation]);
    let premise = session.import(&premise).ok_or_eyre("missing premise")?;
    let activation = session
        .import(&activation)
        .ok_or_eyre("missing activation")?;
    let inactive = session
        .not(activation)
        .ok_or_eyre("cannot negate activation")?;
    sim_assert_eq!(
        have: session.and(premise, inactive),
        want: Some(PredicateResidualNode::FALSE),
    );
    Ok(())
}

#[test]
fn residuals_support_deep_decisions_for_flat_predicates() -> eyre::Result<()> {
    let guards = (0..513)
        .rev()
        .map(|index| Predicate::truthy_path(format!("value-{index:03}")))
        .collect::<Vec<_>>();
    let newest = guards.first().ok_or_eyre("missing first literal")?;
    let premise = Predicate::And(guards.clone());
    assert!(premise.exactly_implies(newest));

    let mut session = PredicateResiduals::new([&premise, newest]);
    let premise = session
        .import(&premise)
        .ok_or_eyre("missing descending conjunction")?;
    let activation = session.import(newest).ok_or_eyre("missing activation")?;
    let inactive = session
        .not(activation)
        .ok_or_eyre("cannot negate activation")?;
    sim_assert_eq!(
        have: session.and(premise, inactive),
        want: Some(PredicateResidualNode::FALSE),
    );
    Ok(())
}

#[test]
fn conjunction_activation_retains_at_most_two_residuals_per_frontier() -> eyre::Result<()> {
    let guards = (0..64).map(guard).collect::<Vec<_>>();
    let activation = Predicate::And(guards.clone());
    let mut session = PredicateResiduals::new(guards.iter().chain([&activation]));
    let mut live = session
        .atoms(&activation)
        .ok_or_eyre("missing activation atoms")?;
    let activation = session
        .import(&activation)
        .ok_or_eyre("missing activation")?;
    let initial = session
        .not(activation)
        .ok_or_eyre("cannot negate activation")?;
    let mut residuals = BTreeSet::from([initial]);
    for guard in &guards {
        let atoms = session.atoms(guard).ok_or_eyre("missing split atom")?;
        live.retain(|atom| !atoms.contains(atom));
        let literal = session.import(guard).ok_or_eyre("missing split literal")?;
        let negative = session
            .not(literal)
            .ok_or_eyre("cannot negate split literal")?;
        let mut next = BTreeSet::new();
        for residual in residuals {
            for branch in [literal, negative] {
                let scoped = session
                    .and(residual, branch)
                    .ok_or_eyre("cannot scope residual")?;
                next.insert(
                    session
                        .forget_except(scoped, &live)
                        .ok_or_eyre("cannot project residual")?,
                );
            }
        }
        assert!(next.len() <= 2);
        residuals = next;
    }
    sim_assert_eq!(
        have: residuals,
        want: BTreeSet::from([PredicateResidualNode::FALSE, PredicateResidualNode::TRUE]),
    );
    Ok(())
}

#[test]
fn residual_limits_are_local_and_warm_operations_pay_the_same_work() -> eyre::Result<()> {
    let guards = (0..=MAX_BDD_NODES).map(guard).collect::<Vec<_>>();
    let unknown = Predicate::approximate("unresolved", BTreeSet::new());
    let conjunction = Predicate::And(guards.iter().take(32).cloned().collect());
    let mut session = PredicateResiduals::new(guards.iter().chain([&unknown, &conjunction]));
    assert!(session.atoms(&unknown).is_none());
    assert!(session.import(&unknown).is_none());

    let cold = session
        .import(&conjunction)
        .ok_or_eyre("missing cold conjunction")?;
    let cold_allowance = session.bdd.remaining_work;
    for predicate in &guards {
        assert!(session.import(predicate).is_some());
    }
    let warm = session
        .import(&conjunction)
        .ok_or_eyre("missing warm conjunction")?;
    sim_assert_eq!(have: cold, want: warm);
    sim_assert_eq!(have: session.bdd.remaining_work, want: cold_allowance);
    let independent = PredicateResiduals::new(guards.iter().rev().chain([&conjunction]));
    sim_assert_eq!(have: independent.atoms(&conjunction), want: session.atoms(&conjunction));
    Ok(())
}

#[test]
fn failed_residual_operations_discard_all_new_nodes() -> eyre::Result<()> {
    let outside = Predicate::truthy_path("outside");
    let too_large = Predicate::And(
        (0..100)
            .map(|index| Predicate::truthy_path(format!("value-{index:03}")))
            .collect(),
    );
    let mut session = PredicateResiduals::new([&outside, &too_large]);
    let precedent = session
        .import(&outside)
        .ok_or_eyre("missing preceding result")?;
    assert!(session.atoms(&too_large).is_some());
    for _ in 0..6 {
        assert!(session.import(&too_large).is_none());
        sim_assert_eq!(have: session.bdd.tables.scratch.nodes.len(), want: 1);
        sim_assert_eq!(have: session.bdd.tables.scratch.unique_nodes.len(), want: 1);
    }
    sim_assert_eq!(have: session.import(&outside), want: Some(precedent));
    Ok(())
}

#[test]
fn successful_residual_operations_commit_only_reachable_new_nodes() -> eyre::Result<()> {
    let outside = Predicate::truthy_path("outside");
    let conjunction = Predicate::And(
        (0..40)
            .map(|index| Predicate::truthy_path(format!("value-{index:03}")))
            .collect(),
    );
    let mut session = PredicateResiduals::new([&outside, &conjunction]);
    let precedent = session
        .import(&outside)
        .ok_or_eyre("missing preceding result")?;
    let first = session
        .import(&conjunction)
        .ok_or_eyre("missing reduced conjunction")?;
    sim_assert_eq!(have: session.bdd.tables.scratch.nodes.len(), want: 41);
    sim_assert_eq!(have: session.bdd.tables.scratch.unique_nodes.len(), want: 41);
    sim_assert_eq!(have: session.import(&outside), want: Some(precedent));
    sim_assert_eq!(have: session.import(&conjunction), want: Some(first));
    sim_assert_eq!(have: session.bdd.tables.scratch.nodes.len(), want: 41);
    Ok(())
}

#[test]
fn shared_predicate_dag_normalizes_without_unfolding_occurrences() -> eyre::Result<()> {
    let leaf = guard(0);
    let mut predicate = leaf.clone();
    // Forty shared levels represent over a trillion unfolded occurrences.
    for level in 0..40 {
        predicate = if level % 2 == 0 {
            Predicate::And(vec![predicate.clone(), predicate])
        } else {
            Predicate::Or(vec![predicate.clone(), predicate])
        };
    }
    assert!(predicate.syntax_size() > 1_000_000_000_000);
    sim_assert_eq!(have: predicate.dag_size(40), want: None);
    sim_assert_eq!(have: predicate.dag_size(41), want: Some(41));
    let mut bdd = PredicateBdd::for_predicate(&predicate).ok_or_eyre("exact DAG has one atom")?;
    sim_assert_eq!(have: bdd.build(&predicate), want: Some(2));
    assert!(
        matches!(bdd.built, super::PredicateBuilds::Identity),
        "normalization must memoize this shared predicate by identity"
    );
    sim_assert_eq!(have: bdd.tables.scratch.built_identity.len(), want: 41);
    let mut remaining = 256;
    sim_assert_eq!(have: PredicateMemo::new().normalize_bounded(predicate.clone(), &mut remaining), want: Some(leaf.clone()));
    sim_assert_eq!(have: predicate.normalize_boolean(), want: leaf);
    Ok(())
}

/// The unfolded formula fits the allowance too, and it would leave nothing of it.
#[test]
fn shared_predicate_nodes_consume_the_allowance_once() {
    let leaf = guard(0);
    let mut predicate = leaf.clone();
    for level in 0..8 {
        predicate = if level % 2 == 0 {
            Predicate::And(vec![predicate.clone(), predicate])
        } else {
            Predicate::Or(vec![predicate.clone(), predicate])
        };
    }
    let allowance = predicate.syntax_size();
    assert!(allowance > 500);
    let mut remaining = allowance;
    sim_assert_eq!(have: PredicateMemo::new().normalize_bounded(predicate, &mut remaining), want: Some(leaf));
    assert!(allowance - remaining < 100);
}

#[test]
fn owned_compound_guard_payloads_consume_the_input_allowance() {
    let predicate = Predicate::Guard(Guard::AnyOf {
        alternatives: vec![
            (0..5000)
                .map(|index| Guard::Truthy {
                    path: ValuesPath::from_segments([format!("key{index}")]),
                })
                .collect(),
        ],
    });
    sim_assert_eq!(have: predicate.dag_size(32), want: None);
    let mut remaining = 32;
    sim_assert_eq!(have: PredicateMemo::new().normalize_bounded(predicate, &mut remaining), want: None);
    sim_assert_eq!(have: remaining, want: 0);
}

#[test]
fn path_extraction_charges_before_copying_a_completed_path() -> eyre::Result<()> {
    let predicate = Predicate::And(vec![guard(0), guard(1)]);
    let mut bdd =
        PredicateBdd::for_predicate(&predicate).ok_or_eyre("exact conjunction has a BDD")?;
    let root = bdd.build(&predicate).ok_or_eyre("small conjunction fits")?;
    let mut remaining = 2;
    sim_assert_eq!(have: bdd.paths_to_with_work(root, TRUE, &mut remaining), want: None);
    sim_assert_eq!(have: remaining, want: 0);
    Ok(())
}

#[test]
fn exhausted_normalization_abstains_without_poisoning_a_later_proof() {
    let memo = PredicateMemo::new();
    let first = guard(0);
    let second = guard(1);
    let predicate = Predicate::Or(vec![
        Predicate::And(vec![first.clone(), second.clone()]),
        Predicate::And(vec![first.clone(), second.negated()]),
    ]);
    for allowance in [0, 6] {
        let mut remaining = allowance;
        sim_assert_eq!(have: memo.normalize_bounded(predicate.clone(), &mut remaining), want: None);
    }
    let mut remaining = 256;
    sim_assert_eq!(have: memo.normalize_bounded(predicate, &mut remaining), want: Some(first));
    assert!(remaining < 256);
}

fn generated_predicates() -> Vec<Predicate> {
    let first = guard(0);
    let second = guard(1);
    let approximation = Predicate::Approximate(
        "opaque".to_string(),
        BTreeSet::from([ValuesPath::from_segments(["opaque"])]),
        ApproximationRole::Control,
        Some(Box::new(first.clone())),
    );
    let normal_form_cap = Predicate::And(
        (0..9)
            .map(|index| Predicate::Or(vec![guard(index * 2), guard(index * 2 + 1)]))
            .collect(),
    );
    let bdd_node_cap = Predicate::And((0..=super::MAX_BDD_NODES).map(guard).collect());

    vec![
        Predicate::True,
        Predicate::False,
        first.clone(),
        first.negated(),
        Predicate::And(vec![first.clone(), second.clone(), approximation.clone()]),
        Predicate::Or(vec![first, second, approximation.clone()]),
        approximation,
        normal_form_cap,
        bdd_node_cap,
    ]
}

fn comparison_guards() -> Vec<Guard> {
    let path = ValuesPath::parse("subject");
    vec![
        Guard::Truthy { path: path.clone() },
        Guard::Not { path: path.clone() },
        Guard::Eq {
            path: path.clone(),
            value: GuardValue::Bool(true),
        },
        Guard::NotEq {
            path: path.clone(),
            value: GuardValue::Bool(true),
        },
        Guard::Absent { path: path.clone() },
        Guard::MatchesPattern {
            path: path.clone(),
            pattern: "^a$".into(),
            templated: false,
        },
        Guard::NotMatchesPattern {
            path: path.clone(),
            pattern: "^a$".into(),
        },
        Guard::MatchesValue {
            path: path.clone(),
            pattern: std::sync::Arc::new(ValuePattern::Any),
        },
        Guard::TypeIs {
            path: path.clone(),
            schema_type: "string".into(),
        },
        Guard::NotTypeIs {
            path: path.clone(),
            schema_type: "string".into(),
        },
        Guard::IntGt {
            path: path.clone(),
            bound: 0,
        },
        Guard::IntLt {
            path: path.clone(),
            bound: 3,
        },
        Guard::HasKey {
            path: path.clone(),
            key: "key".into(),
        },
        Guard::NotHasKey {
            path,
            key: "key".into(),
        },
    ]
}

fn collection_guards() -> Vec<Guard> {
    let path = ValuesPath::parse("subject");
    vec![
        Guard::CollectionPattern {
            path: path.clone(),
            domain: CollectionDomain::ObjectValues,
            quantifier: CollectionQuantifier::All,
            pattern: "^a$".into(),
        },
        Guard::RangeKeyPrefix {
            path: path.clone(),
            prefix: "a".into(),
        },
        Guard::RangeKeyEquals {
            path: path.clone(),
            key: "key".into(),
        },
        Guard::RangeKeyMatches {
            path: path.clone(),
            pattern: "^a$".into(),
        },
        Guard::Range { path: path.clone() },
        Guard::With { path: path.clone() },
        Guard::Default { path: path.clone() },
        Guard::AtMostOneMember { path: path.clone() },
        Guard::MinMembers {
            path: path.clone(),
            bound: 1,
        },
        Guard::ContainsEquals {
            path: path.clone(),
            value: GuardValue::Null,
        },
        Guard::ContainsMemberEquals {
            path: path.clone(),
            member: "key".into(),
            value: GuardValue::Bool(true),
        },
        Guard::ContainsTruthyMember {
            path,
            member: "key".into(),
        },
    ]
}

fn coupled_guard_predicates() -> Vec<Predicate> {
    let path = ValuesPath::parse("subject");
    let first = Guard::Eq {
        path: path.clone(),
        value: GuardValue::Int(1),
    };
    let second = Guard::Eq {
        path: path.clone(),
        value: GuardValue::Int(2),
    };
    let third = Guard::Eq {
        path: path.clone(),
        value: GuardValue::Int(3),
    };
    let fourth = Guard::Eq {
        path: path.clone(),
        value: GuardValue::Int(4),
    };
    let string = Guard::TypeIs {
        path: path.clone(),
        schema_type: "string".into(),
    };
    let pattern = Guard::MatchesPattern {
        path: path.clone(),
        pattern: "^a$".into(),
        templated: false,
    };
    let compound = Guard::AnyOf {
        alternatives: vec![vec![first.clone(), second.clone()]],
    };
    vec![
        Predicate::And(vec![first.clone().into(), second.clone().into()]),
        Predicate::And(vec![first.clone().into(), string.into()]),
        Predicate::And(vec![first.clone().into(), pattern.into()]),
        Predicate::Guard(compound.clone()),
        compound.into(),
        Predicate::Guard(Guard::AnyOf {
            alternatives: Vec::new(),
        }),
        Predicate::from(Guard::AnyOf {
            alternatives: Vec::new(),
        }),
        Predicate::Guard(Guard::AnyOf {
            alternatives: vec![
                vec![Guard::Truthy { path: path.clone() }],
                vec![Guard::Not { path: path.clone() }],
            ],
        }),
        Predicate::Guard(Guard::Or { paths: vec![path] }),
        // The first Boolean path conflicts on subject; the later path admits subject=1.
        Predicate::Or(vec![
            first.clone().into(),
            Predicate::And(vec![second.clone().into(), third.clone().into()]),
        ]),
        Predicate::Or(vec![
            Predicate::Guard(first.clone()).negated(),
            Predicate::And(vec![second.clone().into(), third.clone().into()]),
        ]),
        Predicate::Or(vec![
            Predicate::And(vec![first.into(), second.clone().into()]),
            Predicate::And(vec![third.into(), fourth.into()]),
        ]),
        // Every typed path conflicts, but the old path bound must still abstain.
        Predicate::And(vec![
            Predicate::And(vec![
                second.into(),
                Guard::Eq {
                    path: ValuesPath::parse("subject"),
                    value: GuardValue::Int(3),
                }
                .into(),
            ]),
            Predicate::And(
                (0..9)
                    .map(|index| Predicate::Or(vec![guard(index * 2), guard(index * 2 + 1)]))
                    .collect(),
            ),
        ]),
    ]
}

fn check_memoized_conjunction(predicate: Predicate) {
    let expected = normalize_uncached(predicate.clone());
    let memo = PredicateMemo::new();
    sim_assert_eq!(have: memo.may_be_true(predicate.clone()), want: expected != Predicate::False);
    sim_assert_eq!(have: memo.normalize(predicate), want: expected);
}

fn check_literal_conjunctions() {
    let path = ValuesPath::parse("subject");
    let guards = [
        Guard::Truthy { path: path.clone() },
        Guard::Not { path: path.clone() },
        Guard::Eq {
            path: path.clone(),
            value: GuardValue::Int(1),
        },
        Guard::NotEq {
            path: path.clone(),
            value: GuardValue::Int(1),
        },
        Guard::Eq {
            path: path.clone(),
            value: GuardValue::Int(2),
        },
        Guard::TypeIs {
            path: path.clone(),
            schema_type: "string".into(),
        },
        Guard::NotTypeIs {
            path: path.clone(),
            schema_type: "string".into(),
        },
        Guard::MatchesPattern {
            path: path.clone(),
            pattern: "^a$".into(),
            templated: false,
        },
        Guard::HasKey {
            path: path.clone(),
            key: "key".into(),
        },
        Guard::NotHasKey {
            path,
            key: "key".into(),
        },
    ];
    let literals = guards
        .into_iter()
        .flat_map(|guard| {
            let predicate = Predicate::Guard(guard);
            [predicate.clone(), predicate.negated()]
        })
        .collect::<Vec<_>>();
    for first in &literals {
        sim_assert_eq!(have: normalize_literal_conjunction(first).is_some(), want: true);
        check_memoized_conjunction(first.clone());
        for second in &literals {
            check_memoized_conjunction(Predicate::And(vec![first.clone(), second.clone()]));
            for third in &literals {
                check_memoized_conjunction(Predicate::And(vec![
                    first.clone(),
                    second.clone(),
                    third.clone(),
                ]));
            }
        }
    }
    for count in [43, 44, 45, 256, 257] {
        let predicate = Predicate::And((0..count).map(guard).collect());
        sim_assert_eq!(have: normalize_literal_conjunction(&predicate).is_some(), want: count <= 44);
        check_memoized_conjunction(predicate.clone());
        check_memoized_conjunction(Predicate::And(vec![predicate, guard(0).negated()]));
    }
    let aliases = Predicate::And(literals.into_iter().cycle().take(257).collect());
    sim_assert_eq!(have: normalize_literal_conjunction(&aliases), want: None);
    check_memoized_conjunction(aliases);

    // An early contradiction must not bypass rejection of an unsupported later factor.
    let unsupported = Predicate::And(vec![
        guard(0),
        guard(0).negated(),
        Predicate::Or(vec![guard(1), guard(2)]),
    ]);
    sim_assert_eq!(have: normalize_literal_conjunction(&unsupported), want: None);
    check_memoized_conjunction(unsupported);
}

fn check_structural_fixed_points() {
    let mut predicates = generated_predicates();
    predicates.extend(coupled_guard_predicates());
    predicates.extend(
        comparison_guards()
            .into_iter()
            .chain(collection_guards())
            .flat_map(|guard| [Predicate::Guard(guard.clone()), Predicate::from(guard)]),
    );
    let capped = Predicate::And((0..=super::MAX_BDD_NODES).map(guard).collect());
    predicates.push(Predicate::And(vec![
        capped.clone(),
        Predicate::Approximate(
            "bounded exact antecedent".into(),
            BTreeSet::new(),
            ApproximationRole::Control,
            Some(Box::new(capped)),
        ),
    ]));
    for predicate in predicates.clone() {
        predicates.extend([
            Predicate::And(vec![predicate.clone(), Predicate::True]),
            Predicate::Or(vec![Predicate::False, predicate.clone()]),
            Predicate::Not(Box::new(Predicate::Not(Box::new(predicate)))),
        ]);
    }
    for predicate in predicates {
        let simplified = simplify_structure(predicate.clone(), &PredicateMemo::new());
        sim_assert_eq!(have: simplify_structure(simplified.clone(), &PredicateMemo::new()), want: simplified.clone());
        let memo = PredicateMemo::new();
        sim_assert_eq!(have: simplify_structure(predicate, &memo), want: simplified.clone());
        let populated = memo.simplified.borrow().len();
        sim_assert_eq!(have: simplify_structure(simplified.clone(), &memo), want: simplified);
        sim_assert_eq!(have: memo.simplified.borrow().len(), want: populated);
    }
}

#[test]
fn memoized_predicate_operations_match_uncached_results() {
    let predicates = generated_predicates();

    for predicate in &predicates {
        let want = normalize_uncached(predicate.clone());

        let memo = PredicateMemo::new();
        let have = memo.normalize(predicate.clone());
        sim_assert_eq!(have: have.clone(), want: want);
        let populated = memo_sizes(&memo);
        sim_assert_eq!(have: memo.normalize(predicate.clone()), want: have);
        sim_assert_eq!(have: memo_sizes(&memo), want: populated);
    }

    for antecedent in &predicates {
        for consequent in &predicates {
            let want = exact_implies_uncached(antecedent, consequent);

            let memo = PredicateMemo::new();
            let have = memo.exactly_implies(antecedent, consequent);
            sim_assert_eq!(have: have, want: want);
            let populated = memo_sizes(&memo);
            sim_assert_eq!(
                have: memo.exactly_implies(antecedent, consequent),
                want: have
            );
            sim_assert_eq!(have: memo_sizes(&memo), want: populated);
        }
    }

    let mut feasibility_predicates = predicates.clone();
    feasibility_predicates.extend(coupled_guard_predicates());
    feasibility_predicates.extend(
        comparison_guards()
            .into_iter()
            .chain(collection_guards())
            .flat_map(|guard| [Predicate::Guard(guard.clone()), Predicate::from(guard)]),
    );
    let normal_form_cap = Predicate::And(
        (0..9)
            .map(|index| Predicate::Or(vec![guard(index * 2), guard(index * 2 + 1)]))
            .collect(),
    );
    for compound in [
        Guard::Or { paths: Vec::new() },
        Guard::AnyOf {
            alternatives: Vec::new(),
        },
        Guard::AnyOf {
            alternatives: vec![
                vec![Guard::Truthy {
                    path: ValuesPath::parse("a"),
                }],
                vec![Guard::Not {
                    path: ValuesPath::parse("a"),
                }],
            ],
        },
    ] {
        let compound = Predicate::Guard(compound);
        feasibility_predicates.extend([
            Predicate::And(vec![normal_form_cap.clone(), compound.clone()]),
            Predicate::Or(vec![normal_form_cap.clone(), compound]),
        ]);
    }
    feasibility_predicates.extend([
        Predicate::And(vec![guard(0), guard(0).negated()]),
        Predicate::And(vec![
            guard(0),
            guard(0).negated(),
            Predicate::Approximate(
                "contradictory opaque arm".to_owned(),
                BTreeSet::new(),
                ApproximationRole::Control,
                Some(Box::new(guard(0))),
            ),
        ]),
        Predicate::And(
            (0..=super::MAX_BDD_NODES)
                .map(guard)
                .chain([guard(0).negated()])
                .collect(),
        ),
    ]);
    for predicate in feasibility_predicates {
        let normalized = normalize_uncached(predicate.clone());
        let want = normalized != Predicate::False;
        let memo = PredicateMemo::new();
        sim_assert_eq!(have: memo.may_be_true(predicate.clone()), want: want);
        let populated = memo.feasibility.borrow().len();
        sim_assert_eq!(have: memo.may_be_true(predicate.clone()), want: want);
        sim_assert_eq!(have: memo.feasibility.borrow().len(), want: populated);
        sim_assert_eq!(have: memo.normalize(predicate.clone()), want: normalized);
        sim_assert_eq!(have: memo.may_be_true(predicate), want: want);
    }
}

#[test]
fn distinct_inputs_reuse_one_simplified_root() {
    let value_is = |value: &str| {
        Predicate::from(Guard::Eq {
            path: ValuesPath::parse("choice"),
            value: GuardValue::String(value.to_owned()),
        })
    };
    let root = Predicate::Or(vec![
        Predicate::And(vec![value_is("a"), value_is("b")]),
        Predicate::And(vec![value_is("b"), value_is("c")]),
    ]);
    let memo = PredicateMemo::new();
    let mut neutral = Predicate::True;
    for _ in 0..16 {
        neutral = Predicate::Not(Box::new(Predicate::Not(Box::new(neutral))));
        let predicate = Predicate::And(vec![root.clone(), neutral.clone()]);
        assert!(!memo.may_be_true(predicate));
    }
    sim_assert_eq!(have: memo.feasibility.borrow().len(), want: 16);
    sim_assert_eq!(have: memo.fallback_feasibility.borrow().len(), want: 1);
}

#[test]
fn fallback_cache_reuses_only_equal_sharing() {
    let build = |common: &dyn Fn() -> Predicate| {
        Predicate::Or(
            (1..=16)
                .map(|index| Predicate::And(vec![common(), guard(index)]))
                .collect(),
        )
    };
    let shared = guard(0);
    let first = build(&|| shared.clone());
    let equal_shared = guard(0);
    let second = build(&|| equal_shared.clone());
    let unshared = build(&|| guard(0));
    sim_assert_eq!(have: &first, want: &second);
    sim_assert_eq!(have: &first, want: &unshared);
    let memo = PredicateMemo::new();
    // Seed a different verdict so the lookup and a fresh proof are distinguishable.
    memo.fallback_feasibility.borrow_mut().insert(
        first,
        super::FeasibilityEntry {
            feasible: false,
            sharing_independent: false,
        },
    );
    assert!(!memo.fallback_may_be_true(second));
    assert!(memo.fallback_may_be_true(unshared));
}

#[test]
fn generated_predicates_reach_bounded_bdd_abstentions() {
    let normal_form_cap = Predicate::And(
        (0..9)
            .map(|index| Predicate::Or(vec![guard(index * 2), guard(index * 2 + 1)]))
            .collect(),
    );
    let true_paths = PredicateBdd::for_predicate(&normal_form_cap).and_then(|mut bdd| {
        let root = bdd.build(&normal_form_cap)?;
        Some(bdd.paths_to(root, TRUE))
    });
    assert!(matches!(true_paths, Some(None)));

    let bdd_node_cap = Predicate::And((0..=super::MAX_BDD_NODES).map(guard).collect());
    let built =
        PredicateBdd::for_predicate(&bdd_node_cap).and_then(|mut bdd| bdd.build(&bdd_node_cap));
    assert!(built.is_none());
}

#[test]
fn borrowed_atoms_canonicalize_negative_guards_without_cloning_keys() {
    let path = ValuesPath::from_segments(["selected"]);
    let positive = Predicate::from(Guard::Truthy { path: path.clone() });
    let negative = Predicate::from(Guard::Not { path });
    let predicate = Predicate::And(vec![positive.clone(), negative.clone()]);
    let bdd = PredicateBdd::for_predicate(&predicate);
    sim_assert_eq!(have: bdd.is_some(), want: true);
    let Some(mut bdd) = bdd else {
        return;
    };

    sim_assert_eq!(have: bdd.atoms.len(), want: 1);
    sim_assert_eq!(
        have: bdd.atoms[0].to_guard(),
        want: Some(Guard::Truthy {
            path: ValuesPath::from_segments(["selected"]),
        })
    );
    sim_assert_eq!(have: bdd.build(&positive), want: Some(2));
    sim_assert_eq!(have: bdd.build(&negative), want: Some(3));
    sim_assert_eq!(have: bdd.build(&predicate), want: Some(FALSE));
}

fn same_compound_storage(left: &Predicate, right: &Predicate) -> bool {
    match (left.kind(), right.kind()) {
        (PredicateKind::And(left), PredicateKind::And(right))
        | (PredicateKind::Or(left), PredicateKind::Or(right)) => {
            std::ptr::eq(left.as_ptr(), right.as_ptr())
        }
        (PredicateKind::Not(left), PredicateKind::Not(right)) => std::ptr::eq(left, right),
        _ => false,
    }
}

#[test]
fn structural_simplification_retains_unchanged_boolean_dag_storage() {
    let shared = simplify_structure(
        Predicate::Or(vec![guard(1), guard(0).negated()]),
        &PredicateMemo::new(),
    );
    let negated = Predicate::Not(Box::new(shared.clone()));
    let root = simplify_structure(
        Predicate::And(vec![shared.clone(), negated.clone()]),
        &PredicateMemo::new(),
    );
    for predicate in [shared, negated, root] {
        let simplified = simplify_structure(predicate.clone(), &PredicateMemo::new());
        sim_assert_eq!(have: simplified.clone(), want: predicate.clone());
        sim_assert_eq!(have: same_compound_storage(&predicate, &simplified), want: true);
    }
    check_structural_fixed_points();
}

#[test]
fn structural_simplification_changes_only_the_required_branch() {
    let shared = simplify_structure(
        Predicate::Or(vec![guard(0), guard(1)]),
        &PredicateMemo::new(),
    );
    let changed = Predicate::And(vec![
        Predicate::True,
        Predicate::Not(Box::new(Predicate::Not(Box::new(shared.clone())))),
    ]);
    let simplified = simplify_structure(changed, &PredicateMemo::new());
    sim_assert_eq!(have: simplified.clone(), want: shared.clone());
    sim_assert_eq!(have: same_compound_storage(&shared, &simplified), want: true);

    for predicate in generated_predicates() {
        let memo = PredicateMemo::new();
        sim_assert_eq!(have: memo.normalize(predicate.clone()), want: normalize_uncached(predicate.clone()));
        let normal_forms = memo.normal_forms.borrow().len();
        for wrapped in [
            Predicate::And(vec![predicate.clone(), Predicate::True]),
            Predicate::Or(vec![Predicate::False, predicate.clone()]),
            Predicate::Not(Box::new(Predicate::Not(Box::new(predicate)))),
        ] {
            let want = normalize_uncached(wrapped.clone());
            sim_assert_eq!(have: memo.may_be_true(wrapped.clone()), want: want != Predicate::False);
            sim_assert_eq!(have: memo.normal_forms.borrow().len(), want: normal_forms);
            sim_assert_eq!(have: memo.normalize(wrapped), want: want);
            sim_assert_eq!(have: memo.normal_forms.borrow().len(), want: normal_forms);
        }
    }
    check_literal_conjunctions();
}

#[test]
fn requirement_fold_projects_after_combining_occurrences() -> eyre::Result<()> {
    let choice = crate::RequirementChoice {
        scope: "chart".to_owned(),
        decision: 17,
    };
    let atoms = vec![
        crate::RequirementAtom::Choice(choice.clone()),
        crate::RequirementAtom::Value(Guard::Truthy {
            path: ValuesPath::parse("enabled"),
        }),
    ];
    let mut work = 16_384;
    let mut bdd =
        crate::RequirementBdd::new(&atoms, &mut work).ok_or_eyre("inventory exhausted")?;
    let unknown = bdd.choice(&choice).ok_or_eyre("choice exhausted")?;
    let enabled = bdd
        .atom(atoms.get(1).ok_or_eyre("enabled atom missing")?)
        .ok_or_eyre("value atom exhausted")?;
    let yes = bdd.and(unknown, enabled).ok_or_eyre("true arm exhausted")?;
    let not_unknown = bdd.not(unknown).ok_or_eyre("complement exhausted")?;
    let no = bdd
        .and(not_unknown, enabled)
        .ok_or_eyre("false arm exhausted")?;
    let root = bdd.or(yes, no).ok_or_eyre("aggregation exhausted")?;
    let projected = bdd
        .finish(root)
        .ok_or_eyre("projection exhausted")?
        .predicate()
        .normalize_boolean();
    sim_assert_eq!(have: projected, want: Predicate::truthy_path("enabled"));
    Ok(())
}

#[test]
fn requirement_fold_exhaustion_omits_a_positive_obligation() -> eyre::Result<()> {
    let atoms = vec![crate::RequirementAtom::Value(Guard::Truthy {
        path: ValuesPath::parse("enabled"),
    })];
    for allowance in [0, 1, 2] {
        let mut work = allowance;
        let projected = crate::RequirementBdd::new(&atoms, &mut work).and_then(|mut bdd| {
            let root = bdd.atom(atoms.first()?)?;
            bdd.finish(root)
        });
        sim_assert_eq!(have: projected, want: None);
    }
    let mut work = 16_384;
    let mut bdd =
        crate::RequirementBdd::new(&atoms, &mut work).ok_or_eyre("inventory exhausted")?;
    let root = bdd
        .atom(atoms.first().ok_or_eyre("positive atom missing")?)
        .ok_or_eyre("atom exhausted")?;
    let projected = bdd
        .finish(root)
        .ok_or_eyre("positive projection exhausted")?;
    sim_assert_eq!(have: projected.predicate().normalize_boolean(), want: Predicate::truthy_path("enabled"));
    Ok(())
}

#[test]
fn requirement_fold_never_correlates_distinct_unknown_choices() -> eyre::Result<()> {
    for (scope, decision) in [("chart", 18), ("dependency", 17)] {
        let first = crate::RequirementChoice {
            scope: "chart".to_owned(),
            decision: 17,
        };
        let second = crate::RequirementChoice {
            scope: scope.to_owned(),
            decision,
        };
        let atoms = vec![
            crate::RequirementAtom::Choice(first.clone()),
            crate::RequirementAtom::Choice(second.clone()),
        ];
        let mut work = 16_384;
        let mut bdd =
            crate::RequirementBdd::new(&atoms, &mut work).ok_or_eyre("inventory exhausted")?;
        let yes = bdd.choice(&first).ok_or_eyre("first choice exhausted")?;
        let no = bdd.choice(&second).ok_or_eyre("second choice exhausted")?;
        let no = bdd.not(no).ok_or_eyre("complement exhausted")?;
        let root = bdd.or(yes, no).ok_or_eyre("aggregation exhausted")?;
        let projected = bdd.finish(root).ok_or_eyre("projection exhausted")?;
        sim_assert_eq!(have: projected.predicate().normalize_boolean(), want: Predicate::False);
    }
    Ok(())
}

#[test]
fn requirement_fold_keeps_exact_atoms_and_eliminates_the_others() -> eyre::Result<()> {
    let count = || ValuesPath::parse("count");
    let negative = Predicate::from(Guard::MatchesValue {
        path: count(),
        pattern: crate::ValuePattern::IntegerRange {
            minimum: i64::MIN,
            maximum: -1,
        }
        .into(),
    });
    for (guard, want) in [
        (
            Guard::IntGt {
                path: count(),
                bound: 0,
            },
            Predicate::False,
        ),
        // Helm ranges over a truthy collection and a positive integer, and over no negative one.
        (
            Guard::Range { path: count() },
            Predicate::all(vec![Predicate::truthy_path("count"), negative.negated()]),
        ),
    ] {
        let atoms = vec![crate::RequirementAtom::Value(guard)];
        let mut work = 16_384;
        let mut bdd =
            crate::RequirementBdd::new(&atoms, &mut work).ok_or_eyre("inventory exhausted")?;
        let root = bdd
            .atom(atoms.first().ok_or_eyre("atom missing")?)
            .ok_or_eyre("atom exhausted")?;
        let projected = bdd.finish(root).ok_or_eyre("projection exhausted")?;
        sim_assert_eq!(
            have: projected.predicate().normalize_boolean(),
            want: want.normalize_boolean()
        );
    }
    Ok(())
}

#[test]
fn requirement_fold_retains_portable_matches_value_and_drops_non_portable() -> eyre::Result<()> {
    let long_portable = format!("^(?:{})$", ["[0-9]{1,3}"; 180].join("|"));
    assert!(long_portable.len() > 1000);
    let kept = Guard::MatchesValue {
        path: ValuesPath::parse("version"),
        pattern: std::sync::Arc::new(crate::ValuePattern::AllOf(vec![
            crate::ValuePattern::String {
                pattern: long_portable,
            },
            crate::ValuePattern::String {
                pattern: "^[0-9]{1,256}$".to_owned(),
            },
        ])),
    };
    let atoms = vec![crate::RequirementAtom::Value(kept.clone())];
    let mut work = 16_384;
    let mut bdd =
        crate::RequirementBdd::new(&atoms, &mut work).ok_or_eyre("inventory exhausted")?;
    let root = bdd
        .atom(atoms.first().ok_or_eyre("atom missing")?)
        .ok_or_eyre("atom exhausted")?;
    let projected = bdd.finish(root).ok_or_eyre("projection exhausted")?;
    sim_assert_eq!(
        have: projected.predicate().normalize_boolean(),
        want: Predicate::from(kept)
    );

    for dropped in [
        Guard::MatchesValue {
            path: ValuesPath::parse("text"),
            pattern: std::sync::Arc::new(crate::ValuePattern::Contained),
        },
        Guard::MatchesValue {
            path: ValuesPath::parse("text"),
            pattern: std::sync::Arc::new(crate::ValuePattern::String {
                pattern: "(?P<name>foo)".to_owned(),
            }),
        },
    ] {
        let atoms = vec![crate::RequirementAtom::Value(dropped)];
        let mut work = 16_384;
        let mut bdd =
            crate::RequirementBdd::new(&atoms, &mut work).ok_or_eyre("inventory exhausted")?;
        let root = bdd
            .atom(atoms.first().ok_or_eyre("atom missing")?)
            .ok_or_eyre("atom exhausted")?;
        let projected = bdd.finish(root).ok_or_eyre("projection exhausted")?;
        sim_assert_eq!(
            have: projected.predicate().normalize_boolean(),
            want: Predicate::False
        );
    }
    Ok(())
}

#[test]
fn requirement_export_depth_and_bytes_have_positive_caps() {
    let mut graph = crate::RequirementGuard {
        decisions: Vec::new(),
        root: 1,
        projection_exact: true,
    };
    for index in 0..129 {
        graph.decisions.push(crate::RequirementDecision {
            test: crate::ConditionalGuard::Truthy {
                path: ValuesPath::parse(&format!("flag{index}")),
            },
            when_true: graph.root,
            when_false: 0,
        });
        graph.root = graph.decisions.len() + 1;
    }
    let mut work = 16_384;
    sim_assert_eq!(have: graph.check_export_budget(&mut work, None), want: None);
    graph.decisions.truncate(1);
    graph.root = 2;
    let mut work = 16_384;
    sim_assert_eq!(have: graph.check_export_budget(&mut work, None), want: Some(()));
    graph.decisions.clear();
    graph.root = 1;
    for index in 0..100 {
        graph.decisions.push(crate::RequirementDecision {
            test: crate::ConditionalGuard::Eq {
                path: ValuesPath::parse(&format!("flag{index}")),
                value: crate::GuardValue::String("x".repeat(500)),
            },
            when_true: 1,
            when_false: 0,
        });
    }
    let mut work = 16_384;
    sim_assert_eq!(have: graph.check_export_budget(&mut work, None), want: None);
}

#[test]
fn requirement_inventory_bounds_payloads_and_empty_root_paths() {
    let atom = crate::RequirementAtom::Value(Guard::Eq {
        path: ValuesPath::parse("mode"),
        value: crate::GuardValue::String("x".repeat(8193)),
    });
    let mut work = 16_384;
    assert!(crate::RequirementBdd::new(&[atom], &mut work).is_none());
    assert!(work < 16_384);
    let atom = crate::RequirementAtom::Value(Guard::Or {
        paths: vec![ValuesPath::default(); 1000],
    });
    let mut work = 10;
    sim_assert_eq!(have: atom.charge_inventory(&mut work, 1), want: None);
    let mut work = 2000;
    sim_assert_eq!(have: atom.charge_inventory(&mut work, 1), want: Some(()));
    assert!(work < 1000);
}

#[test]
fn requirement_fold_closes_complementary_opaque_cones_beyond_the_dnf_cap() -> eyre::Result<()> {
    let choices = (0..10)
        .map(|decision| crate::RequirementChoice {
            scope: "chart".to_owned(),
            decision,
        })
        .collect::<Vec<_>>();
    let enabled = crate::RequirementAtom::Value(Guard::Truthy {
        path: ValuesPath::parse("enabled"),
    });
    let atoms = std::iter::once(enabled.clone())
        .chain(choices.iter().cloned().map(crate::RequirementAtom::Choice))
        .collect::<Vec<_>>();
    let mut work = 16_384;
    let mut bdd =
        crate::RequirementBdd::new(&atoms, &mut work).ok_or_eyre("inventory exhausted")?;
    let mut parity = crate::RequirementBdd::never();
    for choice in &choices {
        let choice = bdd.choice(choice).ok_or_eyre("choice exhausted")?;
        let not_choice = bdd.not(choice).ok_or_eyre("choice complement exhausted")?;
        let not_parity = bdd.not(parity).ok_or_eyre("parity complement exhausted")?;
        let odd = bdd
            .and(not_parity, choice)
            .ok_or_eyre("odd arm exhausted")?;
        let even = bdd
            .and(parity, not_choice)
            .ok_or_eyre("even arm exhausted")?;
        parity = bdd.or(odd, even).ok_or_eyre("parity exhausted")?;
    }
    let enabled = bdd.atom(&enabled).ok_or_eyre("enabled atom exhausted")?;
    let yes = bdd
        .and(parity, enabled)
        .ok_or_eyre("first occurrence exhausted")?;
    let crate::RequirementNode(yes_index) = yes;
    assert!(
        bdd.bdd.paths_to(yes_index, TRUE).is_none(),
        "the old bounded DNF cannot enumerate this positive cone"
    );
    let opposite = bdd.not(parity).ok_or_eyre("complement exhausted")?;
    let no = bdd
        .and(opposite, enabled)
        .ok_or_eyre("second occurrence exhausted")?;
    let root = bdd.or(yes, no).ok_or_eyre("aggregation exhausted")?;
    let projected = bdd.finish(root).ok_or_eyre("projection exhausted")?;
    sim_assert_eq!(have: projected.predicate().normalize_boolean(), want: Predicate::truthy_path("enabled"));
    Ok(())
}

#[test]
fn atom_hash_indices_match_ordered_lookup_for_polarities_payloads_and_scopes() {
    let literal = ValuesPath::from_segments(["sets", "*"]);
    let member = ValuesPath::parse("sets.*");
    let guards = [
        Guard::Truthy {
            path: literal.clone(),
        },
        Guard::Not {
            path: literal.clone(),
        },
        Guard::Truthy { path: member },
        Guard::Eq {
            path: literal.clone(),
            value: GuardValue::Int(1),
        },
        Guard::NotEq {
            path: literal.clone(),
            value: GuardValue::Int(1),
        },
        Guard::Eq {
            path: literal.clone(),
            value: GuardValue::Bool(true),
        },
        Guard::TypeIs {
            path: literal.clone(),
            schema_type: "string".to_owned(),
        },
        Guard::NotTypeIs {
            path: literal.clone(),
            schema_type: "string".to_owned(),
        },
        Guard::TypeIs {
            path: literal.clone(),
            schema_type: "number".to_owned(),
        },
        Guard::MatchesPattern {
            path: literal.clone(),
            pattern: "^a".to_owned(),
            templated: false,
        },
        Guard::MatchesPattern {
            path: literal,
            pattern: "^a".to_owned(),
            templated: true,
        },
    ];
    let choices = [
        crate::RequirementChoice {
            scope: "first".to_owned(),
            decision: 7,
        },
        crate::RequirementChoice {
            scope: "second".to_owned(),
            decision: 7,
        },
        crate::RequirementChoice {
            scope: "first".to_owned(),
            decision: 8,
        },
    ];
    let atoms = guards
        .iter()
        .map(super::GuardAtom::new)
        .chain(choices.iter().map(super::GuardAtom::Choice))
        .collect::<Vec<_>>();
    let ordered = atoms.iter().copied().collect::<BTreeSet<_>>();
    let original = ordered
        .iter()
        .copied()
        .enumerate()
        .map(|(index, atom)| (atom, index))
        .collect::<std::collections::BTreeMap<_, _>>();
    let hashed = ordered
        .iter()
        .copied()
        .enumerate()
        .map(|(index, atom)| (atom.index_key(), index))
        .collect::<ahash::AHashMap<_, _>>();
    sim_assert_eq!(have: hashed.len(), want: original.len());
    for atom in atoms {
        sim_assert_eq!(have: hashed.get(&atom.index_key()).copied(), want: original.get(&atom).copied());
    }
}

#[derive(Default)]
struct ReferencePathExport {
    current: Vec<Predicate>,
    paths: Vec<Vec<Predicate>>,
    literal_count: usize,
}

impl ReferencePathExport {
    // Preserve the original traversal and charging independently of the prototype cache.
    fn collect(
        &mut self,
        bdd: &PredicateBdd<'_>,
        node: usize,
        target: usize,
        remaining: &mut usize,
    ) -> Option<()> {
        let cost = if node == target {
            self.current.len() + 1
        } else {
            1
        };
        let Some(next) = remaining.checked_sub(cost) else {
            *remaining = 0;
            return None;
        };
        *remaining = next;
        if node == target {
            if self.paths.len() >= super::MAX_NORMAL_FORM_PATHS
                || self.literal_count + self.current.len() > super::MAX_NORMAL_FORM_LITERALS
            {
                return None;
            }
            self.literal_count += self.current.len();
            self.paths.push(self.current.clone());
            return Some(());
        }
        if node == FALSE || node == TRUE {
            return Some(());
        }
        let node = bdd.node(node)?;
        let atom = bdd.atoms.get(node.variable as usize).copied()?;
        let cost = match atom {
            super::GuardAtom::Other(guard) => crate::predicate::guard_syntax_size(guard),
            super::GuardAtom::Truthy(_, _)
            | super::GuardAtom::Eq(_, _, _)
            | super::GuardAtom::TypeIs(_, _, _)
            | super::GuardAtom::Choice(_) => 1,
        };
        let Some(next) = remaining.checked_sub(cost) else {
            *remaining = 0;
            return None;
        };
        *remaining = next;
        let atom = Predicate::from(atom.to_guard()?);
        self.current.push(atom.negated());
        self.collect(bdd, node.when_false as usize, target, remaining)?;
        self.current.pop();
        self.current.push(atom);
        self.collect(bdd, node.when_true as usize, target, remaining)?;
        self.current.pop();
        Some(())
    }
}

fn predicate_aliases(paths: &[Vec<Predicate>], aliases: &mut BTreeMap<usize, usize>) -> Vec<usize> {
    fn visit(predicate: &Predicate, aliases: &mut BTreeMap<usize, usize>, result: &mut Vec<usize>) {
        let next = aliases.len();
        result.push(*aliases.entry(predicate.node_id()).or_insert(next));
        for child in predicate.children() {
            visit(child, aliases, result);
        }
    }
    let mut result = Vec::new();
    for predicate in paths.iter().flatten() {
        visit(predicate, aliases, &mut result);
    }
    result
}

fn reference_predicate_from_disjunction(paths: &[Vec<Predicate>]) -> Predicate {
    let condition = crate::GuardDnf::from_disjunction(paths.iter().cloned());
    if condition.is_never() {
        return Predicate::False;
    }
    if condition.is_unconditional() {
        return Predicate::True;
    }
    let alternatives = condition
        .disjuncts()
        .iter()
        .map(|conjunction| Predicate::all(conjunction.iter().cloned().collect()))
        .collect::<Vec<_>>();
    match alternatives.as_slice() {
        [] => Predicate::False,
        [predicate] => predicate.clone(),
        _ => Predicate::Or(alternatives),
    }
}

fn compare_disjunction_conversion(paths: &[Vec<Predicate>]) -> Predicate {
    let mut aliases = BTreeMap::new();
    predicate_aliases(paths, &mut aliases);
    let mut reference_aliases = aliases.clone();
    let mut actual_aliases = aliases;
    let expected = reference_predicate_from_disjunction(paths);
    let actual = super::predicate_from_disjunction(paths.iter().cloned());
    sim_assert_eq!(have: &actual, want: &expected);
    sim_assert_eq!(
        have: predicate_aliases(&[vec![actual.clone()]], &mut actual_aliases),
        want: predicate_aliases(&[vec![expected]], &mut reference_aliases)
    );
    actual
}

fn oversized_disjunction(depth: usize) -> Predicate {
    if depth == 0 {
        guard(2)
    } else {
        Predicate::Or(vec![
            oversized_disjunction(depth - 1),
            oversized_disjunction(depth - 1),
        ])
    }
}

#[test]
fn direct_disjunction_conversion_preserves_normalization_and_node_aliases() {
    let first = guard(0);
    let second = guard(1);
    let independent_first = guard(0);
    let raw_not = Predicate::Not(Box::new(first.clone()));
    let alternatives = [
        vec![first.clone(), second.clone()],
        vec![independent_first, second.negated()],
        vec![raw_not.clone()],
        vec![Predicate::Not(Box::new(raw_not))],
        vec![first.clone(), first.clone()],
        vec![Predicate::False],
        vec![Predicate::True],
        vec![first.clone(), Predicate::Or(vec![first.clone(), second])],
    ];
    for mask in 0_u16..(1 << alternatives.len()) {
        let paths = alternatives
            .iter()
            .enumerate()
            .filter_map(|(index, path)| (mask & (1 << index) != 0).then_some(path.clone()))
            .collect::<Vec<_>>();
        compare_disjunction_conversion(&paths);
        compare_disjunction_conversion(&paths.into_iter().rev().collect::<Vec<_>>());
    }

    // Resolution can expose a provable approximation only to a subsequent normalization pass.
    let approximation = Predicate::Approximate(
        "opaque".into(),
        BTreeSet::new(),
        ApproximationRole::Control,
        Some(Box::new(first.clone())),
    );
    let oversized = oversized_disjunction(14);
    let result = compare_disjunction_conversion(&[
        vec![first.clone(), approximation.clone(), oversized.clone()],
        vec![first, approximation, oversized.negated()],
    ]);
    assert!(result.contains_approximation());
}

fn compare_path_exports(bdd: &PredicateBdd<'_>, root: usize, allowances: &[usize]) {
    let mut retained = Vec::new();
    let mut reference_aliases = BTreeMap::new();
    let mut actual_aliases = BTreeMap::new();
    for allowance in allowances {
        for target in [TRUE, FALSE] {
            let mut reference = ReferencePathExport::default();
            let mut expected_remaining = *allowance;
            let expected = reference
                .collect(bdd, root, target, &mut expected_remaining)
                .map(|()| reference.paths);
            let mut actual_remaining = *allowance;
            let actual = bdd.paths_to_with_work(root, target, &mut actual_remaining);
            sim_assert_eq!(have: &actual, want: &expected);
            sim_assert_eq!(have: actual_remaining, want: expected_remaining);
            if let (Some(actual), Some(expected)) = (&actual, &expected) {
                // Compare alias relationships across exports, not allocator addresses.
                sim_assert_eq!(
                    have: predicate_aliases(actual, &mut actual_aliases),
                    want: predicate_aliases(expected, &mut reference_aliases)
                );
            }
            retained.extend(actual.into_iter().chain(expected).flatten());
        }
    }
}

#[test]
fn path_literal_prototypes_preserve_budgets_and_node_aliases() -> eyre::Result<()> {
    let compound = Predicate::Guard(Guard::AnyOf {
        alternatives: vec![vec![Guard::Truthy {
            path: ValuesPath::parse("compound"),
        }]],
    });
    let shared = Predicate::Or(vec![guard(2), guard(3)]);
    let predicate = Predicate::Or(vec![
        Predicate::And(vec![guard(0), shared.clone()]),
        Predicate::And(vec![guard(1), shared, compound]),
    ]);
    let mut bdd = PredicateBdd::for_predicate(&predicate).ok_or_eyre("inventory exhausted")?;
    let root = bdd.build(&predicate).ok_or_eyre("construction exhausted")?;
    let allowances = (0..256).chain([16_384, 1, 16_384]).collect::<Vec<_>>();
    compare_path_exports(&bdd, root, &allowances);
    compare_path_exports(&bdd, TRUE, &allowances);
    compare_path_exports(&bdd, FALSE, &allowances);
    Ok(())
}

#[test]
fn path_literal_prototypes_preserve_positive_export_caps() -> eyre::Result<()> {
    for (prefix, parity) in [(0, 10), (100, 8)] {
        let inventory = Predicate::And((0..prefix + parity).map(guard).collect());
        let mut bdd = PredicateBdd::for_predicate(&inventory).ok_or_eyre("inventory exhausted")?;
        let mut positive = TRUE;
        let mut negative = FALSE;
        for variable in (prefix..prefix + parity).rev() {
            let next_positive = bdd
                .make_node(variable, negative, positive)
                .ok_or_eyre("parity exhausted")?;
            negative = bdd
                .make_node(variable, positive, negative)
                .ok_or_eyre("complement exhausted")?;
            positive = next_positive;
        }
        for variable in (0..prefix).rev() {
            positive = bdd
                .make_node(variable, FALSE, positive)
                .ok_or_eyre("prefix exhausted")?;
        }
        compare_path_exports(&bdd, positive, &[0, 32, 16_384, 1_000_000]);
        sim_assert_eq!(have: bdd.paths_to_with_work(positive, TRUE, &mut 1_000_000), want: None);
    }
    Ok(())
}

#[test]
fn path_literal_prototypes_charge_unexportable_choices() -> eyre::Result<()> {
    let choice = crate::RequirementChoice {
        scope: "chart".into(),
        decision: 13,
    };
    let inventory = [crate::RequirementAtom::Choice(choice.clone())];
    let mut work = 16_384;
    let mut bdd =
        crate::RequirementBdd::new(&inventory, &mut work).ok_or_eyre("inventory exhausted")?;
    let root = bdd.choice(&choice).ok_or_eyre("choice exhausted")?;
    let crate::RequirementNode(root) = root;
    compare_path_exports(&bdd.bdd, root, &[0, 1, 2, 32]);
    Ok(())
}

fn holds(predicate: &Predicate, atoms: &[Predicate], values: usize) -> bool {
    if let Some(index) = atoms.iter().position(|atom| atom == predicate) {
        return values >> index & 1 == 1;
    }
    match predicate.kind() {
        PredicateKind::True => true,
        PredicateKind::Not(inner) => !holds(inner, atoms, values),
        PredicateKind::And(parts) => parts.iter().all(|part| holds(part, atoms, values)),
        PredicateKind::Or(parts) => parts.iter().any(|part| holds(part, atoms, values)),
        PredicateKind::False | PredicateKind::Guard(_) | PredicateKind::Approximate { .. } => false,
    }
}

/// Every boolean function of three independent atoms, written as the disjunction of its rows of
/// the truth table and as the conjunction of the rows it excludes.
#[test]
fn normal_forms_agree_with_the_truth_table_of_every_function_of_three_atoms() {
    let atoms = [guard(0), guard(1), guard(2)];
    let row = |values: usize| {
        Predicate::all(
            atoms
                .iter()
                .enumerate()
                .map(|(index, atom)| {
                    if values >> index & 1 == 1 {
                        atom.clone()
                    } else {
                        atom.clone().negated()
                    }
                })
                .collect(),
        )
    };
    for function in 0_usize..256 {
        let held = |values: usize| function >> values & 1 == 1;
        let as_rows = Predicate::Or((0..8).filter(|&values| held(values)).map(row).collect());
        let as_exclusions = Predicate::all(
            (0..8)
                .rev()
                .filter(|&values| !held(values))
                .map(|values| row(values).negated())
                .collect(),
        );
        for written in [as_rows, as_exclusions] {
            let memo = PredicateMemo::new();
            let normal = memo.normalize(written.clone());
            let short = memo.normalize_irredundant(written.clone());
            for values in 0..8 {
                sim_assert_eq!(have: holds(&normal, &atoms, values), want: held(values));
                sim_assert_eq!(have: holds(&short, &atoms, values), want: held(values));
            }
            assert!(short.syntax_size() <= normal.syntax_size());
            sim_assert_eq!(have: memo.normalize_irredundant(short.clone()), want: short);
            // The shared normal form is not the shortened one.
            sim_assert_eq!(have: memo.normalize(written), want: normal);
        }
    }
}

#[test]
fn domain_contradictory_false_paths_collapse_exhaustive_equality_tautology() {
    let eq_false = Predicate::from(Guard::Eq {
        path: ValuesPath::parse("flag"),
        value: GuardValue::Bool(false),
    });
    let eq_true = Predicate::from(Guard::Eq {
        path: ValuesPath::parse("flag"),
        value: GuardValue::Bool(true),
    });
    // Exhaustive over all JSON values because `flag == false` implies `flag != true`.
    let tautology = Predicate::Or(vec![
        Predicate::And(vec![eq_false.clone(), eq_true.negated()]),
        eq_false.negated(),
    ]);
    sim_assert_eq!(have: PredicateMemo::new().normalize(tautology), want: Predicate::True);

    // Not exhaustive: fails when `flag` is neither `true` nor `false` (e.g., absent or `"yes"`).
    let partial = Predicate::Or(vec![
        Predicate::And(vec![eq_false.clone(), eq_true.negated()]),
        eq_true.clone(),
    ]);
    let normalized = PredicateMemo::new().normalize(partial);
    assert_ne!(normalized, Predicate::True);
    sim_assert_eq!(have: normalized, want: Predicate::Or(vec![eq_false, eq_true]));
}

#[test]
fn domain_contradictory_false_path_simplifies_shared_prefix_disjunction() {
    let x1 = Predicate::from(Guard::Eq {
        path: ValuesPath::parse("prometheus.enabled"),
        value: GuardValue::Bool(false),
    });
    let x2 = Predicate::from(Guard::Eq {
        path: ValuesPath::parse("rabbitmq.enabled"),
        value: GuardValue::Bool(false),
    });
    let a = Predicate::truthy_path("prometheus.alertmanager.ingressPerReplica.enabled");
    let b = Predicate::truthy_path("prometheus.alertmanager.servicePerReplica.enabled");
    let am_false = Predicate::from(Guard::Eq {
        path: ValuesPath::parse("prometheus.alertmanager.enabled"),
        value: GuardValue::Bool(false),
    });
    let am_true = Predicate::from(Guard::Eq {
        path: ValuesPath::parse("prometheus.alertmanager.enabled"),
        value: GuardValue::Bool(true),
    });
    let prefix = vec![x1.clone(), x2.clone()];
    let with_prefix = |mut extra: Vec<Predicate>| {
        let mut factors = prefix.clone();
        factors.append(&mut extra);
        Predicate::And(factors)
    };
    let disjunction = Predicate::Or(vec![
        with_prefix(vec![
            a.clone(),
            b.clone(),
            am_false.clone(),
            am_true.negated(),
        ]),
        with_prefix(vec![a.clone(), b.clone(), am_false.negated()]),
        with_prefix(vec![a.clone(), b.negated()]),
        with_prefix(vec![a.negated()]),
    ]);
    sim_assert_eq!(
        have: PredicateMemo::new().normalize(disjunction),
        want: Predicate::And(vec![x1, x2]),
    );
}

#[test]
fn float_and_int_equalities_do_not_drop_false_paths_unsoundly() {
    let eq_int = Predicate::from(Guard::Eq {
        path: ValuesPath::parse("count"),
        value: GuardValue::Int(0),
    });
    let eq_float = Predicate::from(Guard::Eq {
        path: ValuesPath::parse("count"),
        value: GuardValue::Float("0.0".to_owned()),
    });
    let is_int = Predicate::from(Guard::TypeIs {
        path: ValuesPath::parse("count"),
        schema_type: "integer".to_owned(),
    });
    // JSON `0` satisfies both `Eq(Int(0))` and `Eq(Float("0.0"))`, so this is NOT a tautology.
    let int_float = Predicate::Or(vec![
        Predicate::And(vec![eq_int.clone(), eq_float.negated()]),
        eq_int.negated(),
    ]);
    assert_ne!(PredicateMemo::new().normalize(int_float), Predicate::True);

    // JSON `0.0` satisfies both `Eq(Float("0.0"))` and `TypeIs("integer")`, so this is NOT a tautology.
    let float_int_type = Predicate::Or(vec![
        Predicate::And(vec![eq_float.clone(), is_int.negated()]),
        eq_float.negated(),
    ]);
    assert_ne!(
        PredicateMemo::new().normalize(float_int_type),
        Predicate::True
    );
    assert!(!eq_int.exactly_implies(&eq_float.negated()));
    assert!(!eq_float.exactly_implies(&is_int.negated()));
}

#[test]
fn requirement_bdd_residuals_and_implication_agree_on_disjoint_equalities() -> eyre::Result<()> {
    let is_false = Guard::Eq {
        path: ValuesPath::parse("sibEnabled"),
        value: GuardValue::Bool(false),
    };
    let is_true = Guard::Eq {
        path: ValuesPath::parse("sibEnabled"),
        value: GuardValue::Bool(true),
    };
    let enabled = Predicate::Or(vec![
        Predicate::from(is_true.clone()),
        Predicate::And(vec![
            Predicate::from(is_false.clone()).negated(),
            Predicate::from(is_true.clone()).negated(),
        ]),
    ]);
    let missing = PredicateMemo::new().normalize(enabled.negated());
    sim_assert_eq!(have: missing, want: Predicate::from(is_false.clone()));

    // `exact_implies` agrees with `normalize` on mutually-exclusive equalities.
    assert!(enabled.exactly_implies(&missing.negated()));
    assert!(missing.negated().exactly_implies(&enabled));
    assert!(
        Predicate::from(is_true.clone())
            .exactly_implies(&Predicate::from(is_false.clone()).negated())
    );

    // `RequirementBdd` collapses `enabled && normalize(!enabled)` to FALSE instead of exporting
    // the unsatisfiable `Eq(false) && Eq(true)` decision graph.
    let atoms = vec![
        crate::RequirementAtom::Value(is_false),
        crate::RequirementAtom::Value(is_true),
    ];
    let mut work = crate::RequirementBdd::WORK_BUDGET;
    let mut bdd =
        crate::RequirementBdd::new(&atoms, &mut work).ok_or_eyre("inventory exhausted")?;
    let enabled_node = bdd.predicate(&enabled).ok_or_eyre("enabled exhausted")?;
    let missing_node = bdd.predicate(&missing).ok_or_eyre("missing exhausted")?;
    let joint = bdd
        .and(enabled_node, missing_node)
        .ok_or_eyre("joint exhausted")?;
    let restricted = bdd.restrict_disjoint(joint);
    assert!(crate::RequirementBdd::is_never(restricted));
    let guard = bdd.finish(joint).ok_or_eyre("finish exhausted")?;
    sim_assert_eq!(have: guard.predicate().normalize_boolean(), want: Predicate::False);

    // `PredicateResiduals` agrees that `enabled` leaves no counterexample against `!missing`.
    let not_missing = missing.negated();
    let mut residuals = PredicateResiduals::new([&enabled, &not_missing]);
    let enabled_res = residuals.import(&enabled).ok_or_eyre("import enabled")?;
    let not_missing_res = residuals
        .import(&not_missing)
        .ok_or_eyre("import not_missing")?;
    let counterexample = residuals
        .not(not_missing_res)
        .ok_or_eyre("negate not_missing")?;
    sim_assert_eq!(
        have: residuals.and(enabled_res, counterexample),
        want: Some(PredicateResidualNode::FALSE),
    );
    Ok(())
}

#[test]
fn has_key_implications_eliminate_redundant_ancestor_keys() -> eyre::Result<()> {
    let root_has_proxy = Guard::HasKey {
        path: ValuesPath::default(),
        key: "proxy".to_owned(),
    };
    let proxy_has_prom = Guard::HasKey {
        path: ValuesPath::parse("proxy"),
        key: "prometheus".to_owned(),
    };
    let prom_has_enabled = Guard::HasKey {
        path: ValuesPath::parse("proxy.prometheus"),
        key: "enabled".to_owned(),
    };
    let enabled_empty = Guard::Eq {
        path: ValuesPath::parse("proxy.prometheus.enabled"),
        value: GuardValue::String(String::new()),
    };
    let port_truthy = Guard::Truthy {
        path: ValuesPath::parse("proxy.prometheus.port"),
    };
    let formula = Predicate::all(vec![
        Predicate::from(root_has_proxy.clone()),
        Predicate::from(proxy_has_prom.clone()),
        Predicate::Or(vec![
            Predicate::all(vec![
                Predicate::from(prom_has_enabled.clone()),
                Predicate::from(enabled_empty.clone()).negated(),
            ]),
            Predicate::from(port_truthy.clone()),
        ]),
    ]);
    let atoms = vec![
        crate::RequirementAtom::Value(root_has_proxy),
        crate::RequirementAtom::Value(proxy_has_prom),
        crate::RequirementAtom::Value(prom_has_enabled),
        crate::RequirementAtom::Value(enabled_empty),
        crate::RequirementAtom::Value(port_truthy),
    ];
    let mut work = crate::RequirementBdd::WORK_BUDGET;
    let mut bdd =
        crate::RequirementBdd::new(&atoms, &mut work).ok_or_eyre("inventory exhausted")?;
    let node = bdd.predicate(&formula).ok_or_eyre("predicate exhausted")?;
    let guard = bdd.finish(node).ok_or_eyre("finish exhausted")?;
    let paths = guard.value_paths();
    assert!(
        !paths.contains(&ValuesPath::default()),
        "redundant root HasKey(\"\", \"proxy\") should be eliminated; paths={paths:?}"
    );
    assert!(
        !paths.contains(&ValuesPath::parse("proxy")),
        "redundant ancestor HasKey(\"proxy\", \"prometheus\") should be eliminated; paths={paths:?}"
    );
    assert!(paths.contains(&ValuesPath::parse("proxy.prometheus")));
    assert!(paths.contains(&ValuesPath::parse("proxy.prometheus.port")));
    Ok(())
}

/// `1` from a values file equals `1.0` and prints as `1`: literals of one number do not exclude each
/// other, however many equalities stand beside them, and literals of two numbers do.
#[test]
fn one_number_equals_all_of_its_spellings_and_no_other_number() {
    let equal = |path: &str, value: GuardValue| {
        Predicate::from(Guard::Eq {
            path: ValuesPath::parse(path),
            value,
        })
    };
    let float = |value: &str| GuardValue::Float(value.to_owned());
    let integer = Predicate::from(Guard::TypeIs {
        path: ValuesPath::parse("count"),
        schema_type: "integer".to_owned(),
    });
    for (first, second, possible) in [
        (GuardValue::Int(1), float("1"), true),
        (GuardValue::Int(1000), float("1e3"), true),
        (GuardValue::Int(0), float("-0"), true),
        (float("0"), float("-0"), true),
        (float("0.1"), float("0.10000000000000001"), true),
        // A values file rounds the first to the second.
        (
            GuardValue::Int(9_007_199_254_740_993),
            float("9007199254740992"),
            true,
        ),
        (GuardValue::Int(1), GuardValue::Int(2), false),
        (GuardValue::Int(1), float("2"), false),
        (float("1"), float("2"), false),
        (float("0.5"), GuardValue::Int(0), false),
        (
            GuardValue::Int(1),
            GuardValue::String("1".to_owned()),
            false,
        ),
        (GuardValue::Int(1), GuardValue::Bool(true), false),
        (GuardValue::Int(0), GuardValue::Null, false),
    ] {
        for others in [0, 12] {
            let conditions = [
                equal("count", first.clone()),
                // The choice makes the search for a witness take a branch.
                Predicate::Or(vec![
                    equal("count", second.clone()),
                    equal("count", GuardValue::String("other".to_owned())),
                ]),
            ];
            let others =
                (0..others).map(|index| equal(&format!("other{index}"), GuardValue::Bool(true)));
            let all = Predicate::all(conditions.into_iter().chain(others).collect());
            sim_assert_eq!(
                have: PredicateMemo::new().may_be_true(all),
                want: possible,
                "{first:?} and {second:?}"
            );
        }
    }
    for (value, whole) in [
        (GuardValue::Int(1), true),
        (float("1"), true),
        (float("1e3"), true),
        (float("0.5"), false),
    ] {
        let both = Predicate::all(vec![equal("count", value.clone()), integer.clone()]);
        sim_assert_eq!(have: PredicateMemo::new().may_be_true(both), want: whole, "{value:?}");
    }
}

/// The number between two others has the key of the first, and does not hide that the last has not.
#[test]
fn a_spelling_between_two_numbers_hides_nothing() {
    let equal = |path: &str, value: GuardValue| {
        Predicate::from(Guard::Eq {
            path: ValuesPath::parse(path),
            value,
        })
    };
    let conditions = [
        GuardValue::Int(1),
        GuardValue::Float("1".to_owned()),
        GuardValue::Int(2),
    ]
    .map(|value| equal("count", value))
    .into_iter()
    .chain((0..6).map(|index| equal(&format!("other{index}"), GuardValue::Bool(true))))
    .collect();
    let all = Predicate::all(conditions);
    assert!(!PredicateMemo::new().has_consistent_witness(&all));
    assert!(!PredicateMemo::new().may_be_true(all));
}

/// `eq .Values.mode "hard"` holds only where `mode` is not empty, and `eq .Values.mode ""` only where
/// it is.
#[test]
fn equality_with_a_literal_decides_whether_the_value_is_empty() {
    let path = ValuesPath::parse("mode");
    let truthy = Predicate::from(Guard::Truthy { path: path.clone() });
    let elsewhere = Predicate::Or(vec![
        Predicate::from(Guard::Truthy {
            path: ValuesPath::parse("first"),
        }),
        Predicate::from(Guard::Truthy {
            path: ValuesPath::parse("second"),
        }),
    ]);
    for (value, truth) in [
        (GuardValue::String("hard".to_owned()), true),
        (GuardValue::String("0".to_owned()), true),
        (GuardValue::String(String::new()), false),
        (GuardValue::Bool(true), true),
        (GuardValue::Bool(false), false),
        (GuardValue::Int(2), true),
        (GuardValue::Int(0), false),
        (GuardValue::Float("0.5".to_owned()), true),
        (GuardValue::Float("-0".to_owned()), false),
        (GuardValue::Null, false),
    ] {
        let equal = Predicate::from(Guard::Eq {
            path: path.clone(),
            value: value.clone(),
        });
        let (follows, excluded) = if truth {
            (truthy.clone(), truthy.negated())
        } else {
            (truthy.negated(), truthy.clone())
        };
        // Only the equality is stated, the truth follows from it.
        let unstated = Predicate::all(vec![equal.clone(), follows.clone()]).negated();
        for beside in [Predicate::True, elsewhere.clone()] {
            let possible = |parts: Vec<Predicate>| {
                let parts = parts.into_iter().chain([beside.clone()]).collect();
                PredicateMemo::new().may_be_true(Predicate::all(parts))
            };
            assert!(
                !possible(vec![equal.clone(), excluded.clone()]),
                "{value:?}"
            );
            assert!(
                !possible(vec![equal.clone(), unstated.clone()]),
                "{value:?}"
            );
            assert!(possible(vec![equal.clone(), follows.clone()]), "{value:?}");
            assert!(
                possible(vec![equal.negated(), excluded.clone()]),
                "{value:?}"
            );
        }
        let implies = |premise: &Predicate, conclusion: &Predicate| {
            PredicateMemo::new().exactly_implies(premise, conclusion)
        };
        assert!(implies(&equal, &follows), "{value:?}");
        assert!(
            implies(
                &equal,
                &Predicate::all(vec![equal.clone(), follows.clone()])
            ),
            "{value:?}"
        );
        assert!(!implies(&follows, &equal), "{value:?}");
    }
}

/// The members of two loops over one list share a path, and one can be `"hard"` where the other is
/// empty.
#[test]
fn equality_with_a_literal_says_nothing_about_another_member() {
    let mut member = ValuesPath::parse("modes");
    member.push_each_member();
    let hard = Predicate::from(Guard::Eq {
        path: member.clone(),
        value: GuardValue::String("hard".to_owned()),
    });
    let empty = Predicate::from(Guard::Truthy { path: member }).negated();
    assert!(PredicateMemo::new().may_be_true(Predicate::all(vec![hard, empty])));
}

/// What literals say about truth is worked out beside the caller's budget: a condition that had
/// just enough of it before is still simplified.
#[test]
fn the_truth_of_literals_costs_the_caller_nothing() {
    let truthy = |path: &str| {
        Predicate::from(Guard::Truthy {
            path: ValuesPath::parse(path),
        })
    };
    let equal = |path: &str, value: &str| {
        Predicate::from(Guard::Eq {
            path: ValuesPath::parse(path),
            value: GuardValue::String(value.to_owned()),
        })
    };
    let spent = |same_paths: bool| {
        let other = |path: &str| {
            if same_paths {
                path.to_owned()
            } else {
                format!("{path}2")
            }
        };
        let mut alternatives = vec![truthy("z"), equal(&other("z"), "")];
        for path in ["b", "c", "d"] {
            alternatives.push(truthy(path).negated());
            alternatives.push(equal(&other(path), "hard"));
        }
        let condition = Predicate::all(vec![truthy("a"), Predicate::Or(alternatives)]);
        let mut remaining = 1 << 14;
        let normalized = PredicateMemo::new().normalize_bounded(condition, &mut remaining);
        assert!(normalized.is_some());
        (1 << 14) - remaining
    };
    sim_assert_eq!(have: spent(true), want: spent(false));
}

/// The nodes that the truth of literals needed on the way do not count against what comes after it.
#[test]
fn the_truth_of_literals_leaves_room_for_the_projection() -> eyre::Result<()> {
    let path = |index: usize| ValuesPath::parse(&format!("p{index:02}"));
    let truths = (0..44).map(|index| Guard::Truthy { path: path(index) });
    let last = Guard::Eq {
        path: ValuesPath::parse("z"),
        value: GuardValue::String("hard".to_owned()),
    };
    let literals = (0..44)
        .map(|index| Guard::Eq {
            path: path(index),
            value: GuardValue::String("hard".to_owned()),
        })
        .chain([last.clone()]);
    let choice = crate::RequirementChoice {
        scope: "chart".to_owned(),
        decision: 17,
    };
    let atoms = truths
        .clone()
        .chain(literals.clone())
        .map(crate::RequirementAtom::Value)
        .chain([crate::RequirementAtom::Choice(choice.clone())])
        .collect::<Vec<_>>();
    let any = |guards: Vec<Guard>| Predicate::Or(guards.into_iter().map(Predicate::from).collect());
    let empty = any(truths.collect()).negated();
    let hard = any(literals.collect());

    let mut work = crate::RequirementBdd::WORK_BUDGET;
    let mut bdd =
        crate::RequirementBdd::new(&atoms, &mut work).ok_or_eyre("inventory exhausted")?;
    let some_literal = bdd.predicate(&hard).ok_or_eyre("literals exhausted")?;
    let unknown = bdd.choice(&choice).ok_or_eyre("choice exhausted")?;
    let some = bdd.or(some_literal, unknown).ok_or_eyre("or exhausted")?;
    let none = bdd.predicate(&empty).ok_or_eyre("truths exhausted")?;
    let root = bdd.and(none, some).ok_or_eyre("and exhausted")?;
    let projected = bdd.finish(root).ok_or_eyre("projection exhausted")?;
    let have = projected.predicate();
    let want = Predicate::all(vec![empty, Predicate::from(last)]);
    let memo = PredicateMemo::new();
    assert!(memo.exactly_implies(&have, &want), "{have:?}");
    assert!(memo.exactly_implies(&want, &have), "{have:?}");
    Ok(())
}

#[test]
fn has_key_implies_parent_truthiness_and_object_type_in_memo() {
    let memo = PredicateMemo::new();
    for (parent, key) in [
        (ValuesPath::default(), "proxy"),
        (ValuesPath::parse("cfg"), "deprecated"),
    ] {
        let has_key = Predicate::from(Guard::HasKey {
            path: parent.clone(),
            key: key.to_owned(),
        });
        let parent_truthy = Predicate::from(Guard::Truthy {
            path: parent.clone(),
        });
        let parent_object = Predicate::from(Guard::TypeIs {
            path: parent,
            schema_type: "object".to_owned(),
        });
        assert!(memo.exactly_implies(&has_key, &parent_truthy));
        assert!(memo.exactly_implies(&has_key, &parent_object));
        assert!(!memo.may_be_true(Predicate::all(vec![
            has_key.clone(),
            parent_truthy.negated(),
        ])));
        assert!(!memo.may_be_true(Predicate::all(vec![
            has_key.clone(),
            parent_object.negated(),
        ])));
        sim_assert_eq!(
            have: memo.normalize(Predicate::all(vec![has_key.clone(), parent_truthy])),
            want: has_key,
        );
    }

    // Large (>32-node) conjunctions with `HasKey` still split unrelated components while keeping
    // parent/child `HasKey` subtrees in the same component.
    let mut parts: Vec<Predicate> = (0..40)
        .map(|index| {
            Predicate::Or(vec![
                Predicate::from(Guard::Truthy {
                    path: ValuesPath::parse(&format!("unrelated{index}")),
                }),
                Predicate::from(Guard::Eq {
                    path: ValuesPath::parse(&format!("unrelated{index}")),
                    value: GuardValue::Int(index),
                }),
            ])
        })
        .collect();
    parts.push(Predicate::from(Guard::Truthy {
        path: ValuesPath::parse("proxy.prometheus.port"),
    }));
    parts.push(
        Predicate::from(Guard::HasKey {
            path: ValuesPath::default(),
            key: "proxy".to_owned(),
        })
        .negated(),
    );
    assert!(!memo.may_be_true(Predicate::all(parts)));
}

/// A conjunction falls into the same components in the same order whatever its memo has seen.
/// The normal form lists them in that order, and a bounded proof spends its allowance in it.
#[test]
fn a_split_does_not_depend_on_the_history_of_its_memo() {
    let [zero, one, two] = [0, 1, 2].map(guard);
    let both = Predicate::Or(vec![zero.clone(), one.clone()]);
    let without = two.negated();
    let double = Predicate::Not(without.clone());
    let conjunction = Predicate::And(vec![
        zero.clone(),
        two.clone(),
        one.clone(),
        both.clone(),
        without.clone(),
        double.clone(),
    ]);
    // `both` names the value of `one` last, so their component stands at the place of `one`.
    let components = vec![
        Predicate::And(vec![two, without, double]),
        Predicate::And(vec![zero, one, both]),
    ];
    for earlier in 0..4 {
        let memo = PredicateMemo::new();
        memo.split_disjoint_conjunction(&Predicate::And(vec![guard(earlier), guard(4)]));
        sim_assert_eq!(
            have: memo.split_disjoint_conjunction(&conjunction),
            want: Some(components.clone()),
            "value-{earlier} seen before"
        );
    }
}

/// Two parts about one value stay together when the memo fills up between them.
#[test]
fn a_memo_that_fills_up_during_a_split_keeps_its_components() {
    let [zero, one] = [0, 1].map(guard);
    let without = zero.negated();
    let memo = PredicateMemo::new();
    let seen = (2..=super::MAX_PREDICATE_MEMO_ENTRIES).map(guard).collect();
    memo.split_disjoint_conjunction(&Predicate::And(vec![Predicate::Or(seen), guard(2)]));
    let conjunction = Predicate::And(vec![zero.clone(), one.clone(), without.clone()]);
    sim_assert_eq!(
        have: memo.split_disjoint_conjunction(&conjunction),
        want: Some(vec![one, Predicate::And(vec![zero, without])])
    );
}
