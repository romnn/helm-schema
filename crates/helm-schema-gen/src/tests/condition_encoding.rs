use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use color_eyre::eyre::{self, OptionExt as _};
use helm_schema_core::{
    CollectionDomain, CollectionQuantifier, ConditionalGuard, Guard, GuardValue,
    RequirementConditionBuilder, ValuePattern, ValuesPath,
};
use serde_json::{Value, json};
use test_util::prelude::sim_assert_eq;

use crate::condition_encoding::{
    AbsenceDefaults, ConditionFragmentCache, ConditionPolarity, evaluate_guard_set_on_values,
};
use crate::schema_node::SchemaNode;
use crate::schema_tree::TypePartitionMemo;

pub(super) fn build_condition_clauses(
    guards: &[ConditionalGuard],
    ancestor_segments: &[String],
    values_yaml_doc: &serde_yaml::Value,
    absence: AbsenceDefaults<'_>,
    polarity: ConditionPolarity,
) -> Vec<crate::schema_node::SchemaNode> {
    fragments(
        &mut ConditionFragmentCache::default(),
        guards,
        ancestor_segments,
        values_yaml_doc,
        absence,
        polarity,
    )
}

/// The fragments of the guards this polarity can state, each encoded on its own.
pub(super) fn fragments(
    cache: &mut ConditionFragmentCache,
    guards: &[ConditionalGuard],
    ancestor: &[String],
    values: &serde_yaml::Value,
    absence: AbsenceDefaults<'_>,
    polarity: ConditionPolarity,
) -> Vec<SchemaNode> {
    guards
        .iter()
        .filter_map(|guard| cache.fragment(guard, ancestor, values, absence, polarity))
        .collect()
}

/// Only a merge that runs after coalescing can fill an empty map again, so the refill document is
/// part of a cached fragment's identity, and only the necessary condition admits the empty map.
#[test]
fn condition_cache_separates_refill_documents() -> eyre::Result<()> {
    let empty = serde_yaml::from_str("feature: {}")?;
    let filled = serde_yaml::from_str("feature: {enabled: true}")?;
    let dependency_roots = BTreeSet::new();
    let guards = [ConditionalGuard::Truthy {
        path: ValuesPath::parse("feature"),
    }];
    let mut cache = ConditionFragmentCache::new();
    let mut encode = |runtime_defaults, polarity| {
        let absence = AbsenceDefaults {
            runtime_defaults,
            dependency_refill: &empty,
            dependency_roots: &dependency_roots,
        };
        let cached = fragments(&mut cache, &guards, &[], &filled, absence, polarity);
        let fresh = build_condition_clauses(&guards, &[], &filled, absence, polarity);
        sim_assert_eq!(have: &cached, want: &fresh);
        cached
    };
    let base = encode(&empty, ConditionPolarity::Necessary);
    let refilled = encode(&filled, ConditionPolarity::Necessary);
    let sufficient = encode(&empty, ConditionPolarity::Sufficient);
    sim_assert_eq!(have: &base, want: &sufficient);
    eyre::ensure!(
        base != refilled,
        "a refill document must produce its own necessary condition"
    );
    Ok(())
}

/// Every form of a guard on `subject` and `other` below `scope`, beside one no condition can state.
fn leaf_guards(scope: &str) -> Vec<ConditionalGuard> {
    let subject = ValuesPath::parse(&format!("{scope}subject"));
    vec![
        // `Absent` counts a present null as absent, and the evaluator does not, so it reads a path
        // that is never null here.
        ConditionalGuard::Absent {
            path: ValuesPath::parse(&format!("{scope}other")),
        },
        ConditionalGuard::Truthy {
            path: subject.clone(),
        },
        ConditionalGuard::Eq {
            path: subject.clone(),
            value: GuardValue::Null,
        },
        ConditionalGuard::NotEq {
            path: subject.clone(),
            value: GuardValue::String("a".to_owned()),
        },
        ConditionalGuard::TypeIs {
            path: subject.clone(),
            schema_type: "object".to_owned(),
        },
        ConditionalGuard::HasKey {
            path: subject.clone(),
            key: "a".to_owned(),
        },
        ConditionalGuard::MatchesPattern {
            path: subject.clone(),
            pattern: "^a$".to_owned(),
        },
        ConditionalGuard::MatchesPattern {
            path: subject.clone(),
            pattern: "[".to_owned(),
        },
        ConditionalGuard::CollectionPattern {
            path: subject.clone(),
            domain: CollectionDomain::ObjectKeys,
            quantifier: CollectionQuantifier::All,
            pattern: "^a$".to_owned(),
        },
        ConditionalGuard::MatchesValue {
            path: subject,
            pattern: ValuePattern::Array {
                prefix: vec![ValuePattern::Any],
                items: Some(Box::new(ValuePattern::Scalar)),
            }
            .into(),
        },
    ]
}

fn decision_guard() -> eyre::Result<ConditionalGuard> {
    let atom = helm_schema_core::RequirementAtom::Value(Guard::Truthy {
        path: ValuesPath::parse("subject"),
    });
    let atoms = [atom.clone()];
    let mut work = 16_384;
    let mut bdd = helm_schema_core::RequirementBdd::new(&atoms, &mut work)
        .ok_or_eyre("decision inventory")?;
    let root = bdd.atom(&atom).ok_or_eyre("decision atom")?;
    bdd.finish(root).ok_or_eyre("decision export")
}

/// The guards alone, negated, and inside each junction of two.
fn guard_forms(leaves: &[ConditionalGuard]) -> Vec<ConditionalGuard> {
    let negated = |guard: &ConditionalGuard| ConditionalGuard::Not(Arc::new(guard.clone()));
    let mut guards = vec![
        ConditionalGuard::AllOf(Vec::new().into()),
        ConditionalGuard::AnyOf(Vec::new().into()),
    ];
    for left in leaves {
        guards.extend([left.clone(), negated(left), negated(&negated(left))]);
        for right in leaves {
            for (left, right) in [
                (left.clone(), right.clone()),
                (negated(left), right.clone()),
                (negated(left), negated(right)),
            ] {
                let all = ConditionalGuard::AllOf(vec![left.clone(), right.clone()].into());
                let any = ConditionalGuard::AnyOf(vec![left, right].into());
                guards.extend([negated(&all), negated(&any), all, any]);
            }
        }
    }
    guards
}

/// Every kind of `subject`, empty and not, beside a present or missing `other`.
fn guarded_documents() -> Vec<Value> {
    vec![
        json!({}),
        json!({"subject": null}),
        json!({"subject": {}}),
        json!({"subject": {"a": 1}}),
        json!({"subject": []}),
        json!({"subject": ["b"]}),
        json!({"subject": "a"}),
        json!({"subject": "["}),
        json!({"subject": ""}),
        json!({"subject": 0}),
        json!({"subject": true}),
        json!({"subject": true, "other": 1}),
        json!({"other": 1}),
    ]
}

/// A sufficient fragment holds only where its guard does, and a guard holds only where its
/// necessary fragment does. A part without an encoding never turns into a weaker condition.
#[test]
fn fragments_err_only_the_way_their_polarity_allows() -> eyre::Result<()> {
    let defaults = serde_yaml::from_str("subject: {enabled: true}")?;
    let empty = serde_yaml::Value::Null;
    let roots = BTreeSet::new();
    let absence = AbsenceDefaults {
        runtime_defaults: &empty,
        dependency_refill: &empty,
        dependency_roots: &roots,
    };
    let mut stated = [0_usize; 3];
    let documents = guarded_documents();
    let mut leaves = leaf_guards("");
    leaves.push(decision_guard()?);
    for guard in guard_forms(&leaves) {
        for (index, polarity) in [
            ConditionPolarity::Sufficient,
            ConditionPolarity::Necessary,
            ConditionPolarity::Exact,
        ]
        .into_iter()
        .enumerate()
        {
            let mut cache = test_truthy_cache();
            let Some(fragment) = cache.fragment(&guard, &[], &defaults, absence, polarity) else {
                continue;
            };
            stated[index] += 1;
            let validator = fragment_validator(&cache, fragment)?;
            for document in &documents {
                let values = serde_yaml::to_value(document)?;
                // An unreadable pattern leaves the guard's truth open.
                let Some(holds) = evaluate_guard_set_on_values([&guard], &values) else {
                    continue;
                };
                let fragment_holds = validator.is_valid(document);
                let allowed = match polarity {
                    ConditionPolarity::Sufficient => !fragment_holds || holds,
                    ConditionPolarity::Necessary => !holds || fragment_holds,
                    ConditionPolarity::Exact => fragment_holds == holds,
                };
                assert!(allowed, "{polarity:?} {guard:?} on {document}");
            }
        }
    }
    assert!(stated.iter().all(|stated| *stated > 100), "{stated:?}");
    Ok(())
}

/// A fragment scoped to one member states a guard whenever a document of its own could, and holds on
/// the same members. A decision about a member has lost the member's prefix before it gets here.
#[test]
fn a_member_states_its_guards_as_a_document_does() -> eyre::Result<()> {
    let empty = serde_yaml::Value::Null;
    let roots = BTreeSet::new();
    let absence = AbsenceDefaults {
        runtime_defaults: &empty,
        dependency_refill: &empty,
        dependency_roots: &roots,
    };
    let documents = guarded_documents();
    let member = ["sets".to_owned(), "*".to_owned()];
    let own = guard_forms(&leaf_guards(""));
    let scoped = guard_forms(&leaf_guards("sets.*."));
    for (own, scoped) in own.iter().zip(&scoped) {
        for polarity in [
            ConditionPolarity::Sufficient,
            ConditionPolarity::Necessary,
            ConditionPolarity::Exact,
        ] {
            let holds = |guard, ancestor: &[String]| -> eyre::Result<Option<Vec<bool>>> {
                let mut cache = test_truthy_cache();
                let Some(fragment) = cache.fragment(guard, ancestor, &empty, absence, polarity)
                else {
                    return Ok(None);
                };
                let validator = fragment_validator(&cache, fragment)?;
                Ok(Some(
                    documents
                        .iter()
                        .map(|doc| validator.is_valid(doc))
                        .collect(),
                ))
            };
            sim_assert_eq!(have: holds(scoped, &member)?, want: holds(own, &[])?, "{polarity:?} {own:?}");
        }
    }
    Ok(())
}

/// An inexact projection holds on fewer documents than the execution it was taken from, so its
/// absence says nothing.
#[test]
fn an_inexact_projection_is_only_sufficient() -> eyre::Result<()> {
    // Outside a member no condition states the second guard, and the projection keeps the first.
    let atoms = ["subject", "sets.*.subject"].map(|path| {
        helm_schema_core::RequirementAtom::Value(Guard::Truthy {
            path: ValuesPath::parse(path),
        })
    });
    let [first, second] = &atoms;
    let mut work = 16_384;
    let mut bdd = helm_schema_core::RequirementBdd::new(&atoms, &mut work)
        .ok_or_eyre("decision inventory")?;
    let first = bdd.atom(first).ok_or_eyre("first atom")?;
    let second = bdd.atom(second).ok_or_eyre("second atom")?;
    let either = bdd.or(first, second).ok_or_eyre("either atom")?;
    let decision = bdd.finish(either).ok_or_eyre("decision export")?;
    let mut builder = RequirementConditionBuilder::default();
    let gate = builder.guard(flag_guard("subject"));
    let requirement = ConditionalGuard::Requirement(builder.freeze().root(gate, false));
    let empty = serde_yaml::Value::Null;
    let roots = BTreeSet::new();
    let absence = AbsenceDefaults {
        runtime_defaults: &empty,
        dependency_refill: &empty,
        dependency_roots: &roots,
    };
    for guard in [decision, requirement] {
        let stated = |guard: &ConditionalGuard| {
            [
                ConditionPolarity::Sufficient,
                ConditionPolarity::Necessary,
                ConditionPolarity::Exact,
            ]
            .map(|polarity| {
                test_truthy_cache()
                    .fragment(guard, &[], &empty, absence, polarity)
                    .is_some()
            })
        };
        sim_assert_eq!(have: stated(&guard), want: [true, false, false], "{guard:?}");
        let negated = ConditionalGuard::Not(Arc::new(guard));
        sim_assert_eq!(have: stated(&negated), want: [false, true, false], "{negated:?}");
    }
    Ok(())
}

fn fragment_validator(
    cache: &ConditionFragmentCache,
    fragment: SchemaNode,
) -> eyre::Result<jsonschema::Validator> {
    Ok(jsonschema::validator_for(&json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": cache.definitions,
        "allOf": [fragment.into_value()],
    }))?)
}

struct CollectionCase {
    all_guard: Guard,
    any_guard: Guard,
    wrong_kind: Value,
    all_schema: Value,
    any_schema: Value,
    samples: Vec<CollectionSample>,
}

struct CollectionSample {
    value: Value,
    all: bool,
    any: bool,
}

#[test]
fn collection_pattern_quantifiers_are_exact_in_both_polarities() -> eyre::Result<()> {
    for case in [
        array_collection_case(),
        object_values_collection_case(),
        object_keys_collection_case(),
    ] {
        check_collection_case(case)?;
    }
    Ok(())
}

fn array_collection_case() -> CollectionCase {
    let member = json!({"type": "string", "pattern": "^a$"});
    CollectionCase {
        all_guard: Guard::MatchesValue {
            path: ValuesPath::parse("subject"),
            pattern: ValuePattern::Array {
                prefix: vec![],
                items: Some(Box::new(ValuePattern::String {
                    pattern: "^a$".to_owned(),
                })),
            }
            .into(),
        },
        any_guard: Guard::MatchesValue {
            path: ValuesPath::parse("subject"),
            pattern: ValuePattern::Contains(Box::new(ValuePattern::String {
                pattern: "^a$".to_owned(),
            }))
            .into(),
        },
        wrong_kind: json!({}),
        all_schema: json!({"type": "array", "items": member}),
        any_schema: json!({"type": "array", "contains": member}),
        samples: vec![
            CollectionSample {
                value: json!([]),
                all: true,
                any: false,
            },
            CollectionSample {
                value: json!(["a"]),
                all: true,
                any: true,
            },
            CollectionSample {
                value: json!(["a", "b"]),
                all: false,
                any: true,
            },
            CollectionSample {
                value: json!(["b"]),
                all: false,
                any: false,
            },
            CollectionSample {
                value: json!(["a", 1]),
                all: false,
                any: true,
            },
            CollectionSample {
                value: json!([1]),
                all: false,
                any: false,
            },
        ],
    }
}

fn object_values_collection_case() -> CollectionCase {
    let member = json!({"type": "string", "pattern": "^a$"});
    CollectionCase {
        all_guard: Guard::CollectionPattern {
            path: ValuesPath::parse("subject"),
            domain: CollectionDomain::ObjectValues,
            quantifier: CollectionQuantifier::All,
            pattern: "^a$".to_owned(),
        },
        any_guard: Guard::CollectionPattern {
            path: ValuesPath::parse("subject"),
            domain: CollectionDomain::ObjectValues,
            quantifier: CollectionQuantifier::Any,
            pattern: "^a$".to_owned(),
        },
        wrong_kind: json!([]),
        all_schema: json!({"type": "object", "additionalProperties": member}),
        any_schema: json!({"type": "object", "not": {"additionalProperties": {"not": member}}}),
        samples: vec![
            CollectionSample {
                value: json!({}),
                all: true,
                any: false,
            },
            CollectionSample {
                value: json!({"x": "a"}),
                all: true,
                any: true,
            },
            CollectionSample {
                value: json!({"x": "a", "y": "b"}),
                all: false,
                any: true,
            },
            CollectionSample {
                value: json!({"x": "b"}),
                all: false,
                any: false,
            },
            CollectionSample {
                value: json!({"x": "a", "y": 1}),
                all: false,
                any: true,
            },
            CollectionSample {
                value: json!({"x": 1}),
                all: false,
                any: false,
            },
        ],
    }
}

fn object_keys_collection_case() -> CollectionCase {
    let member = json!({"type": "string", "pattern": "^a$"});
    CollectionCase {
        all_guard: Guard::CollectionPattern {
            path: ValuesPath::parse("subject"),
            domain: CollectionDomain::ObjectKeys,
            quantifier: CollectionQuantifier::All,
            pattern: "^a$".to_owned(),
        },
        any_guard: Guard::CollectionPattern {
            path: ValuesPath::parse("subject"),
            domain: CollectionDomain::ObjectKeys,
            quantifier: CollectionQuantifier::Any,
            pattern: "^a$".to_owned(),
        },
        wrong_kind: json!([]),
        all_schema: json!({"type": "object", "propertyNames": member}),
        any_schema: json!({"type": "object", "not": {"propertyNames": {"not": member}}}),
        samples: vec![
            CollectionSample {
                value: json!({}),
                all: true,
                any: false,
            },
            CollectionSample {
                value: json!({"a": 1}),
                all: true,
                any: true,
            },
            CollectionSample {
                value: json!({"a": null, "b": "a"}),
                all: false,
                any: true,
            },
            CollectionSample {
                value: json!({"b": "a"}),
                all: false,
                any: false,
            },
        ],
    }
}

fn check_collection_case(case: CollectionCase) -> eyre::Result<()> {
    let absent = serde_yaml::Value::Null;
    let dependency_roots = BTreeSet::new();
    let absence = AbsenceDefaults {
        runtime_defaults: &absent,
        dependency_refill: &absent,
        dependency_roots: &dependency_roots,
    };
    let CollectionCase {
        all_guard,
        any_guard,
        wrong_kind,
        all_schema,
        any_schema,
        samples,
    } = case;
    for (quantifier, core_guard) in [
        (CollectionQuantifier::All, all_guard),
        (CollectionQuantifier::Any, any_guard),
    ] {
        let guard = ConditionalGuard::try_from(&core_guard)
            .map_err(|()| eyre::eyre!("collection guard conversion failed"))?;
        sim_assert_eq!(have: guard.predicate(), want: helm_schema_core::Predicate::from(core_guard));
        let leaf = match quantifier {
            CollectionQuantifier::All => &all_schema,
            CollectionQuantifier::Any => &any_schema,
        };
        let expected =
            json!({"type": "object", "required": ["subject"], "properties": {"subject": leaf}});
        for polarity in [ConditionPolarity::Sufficient, ConditionPolarity::Necessary] {
            for negated in [false, true] {
                let guard = if negated {
                    ConditionalGuard::Not(std::sync::Arc::new(guard.clone()))
                } else {
                    guard.clone()
                };
                let fragments = build_condition_clauses(&[guard], &[], &absent, absence, polarity);
                let actual = fragments
                    .first()
                    .ok_or_eyre("missing collection condition")?
                    .clone()
                    .into_value();
                sim_assert_eq!(have: fragments.len(), want: 1);
                sim_assert_eq!(have: &actual, want: &if negated { json!({"not": expected}) } else { expected.clone() });
                let validator = jsonschema::validator_for(&actual)?;
                for CollectionSample { value, all, any } in &samples {
                    let matches = match quantifier {
                        CollectionQuantifier::All => *all,
                        CollectionQuantifier::Any => *any,
                    };
                    sim_assert_eq!(have: validator.is_valid(&json!({"subject": value})), want: matches != negated);
                }
                // Presence and collection type remain required even for a vacuous universal.
                for value in [
                    json!({}),
                    json!({"subject": null}),
                    json!({"subject": "a"}),
                    json!({"subject": false}),
                ] {
                    sim_assert_eq!(have: validator.is_valid(&value), want: negated);
                }
                sim_assert_eq!(have: validator.is_valid(&json!({"subject": wrong_kind})), want: negated);
            }
        }
    }
    Ok(())
}

#[test]
fn collection_pattern_guards_keep_their_domain_and_quantifier_when_paths_change() {
    let guard = ConditionalGuard::CollectionPattern {
        path: ValuesPath::parse("before"),
        domain: CollectionDomain::ObjectKeys,
        quantifier: CollectionQuantifier::Any,
        pattern: "^a$".to_owned(),
    };
    sim_assert_eq!(have: guard.predicate().map_value_paths(&mut |_| ValuesPath::parse("after")), want: ConditionalGuard::CollectionPattern {
        path: ValuesPath::parse("after"), domain: CollectionDomain::ObjectKeys,
        quantifier: CollectionQuantifier::Any, pattern: "^a$".to_owned(),
    }.predicate());
    sim_assert_eq!(have: guard.map_value_paths(&mut |_| ValuesPath::parse("after")), want: ConditionalGuard::CollectionPattern {
        path: ValuesPath::parse("after"), domain: CollectionDomain::ObjectKeys,
        quantifier: CollectionQuantifier::Any, pattern: "^a$".to_owned(),
    });
}

#[test]
fn collection_pattern_quantifiers_abstain_on_current_member_paths() {
    let absent = serde_yaml::Value::Null;
    let dependency_roots = BTreeSet::new();
    let absence = AbsenceDefaults {
        runtime_defaults: &absent,
        dependency_refill: &absent,
        dependency_roots: &dependency_roots,
    };
    let array_guard = ConditionalGuard::MatchesValue {
        path: ValuesPath::parse("subject.*.member"),
        pattern: ValuePattern::Array {
            prefix: vec![],
            items: Some(Box::new(ValuePattern::String {
                pattern: "^a$".to_owned(),
            })),
        }
        .into(),
    };
    let object_guard = ConditionalGuard::CollectionPattern {
        path: ValuesPath::parse("subject.*.member"),
        domain: CollectionDomain::ObjectValues,
        quantifier: CollectionQuantifier::All,
        pattern: "^a$".to_owned(),
    };
    for guard in [array_guard, object_guard].into_iter().flat_map(|guard| {
        [
            guard.clone(),
            ConditionalGuard::Not(std::sync::Arc::new(guard)),
        ]
    }) {
        for polarity in [ConditionPolarity::Sufficient, ConditionPolarity::Necessary] {
            sim_assert_eq!(have: build_condition_clauses(std::slice::from_ref(&guard), &[], &absent, absence, polarity), want: vec![]);
        }
    }
}

struct ValuePatternSample {
    value: Value,
    expected: bool,
}

#[test]
fn value_patterns_preserve_order_and_nested_arrays() -> eyre::Result<()> {
    let bad = ValuePattern::String {
        pattern: "^bad$".to_owned(),
    };
    let pattern = ValuePattern::Array {
        prefix: vec![
            ValuePattern::String {
                pattern: "^safe$".to_owned(),
            },
            ValuePattern::AnyOf(vec![
                bad.clone(),
                ValuePattern::Array {
                    prefix: vec![bad],
                    items: None,
                },
            ]),
        ],
        items: None,
    };
    let bad = string_pattern_schema("^bad$");
    check_value_pattern(
        &pattern,
        &json!({
            "type": "array", "minItems": 2, "additionalItems": false,
            "items": [
                string_pattern_schema("^safe$"),
                {"anyOf": [bad, {"type": "array", "minItems": 1, "items": [bad], "additionalItems": false}]},
            ],
        }),
        &[
            ValuePatternSample {
                value: json!(["safe", "bad"]),
                expected: true,
            },
            ValuePatternSample {
                value: json!(["bad", "safe"]),
                expected: false,
            },
            ValuePatternSample {
                value: json!(["safe", ["bad"]]),
                expected: true,
            },
            ValuePatternSample {
                value: json!([["bad"], "safe"]),
                expected: false,
            },
            ValuePatternSample {
                value: json!(["safe"]),
                expected: false,
            },
            ValuePatternSample {
                value: json!(["safe", "bad", "extra"]),
                expected: false,
            },
            ValuePatternSample {
                value: json!(["safe", ["bad", "extra"]]),
                expected: false,
            },
            ValuePatternSample {
                value: json!([null, "bad"]),
                expected: false,
            },
        ],
    )
}

#[test]
fn value_patterns_test_remaining_items_after_the_required_prefix() -> eyre::Result<()> {
    let pattern = ValuePattern::Array {
        prefix: vec![ValuePattern::String {
            pattern: "^first$".to_owned(),
        }],
        items: Some(Box::new(ValuePattern::AnyOf(vec![
            ValuePattern::String {
                pattern: "^tail$".to_owned(),
            },
            ValuePattern::Array {
                prefix: vec![],
                items: None,
            },
        ]))),
    };
    check_value_pattern(
        &pattern,
        &json!({
            "type": "array", "minItems": 1,
            "items": [string_pattern_schema("^first$")],
            "additionalItems": {"anyOf": [
                string_pattern_schema("^tail$"), {"type": "array", "maxItems": 0},
            ]},
        }),
        &[
            ValuePatternSample {
                value: json!(["first"]),
                expected: true,
            },
            ValuePatternSample {
                value: json!(["first", "tail", []]),
                expected: true,
            },
            ValuePatternSample {
                value: json!(["first", ["tail"]]),
                expected: false,
            },
            ValuePatternSample {
                value: json!([]),
                expected: false,
            },
            ValuePatternSample {
                value: json!(["tail", "first"]),
                expected: false,
            },
            ValuePatternSample {
                value: json!([1]),
                expected: false,
            },
            ValuePatternSample {
                value: json!(["first", false]),
                expected: false,
            },
        ],
    )
}

#[test]
fn value_patterns_empty_prefix_and_empty_union_use_valid_draft07_schemas() -> eyre::Result<()> {
    check_value_pattern(
        &ValuePattern::Array {
            prefix: vec![],
            items: None,
        },
        &json!({"type": "array", "maxItems": 0}),
        &[
            ValuePatternSample {
                value: json!([]),
                expected: true,
            },
            ValuePatternSample {
                value: json!(["x"]),
                expected: false,
            },
        ],
    )?;
    check_value_pattern(
        &ValuePattern::Array {
            prefix: vec![],
            items: Some(Box::new(ValuePattern::Any)),
        },
        &json!({"type": "array", "items": true}),
        &[
            ValuePatternSample {
                value: json!([]),
                expected: true,
            },
            ValuePatternSample {
                value: json!([null, {}, false]),
                expected: true,
            },
        ],
    )?;
    check_value_pattern(
        &ValuePattern::AnyOf(vec![]),
        &json!(false),
        &[
            ValuePatternSample {
                value: json!([]),
                expected: false,
            },
            ValuePatternSample {
                value: json!([null]),
                expected: false,
            },
        ],
    )
}

fn check_value_pattern(
    pattern: &ValuePattern,
    leaf: &Value,
    samples: &[ValuePatternSample],
) -> eyre::Result<()> {
    let guard = ConditionalGuard::MatchesValue {
        path: ValuesPath::parse("subject"),
        pattern: pattern.clone().into(),
    };
    sim_assert_eq!(have: ConditionalGuard::try_from(&Guard::MatchesValue { path: ValuesPath::parse("subject"), pattern: pattern.clone().into() }), want: Ok(guard.clone()));
    let absent = serde_yaml::Value::Null;
    let dependency_roots = BTreeSet::new();
    let absence = AbsenceDefaults {
        runtime_defaults: &absent,
        dependency_refill: &absent,
        dependency_roots: &dependency_roots,
    };
    let expected =
        &json!({"type": "object", "required": ["subject"], "properties": {"subject": leaf}});
    for polarity in [ConditionPolarity::Sufficient, ConditionPolarity::Necessary] {
        for negated in [false, true] {
            let guard = if negated {
                ConditionalGuard::Not(std::sync::Arc::new(guard.clone()))
            } else {
                guard.clone()
            };
            let fragments = build_condition_clauses(&[guard], &[], &absent, absence, polarity);
            let actual = fragments
                .first()
                .ok_or_eyre("missing structural value condition")?
                .clone()
                .into_value();
            sim_assert_eq!(have: fragments.len(), want: 1);
            sim_assert_eq!(have: &actual, want: &if negated { json!({"not": expected}) } else { expected.clone() });
            let validator = jsonschema::options()
                .with_draft(jsonschema::Draft::Draft7)
                .build(&actual)?;
            for ValuePatternSample { value, expected } in samples {
                sim_assert_eq!(have: pattern.matches(value), want: Some(*expected));
                sim_assert_eq!(have: validator.is_valid(&json!({"subject": value})), want: *expected != negated);
            }
            sim_assert_eq!(have: validator.is_valid(&json!({})), want: negated);
        }
    }
    Ok(())
}

fn string_pattern_schema(pattern: &str) -> Value {
    json!({"type": "string", "pattern": pattern})
}

#[test]
fn value_patterns_require_the_printed_field_and_leave_other_fields_free() -> eyre::Result<()> {
    check_value_pattern(
        &ValuePattern::Field {
            key: "name".to_owned(),
            value: Box::new(ValuePattern::String {
                pattern: "^disk$".to_owned(),
            }),
        },
        &json!({
            "type": "object",
            "required": ["name"],
            "properties": {"name": string_pattern_schema("^disk$")}
        }),
        &[
            ValuePatternSample {
                value: json!({"name": "disk", "extra": []}),
                expected: true,
            },
            ValuePatternSample {
                value: json!({"name": "disk\n"}),
                expected: false,
            },
            ValuePatternSample {
                value: json!({"name": null}),
                expected: false,
            },
            ValuePatternSample {
                value: json!({}),
                expected: false,
            },
            ValuePatternSample {
                value: json!([]),
                expected: false,
            },
        ],
    )
}

#[test]
fn value_patterns_end_anchors_reject_trailing_line_breaks() -> eyre::Result<()> {
    let mut samples = vec![
        ValuePatternSample {
            value: json!("ab"),
            expected: true,
        },
        ValuePatternSample {
            value: json!("abx"),
            expected: false,
        },
        ValuePatternSample {
            value: json!(null),
            expected: false,
        },
    ];
    for line_break in ['\r', '\n', '\u{85}', '\u{2028}', '\u{2029}'] {
        samples.push(ValuePatternSample {
            value: json!(format!("ab{line_break}")),
            expected: false,
        });
    }
    check_value_pattern(
        &ValuePattern::String {
            pattern: "^ab$".to_owned(),
        },
        &string_pattern_schema("^ab$"),
        &samples,
    )
}

#[test]
fn value_patterns_strings_accept_explicit_line_breaks() -> eyre::Result<()> {
    check_value_pattern(
        &ValuePattern::String {
            pattern: r"^a\nb$".to_owned(),
        },
        &string_pattern_schema(r"^a\nb$"),
        &[
            ValuePatternSample {
                value: json!("a\nb"),
                expected: true,
            },
            ValuePatternSample {
                value: json!("ab"),
                expected: false,
            },
            ValuePatternSample {
                value: json!("a\nb\n"),
                expected: false,
            },
        ],
    )
}

#[test]
fn value_patterns_combine_homogeneous_items_with_a_matching_witness() -> eyre::Result<()> {
    let allowed = ValuePattern::String {
        pattern: "^[ab]$".to_owned(),
    };
    let bad = ValuePattern::String {
        pattern: "^b$".to_owned(),
    };
    let pattern = ValuePattern::AllOf(vec![
        ValuePattern::Array {
            prefix: vec![],
            items: Some(Box::new(allowed)),
        },
        ValuePattern::Contains(Box::new(bad)),
    ]);
    check_value_pattern(
        &pattern,
        &json!({"allOf": [
            {"type": "array", "items": {"type": "string", "pattern": "^[ab]$"}},
            {"type": "array", "contains": {"type": "string", "pattern": "^b$"}},
        ]}),
        &[
            ValuePatternSample {
                value: json!([]),
                expected: false,
            },
            ValuePatternSample {
                value: json!(["a"]),
                expected: false,
            },
            ValuePatternSample {
                value: json!(["b"]),
                expected: true,
            },
            ValuePatternSample {
                value: json!(["a", "b"]),
                expected: true,
            },
            ValuePatternSample {
                value: json!(["b", "a"]),
                expected: true,
            },
            ValuePatternSample {
                value: json!(["a", "c", "b"]),
                expected: false,
            },
            ValuePatternSample {
                value: json!(["b", 1]),
                expected: false,
            },
            ValuePatternSample {
                value: json!(null),
                expected: false,
            },
            ValuePatternSample {
                value: json!({"b": true}),
                expected: false,
            },
        ],
    )
}

#[test]
fn value_patterns_contains_matches_nested_tuples() -> eyre::Result<()> {
    let pattern = ValuePattern::Contains(Box::new(ValuePattern::Array {
        prefix: vec![ValuePattern::String {
            pattern: "^good$".to_owned(),
        }],
        items: None,
    }));
    check_value_pattern(
        &pattern,
        &json!({"type": "array", "contains": {
            "type": "array", "minItems": 1,
            "items": [{"type": "string", "pattern": "^good$"}], "additionalItems": false,
        }}),
        &[
            ValuePatternSample {
                value: json!([]),
                expected: false,
            },
            ValuePatternSample {
                value: json!(["good"]),
                expected: false,
            },
            ValuePatternSample {
                value: json!([["good"]]),
                expected: true,
            },
            ValuePatternSample {
                value: json!([false, ["good"]]),
                expected: true,
            },
            ValuePatternSample {
                value: json!([["good", "extra"]]),
                expected: false,
            },
            ValuePatternSample {
                value: json!("good"),
                expected: false,
            },
        ],
    )
}

#[test]
fn value_patterns_conjunction_and_contains_keep_their_empty_set_semantics() -> eyre::Result<()> {
    check_value_pattern(
        &ValuePattern::AllOf(vec![]),
        &json!(true),
        &[
            ValuePatternSample {
                value: json!(null),
                expected: true,
            },
            ValuePatternSample {
                value: json!(false),
                expected: true,
            },
        ],
    )?;
    check_value_pattern(
        &ValuePattern::Contains(Box::new(ValuePattern::Any)),
        // A nonempty array, spelled with a keyword every Draft-07 consumer evaluates.
        &json!({"type": "array", "minItems": 1}),
        &[
            ValuePatternSample {
                value: json!([]),
                expected: false,
            },
            ValuePatternSample {
                value: json!([null]),
                expected: true,
            },
            ValuePatternSample {
                value: json!([false, {}]),
                expected: true,
            },
            ValuePatternSample {
                value: json!({}),
                expected: false,
            },
        ],
    )
}

pub(super) fn expand_conditions(
    value: serde_json::Value,
    definitions: &std::collections::BTreeMap<String, serde_json::Value>,
) -> serde_json::Value {
    match value {
        serde_json::Value::Object(object) => {
            if object.len() == 1
                && let Some(reference) = object.get("$ref").and_then(serde_json::Value::as_str)
                && let Some(reference) =
                    helm_schema_json_schema_walk::parse_definition_reference(reference)
                && let Some(body) = definitions.get(&reference.name)
            {
                return expand_conditions(body.clone(), definitions);
            }
            serde_json::Value::Object(
                object
                    .into_iter()
                    .map(|(key, child)| (key, expand_conditions(child, definitions)))
                    .collect(),
            )
        }
        serde_json::Value::Array(children) => serde_json::Value::Array(
            children
                .into_iter()
                .map(|child| expand_conditions(child, definitions))
                .collect(),
        ),
        leaf => leaf,
    }
}

#[test]
fn shared_condition_definitions_preserve_formula_scope_values_and_polarity() -> eyre::Result<()> {
    let empty = serde_yaml::Value::Null;
    let mapping = serde_yaml::from_str("feature: {enabled: true}")?;
    let roots = BTreeSet::new();
    let absence = AbsenceDefaults {
        runtime_defaults: &empty,
        dependency_refill: &empty,
        dependency_roots: &roots,
    };
    let leaf = ConditionalGuard::Truthy {
        path: ValuesPath::parse("feature"),
    };
    let guard = ConditionalGuard::Not(std::sync::Arc::new(ConditionalGuard::AnyOf(
        vec![leaf.clone(), leaf].into(),
    )));
    let mut cache = ConditionFragmentCache::new();
    for values in [&empty, &mapping] {
        for ancestor in [Vec::new(), vec!["feature".to_owned()]] {
            for polarity in [ConditionPolarity::Sufficient, ConditionPolarity::Necessary] {
                let guards = std::slice::from_ref(&guard);
                let encoded = fragments(&mut cache, guards, &ancestor, values, absence, polarity);
                let expected =
                    build_condition_clauses(guards, &ancestor, values, absence, polarity);
                let actual = encoded
                    .into_iter()
                    .map(crate::schema_node::SchemaNode::into_value)
                    .map(|value| expand_conditions(value, &cache.definitions))
                    .collect::<Vec<_>>();
                sim_assert_eq!(have: actual, want: expected.into_iter().map(crate::schema_node::SchemaNode::into_value).collect::<Vec<_>>());
            }
        }
    }
    Ok(())
}

#[test]
fn generated_condition_graph_keeps_shared_boolean_bodies_linear() {
    let empty = serde_yaml::Value::Null;
    let roots = BTreeSet::new();
    let absence = AbsenceDefaults {
        runtime_defaults: &empty,
        dependency_refill: &empty,
        dependency_roots: &roots,
    };
    let mut guard = ConditionalGuard::Truthy {
        path: ValuesPath::parse("seed"),
    };
    for index in 0..6 {
        guard = ConditionalGuard::AnyOf(
            vec![
                ConditionalGuard::AllOf(
                    vec![
                        guard.clone(),
                        ConditionalGuard::Truthy {
                            path: ValuesPath::parse(&format!("left{index}")),
                        },
                    ]
                    .into(),
                ),
                ConditionalGuard::AllOf(
                    vec![
                        ConditionalGuard::Not(std::sync::Arc::new(guard)),
                        ConditionalGuard::Truthy {
                            path: ValuesPath::parse(&format!("right{index}")),
                        },
                    ]
                    .into(),
                ),
            ]
            .into(),
        );
    }
    let mut cache = ConditionFragmentCache::new();
    let encoded = fragments(
        &mut cache,
        std::slice::from_ref(&guard),
        &[],
        &empty,
        absence,
        ConditionPolarity::Sufficient,
    );
    let expected = build_condition_clauses(
        &[guard],
        &[],
        &empty,
        absence,
        ConditionPolarity::Sufficient,
    );
    sim_assert_eq!(have: encoded.into_iter().map(crate::schema_node::SchemaNode::into_value).map(|value| expand_conditions(value, &cache.definitions)).collect::<Vec<_>>(), want: expected.into_iter().map(crate::schema_node::SchemaNode::into_value).collect::<Vec<_>>());
    assert!(cache.definitions.len() <= 48);
}

#[test]
fn private_condition_names_avoid_definitions_and_dangling_references() {
    let empty = serde_yaml::Value::Null;
    let roots = BTreeSet::new();
    let absence = AbsenceDefaults {
        runtime_defaults: &empty,
        dependency_refill: &empty,
        dependency_roots: &roots,
    };
    let mut cache = ConditionFragmentCache::new();
    cache.reserve(&serde_json::json!({ "definitions": { "helm-condition-0": true }, "allOf": [{ "$ref": "#/definitions/helm-condition-1" }], "properties": { "id": { "const": { "$id": "data" } } } }));
    let guard = ConditionalGuard::Not(std::sync::Arc::new(ConditionalGuard::Truthy {
        path: ValuesPath::parse("flag"),
    }));
    let encoded = fragments(
        &mut cache,
        &[guard],
        &[],
        &empty,
        absence,
        ConditionPolarity::Sufficient,
    );
    sim_assert_eq!(have: encoded.into_iter().map(crate::schema_node::SchemaNode::into_value).collect::<Vec<_>>(), want: vec![serde_json::json!({ "$ref": "#/definitions/helm-condition-2" })]);
    sim_assert_eq!(have: cache.definitions.keys().cloned().collect::<Vec<_>>(), want: vec!["helm-condition-2".to_owned()]);
}

#[test]
fn scalar_default_validation_resolves_only_the_supplied_condition_definitions() {
    let schema = serde_json::json!({ "if": { "$ref": "#/definitions/condition" }, "then": { "const": "yes" }, "else": { "const": "" } });
    let definitions = std::collections::BTreeMap::from([
        (
            "condition".to_owned(),
            serde_json::json!({ "$ref": "#/definitions/inner" }),
        ),
        (
            "inner".to_owned(),
            serde_json::json!({ "$ref": format!("#/definitions/{}", crate::condition_encoding::HELM_TRUTHY_DEFINITION_NAME) }),
        ),
        (
            "unreachable".to_owned(),
            serde_json::json!({ "$ref": "#/definitions/missing" }),
        ),
    ]);
    let declared = serde_json::json!("yes");
    sim_assert_eq!(have: crate::resolve_policy::preserve_declared_default_with_definitions(schema.clone(), &declared, &definitions), want: schema.clone());
    let fallback = super::preserve_declared_default_in_schema(schema.clone(), &declared);
    sim_assert_eq!(have: fallback, want: serde_json::json!({ "anyOf": [{ "const": "yes" }, schema] }));
}

#[test]
fn shared_type_partition_conditions_keep_the_original_host_shape() {
    let empty = serde_yaml::Value::Null;
    let roots = BTreeSet::new();
    let absence = AbsenceDefaults {
        runtime_defaults: &empty,
        dependency_refill: &empty,
        dependency_roots: &roots,
    };
    let guards = [ConditionalGuard::Not(std::sync::Arc::new(
        ConditionalGuard::AnyOf(
            vec![
                ConditionalGuard::TypeIs {
                    path: ValuesPath::parse("value"),
                    schema_type: "string".to_owned(),
                },
                ConditionalGuard::TypeIs {
                    path: ValuesPath::parse("value"),
                    schema_type: "array".to_owned(),
                },
            ]
            .into(),
        ),
    ))];
    let ancestor = vec!["value".to_owned()];
    let mut cache = ConditionFragmentCache::new();
    let encoded = crate::schema_node::SchemaNode::all_of(fragments(
        &mut cache,
        &guards,
        &ancestor,
        &empty,
        absence,
        ConditionPolarity::Sufficient,
    ));
    let mut inline_cache = ConditionFragmentCache::default();
    let original = SchemaNode::all_of(fragments(
        &mut inline_cache,
        &guards,
        &ancestor,
        &empty,
        absence,
        ConditionPolarity::Sufficient,
    ));
    let mut shared = crate::schema_tree::SchemaDocument::new_root_object(crate::RootPolicy::Open);
    let mut inline = shared.clone();
    let type_partition = cache.is_type_partition(&encoded);
    assert!(type_partition);
    shared.append_conditional_with_type_partition(
        &ancestor,
        encoded,
        crate::schema_node::SchemaNode::from_value(serde_json::json!({"required":["child"]})),
        type_partition,
    );
    let type_partition = inline_cache.is_type_partition(&original);
    assert!(type_partition);
    inline.append_conditional_with_type_partition(
        &ancestor,
        original,
        crate::schema_node::SchemaNode::from_value(serde_json::json!({"required":["child"]})),
        type_partition,
    );
    sim_assert_eq!(have: expand_conditions(shared.into_value(), &cache.definitions), want: inline.into_value());
}

#[derive(Clone, Default)]
struct RequirementVisits {
    encoded: Arc<AtomicU64>,
}

impl tracing::field::Visit for RequirementVisits {
    fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}

    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        if field.name() == "requirement_encoding_visits" {
            self.encoded.store(value, Ordering::Relaxed);
        }
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for RequirementVisits {
    fn on_new_span(
        &self,
        attributes: &tracing::span::Attributes<'_>,
        _: &tracing::span::Id,
        _: tracing_subscriber::layer::Context<'_, S>,
    ) {
        if attributes.metadata().name() == "condition_encoding_storage" {
            attributes.record(&mut self.clone());
        }
    }
}

fn flag_guard(name: &str) -> ConditionalGuard {
    ConditionalGuard::Eq {
        path: ValuesPath::parse(name),
        value: GuardValue::Bool(true),
    }
}

fn flag_schema(name: &str) -> Value {
    json!({"type": "object", "properties": {(name): {"enum": [true]}}, "required": [name]})
}

fn definition_ref(name: &str) -> Value {
    json!({"$ref": helm_schema_json_schema_walk::GENERATED_DEFINITIONS.reference(name)})
}

#[test]
fn requirement_encoding_prunes_shared_interiors() -> eyre::Result<()> {
    use tracing_subscriber::prelude::*;

    let width = 1_024_u64;
    let roots = 512_u64;
    let mut builder = RequirementConditionBuilder::default();
    let shared = (0..width)
        .map(|index| builder.guard(flag_guard(&format!("shared-{index:04}"))))
        .collect::<Vec<_>>();
    let shared = builder.or(shared);
    let root_ids = (0..roots)
        .map(|index| {
            let gate = builder.guard(flag_guard(&format!("gate-{index:04}")));
            builder.and([gate, shared])
        })
        .collect::<Vec<_>>();
    let arena = builder.freeze();
    let empty = serde_yaml::Value::Null;
    let dependency_roots = BTreeSet::new();
    let absence = AbsenceDefaults {
        runtime_defaults: &empty,
        dependency_refill: &empty,
        dependency_roots: &dependency_roots,
    };
    let mut cache = ConditionFragmentCache::new();
    let mut encoded_roots = Vec::new();
    for id in root_ids {
        let requirement = ConditionalGuard::Requirement(arena.root(id, true));
        let clauses = fragments(
            &mut cache,
            &[requirement],
            &[],
            &empty,
            absence,
            ConditionPolarity::Sufficient,
        );
        encoded_roots.extend(clauses.into_iter().map(SchemaNode::into_value));
    }

    let visits = RequirementVisits::default();
    let subscriber = tracing_subscriber::registry().with(visits.clone());
    tracing::subscriber::with_default(subscriber, || cache.record_storage());
    // After the first root, each traversal enters only the root, its gate, and the shared cache hit.
    let expected_visits = width + roots * 3;
    sim_assert_eq!(have: visits.encoded.load(Ordering::Relaxed), want: expected_visits);

    let alternatives = (0..width)
        .map(|index| flag_schema(&format!("shared-{index:04}")))
        .collect::<Vec<_>>();
    let mut definitions = BTreeMap::from([(
        "helm-condition-0".to_owned(),
        json!({"anyOf": alternatives}),
    )]);
    let mut expected_roots = Vec::new();
    for index in 0..roots {
        let key = format!("helm-condition-{}", index + 1);
        definitions.insert(key.clone(), json!({"allOf": [flag_schema(&format!("gate-{index:04}")), definition_ref("helm-condition-0")]}));
        expected_roots.push(definition_ref(&key));
    }
    let schema = json!({"definitions": cache.definitions, "anyOf": encoded_roots});
    sim_assert_eq!(have: &schema, want: &json!({"definitions": definitions, "anyOf": expected_roots}));
    let validator = jsonschema::validator_for(&schema)?;
    assert!(validator.is_valid(&json!({"shared-0511": true, "gate-0511": true})));
    assert!(!validator.is_valid(&json!({"shared-0511": true})));
    assert!(!validator.is_valid(&json!({"gate-0511": true})));
    Ok(())
}

#[test]
fn unavailable_requirement_nodes_do_not_poison_other_roots_or_anchors() {
    let empty = serde_yaml::Value::Null;
    let dependency_roots = BTreeSet::new();
    let absence = AbsenceDefaults {
        runtime_defaults: &empty,
        dependency_refill: &empty,
        dependency_roots: &dependency_roots,
    };
    let mut builder = RequirementConditionBuilder::default();
    let outside = builder.guard(flag_guard("outside"));
    let inside = builder.guard(flag_guard("inside.ready"));
    let root = builder.split(flag_guard("inside.testing"), outside, inside);
    let arena = builder.freeze();
    let requirement = ConditionalGuard::Requirement(arena.root(root, true));
    let available_sibling = ConditionalGuard::Requirement(arena.root(inside, true));
    let anchor = ["inside".to_owned()];
    let mut cache = ConditionFragmentCache::new();
    for (guard, ancestor, encodes) in [
        (&requirement, anchor.as_slice(), false),
        (&available_sibling, anchor.as_slice(), true),
        (&requirement, &[], true),
    ] {
        let fragment = cache.fragment(
            guard,
            ancestor,
            &empty,
            absence,
            ConditionPolarity::Sufficient,
        );
        sim_assert_eq!(have: fragment.is_some(), want: encodes);
    }
}

#[test]
fn type_partition_diamonds_visit_each_definition_once() {
    let mut previous = "kind/0".to_owned();
    let mut definitions = BTreeMap::from([(previous.clone(), json!({"type": "string"}))]);
    for level in 1..=24 {
        let name = format!("kind/{level}");
        let reference = definition_ref(&previous);
        definitions.insert(
            name.clone(),
            json!({"anyOf": [
                {"not": reference}, {"allOf": [reference, {"type": "array"}]}
            ]}),
        );
        previous = name;
    }
    let mut memo = TypePartitionMemo::default();
    assert!(memo.classify(&definition_ref(&previous), &definitions));
    assert!(memo.classify(&definition_ref("kind/20"), &definitions));
    sim_assert_eq!(have: memo.definition_visits(), want: definitions.len());

    let mut non_partition = "members/0".to_owned();
    definitions.insert(non_partition.clone(), json!({"required": ["child"]}));
    for level in 1..=24 {
        let name = format!("members/{level}");
        definitions.insert(
            name.clone(),
            json!({"allOf": [
                definition_ref(&non_partition), definition_ref(&previous)
            ]}),
        );
        non_partition = name;
    }
    assert!(!memo.classify(&definition_ref(&non_partition), &definitions));
    for level in 0..=24 {
        assert!(!memo.classify(&definition_ref(&format!("members/{level}")), &definitions));
    }
    sim_assert_eq!(have: memo.definition_visits(), want: definitions.len());
}

#[test]
fn type_partitions_require_closed_references_in_the_current_scope() {
    let mut definitions = BTreeMap::from([
        ("pending".to_owned(), definition_ref("late")),
        (
            "recurse".to_owned(),
            json!({"not": definition_ref("recurse")}),
        ),
    ]);
    let mut memo = TypePartitionMemo::default();
    let pending = definition_ref("pending");
    assert!(!memo.classify(&pending, &definitions));
    definitions.insert("late".to_owned(), json!({"type": "string"}));
    assert!(memo.classify(&pending, &definitions));

    for reference in [
        definition_ref("recurse"),
        json!({"$ref": "#/definitions/late/type"}),
        json!({"$ref": "other.json#/definitions/late"}),
        json!({"$id": "urn:other", "$ref": "#/definitions/late"}),
        // The other container's spelling names a different, absent definition.
        json!({"$ref": "#/$defs/late"}),
    ] {
        assert!(!memo.classify(&reference, &definitions));
    }
    let mut other_scope = TypePartitionMemo::default();
    assert!(!other_scope.classify(&pending, &BTreeMap::new()));
}

#[test]
fn resource_scopes_and_addressed_inline_conditions_keep_bodies_inline() {
    let empty = serde_yaml::Value::Null;
    let roots = BTreeSet::new();
    let absence = AbsenceDefaults {
        runtime_defaults: &empty,
        dependency_refill: &empty,
        dependency_roots: &roots,
    };
    let guard = ConditionalGuard::Not(std::sync::Arc::new(ConditionalGuard::Truthy {
        path: ValuesPath::parse("flag"),
    }));
    for source in [
        serde_json::json!({ "properties": { "nested": { "$id": "urn:example:nested", "type": "object" } } }),
        serde_json::json!({ "$ref": "#/allOf/0/if/allOf/0" }),
    ] {
        let mut cache = ConditionFragmentCache::new();
        cache.reserve(&source);
        let encoded = fragments(
            &mut cache,
            std::slice::from_ref(&guard),
            &[],
            &empty,
            absence,
            ConditionPolarity::Sufficient,
        );
        let expected = build_condition_clauses(
            std::slice::from_ref(&guard),
            &[],
            &empty,
            absence,
            ConditionPolarity::Sufficient,
        );
        sim_assert_eq!(have: encoded.into_iter().map(crate::schema_node::SchemaNode::into_value).collect::<Vec<_>>(), want: expected.into_iter().map(crate::schema_node::SchemaNode::into_value).collect::<Vec<_>>());
        sim_assert_eq!(have: cache.definitions.is_empty(), want: true);
    }
}

/// Relativizing an absent source never turns its arm into an unconditional provider constraint.
#[test]
fn current_value_absence_remains_exact_in_both_polarities() -> eyre::Result<()> {
    let defaults = serde_yaml::Value::Null;
    let roots = BTreeSet::new();
    let absence = AbsenceDefaults {
        runtime_defaults: &defaults,
        dependency_refill: &defaults,
        dependency_roots: &roots,
    };
    let root = ConditionalGuard::Absent {
        path: ValuesPath::default(),
    };
    let guard = ConditionalGuard::Absent {
        path: ValuesPath::parse("subject"),
    };
    for polarity in [ConditionPolarity::Sufficient, ConditionPolarity::Necessary] {
        let unanchored = std::slice::from_ref(&root);
        sim_assert_eq!(
            have: build_condition_clauses(unanchored, &[], &defaults, absence, polarity),
            want: vec![]
        );
        for negated in [false, true] {
            let guard = if negated {
                ConditionalGuard::Not(std::sync::Arc::new(guard.clone()))
            } else {
                guard.clone()
            };
            let fragments = build_condition_clauses(
                &[guard],
                &["subject".to_owned()],
                &defaults,
                absence,
                polarity,
            );
            let actual = fragments
                .first()
                .ok_or_eyre("missing current-value absence condition")?
                .clone()
                .into_value();
            sim_assert_eq!(have: fragments.len(), want: 1);
            let expected = json!({"enum": [null]});
            sim_assert_eq!(have: &actual, want: &if negated { json!({"not": expected}) } else { expected });
        }
    }
    Ok(())
}

#[test]
fn requirement_decisions_test_coalesced_empty_maps_exactly() -> eyre::Result<()> {
    let atom = helm_schema_core::RequirementAtom::Value(Guard::Truthy {
        path: ValuesPath::parse("feature"),
    });
    let atoms = vec![atom.clone()];
    let mut work = 16_384;
    let mut bdd = helm_schema_core::RequirementBdd::new(&atoms, &mut work)
        .ok_or_eyre("BDD inventory exhausted")?;
    let root = bdd.atom(&atom).ok_or_eyre("BDD atom exhausted")?;
    let guard = bdd.finish(root).ok_or_eyre("BDD export exhausted")?;
    let defaults = serde_yaml::from_str("feature: {enabled: true}")?;
    let absent = serde_yaml::Value::Null;
    let dependency_roots = BTreeSet::new();
    let absence = AbsenceDefaults {
        runtime_defaults: &absent,
        dependency_refill: &absent,
        dependency_roots: &dependency_roots,
    };
    let mut cache = ConditionFragmentCache::new();
    let clauses = fragments(
        &mut cache,
        &[guard],
        &[],
        &defaults,
        absence,
        ConditionPolarity::Sufficient,
    );
    let truthy = json!({"anyOf": [{"const": true}, {"type": "number", "not": {"const": 0}}, {"type": "string", "minLength": 1}, {"type": "array", "minItems": 1}, {"type": "object", "minProperties": 1}]});
    cache.definitions.insert("t".to_owned(), truthy.clone());
    let schema = json!({"$schema": "http://json-schema.org/draft-07/schema#", "definitions": cache.definitions, "allOf": clauses.into_iter().map(crate::schema_node::SchemaNode::into_value).collect::<Vec<_>>()});
    sim_assert_eq!(have: &schema, want: &json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": {"t": truthy, "helm-condition-0": {"if": {"type": "object", "properties": {"feature": {"$ref": "#/definitions/t"}}, "required": ["feature"]}, "then": true, "else": false}},
        "allOf": [{"$ref": "#/definitions/helm-condition-0"}]
    }));
    let validator = jsonschema::validator_for(&schema)?;
    for feature in [json!({}), json!([]), json!(false), json!(0), json!("")] {
        assert!(!validator.is_valid(&json!({"feature": feature})));
    }
    assert!(validator.is_valid(&json!({"feature": {"enabled": true}})));
    Ok(())
}

/// A validity atom with `ok = None` nested inside `AllOf`/`AnyOf` fails wherever its effect is
/// reached, as a top-level one does.
#[test]
fn nested_validity_atom_without_ok_fails_where_reached() -> eyre::Result<()> {
    let reach = helm_schema_core::Predicate::from(Guard::Truthy {
        path: ValuesPath::parse("a"),
    });
    let atom = helm_schema_core::ValidityAtom::new(reach, true, None, &mut |predicate| {
        if let helm_schema_core::PredicateKind::Guard(Guard::Truthy { path }) = predicate.kind() {
            Some(ConditionalGuard::Truthy { path: path.clone() })
        } else {
            None
        }
    });
    let validity = helm_schema_core::Validity::new(None, vec![atom]);
    let nested = ConditionalGuard::AllOf(
        vec![
            ConditionalGuard::Validity(validity),
            ConditionalGuard::AnyOf(
                vec![
                    ConditionalGuard::Truthy {
                        path: ValuesPath::parse("a"),
                    },
                    ConditionalGuard::Truthy {
                        path: ValuesPath::parse("b"),
                    },
                ]
                .into(),
            ),
        ]
        .into(),
    );
    let defaults = serde_yaml::from_str(indoc::indoc! {"
        a: false
        b: false"})?;
    let absent = serde_yaml::Value::Null;
    let dependency_roots = BTreeSet::new();
    let absence = AbsenceDefaults {
        runtime_defaults: &absent,
        dependency_refill: &absent,
        dependency_roots: &dependency_roots,
    };
    let mut cache = ConditionFragmentCache::new();
    let clauses = fragments(
        &mut cache,
        &[nested],
        &[],
        &defaults,
        absence,
        ConditionPolarity::Sufficient,
    );
    let truthy = json!({"anyOf": [{"const": true}, {"type": "number", "not": {"const": 0}}, {"type": "string", "minLength": 1}, {"type": "array", "minItems": 1}, {"type": "object", "minProperties": 1}]});
    cache.definitions.insert("t".to_owned(), truthy);
    let schema = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": cache.definitions,
        "allOf": clauses
            .into_iter()
            .map(crate::schema_node::SchemaNode::into_value)
            .collect::<Vec<_>>()
    });
    let validator = jsonschema::validator_for(&schema)?;
    // When `a` is true, the opaque effect with `ok = None` is reached, so the nested validity atom
    // must NOT hold (`not reach` is false).
    sim_assert_eq!(have: validator.is_valid(&json!({"a": true, "b": false})), want: false, "{schema:#}");
    // When `a` is false and `b` is true, the effect is unreached and the disjunction holds.
    sim_assert_eq!(have: validator.is_valid(&json!({"a": false, "b": true})), want: true, "{schema:#}");
    Ok(())
}

#[test]
fn inexact_ok_validity_atom_widens_under_negated_polarity() -> eyre::Result<()> {
    let reach = helm_schema_core::Predicate::from(Guard::Truthy {
        path: ValuesPath::parse("a"),
    });
    let ok = helm_schema_core::Predicate::from(Guard::MatchesValue {
        path: ValuesPath::parse("b"),
        pattern: ValuePattern::TemplateActionFree.into(),
    });
    let atom = helm_schema_core::ValidityAtom::new_with_polarity(
        reach,
        true,
        Some(ok),
        &mut |predicate, over_approx| match predicate.kind() {
            helm_schema_core::PredicateKind::Guard(Guard::Truthy { path }) => {
                Some((ConditionalGuard::Truthy { path: path.clone() }, over_approx))
            }
            helm_schema_core::PredicateKind::Guard(Guard::MatchesValue { path, pattern }) => {
                Some((
                    ConditionalGuard::MatchesValue {
                        path: path.clone(),
                        pattern: pattern.clone(),
                    },
                    false,
                ))
            }
            _ => None,
        },
    );
    assert!(!atom.exact_ok());
    let validity = helm_schema_core::Validity::new(None, vec![atom]);
    let negated = ConditionalGuard::Not(Arc::new(ConditionalGuard::Validity(validity)));
    let defaults = serde_yaml::from_str(indoc::indoc! {"
        a: true
        b: plain
    "})?;
    let absent = serde_yaml::Value::Null;
    let dependency_roots = BTreeSet::new();
    let absence = AbsenceDefaults {
        runtime_defaults: &absent,
        dependency_refill: &absent,
        dependency_roots: &dependency_roots,
    };
    let mut cache = ConditionFragmentCache::new();
    let clauses = fragments(
        &mut cache,
        &[negated],
        &[],
        &defaults,
        absence,
        ConditionPolarity::Sufficient,
    );
    let schema = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": cache.definitions,
        "allOf": clauses
            .into_iter()
            .map(crate::schema_node::SchemaNode::into_value)
            .collect::<Vec<_>>()
    });
    let validator = jsonschema::validator_for(&schema)?;
    // Under negation, an inexact `ok` cannot claim the validity atom failed, so `not(validity)`
    // must be false even when `a` is truthy and `b` contains `{{`.
    sim_assert_eq!(have: validator.is_valid(&json!({"a": true, "b": "{{ x }}"})), want: false, "{schema:#}");
    Ok(())
}

fn collect_definition_refs<'a>(value: &'a Value, out: &mut Vec<&'a str>) {
    match value {
        Value::Object(map) => {
            if let Some(reference) = map.get("$ref").and_then(Value::as_str)
                && let Some(name) = reference.strip_prefix("#/definitions/")
            {
                out.push(name);
            }
            for child in map.values() {
                collect_definition_refs(child, out);
            }
        }
        Value::Array(items) => {
            for child in items {
                collect_definition_refs(child, out);
            }
        }
        _ => {}
    }
}

fn max_ref_chain_depth(definitions: &BTreeMap<String, Value>) -> usize {
    let mut adj: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (name, body) in definitions {
        let mut refs = Vec::new();
        collect_definition_refs(body, &mut refs);
        adj.insert(name.as_str(), refs);
    }
    let mut depth: BTreeMap<&str, usize> = BTreeMap::new();
    for start in definitions.keys() {
        if depth.contains_key(start.as_str()) {
            continue;
        }
        let mut stack: Vec<(&str, bool)> = vec![(start.as_str(), false)];
        while let Some((node, exiting)) = stack.pop() {
            if exiting {
                let best = adj
                    .get(node)
                    .into_iter()
                    .flatten()
                    .filter_map(|target| depth.get(target).map(|d| d + 1))
                    .max()
                    .unwrap_or(0);
                depth.insert(node, best);
                continue;
            }
            if depth.contains_key(node) {
                continue;
            }
            depth.insert(node, 0);
            stack.push((node, true));
            if let Some(targets) = adj.get(node) {
                for &target in targets {
                    if !depth.contains_key(target) {
                        stack.push((target, false));
                    }
                }
            }
        }
    }
    depth.values().copied().max().unwrap_or(0)
}

fn validity_atom_for(index: usize) -> helm_schema_core::ValidityAtom {
    let reach = helm_schema_core::Predicate::from(Guard::Truthy {
        path: ValuesPath::parse(&format!("r{index}")),
    });
    let ok = helm_schema_core::Predicate::from(Guard::Truthy {
        path: ValuesPath::parse(&format!("o{index}")),
    });
    helm_schema_core::ValidityAtom::new(reach, true, Some(ok), &mut |predicate| {
        if let helm_schema_core::PredicateKind::Guard(Guard::Truthy { path }) = predicate.kind() {
            Some(ConditionalGuard::Truthy { path: path.clone() })
        } else {
            None
        }
    })
}

fn test_truthy_cache() -> ConditionFragmentCache {
    let mut cache = ConditionFragmentCache::new();
    cache.definitions.insert(
        "t".to_owned(),
        json!({
            "anyOf": [
                {"const": true},
                {"type": "number", "not": {"const": 0}},
                {"type": "string", "minLength": 1},
                {"type": "array", "minItems": 1},
                {"type": "object", "minProperties": 1}
            ]
        }),
    );
    cache
}

fn encode_validity_clause(
    cache: &mut ConditionFragmentCache,
    validity: helm_schema_core::Validity,
) -> eyre::Result<Value> {
    let defaults = serde_yaml::Value::Mapping(serde_yaml::Mapping::new());
    let absent = serde_yaml::Value::Null;
    let dependency_roots = BTreeSet::new();
    let absence = AbsenceDefaults {
        runtime_defaults: &absent,
        dependency_refill: &absent,
        dependency_roots: &dependency_roots,
    };
    cache
        .fragment(
            &ConditionalGuard::Validity(validity),
            &[],
            &defaults,
            absence,
            ConditionPolarity::Sufficient,
        )
        .map(SchemaNode::into_value)
        .ok_or_eyre("expected validity clause")
}

/// Deep `Validity` chains encode with logarithmic `$ref` depth (a Fenwick prefix DAG, not a
/// linked list) so external Draft-07 validators compile and validate them within the default
/// worker thread stack while preserving exact branching and empty-node semantics.
#[test]
fn deep_validity_chain_encodes_with_logarithmic_ref_depth_and_exact_semantics() -> eyre::Result<()>
{
    const CHAIN_LEN: usize = 750;
    let mut nodes: Vec<helm_schema_core::Validity> = Vec::with_capacity(CHAIN_LEN);
    let mut current: Option<helm_schema_core::Validity> = None;
    for i in 0..CHAIN_LEN {
        if i == 100 {
            let empty = helm_schema_core::Validity::new(current.clone(), Vec::new());
            current = Some(empty);
        }
        let next = helm_schema_core::Validity::new(current, vec![validity_atom_for(i)]);
        nodes.push(next.clone());
        current = Some(next);
    }
    let branch =
        helm_schema_core::Validity::new(Some(nodes[375].clone()), vec![validity_atom_for(999)]);
    let mut cache = test_truthy_cache();

    // Encode the tail first (matching gitea's root `allOf[3]` hitting the top of the chain first).
    let tail_clause = encode_validity_clause(&mut cache, nodes[CHAIN_LEN - 1].clone())?;
    let branch_clause = encode_validity_clause(&mut cache, branch)?;

    let max_hops = max_ref_chain_depth(&cache.definitions);
    assert!(
        max_hops <= 24,
        "expected O(log N) <= 24 $ref hops for {CHAIN_LEN}-node validity chain, got {max_hops}"
    );

    let tail_schema = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": cache.definitions,
        "allOf": [tail_clause]
    });
    let tail_validator = jsonschema::validator_for(&tail_schema)?;
    sim_assert_eq!(have: tail_validator.is_valid(&json!({})), want: true);
    for failing_idx in [0_usize, 1, 99, 100, 375, 511, 512, CHAIN_LEN - 1] {
        let mut doc = serde_json::Map::new();
        doc.insert(format!("r{failing_idx}"), json!(true));
        sim_assert_eq!(
            have: tail_validator.is_valid(&Value::Object(doc.clone())),
            want: false,
            "tail must reject when r{failing_idx}=true without o{failing_idx}"
        );
        doc.insert(format!("o{failing_idx}"), json!(true));
        sim_assert_eq!(
            have: tail_validator.is_valid(&Value::Object(doc)),
            want: true,
            "tail must accept when r{failing_idx}=true and o{failing_idx}=true"
        );
    }
    sim_assert_eq!(have: tail_validator.is_valid(&json!({"r999": true})), want: true);

    let branch_schema = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": cache.definitions,
        "allOf": [branch_clause]
    });
    let branch_validator = jsonschema::validator_for(&branch_schema)?;
    sim_assert_eq!(have: branch_validator.is_valid(&json!({"r0": true})), want: false);
    sim_assert_eq!(have: branch_validator.is_valid(&json!({"r375": true})), want: false);
    sim_assert_eq!(have: branch_validator.is_valid(&json!({"r999": true})), want: false);
    sim_assert_eq!(have: branch_validator.is_valid(&json!({"r999": true, "o999": true})), want: true);
    sim_assert_eq!(have: branch_validator.is_valid(&json!({"r376": true})), want: true);
    sim_assert_eq!(have: branch_validator.is_valid(&json!({"r749": true})), want: true);
    Ok(())
}

/// Intrinsically false `Validity` nodes absorb their own descendants without poisoning a surviving
/// sibling branch, and generated `helm-validity-*` definitions skip pre-reserved colliding names.
#[test]
fn validity_dag_handles_false_branches_siblings_and_reserved_definition_names() -> eyre::Result<()>
{
    let root = helm_schema_core::Validity::new(None, vec![validity_atom_for(0)]);
    let shared = helm_schema_core::Validity::new(Some(root), vec![validity_atom_for(1)]);
    let surviving_sibling =
        helm_schema_core::Validity::new(Some(shared.clone()), vec![validity_atom_for(2)]);
    let false_atom = helm_schema_core::ValidityAtom::new(
        helm_schema_core::Predicate::True,
        true,
        Some(helm_schema_core::Predicate::False),
        &mut |_| None,
    );
    let false_branch = helm_schema_core::Validity::new(Some(shared), vec![false_atom]);
    let false_descendant =
        helm_schema_core::Validity::new(Some(false_branch.clone()), vec![validity_atom_for(3)]);

    let mut cache = test_truthy_cache();
    let reserved_sentinel = json!({"const": "reserved-validity-collision-sentinel"});
    cache.reserve(&json!({
        "definitions": {
            "helm-validity-0": reserved_sentinel,
            "helm-validity-atom-0": reserved_sentinel,
        }
    }));
    cache
        .definitions
        .insert("helm-validity-0".to_owned(), reserved_sentinel.clone());
    cache
        .definitions
        .insert("helm-validity-1".to_owned(), reserved_sentinel.clone());
    cache
        .definitions
        .insert("helm-validity-atom-0".to_owned(), reserved_sentinel.clone());

    let sibling_clause = encode_validity_clause(&mut cache, surviving_sibling)?;
    let false_branch_clause = encode_validity_clause(&mut cache, false_branch)?;
    let false_descendant_clause = encode_validity_clause(&mut cache, false_descendant)?;

    for name in ["helm-validity-0", "helm-validity-1", "helm-validity-atom-0"] {
        sim_assert_eq!(
            have: cache.definitions.get(name),
            want: Some(&reserved_sentinel),
            "reserved definition {name} must not be overwritten"
        );
    }

    let sibling_schema = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": cache.definitions,
        "allOf": [sibling_clause]
    });
    let sibling_validator = jsonschema::validator_for(&sibling_schema)?;
    sim_assert_eq!(have: sibling_validator.is_valid(&json!({})), want: true);
    sim_assert_eq!(have: sibling_validator.is_valid(&json!({"r1": true})), want: false);
    sim_assert_eq!(have: sibling_validator.is_valid(&json!({"r2": true})), want: false);
    sim_assert_eq!(have: sibling_validator.is_valid(&json!({"r2": true, "o2": true})), want: true);
    sim_assert_eq!(have: sibling_validator.is_valid(&json!({"r3": true})), want: true);

    for (label, clause) in [
        ("false branch", false_branch_clause),
        ("false descendant", false_descendant_clause),
    ] {
        let false_schema = json!({
            "$schema": "http://json-schema.org/draft-07/schema#",
            "definitions": cache.definitions,
            "allOf": [clause]
        });
        let false_validator = jsonschema::validator_for(&false_schema)?;
        sim_assert_eq!(have: false_validator.is_valid(&json!({})), want: false, "{label}");
        sim_assert_eq!(
            have: false_validator.is_valid(&json!({"r3": true, "o3": true})),
            want: false,
            "{label} must absorb descendants"
        );
    }
    Ok(())
}

/// Condition fragments decode `Segment::encode_component` spellings so literal `*` and `\` keys
/// match the actual JSON property names rather than `\*` or `\\`.
#[test]
fn condition_fragments_decode_literal_star_and_backslash_keys() -> eyre::Result<()> {
    use helm_schema_core::Segment;

    let empty = serde_yaml::Value::Null;
    let roots = BTreeSet::new();
    let absence = AbsenceDefaults {
        runtime_defaults: &empty,
        dependency_refill: &empty,
        dependency_roots: &roots,
    };

    for (key, wrong_key) in [("*", r"\*"), (r"a\b", r"a\\b"), (r"\*", r"\\*")] {
        let path = ValuesPath::from_segments([
            Segment::Literal("routes".to_owned()),
            Segment::Literal(key.to_owned()),
        ]);
        for guard in [
            ConditionalGuard::Truthy { path: path.clone() },
            ConditionalGuard::ContainsEquals {
                path: path.clone(),
                value: GuardValue::String("x".to_owned()),
            },
        ] {
            let mut cache = test_truthy_cache();
            let fragment = cache
                .fragment(&guard, &[], &empty, absence, ConditionPolarity::Exact)
                .ok_or_eyre("expected condition fragment")?;
            let validator = fragment_validator(&cache, fragment)?;
            sim_assert_eq!(
                have: validator.is_valid(&json!({"routes": {key: ["x"]}})),
                want: true,
                "literal key {key:?} must match"
            );
            sim_assert_eq!(
                have: validator.is_valid(&json!({"routes": {wrong_key: ["x"]}})),
                want: false,
                "escaped key {wrong_key:?} must not match"
            );
        }
    }

    let member_path = ValuesPath::from_segments([
        Segment::Literal("*".to_owned()),
        Segment::EachMember,
        Segment::Literal("skip".to_owned()),
    ]);
    let negated = ConditionalGuard::Not(Arc::new(ConditionalGuard::Truthy { path: member_path }));
    let mut cache = test_truthy_cache();
    let fragment = cache
        .fragment(&negated, &[], &empty, absence, ConditionPolarity::Exact)
        .ok_or_eyre("expected negated member fragment")?;
    let validator = fragment_validator(&cache, fragment)?;
    sim_assert_eq!(
        have: validator.is_valid(&json!({"*": [{"skip": true}]})),
        want: false
    );
    sim_assert_eq!(
        have: validator.is_valid(&json!({"*": [{"skip": false}]})),
        want: true
    );
    Ok(())
}
