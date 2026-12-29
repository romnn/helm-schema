use super::{Conjunction, Predicate};
use crate::{Guard, GuardValue, ValuesPath};
use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use test_util::prelude::sim_assert_eq;

fn path(value: &str) -> ValuesPath {
    ValuesPath::parse(value)
}

fn shares_allocation(left: &Predicate, right: &Predicate) -> bool {
    match (left, right) {
        (
            Predicate(super::PredicateStorage::Shared(left)),
            Predicate(super::PredicateStorage::Shared(right)),
        ) => std::sync::Arc::ptr_eq(left, right),
        _ => false,
    }
}

#[test]
fn equality_of_independently_shared_dags_visits_node_pairs_once() {
    let build = || {
        let mut predicate = Predicate::truthy_path("leaf");
        for level in 0..40 {
            predicate = if level % 2 == 0 {
                Predicate::And(vec![predicate.clone(), predicate])
            } else {
                Predicate::Or(vec![predicate.clone(), predicate])
            };
        }
        predicate
    };
    sim_assert_eq!(have: build(), want: build());
}

#[test]
fn shared_path_mapping_and_contract_export_do_not_unfold_the_dag() {
    let mut predicate = Predicate::truthy_path("leaf");
    for level in 0..40 {
        predicate = if level % 2 == 0 {
            Predicate::And(vec![predicate.clone(), predicate])
        } else {
            Predicate::Or(vec![predicate.clone(), predicate])
        };
    }
    let mut visits = 0;
    let mapped = predicate.map_value_paths_shared(&mut |_| {
        visits += 1;
        path("mapped")
    });
    sim_assert_eq!(have: visits, want: 1);
    sim_assert_eq!(have: mapped.contract_guards(), want: Some(vec![Guard::Truthy { path: path("mapped") }]));
}

#[test]
fn validity_path_mapping_does_not_unfold_shared_conditions() {
    let mut reach = Predicate::truthy_path("leaf");
    for level in 0..20 {
        reach = if level % 2 == 0 {
            Predicate::And(vec![reach.clone(), reach])
        } else {
            Predicate::Or(vec![reach.clone(), reach])
        };
    }
    let atom = crate::ValidityAtom::new(reach.clone(), true, Some(reach), &mut |_| None);
    let mut visits = 0;
    let mapped = crate::Validity::new(None, vec![atom]).map_value_paths(&mut |_| {
        visits += 1;
        path("mapped")
    });
    // One visit for the paths of the node, one for the shared leaf of both conditions.
    sim_assert_eq!(have: visits, want: 2);
    sim_assert_eq!(have: mapped.value_paths(), want: BTreeSet::from([path("mapped")]));
}

/// Contract rows name the same chain again and again, so its copies must stay one allocation.
#[test]
fn one_path_mapping_keeps_the_lowered_guards_of_a_chain_shared_across_rows() {
    let mut lowered = crate::ConditionalGuard::Truthy { path: path("leaf") };
    for level in 0..20 {
        let parts = std::sync::Arc::new(vec![lowered.clone(), lowered]);
        lowered = if level % 2 == 0 {
            crate::ConditionalGuard::AllOf(parts)
        } else {
            crate::ConditionalGuard::AnyOf(parts)
        };
    }
    let atom = crate::ValidityAtom::new(Predicate::truthy_path("leaf"), true, None, &mut |_| {
        Some(lowered.clone())
    });
    let chain = crate::Validity::new(None, vec![atom]);
    let mut visits = 0;
    let mut mapping = crate::PathMapping::default();
    let mut mapped_chain = || {
        let row = Predicate::Guard(Guard::Validity(chain.clone())).map_value_paths_shared_in(
            &mut |_| {
                visits += 1;
                path("mapped")
            },
            &mut mapping,
        );
        match row.kind() {
            crate::PredicateKind::Guard(Guard::Validity(chain)) => Some(chain.clone()),
            _ => None,
        }
    };
    let first = mapped_chain();
    let second = mapped_chain();
    assert!(
        first
            .zip(second)
            .is_some_and(|(first, second)| first.ptr_eq(&second))
    );
    // One visit for the paths of the chain, one for its reach, two for the innermost lowered pair.
    sim_assert_eq!(have: visits, want: 4);
}

#[test]
fn exhausted_contract_export_cannot_activate_a_fact_unconditionally() {
    let predicate = Predicate::And(
        (0..5000)
            .map(|index| Predicate::truthy_path(format!("key{index}")))
            .collect(),
    );
    sim_assert_eq!(have: predicate.contract_guards(), want: None);
    sim_assert_eq!(have: Predicate::contract_guard_stack(&[predicate]), want: vec![Guard::AnyOf { alternatives: Vec::new() }]);
}

#[test]
fn identity_path_mapping_preserves_shared_predicate_storage() {
    // The syntax has 4,096 leaf occurrences but only one new node per level.
    let mut predicate = Predicate::truthy_path("leaf");
    for depth in 0..12 {
        predicate = if depth % 2 == 0 {
            Predicate::And(vec![predicate.clone(), predicate.clone()])
        } else {
            Predicate::Or(vec![predicate.clone(), predicate.clone()])
        };
    }
    let mut visits = 0;
    let mapped = predicate.clone().map_value_paths(&mut |path| {
        visits += 1;
        path
    });
    sim_assert_eq!(have: visits, want: 4096);
    sim_assert_eq!(have: &mapped, want: &predicate);
    sim_assert_eq!(have: shares_allocation(&mapped, &predicate), want: true);
}

#[test]
fn stateful_path_mapping_visits_each_shared_occurrence_in_order() {
    let leaf = Predicate::truthy_path("leaf");
    let predicate = Predicate::And(vec![leaf.clone(), leaf]);
    let mut visits = 0;
    let mapped = predicate.map_value_paths(&mut |_| {
        visits += 1;
        path(&format!("mapped{visits}"))
    });
    sim_assert_eq!(have: visits, want: 2);
    sim_assert_eq!(
        have: mapped,
        want: Predicate::And(vec![
            Predicate::truthy_path("mapped1"),
            Predicate::truthy_path("mapped2"),
        ])
    );
}

#[test]
fn path_mapping_keeps_unchanged_children_beside_a_changed_path() {
    let retained = Predicate::Not(Box::new(Predicate::truthy_path("retained")));
    let predicate = Predicate::Or(vec![retained.clone(), Predicate::truthy_path(" padded ")]);
    let mapped = predicate.map_value_paths(&mut |value| path(value.encode().trim()));
    sim_assert_eq!(
        have: &mapped,
        want: &Predicate::Or(vec![retained.clone(), Predicate::truthy_path("padded")])
    );
    let unchanged = match mapped.kind() {
        super::PredicateKind::Or(children) => children.first(),
        _ => None,
    };
    sim_assert_eq!(
        have: unchanged.is_some_and(|child| shares_allocation(child, &retained)),
        want: true
    );
}

fn recursive_contains_approximation(predicate: &Predicate) -> bool {
    match predicate.kind() {
        super::PredicateKind::Approximate { .. } => true,
        super::PredicateKind::Not(inner) => recursive_contains_approximation(inner),
        super::PredicateKind::And(predicates) | super::PredicateKind::Or(predicates) => {
            predicates.iter().any(recursive_contains_approximation)
        }
        super::PredicateKind::True
        | super::PredicateKind::False
        | super::PredicateKind::Guard(_) => false,
    }
}

#[test]
fn ordering_equal_shared_predicate_dag_does_not_unfold_it() {
    let mut predicate = Predicate::truthy_path("leaf");
    for depth in 0..30 {
        predicate = if depth % 2 == 0 {
            Predicate::And(vec![predicate.clone(), predicate.clone()])
        } else {
            Predicate::Or(vec![predicate.clone(), predicate.clone()])
        };
    }

    sim_assert_eq!(
        have: predicate.cmp(&predicate.clone()),
        want: Ordering::Equal
    );
}

fn predicate_hash(predicate: &Predicate) -> u64 {
    let mut hasher = DefaultHasher::new();
    predicate.hash(&mut hasher);
    hasher.finish()
}

#[test]
fn cached_predicate_metadata_matches_structural_oracles() {
    let exact = Predicate::And(vec![
        Predicate::truthy_path("alpha"),
        Predicate::Not(Box::new(Predicate::truthy_path("beta"))),
    ]);
    let approximate = Predicate::Approximate(
        "opaque".to_string(),
        [path("gamma")].into_iter().collect(),
        crate::ApproximationRole::Control,
        Some(Box::new(Predicate::truthy_path("alpha"))),
    );
    let predicates = [
        Predicate::True,
        Predicate::False,
        exact.clone(),
        Predicate::Not(Box::new(approximate.clone())),
        Predicate::Or(vec![exact.clone(), approximate]),
    ];
    for predicate in predicates {
        sim_assert_eq!(
            have: predicate.contains_approximation(),
            want: recursive_contains_approximation(&predicate)
        );
    }

    let rebuilt = Predicate::And(vec![
        Predicate::truthy_path("alpha"),
        Predicate::Not(Box::new(Predicate::truthy_path("beta"))),
    ]);
    sim_assert_eq!(have: exact.clone(), want: rebuilt.clone());
    sim_assert_eq!(have: predicate_hash(&exact), want: predicate_hash(&rebuilt));
}

#[test]
fn predicate_order_preserves_the_former_variant_sequence() {
    let guard = Predicate::truthy_path("guard");
    let mut predicates = vec![
        Predicate::Or(vec![guard.clone()]),
        Predicate::And(vec![guard.clone()]),
        Predicate::Not(Box::new(guard.clone())),
        guard.clone(),
        Predicate::approximate("opaque", ["path".to_string()].into_iter().collect()),
        Predicate::False,
        Predicate::True,
    ];
    predicates.sort();

    sim_assert_eq!(
        have: predicates,
        want: vec![
            Predicate::True,
            Predicate::False,
            Predicate::approximate("opaque", ["path".to_string()].into_iter().collect()),
            guard.clone(),
            Predicate::Not(Box::new(guard.clone())),
            Predicate::And(vec![guard.clone()]),
            Predicate::Or(vec![guard]),
        ]
    );
}

#[test]
fn conjunction_canonicalizes_nested_and_identity_parts() {
    let first = Predicate::truthy_path("first");
    let second = Predicate::truthy_path("second");
    let conjunction = Conjunction::new([
        second.clone(),
        Predicate::True,
        Predicate::And(vec![first.clone(), second]),
    ]);

    sim_assert_eq!(have: conjunction.into_vec(), want: vec![first, Predicate::truthy_path("second")]);
}

#[test]
fn or_truthy_predicate_projects_to_or_guard() {
    let predicate = Predicate::from(Guard::Or {
        paths: vec![path("first"), path("second")],
    });

    sim_assert_eq!(
        have: predicate.contract_guards(),
        want: Some(vec![Guard::Or {
            paths: vec![path("first"), path("second")]
        }])
    );
}

#[test]
fn negated_truthy_predicate_projects_to_not_guard() {
    let predicate = Predicate::from(Guard::Truthy {
        path: path("enabled"),
    })
    .negated();

    sim_assert_eq!(
        have: predicate.contract_guards(),
        want: Some(vec![Guard::Not {
            path: path("enabled")
        }])
    );
}

#[test]
fn double_negated_truthy_predicate_projects_to_truthy_guard() {
    let predicate = Predicate::from(Guard::Truthy {
        path: path("enabled"),
    })
    .negated()
    .negated();

    sim_assert_eq!(
        have: predicate.contract_guards(),
        want: Some(vec![Guard::Truthy {
            path: path("enabled")
        }])
    );
}

#[test]
fn negated_eq_predicate_projects_to_not_eq_guard() {
    let predicate = Predicate::Not(Box::new(Predicate::from(Guard::Eq {
        path: path("mode"),
        value: GuardValue::string("prod"),
    })));

    sim_assert_eq!(
        have: predicate.contract_guards(),
        want: Some(vec![Guard::NotEq {
            path: path("mode"),
            value: GuardValue::string("prod"),
        }])
    );
}

#[test]
fn not_eq_predicate_projects_to_not_eq_guard() {
    let predicate = Predicate::from(Guard::NotEq {
        path: path("mode"),
        value: GuardValue::string("disabled"),
    });

    sim_assert_eq!(
        have: predicate.contract_guards(),
        want: Some(vec![Guard::NotEq {
            path: path("mode"),
            value: GuardValue::string("disabled"),
        }])
    );
}

#[test]
fn mixed_or_predicate_projects_to_structural_any_of_guard() {
    let predicate = Predicate::Or(vec![
        Predicate::from(Guard::Truthy {
            path: path("first"),
        }),
        Predicate::from(Guard::Eq {
            path: path("mode"),
            value: GuardValue::string("prod"),
        }),
    ]);

    sim_assert_eq!(
        have: predicate.contract_guards(),
        want: Some(vec![Guard::AnyOf {
            alternatives: vec![
                vec![Guard::Truthy {
                    path: path("first"),
                }],
                vec![Guard::Eq {
                    path: path("mode"),
                    value: GuardValue::string("prod"),
                }],
            ],
        }])
    );
}

#[test]
fn contract_guard_stack_dedupes_projected_guards() {
    let predicate = Predicate::from(Guard::Truthy {
        path: path("enabled"),
    });

    sim_assert_eq!(
        have: Predicate::contract_guard_stack(&[predicate.clone(), predicate]),
        want: vec![Guard::Truthy {
            path: path("enabled")
        }]
    );
}

#[test]
fn approximate_predicate_keeps_an_opaque_complement_without_becoming_a_guard() {
    let predicate =
        Predicate::approximate("condition-1", ["version".to_string()].into_iter().collect());

    sim_assert_eq!(
        have: predicate.negated(),
        want: Predicate::Not(Box::new(predicate.clone()))
    );
    sim_assert_eq!(have: predicate.contract_guards(), want: None);
    assert!(predicate.contains_approximation());
}

#[test]
fn inexact_conjunction_abstains_as_a_whole() {
    let predicate = Predicate::And(vec![
        Predicate::truthy_path("enabled"),
        Predicate::approximate("opaque", ["mode".to_string()].into_iter().collect()),
    ]);

    sim_assert_eq!(have: predicate.contract_guards(), want: None);
}

#[test]
fn boolean_normalization_absorbs_a_repeated_positive_arm() {
    let selected = Predicate::truthy_path("selected");
    let fallback = Predicate::truthy_path("fallback");
    let predicate = Predicate::And(vec![
        selected.clone(),
        Predicate::Or(vec![selected.clone().negated(), fallback.clone()]),
    ]);

    sim_assert_eq!(
        have: predicate.normalize_boolean(),
        want: Predicate::And(vec![fallback, selected])
    );
}

#[test]
fn boolean_normalization_absorbs_a_repeated_negative_arm() {
    let selected = Predicate::truthy_path("selected");
    let fallback = Predicate::truthy_path("fallback");
    let predicate = Predicate::Or(vec![
        selected.clone(),
        Predicate::And(vec![selected.negated(), fallback.clone()]),
    ]);

    sim_assert_eq!(
        have: predicate.normalize_boolean(),
        want: Predicate::Or(vec![fallback, Predicate::truthy_path("selected")])
    );
}

#[test]
fn boolean_normalization_collapses_complementary_branch_outputs() {
    let selected = Predicate::truthy_path("selected");
    let branch = Predicate::truthy_path("branch");
    let predicate = Predicate::Or(vec![
        Predicate::And(vec![selected.clone(), branch.clone()]),
        Predicate::And(vec![selected.clone(), branch.negated()]),
    ]);

    sim_assert_eq!(have: predicate.normalize_boolean(), want: selected);
}

#[test]
fn boolean_normalization_canonicalizes_atomic_negative_guards() {
    let selected = Guard::Eq {
        path: path("mode"),
        value: GuardValue::string("selected"),
    };
    let excluded = Guard::NotEq {
        path: path("mode"),
        value: GuardValue::string("selected"),
    };

    sim_assert_eq!(
        have: Predicate::And(vec![
            Predicate::from(selected),
            Predicate::from(excluded)
        ])
        .normalize_boolean(),
        want: Predicate::False
    );
}

#[test]
fn boolean_normalization_keeps_approximate_formulas_opaque() {
    let approximate = Predicate::approximate_with_sound_predicate(
        "partial",
        ["selected".to_string()].into_iter().collect(),
        Predicate::truthy_path("selected"),
    );
    let predicate = Predicate::Or(vec![approximate, Predicate::truthy_path("fallback")]);

    sim_assert_eq!(
        have: predicate.clone().normalize_boolean(),
        want: predicate
    );
}

#[test]
fn boolean_normalization_drops_an_approximation_implied_by_its_sound_subset() {
    let selected = Predicate::truthy_path("selected");
    let approximate = Predicate::approximate_with_sound_predicate(
        "partial",
        ["fallback".to_string(), "selected".to_string()]
            .into_iter()
            .collect(),
        Predicate::Or(vec![Predicate::truthy_path("fallback"), selected.clone()]),
    );

    sim_assert_eq!(
        have: Predicate::And(vec![approximate, selected.clone()]).normalize_boolean(),
        want: selected
    );
}

#[test]
fn boolean_normalization_keeps_an_unproven_approximate_conjunct() {
    let selected = Predicate::truthy_path("selected");
    let approximate = Predicate::approximate_with_sound_predicate(
        "partial",
        ["fallback".to_string()].into_iter().collect(),
        Predicate::truthy_path("fallback"),
    );
    let predicate = Predicate::And(vec![approximate, selected]);

    sim_assert_eq!(
        have: predicate.clone().normalize_boolean(),
        want: predicate
    );
}

#[test]
fn exact_implication_recognizes_a_selected_disjunction_arm() {
    let selected = Predicate::truthy_path("selected");
    let fallback = Predicate::truthy_path("fallback");

    assert!(selected.exactly_implies(&Predicate::Or(vec![selected.clone(), fallback])));
}

#[test]
fn exact_implication_abstains_for_opaque_approximations() {
    let approximate =
        Predicate::approximate("opaque", ["selected".to_string()].into_iter().collect());

    assert!(!approximate.exactly_implies(&approximate));
}

fn recursive_syntax_size(predicate: &Predicate) -> usize {
    match predicate.kind() {
        super::PredicateKind::Not(inner) => 1 + recursive_syntax_size(inner),
        super::PredicateKind::And(parts) | super::PredicateKind::Or(parts) => {
            1 + parts.iter().map(recursive_syntax_size).sum::<usize>()
        }
        super::PredicateKind::Approximate {
            marker: _,
            paths: _,
            role: _,
            sound_subset,
        } => 1 + sound_subset.map_or(0, recursive_syntax_size),
        super::PredicateKind::True
        | super::PredicateKind::False
        | super::PredicateKind::Guard(_) => 1,
    }
}

#[test]
fn predicate_syntax_size_counts_occurrences_and_approximation_subsets() {
    let shared = Predicate::Not(Box::new(Predicate::truthy_path("shared")));
    let approximate = Predicate::Approximate(
        "opaque".to_owned(),
        BTreeSet::new(),
        crate::ApproximationRole::Control,
        Some(Box::new(shared.clone())),
    );
    for predicate in [
        Predicate::True,
        Predicate::False,
        Predicate::And(Vec::new()),
        Predicate::Or(Vec::new()),
        Predicate::And(vec![shared.clone(), shared.clone()]),
        Predicate::Or(vec![shared, approximate]),
    ] {
        // A shared child occupies syntax in each arm; pointer uniqueness is not the bound.
        sim_assert_eq!(have: predicate.syntax_size(), want: recursive_syntax_size(&predicate));
    }
}

#[test]
fn predicate_syntax_size_saturates_without_unfolding_shared_children() {
    let mut predicate = Predicate::truthy_path("shared");
    for _ in 0..usize::BITS {
        predicate = Predicate::And(vec![predicate.clone(), predicate]);
    }
    sim_assert_eq!(have: predicate.syntax_size(), want: usize::MAX);
}

#[test]
fn path_collection_preserves_sets_across_deep_shared_boolean_graphs() {
    let mut predicate = Predicate::truthy_path("seed");
    let mut conditional = crate::ConditionalGuard::Truthy { path: path("seed") };
    let mut expected = BTreeSet::from([path("seed")]);
    for depth in 0..24 {
        let extra = format!("branch{depth}");
        expected.insert(path(&extra));
        predicate = Predicate::And(vec![
            Predicate::truthy_path(extra.clone()),
            Predicate::Or(vec![predicate.clone(), predicate.negated()]),
        ]);
        conditional = crate::ConditionalGuard::AllOf(
            vec![
                crate::ConditionalGuard::Truthy { path: path(&extra) },
                crate::ConditionalGuard::AnyOf(
                    vec![
                        conditional.clone(),
                        crate::ConditionalGuard::Not(std::sync::Arc::new(conditional)),
                    ]
                    .into(),
                ),
            ]
            .into(),
        );
    }
    sim_assert_eq!(have: predicate.value_paths(), want: expected.clone());
    sim_assert_eq!(have: conditional.value_paths(), want: expected);
    let approximate = Predicate::Approximate(
        "opaque".to_owned(),
        BTreeSet::from([path("visible")]),
        crate::ApproximationRole::Control,
        Some(Box::new(predicate)),
    );
    sim_assert_eq!(have: approximate.value_paths(), want: BTreeSet::from([path("visible")]));
}

#[test]
fn conditional_guard_hash_eq_and_ord_memoize_deep_shared_graphs() {
    use std::hash::{DefaultHasher, Hash as _, Hasher as _};
    let build = || {
        let mut guard = crate::ConditionalGuard::Truthy { path: path("seed") };
        for depth in 0..40 {
            let extra = format!("branch{depth}");
            guard = crate::ConditionalGuard::AllOf(
                vec![
                    crate::ConditionalGuard::Truthy { path: path(&extra) },
                    crate::ConditionalGuard::AnyOf(
                        vec![
                            guard.clone(),
                            crate::ConditionalGuard::Not(std::sync::Arc::new(guard)),
                        ]
                        .into(),
                    ),
                ]
                .into(),
            );
        }
        guard
    };
    let left = build();
    let right = build();
    let hash_of = |guard: &crate::ConditionalGuard| {
        let mut hasher = DefaultHasher::new();
        guard.hash(&mut hasher);
        hasher.finish()
    };
    sim_assert_eq!(have: left == right, want: true);
    sim_assert_eq!(have: left.cmp(&right), want: std::cmp::Ordering::Equal);
    sim_assert_eq!(have: hash_of(&left), want: hash_of(&right));
}

#[test]
fn values_path_interned_ordering_and_roundtrips_match_encoded_bytes() {
    let cases = [
        ValuesPath::default(),
        ValuesPath::parse("a"),
        ValuesPath::parse("a.b"),
        ValuesPath::parse("ab"),
        ValuesPath::parse("01234567"),
        ValuesPath::parse("012345678"),
        ValuesPath::parse("0123456789abcdef"),
        ValuesPath::parse("0123456789abcdef0"),
        ValuesPath::parse("0123456789abcdef1"),
        ValuesPath::parse("a.*.b"),
        ValuesPath::parse("a.\\*.b"),
        ValuesPath::parse("a.b\\.c.d"),
        ValuesPath::parse("a..b"),
        ValuesPath::from_segments(["a\0b", "c"]),
        ValuesPath::from_segments(["a\0", "c"]),
        ValuesPath::from_segments(["a"]),
    ];
    for left in &cases {
        let mut pushed = left.clone();
        pushed.push("leaf");
        sim_assert_eq!(have: pushed.parent().as_ref(), want: Some(left));
        sim_assert_eq!(
            have: ValuesPath::parse(&pushed.encode()),
            want: pushed
        );
        for right in &cases {
            sim_assert_eq!(
                have: left.cmp(right),
                want: left.encode().cmp(&right.encode())
            );
            sim_assert_eq!(
                have: left == right,
                want: left.encode() == right.encode()
            );
        }
    }
}
