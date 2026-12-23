use std::collections::BTreeMap;

use color_eyre::eyre;
use serde_json::{Map, Value, json};
use test_util::prelude::sim_assert_eq;

use super::compact;
use crate::DefinitionOrigin;

fn private(names: &[&str]) -> BTreeMap<String, Vec<DefinitionOrigin>> {
    names
        .iter()
        .map(|name| ((*name).to_string(), Vec::new()))
        .collect()
}

#[test]
fn draft07_boolean_decisions_preserve_every_validation_branch() -> eyre::Result<()> {
    let test = json!({"type":"object", "properties":{"p":{"const":true}}, "required":["p"]});
    let arm = json!({"type":"object", "properties":{"q":{"const":true}}, "required":["q"]});
    let cases = [
        (json!(true), json!(false), test.clone()),
        (json!(false), json!(true), json!({"not":test})),
        (
            json!(true),
            arm.clone(),
            json!({"if":test,"then":true,"else":arm}),
        ),
        (
            json!(false),
            arm.clone(),
            json!({"allOf":[{"not":test},arm]}),
        ),
        (
            arm.clone(),
            json!(true),
            json!({"if":test,"then":arm,"else":true}),
        ),
        (arm.clone(), json!(false), json!({"allOf":[test,arm]})),
        (
            json!(true),
            json!(true),
            json!({"if":test,"then":true,"else":true}),
        ),
        (
            json!(false),
            json!(false),
            json!({"if":test,"then":false,"else":false}),
        ),
    ];
    for (yes, no, expected) in cases {
        let source = json!({
            "$schema":"http://json-schema.org/draft-07/schema#",
            "definitions":{"decision":{"if":test,"then":yes,"else":no}},
            "allOf":[{"$ref":"#/definitions/decision"}],
        });
        let mut schema = source.clone();
        compact(&mut schema, &private(&["decision"]));
        sim_assert_eq!(have: &schema, want: &json!({
            "$schema":"http://json-schema.org/draft-07/schema#",
            "definitions":{"decision":expected},"allOf":[{"$ref":"#/definitions/decision"}],
        }));
        let before = jsonschema::validator_for(&source)?;
        let after = jsonschema::validator_for(&schema)?;
        for input in [
            json!({}),
            json!({"p":true}),
            json!({"p":false}),
            json!({"q":true}),
            json!({"p":true,"q":true}),
            json!({"p":true,"q":false}),
            json!({"p":false,"q":true}),
            json!(null),
            json!(7),
            json!([]),
        ] {
            sim_assert_eq!(have: after.is_valid(&input), want: before.is_valid(&input));
        }
    }
    Ok(())
}

#[test]
fn boolean_decisions_preserve_annotations_from_the_selected_arm() -> eyre::Result<()> {
    let test = json!({"const":"x", "title":"Condition"});
    let arm = json!({"default":"fallback", "title":"Fallback"});
    for (yes, no) in [
        (json!(true), json!(false)),
        (json!(false), json!(true)),
        (json!(false), arm.clone()),
        (arm.clone(), json!(false)),
        (json!(true), arm.clone()),
        (arm, json!(true)),
    ] {
        let source = json!({
            "$schema":"http://json-schema.org/draft-07/schema#",
            "definitions":{"decision":{"if":test,"then":yes,"else":no}},
            "allOf":[{"$ref":"#/definitions/decision"}],
        });
        let mut schema = source.clone();
        compact(&mut schema, &private(&["decision"]));
        let before = jsonschema::validator_for(&source)?;
        let after = jsonschema::validator_for(&schema)?;
        for input in [json!("x"), json!("y"), json!(7), json!({})] {
            let valid = before.is_valid(&input);
            sim_assert_eq!(have: after.is_valid(&input), want: valid);
            if valid {
                let annotations = |validator: &jsonschema::Validator| {
                    let mut values = validator
                        .evaluate(&input)
                        .iter_annotations()
                        .map(|entry| {
                            (
                                entry.instance_location.to_string(),
                                entry.annotations.value().to_string(),
                            )
                        })
                        .collect::<Vec<_>>();
                    values.sort();
                    values
                };
                sim_assert_eq!(have: annotations(&after), want: annotations(&before));
            }
        }
    }
    Ok(())
}

#[test]
fn compacted_boolean_decisions_share_their_referenced_child() -> eyre::Result<()> {
    let source = json!({
        "$schema":"http://json-schema.org/draft-07/schema#",
        "definitions":{
            "test":{"type":"string"},
            "decision":{"if":{"$ref":"#/definitions/test"},"then":true,"else":false},
        },
        "allOf":[{"$ref":"#/definitions/decision"}],
    });
    let mut schema = source.clone();
    compact(&mut schema, &private(&["test", "decision"]));
    sim_assert_eq!(have: &schema, want: &json!({
        "$schema":"http://json-schema.org/draft-07/schema#",
        "definitions":{"test":{"type":"string"}},"allOf":[{"$ref":"#/definitions/test"}],
    }));
    let before = jsonschema::validator_for(&source)?;
    let after = jsonschema::validator_for(&schema)?;
    for input in [json!("text"), json!(1), json!(null), json!({})] {
        sim_assert_eq!(have: after.is_valid(&input), want: before.is_valid(&input));
    }
    Ok(())
}

#[test]
fn boolean_decisions_respect_dialects_origins_and_reference_targets() {
    let source = json!({
        "$schema":"http://json-schema.org/draft-07/schema#",
        "definitions":{"decision":{"if":{"type":"string"},"then":true,"else":false}},
        "allOf":[{"$ref":"#/definitions/decision"}],
    });
    // Unknown and annotation-sensitive dialects keep the original decision structure.
    for dialect in [
        None,
        Some("https://json-schema.org/draft/2020-12/schema"),
        Some("urn:other"),
    ] {
        let mut schema = source.clone();
        if let Some(dialect) = dialect {
            schema["$schema"] = json!(dialect);
        } else if let Some(object) = schema.as_object_mut() {
            object.remove("$schema");
        }
        let expected = schema.clone();
        compact(&mut schema, &private(&["decision"]));
        sim_assert_eq!(have: schema, want: expected);
    }
    for added in [
        json!({"allOf":[{"$ref":"#/definitions/decision"},{"$ref":"#/definitions/decision/if"}]}),
        json!({"allOf":[{"$ref":"#/definitions/decision"},{"$ref":"#/definitions/decision/then"}]}),
        json!({"definitions":{"decision":{"if":{"$ref":"#/definitions/decision"},"then":true,"else":false}}}),
        json!({"definitions":{"decision":{"if":{"$id":"urn:inner","type":"string"},"then":true,"else":false}}}),
        json!({"definitions":{"decision":{"if":{"$ref":"urn:external"},"then":true,"else":false}}}),
        json!({"definitions":{"decision":{"if":"invalid","then":true,"else":false}}}),
    ] {
        let mut schema = source.clone();
        if let (Some(schema), Some(added)) = (schema.as_object_mut(), added.as_object()) {
            schema.extend(added.clone());
        }
        let expected = schema.clone();
        compact(&mut schema, &private(&["decision"]));
        sim_assert_eq!(have: schema, want: expected);
    }
    for origins in [
        BTreeMap::new(),
        BTreeMap::from([(
            "decision".to_owned(),
            vec![DefinitionOrigin {
                provider: "k8s".to_owned(),
                document: "example".to_owned(),
                pointer: "/field".to_owned(),
            }],
        )]),
    ] {
        let mut schema = source.clone();
        compact(&mut schema, &origins);
        sim_assert_eq!(have: schema, want: source);
    }
    let mut schema = source.clone();
    schema["definitions"]["decision"]["description"] = Value::String("keep annotations".to_owned());
    let expected = schema.clone();
    compact(&mut schema, &private(&["decision"]));
    sim_assert_eq!(have: schema, want: expected);
}

#[test]
fn deduplication_follows_canonical_children_and_transparent_aliases() -> eyre::Result<()> {
    let source = json!({
        "$defs": {
            "a-leaf": {"type": "integer"},
            "b-leaf": {"type": "integer"},
            "a-parent": {"properties": {"item": {"$ref": "#/$defs/a-leaf"}}},
            "b-parent": {"properties": {"item": {"$ref": "#/$defs/b-leaf"}}},
            "z-alias": {"$ref": "#/$defs/b-parent"},
        },
        "allOf": [
            {"$ref": "#/$defs/a-parent"},
            {"$ref": "#/$defs/b-parent"},
            {"$ref": "#/$defs/z-alias"},
        ],
        "default": {"$ref": "#/$defs/z-alias"},
    });
    let mut schema = source.clone();
    compact(
        &mut schema,
        &private(&["a-leaf", "b-leaf", "a-parent", "b-parent", "z-alias"]),
    );
    sim_assert_eq!(
        have: &schema,
        want: &json!({
            "$defs": {
                "a-leaf": {"type": "integer"},
                "a-parent": {"properties": {"item": {"$ref": "#/$defs/a-leaf"}}},
            },
            "allOf": [
                {"$ref": "#/$defs/a-parent"},
                {"$ref": "#/$defs/a-parent"},
                {"$ref": "#/$defs/a-parent"},
            ],
            "default": {"$ref": "#/$defs/z-alias"},
        }),
    );
    let before = jsonschema::validator_for(&source)?;
    let after = jsonschema::validator_for(&schema)?;
    for input in [json!({"item": 1}), json!({"item": "text"}), json!({})] {
        sim_assert_eq!(have: after.is_valid(&input), want: before.is_valid(&input));
    }
    Ok(())
}

#[test]
fn only_private_originless_definitions_share() {
    let body = json!({"type": "string", "minLength": 3});
    let mut schema = json!({
        "$defs": {"named": body, "provider": body, "private-a": body, "private-b": body},
        "allOf": [
            {"$ref": "#/$defs/named"},
            {"$ref": "#/$defs/provider"},
            {"$ref": "#/$defs/private-a"},
            {"$ref": "#/$defs/private-b"},
        ],
    });
    let mut anonymous = private(&["private-a", "private-b"]);
    anonymous.insert(
        "provider".to_string(),
        vec![DefinitionOrigin {
            provider: "crd".to_string(),
            document: "example".to_string(),
            pointer: "/spec".to_string(),
        }],
    );
    compact(&mut schema, &anonymous);
    sim_assert_eq!(
        have: schema,
        want: json!({
            "$defs": {"named": body, "provider": body, "private-a": body},
            "allOf": [
                {"$ref": "#/$defs/named"},
                {"$ref": "#/$defs/provider"},
                {"$ref": "#/$defs/private-a"},
                {"$ref": "#/$defs/private-a"},
            ],
        }),
    );
}

#[test]
fn both_definition_namespaces_keep_their_reference_syntax() {
    let mut schema = json!({
        "$defs": {"ambiguous": true, "first": true, "second": true},
        "definitions": {"ambiguous": false, "a/name%": false, "second-legacy": false},
        "allOf": [
            {"$ref": "#/$defs/ambiguous"},
            {"$ref": "#/definitions/ambiguous"},
            {"$ref": "#/$defs/first"},
            {"$ref": "#/$defs/second"},
            {"$ref": "#/definitions/a~1name%25"},
            {"$ref": "#/definitions/second-legacy"},
        ],
    });
    compact(
        &mut schema,
        &private(&["ambiguous", "first", "second", "a/name%", "second-legacy"]),
    );
    sim_assert_eq!(
        have: schema,
        want: json!({
            "$defs": {"ambiguous": true, "first": true},
            "definitions": {"ambiguous": false, "a/name%": false},
            "allOf": [
                {"$ref": "#/$defs/ambiguous"},
                {"$ref": "#/definitions/ambiguous"},
                {"$ref": "#/$defs/first"},
                {"$ref": "#/$defs/first"},
                {"$ref": "#/definitions/a~1name%25"},
                {"$ref": "#/definitions/a~1name%25"},
            ],
        }),
    );
}

#[test]
fn scoped_sibling_and_suffix_targets_stay_addressable() {
    let pinned_body = json!({"type": "object", "properties": {"item": {"type": "string"}}});
    let scoped = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "allOf": [{"$ref": "#/$defs/suffix"}],
    });
    let mut schema = json!({
        "$defs": {
            "suffix": pinned_body,
            "sibling": pinned_body,
            "safe-a": pinned_body,
            "safe-b": pinned_body,
            "scoped": scoped,
        },
        "allOf": [
            {"$ref": "#/$defs/suffix/properties/item"},
            {"$ref": "#/$defs/sibling", "title": "At its original address"},
            {"$ref": "#/$defs/safe-a"},
            {"$ref": "#/$defs/safe-b"},
            {"$ref": "#/$defs/scoped"},
        ],
    });
    compact(
        &mut schema,
        &private(&["suffix", "sibling", "safe-a", "safe-b", "scoped"]),
    );
    sim_assert_eq!(
        have: schema,
        want: json!({
            "$defs": {
                "suffix": pinned_body,
                "sibling": pinned_body,
                "safe-a": pinned_body,
                "scoped": scoped,
            },
            "allOf": [
                {"$ref": "#/$defs/suffix/properties/item"},
                {"$ref": "#/$defs/sibling", "title": "At its original address"},
                {"$ref": "#/$defs/safe-a"},
                {"$ref": "#/$defs/safe-a"},
                {"$ref": "#/$defs/scoped"},
            ],
        }),
    );
}

#[test]
fn draft7_ignored_nested_identifiers_leave_outer_references_addressable() -> eyre::Result<()> {
    for identifier in ["id", "$id"] {
        let source = json!({
            "$schema": "http://json-schema.org/draft-07/schema#",
            "definitions": {"left": {"type": "string"}, "right": {"type": "string"}},
            "allOf": [
                {"$ref": "#/definitions/left"},
                {"$ref": "#/definitions/right"},
                {(identifier): "urn:ignored", "$ref": "#/definitions/right"},
            ],
        });
        let mut schema = source.clone();
        compact(&mut schema, &private(&["left", "right"]));
        sim_assert_eq!(have: &schema, want: &source);
        let before = jsonschema::validator_for(&source)?;
        let after = jsonschema::validator_for(&schema)?;
        for (input, valid) in [(json!("string"), true), (json!(12), false)] {
            sim_assert_eq!(have: before.is_valid(&input), want: valid);
            sim_assert_eq!(have: after.is_valid(&input), want: valid);
        }
    }
    Ok(())
}

#[test]
fn opaque_references_do_not_relocate_private_targets() {
    for reference in [
        json!({"$ref": "other.schema.json#/$defs/right"}),
        json!({"$dynamicRef": "#/definitions/right"}),
        json!({"$ref": "#/default"}),
    ] {
        let mut schema = json!({
            "$defs": {"left": {"type": "string"}, "right": {"type": "string"}},
            "default": {"$ref": "#/$defs/right"},
            "allOf": [
                {"$ref": "#/$defs/left"},
                {"$ref": "#/$defs/right"},
                reference,
            ],
        });
        let expected = schema.clone();
        compact(&mut schema, &private(&["left", "right"]));
        sim_assert_eq!(have: schema, want: expected);
    }
}

#[test]
fn cycles_through_document_root_and_other_definitions_stay_separate() {
    let body = json!({
        "type": "object",
        "properties": {"child": {"$ref": "#"}},
    });
    let mut schema = json!({
        "$defs": {
            "a": body,
            "b": body,
            "a-cycle": {"$ref": "#/$defs/b-cycle"},
            "b-cycle": {"$ref": "#/$defs/a-cycle"},
        },
        "allOf": [
            {"$ref": "#/$defs/a"}, {"$ref": "#/$defs/b"}, {"$ref": "#/$defs/a-cycle"},
        ],
    });
    let expected = schema.clone();
    compact(&mut schema, &private(&["a", "b", "a-cycle", "b-cycle"]));
    sim_assert_eq!(have: schema, want: expected);
}

#[test]
fn representative_is_independent_of_definition_insertion_order() {
    let bodies = [
        (
            "first".to_string(),
            json!({"type": "object", "required": ["flag"]}),
        ),
        (
            "second".to_string(),
            json!({"type": "object", "required": ["flag"]}),
        ),
    ];
    let mut left = json!({
        "$defs": bodies.clone().into_iter().collect::<Map<_, _>>(),
        "allOf": [{"$ref": "#/$defs/second"}, {"$ref": "#/$defs/first"}],
    });
    let mut right = json!({
        "$defs": bodies.into_iter().rev().collect::<Map<_, _>>(),
        "allOf": [{"$ref": "#/$defs/second"}, {"$ref": "#/$defs/first"}],
    });
    let anonymous = private(&["first", "second"]);
    compact(&mut left, &anonymous);
    compact(&mut right, &anonymous);
    sim_assert_eq!(have: &left, want: &right);
    sim_assert_eq!(
        have: left,
        want: json!({
            "$defs": {"first": {"type": "object", "required": ["flag"]}},
            "allOf": [{"$ref": "#/$defs/first"}, {"$ref": "#/$defs/first"}],
        }),
    );
}

fn check_predicate_law(
    definitions: &[(&str, Value)],
    expected: &Value,
    cases: &[(Value, bool)],
) -> eyre::Result<()> {
    let schema = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": definitions.iter().map(|(k, v)| (k.to_string(), v.clone())).collect::<Map<_,_>>(),
        "allOf": [{"$ref": "#/definitions/result"}]
    });
    let mut compacted = schema.clone();
    let mut meanings = super::equivalence::Equivalence::default();
    for (name, _) in definitions {
        meanings.define(
            &mut compacted["definitions"][name],
            &format!("#/definitions/{name}"),
        );
    }
    sim_assert_eq!(have: &compacted["definitions"]["result"], want: expected);
    let original = jsonschema::validator_for(&schema)?;
    let compact = jsonschema::validator_for(&compacted)?;
    for (instance, accepted) in cases {
        sim_assert_eq!(have: original.is_valid(instance), want: *accepted, "{instance}");
        sim_assert_eq!(have: compact.is_valid(instance), want: *accepted, "{instance}");
    }
    Ok(())
}

#[test]
fn truthiness_and_its_complement_partition_every_json_kind() -> eyre::Result<()> {
    check_predicate_law(
        &[
            ("truthy", json!({"not":{"enum":[null,false,0,"",[],{}]}})),
            (
                "result",
                json!({"anyOf":[
                    {"type":"number","not":{"const":0}},
                    {"const":true},
                    {"type":"object","minProperties":1},
                    {"type":"array","minItems":1},
                    {"type":"string","minLength":1}
                ]}),
            ),
        ],
        &json!({"$ref":"#/definitions/truthy"}),
        &[
            (Value::Null, false),
            (json!(false), false),
            (json!(true), true),
            (json!(0.0), false),
            (json!(-2), true),
            (json!(0.25), true),
            (json!(""), false),
            (json!("0"), true),
            (json!([]), false),
            (json!([null]), true),
            (json!({}), false),
            (json!({"a":null}), true),
        ],
    )
}

#[test]
fn the_same_property_reads_the_same_child_in_every_boolean_operand() -> eyre::Result<()> {
    let absent = json!({"properties":{"a":false}});
    check_predicate_law(
        &[
            ("absent", absent),
            (
                "positive",
                json!({"properties":{"a":{"properties":{"b":{"const":4}}}}}),
            ),
            (
                "negative",
                json!({"properties":{"a":{"not":{"properties":{"b":{"const":4}}}}}}),
            ),
            (
                "result",
                json!({"allOf":[{"$ref":"#/definitions/positive"},{"$ref":"#/definitions/negative"}]}),
            ),
        ],
        &json!({"$ref":"#/definitions/absent"}),
        &[
            (json!({"a":{"b":4}}), false),
            (json!({"a":{"b":5}}), false),
            (json!({"a":null}), false),
            (json!({"b":4}), true),
            (json!({}), true),
            (Value::Null, true),
            (json!([]), true),
        ],
    )
}

#[test]
fn a_conjunction_can_reuse_a_decision_that_already_implies_its_other_operand() -> eyre::Result<()> {
    let a = json!({"properties":{"left":{"const":"active"}}});
    let b = json!({"properties":{"right":{"const":"active"}}});
    check_predicate_law(
        &[
            ("left", a),
            ("right", b),
            (
                "either",
                json!({"anyOf":[{"$ref":"#/definitions/left"},{"$ref":"#/definitions/right"}]}),
            ),
            (
                "result",
                json!({"if":{"$ref":"#/definitions/left"},"then":{"$ref":"#/definitions/either"},"else":false}),
            ),
        ],
        &json!({"$ref":"#/definitions/left"}),
        &[
            (json!({"left":"active","right":"off"}), true),
            (json!({"left":"off","right":"active"}), false),
            (json!({"left":false,"right":false}), false),
            (json!({}), true),
            (json!(4), true),
        ],
    )
}

#[test]
fn predicate_aliases_resolve_through_structurally_shared_definitions() -> eyre::Result<()> {
    let source = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": {
            "a": {"properties":{"p":{"const":"active"}}},
            "b": {"properties":{"p":{"const":"active"}}},
            "c": {"not":{"not":{"$ref":"#/definitions/b"}}},
            "d": {"allOf":[{"$ref":"#/definitions/c"},{"$ref":"#/definitions/a"}]}
        },
        "allOf": [{"$ref":"#/definitions/d"}]
    });
    let mut compacted = source.clone();
    super::compact_with_canonical_junctions(&mut compacted, &private(&["a", "b", "c", "d"]), true);
    assert!(crate::protected_reference_targets(&compacted).is_some());
    let before = jsonschema::validator_for(&source)?;
    let after = jsonschema::validator_for(&compacted)?;
    for (instance, accepted) in [
        (json!({}), true),
        (json!({"p":"active"}), true),
        (json!({"p":0}), false),
    ] {
        sim_assert_eq!(have: before.is_valid(&instance), want: accepted);
        sim_assert_eq!(have: after.is_valid(&instance), want: accepted);
    }
    Ok(())
}

#[test]
fn prune_redundant_arms_and_care_sets_simplify_pure_junctions() -> eyre::Result<()> {
    let source = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": {
            "a": {"properties": {"a": {"const": 1}}, "required": ["a"], "type": "object"},
            "b": {"properties": {"b": {"const": 1}}, "required": ["b"], "type": "object"},
            "pruned": {
                "allOf": [
                    {"anyOf": [{"$ref": "#/definitions/a"}, {"$ref": "#/definitions/b"}]},
                    {"$ref": "#/definitions/a"}
                ]
            },
            "care_set": {
                "anyOf": [
                    {"$ref": "#/definitions/a"},
                    {"allOf": [{"not": {"$ref": "#/definitions/a"}}, {"$ref": "#/definitions/b"}]}
                ]
            },
            "annotated_any": {
                "anyOf": [
                    {"$ref": "#/definitions/a"},
                    {"allOf": [{"$ref": "#/definitions/a"}, {"description": "kept on match"}]}
                ]
            }
        },
        "allOf": [
            {"$ref": "#/definitions/pruned"},
            {"$ref": "#/definitions/care_set"},
            {"$ref": "#/definitions/annotated_any"}
        ]
    });
    let mut compacted = source.clone();
    super::compact_with_canonical_junctions(
        &mut compacted,
        &private(&["a", "b", "pruned", "care_set", "annotated_any"]),
        true,
    );
    let before = jsonschema::validator_for(&source)?;
    let after = jsonschema::validator_for(&compacted)?;
    let annotations = |validator: &jsonschema::Validator, instance: &Value| {
        let mut values = validator
            .evaluate(instance)
            .iter_annotations()
            // Draft-07 metadata annotations are JSON objects; arrays are Draft 2020-12 `properties` key lists.
            .filter(|entry| entry.annotations.value().is_object())
            .map(|entry| {
                (
                    entry.instance_location.to_string(),
                    entry.annotations.value().to_string(),
                )
            })
            .collect::<Vec<_>>();
        values.sort();
        values
    };
    for instance in [
        json!({}),
        json!({"a": 1}),
        json!({"b": 1}),
        json!({"a": 1, "b": 1}),
        json!(null),
    ] {
        let valid = before.is_valid(&instance);
        sim_assert_eq!(have: after.is_valid(&instance), want: valid, "{instance}");
        if valid {
            sim_assert_eq!(
                have: annotations(&after, &instance),
                want: annotations(&before, &instance),
                "{instance}"
            );
        }
    }
    Ok(())
}

#[test]
fn root_all_of_negated_fact_beside_conditional_disjunction_keeps_constraint() -> eyre::Result<()> {
    // Defect 2 regression (at the document root, outside any definition):
    // `allOf[not x, anyOf[x, if c then t else e]]` must keep the `if c then t else e` arm
    // across all 16 truth assignments to `(x, c, t, e)`.
    let leaf = |k: &str| {
        json!({
            "type": "object",
            "properties": {k: {"const": 1}},
            "required": [k]
        })
    };
    let source = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": {
            "x": leaf("x"),
            "c": leaf("c"),
            "t": leaf("t"),
            "e": leaf("e"),
        },
        "allOf": [
            {"not": {"$ref": "#/definitions/x"}},
            {
                "anyOf": [
                    {"$ref": "#/definitions/x"},
                    {
                        "if": {"$ref": "#/definitions/c"},
                        "then": {"$ref": "#/definitions/t"},
                        "else": {"$ref": "#/definitions/e"}
                    }
                ]
            }
        ]
    });
    let mut compacted = source.clone();
    super::compact_with_canonical_junctions(&mut compacted, &private(&["x", "c", "t", "e"]), true);
    let before = jsonschema::validator_for(&source)?;
    let after = jsonschema::validator_for(&compacted)?;
    for mask in 0u8..16 {
        let doc = json!({
            "x": i32::from((mask & 1) != 0),
            "c": i32::from((mask & 2) != 0),
            "t": i32::from((mask & 4) != 0),
            "e": i32::from((mask & 8) != 0),
        });
        sim_assert_eq!(
            have: after.is_valid(&doc),
            want: before.is_valid(&doc),
            "mask={mask:#06b} doc={doc}"
        );
    }
    Ok(())
}

/// Exhaustive equivalence law (3,600 small junctions × 9 documents): every two-arm `anyOf`/`allOf`
/// (plain and under `not`) over one shared definition `d` and two UNNAMED inline leaves `F`, `G`
/// (unnamed leaves exercise care-set rewrites whose new standalone predicate is unknown, covering
/// both lost-constraint and false-rejection directions such as `anyOf[not(allOf[d,F]), not(allOf[d,G])]`).
#[test]
fn every_small_junction_keeps_its_documents() -> eyre::Result<()> {
    let ref_d = json!({"$ref": "#/definitions/d"});
    let leaf_f = json!({"properties": {"f": {"type": "string"}}});
    let leaf_g = json!({"properties": {"g": {"type": "string"}}});
    let atoms = [ref_d, leaf_f, leaf_g];

    let mut arms = Vec::with_capacity(30);
    for (i, x) in atoms.iter().enumerate() {
        for (j, y) in atoms.iter().enumerate() {
            if i == j {
                continue;
            }
            arms.push(json!({"allOf": [x, y]}));
            arms.push(json!({"anyOf": [x, y]}));
            arms.push(json!({"not": {"allOf": [x, y]}}));
            arms.push(json!({"if": x, "then": y}));
            arms.push(json!({"allOf": [{"not": x}, y]}));
        }
    }

    let mut docs = vec![Value::Null];
    for d in [0, 1] {
        for f in [json!(0), json!("s")] {
            for g in [json!(0), json!("s")] {
                docs.push(json!({"d": d, "f": f, "g": g}));
            }
        }
    }

    let priv_names = private(&["d", "rule"]);
    let def_d = json!({
        "type": "object",
        "properties": {"d": {"const": 1}},
        "required": ["d"]
    });

    for kw in ["anyOf", "allOf"] {
        for x in &arms {
            for y in &arms {
                for neg in [false, true] {
                    let junction = json!({kw: [x, y]});
                    let rule = if neg {
                        json!({"not": junction})
                    } else {
                        junction
                    };
                    let source = json!({
                        "$schema": "http://json-schema.org/draft-07/schema#",
                        "definitions": {
                            "d": def_d,
                            "rule": rule,
                        },
                        "allOf": [{"$ref": "#/definitions/rule"}, {}]
                    });
                    let mut compacted = source.clone();
                    super::compact_with_canonical_junctions(&mut compacted, &priv_names, true);
                    let before = jsonschema::validator_for(&source)?;
                    let after = jsonschema::validator_for(&compacted)?;
                    for doc in &docs {
                        sim_assert_eq!(
                            have: after.is_valid(doc),
                            want: before.is_valid(doc),
                            "kw={kw} neg={neg} x={x} y={y} doc={doc}"
                        );
                    }
                }
            }
        }
    }
    Ok(())
}
