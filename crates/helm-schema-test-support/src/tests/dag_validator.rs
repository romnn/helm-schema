use std::collections::BTreeSet;

use color_eyre::eyre;
use jsonschema::Draft;
use serde_json::{Value, json};
use test_util::prelude::sim_assert_eq;

use crate::acceptance::dag_validator::{Draft07DagValidator, FastValidator};
use crate::acceptance::screen::{helm_ready, parse_helm_ready};
use crate::helm::adjudication::ValuesViolationKey;

fn assert_matches_jsonschema(
    schema: &Value,
    instances: &[Value],
    expect_dag: bool,
) -> eyre::Result<()> {
    let reference = jsonschema::options()
        .with_draft(Draft::Draft7)
        .build(schema)
        .map_err(|err| eyre::eyre!("reference schema compiles: {err}"))?;
    let dag = Draft07DagValidator::try_compile(schema, true);
    sim_assert_eq!(have: dag.is_some(), want: expect_dag);
    let fast = FastValidator::compile_draft7(schema, "test")?;
    for instance in instances {
        let ref_valid = reference.is_valid(instance);
        sim_assert_eq!(
            have: fast.is_valid(instance),
            want: ref_valid,
            "verdict mismatch for instance {instance}"
        );
        if let Some(dag) = &dag {
            let dag_violations: BTreeSet<ValuesViolationKey> =
                dag.collect_violations(instance).into_iter().collect();
            let ref_violations: BTreeSet<ValuesViolationKey> = reference
                .iter_errors(instance)
                .map(|error| ValuesViolationKey::new(&error))
                .collect();
            sim_assert_eq!(
                have: dag_violations,
                want: ref_violations,
                "violation set mismatch for instance {instance}"
            );
        }
    }
    Ok(())
}

#[test]
fn dag_matches_jsonschema_across_draft7_keywords_and_property_names() -> eyre::Result<()> {
    let schema = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": {
            "shortKey": {
                "type": "string",
                "minLength": 2,
                "maxLength": 4,
                "pattern": "^[a-z]+$"
            },
            "sharedBranch": {
                "anyOf": [
                    {"type": "integer", "minimum": 1, "maximum": 10},
                    {"type": "string", "enum": ["auto", "none"]}
                ]
            }
        },
        "type": "object",
        "required": ["mode"],
        "properties": {
            "mode": {"$ref": "#/definitions/sharedBranch"},
            "backup": {"$ref": "#/definitions/sharedBranch"},
            "nullableField": {"type": "string", "nullable": true},
            "unicode": {"type": "string", "minLength": 2, "maxLength": 3},
            "tuple": {
                "type": "array",
                "items": [{"type": "integer"}, {"type": "string"}],
                "additionalItems": {"type": "boolean"}
            },
            "labels": {
                "type": "object",
                "propertyNames": {"$ref": "#/definitions/shortKey"},
                "additionalProperties": {"type": "string"}
            },
            "exactOne": {
                "oneOf": [
                    {"type": "integer", "multipleOf": 2},
                    {"type": "integer", "multipleOf": 3}
                ]
            }
        },
        "if": {
            "properties": {"mode": {"const": "auto"}}
        },
        "then": {
            "required": ["backup"]
        },
        "else": {
            "not": {"required": ["forbidden"]}
        }
    });

    let instances = vec![
        json!({"mode": 5}),
        json!({"mode": 5.0}),
        json!({"mode": 5.5}),
        json!({"mode": "auto"}),
        json!({"mode": "auto", "backup": 2}),
        json!({"mode": "none", "forbidden": true}),
        json!({"mode": 2, "nullableField": null}),
        json!({"mode": 2, "nullableField": "ok"}),
        json!({"mode": 2, "unicode": "a"}),
        json!({"mode": 2, "unicode": "aé"}),
        json!({"mode": 2, "unicode": "aé😀"}),
        json!({"mode": 2, "unicode": "aé😀x"}),
        json!({"mode": 2, "tuple": [1, "a", true, false]}),
        json!({"mode": 2, "tuple": [1, "a", "bad"]}),
        // Multiple property keys exercise stack-address reuse inside `propertyNames`.
        json!({"mode": 2, "labels": {"ok": "v", "badkey": "v"}}),
        json!({"mode": 2, "labels": {"badkey": "v", "ok": "v"}}),
        json!({"mode": 2, "labels": {"ab": "1", "cd": "2", "ef": "3"}}),
        json!({"mode": 2, "exactOne": 4}),
        json!({"mode": 2, "exactOne": 6}),
        json!({"mode": 2, "exactOne": 5}),
    ];

    assert_matches_jsonschema(&schema, &instances, true)
}

#[test]
fn dag_matches_jsonschema_on_pattern_properties() -> eyre::Result<()> {
    let schema = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "properties": {"ignorePolicy": {"minLength": 2}},
        "patternProperties": {
            "^ignorePolicy": {"type": "string"},
            "/x$": {"required": ["y"]}
        }
    });
    let instances = [
        json!({}),
        json!([1]),
        json!({"other": 1}),
        json!({"ignorePolicy": "ab", "ignorePolicy.foo": "c"}),
        json!({"ignorePolicy": "a"}),
        json!({"ignorePolicy": 1, "ignorePolicy.foo": 2}),
        json!({"ignorePolicy/x": {}}),
        json!({"a/x": {}, "b/x": {"y": 1}}),
    ];
    assert_matches_jsonschema(&schema, &instances, true)
}

/// Boolean and empty `contains` schemas reject empty arrays while malformed `contains` stays ineligible.
#[test]
fn dag_matches_jsonschema_on_boolean_contains() -> eyre::Result<()> {
    for schema in [
        json!({"$schema": "http://json-schema.org/draft-07/schema#", "contains": true}),
        json!({"$schema": "http://json-schema.org/draft-07/schema#", "contains": {}}),
        json!({"$schema": "http://json-schema.org/draft-07/schema#", "contains": false}),
    ] {
        assert_matches_jsonschema(
            &schema,
            &[
                json!([]),
                json!([null]),
                json!([1, "a"]),
                json!(null),
                json!(true),
                json!(42),
                json!("text"),
                json!({}),
            ],
            true,
        )?;
    }

    // Malformed `contains` must stay ineligible so `jsonschema` rejects it.
    let invalid = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "contains": 123
    });
    sim_assert_eq!(
        have: Draft07DagValidator::try_compile(&invalid, true).is_some(),
        want: false
    );
    eyre::ensure!(
        FastValidator::compile_draft7(&invalid, "invalid-contains").is_err(),
        "malformed contains schema must fail FastValidator compilation"
    );
    Ok(())
}

/// Schema-form `contains` matches `jsonschema` across `$ref`, negation, `items`, and recursion.
#[test]
fn dag_matches_jsonschema_on_contains() -> eyre::Result<()> {
    let schema = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": {
            "target": {"type": "integer", "minimum": 10},
            "alwaysFalse": false,
            "nested": {
                "contains": {"$ref": "#/definitions/nested"}
            },
            "sharedContains": {
                "contains": {"enum": ["client-id"]}
            }
        },
        "type": "object",
        "properties": {
            "direct": {"contains": {"type": "integer", "minimum": 10}},
            "refTarget": {"contains": {"$ref": "#/definitions/target"}},
            "refFalse": {"contains": {"$ref": "#/definitions/alwaysFalse"}},
            "withItems": {
                "minItems": 1,
                "items": {"type": "string"},
                "contains": {"enum": ["required"]}
            },
            "negatedMembership": {
                "not": {
                    "type": "array",
                    "contains": {"enum": ["client-id"]}
                }
            },
            "diamond": {
                "allOf": [
                    {"$ref": "#/definitions/sharedContains"},
                    {"$ref": "#/definitions/sharedContains"}
                ]
            },
            "recursive": {"$ref": "#/definitions/nested"}
        }
    });
    let instances = [
        json!({}),
        json!({"direct": []}),
        json!({"direct": [1, "x"]}),
        json!({"direct": ["x", 10, false]}),
        json!({"direct": "not-an-array"}),
        json!({"refTarget": []}),
        json!({"refTarget": [9, "10"]}),
        json!({"refTarget": [10]}),
        json!({"refFalse": []}),
        json!({"refFalse": [1]}),
        json!({"refFalse": {"k": 1}}),
        json!({"withItems": []}),
        json!({"withItems": [1, "other"]}),
        json!({"withItems": ["other", "required"]}),
        json!({"withItems": [1, "required"]}),
        json!({"negatedMembership": []}),
        json!({"negatedMembership": ["other"]}),
        json!({"negatedMembership": ["other", "client-id"]}),
        json!({"negatedMembership": "client-id"}),
        json!({"diamond": []}),
        json!({"diamond": ["other"]}),
        json!({"diamond": ["client-id"]}),
        json!({"recursive": []}),
        json!({"recursive": [[]]}),
        json!({"recursive": [1]}),
        json!({"recursive": [[1]]}),
    ];
    assert_matches_jsonschema(&schema, &instances, true)
}

/// Reading the installed schema resolves a shared rule's plain name for both validators.
#[test]
fn dag_judges_an_installed_schema_with_named_definitions() -> eyre::Result<()> {
    let installed = helm_ready(&json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "$comment": "x".repeat(helm_schema::output::HELM_MAX_CHART_FILE_BYTES),
        "definitions": {
            "values/name": {"type": "string", "minLength": 1},
            "values/count": {"type": "integer", "minimum": 1, "maximum": 100}
        },
        "properties": {
            "name": {"$ref": "#/definitions/values~1name"},
            "alias": {"$ref": "#/definitions/values~1name"},
            "backupCount": {"$ref": "#/definitions/values~1count"},
            "count": {"$ref": "#/definitions/values~1count"}
        }
    }))?;
    let raw: Value = serde_json::from_slice(&installed)?;
    sim_assert_eq!(have: raw.get("$ref"), want: Some(&json!("#d-root")));
    let root = &raw["definitions"]["d-root"];
    let name = &root["properties"]["backupCount"]["$id"];
    assert!(
        name.as_str()
            .is_some_and(|id| id.starts_with('#') && !id.starts_with("#/"))
    );
    sim_assert_eq!(have: &root["properties"]["count"], want: &json!({"$ref": name}));

    let schema = parse_helm_ready(&installed)?;
    sim_assert_eq!(
        have: schema.get("$ref"),
        want: Some(&json!("#/definitions/d-root"))
    );
    sim_assert_eq!(
        have: &schema["definitions"]["d-root"]["properties"]["count"],
        want: &json!({"$ref": "#/definitions/d-root/properties/backupCount"})
    );
    let documents = [
        (json!({"name": "ok", "alias": "ok", "count": 1}), true),
        (json!({"name": ""}), false),
        (json!({"alias": 1}), false),
        (json!({"count": "ok"}), false),
        (json!({"backupCount": 1, "count": 101}), false),
        (json!({"backupCount": 0, "count": 100}), false),
    ];
    let judge = FastValidator::compile_draft7(&schema, "installed")?;
    for (document, accepted) in &documents {
        sim_assert_eq!(have: judge.is_valid(document), want: *accepted, "{document}");
    }
    assert_matches_jsonschema(&schema, &documents.map(|(document, _)| document), true)
}

#[test]
fn dag_supports_guarded_recursion_and_falls_back_on_cycles() -> eyre::Result<()> {
    let guarded_recursive = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": {
            "node": {
                "type": "object",
                "properties": {
                    "next": {"$ref": "#/definitions/node"}
                }
            }
        },
        "$ref": "#/definitions/node"
    });
    assert_matches_jsonschema(
        &guarded_recursive,
        &[json!({"next": {"next": {}}}), json!({"next": 1})],
        true,
    )?;

    let unguarded_cycle = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": {
            "loopA": {"allOf": [{"$ref": "#/definitions/loopB"}]},
            "loopB": {"allOf": [{"$ref": "#/definitions/loopA"}]}
        },
        "$ref": "#/definitions/loopA"
    });
    sim_assert_eq!(
        have: Draft07DagValidator::try_compile(&unguarded_cycle, true).is_some(),
        want: false
    );

    let invalid = json!({"$schema": "http://json-schema.org/draft-07/schema#", "type": 123});
    eyre::ensure!(
        FastValidator::compile_draft7(&invalid, "invalid").is_err(),
        "invalid schema must fail FastValidator compilation"
    );
    Ok(())
}

#[test]
fn dag_root_guard_condition_matches_wrapped_jsonschema() -> eyre::Result<()> {
    let schema = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": {
            "enabled": {
                "type": "object",
                "required": ["enabled"],
                "properties": {"enabled": {"const": true}}
            }
        },
        "allOf": [
            {
                "if": {"$ref": "#/definitions/enabled"},
                "then": {"required": ["url"]}
            }
        ]
    });
    let condition = json!({"$ref": "#/definitions/enabled"});
    let mut dag = Draft07DagValidator::new_for_root_guards(&schema, false)
        .ok_or_else(|| eyre::eyre!("expected guard DAG to initialize"))?;
    let node = dag
        .compile_condition(&schema, &condition)
        .ok_or_else(|| eyre::eyre!("expected guard condition to compile"))?;
    let wrapper = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": schema["definitions"],
        "allOf": [condition]
    });
    let reference =
        jsonschema::validator_for(&wrapper).map_err(|err| eyre::eyre!("compile wrapper: {err}"))?;
    for instance in [
        json!({}),
        json!({"enabled": true}),
        json!({"enabled": false}),
        json!({"enabled": "true"}),
    ] {
        sim_assert_eq!(
            have: dag.is_valid_node(node, &instance),
            want: reference.is_valid(&instance),
            "guard mismatch on {instance}"
        );
    }
    Ok(())
}

struct IneligibleCase {
    label: &'static str,
    schema: Value,
    force_draft7: bool,
    instance: Value,
}

fn ineligible_scope_and_dialect_cases() -> Vec<IneligibleCase> {
    vec![
        IneligibleCase {
            label: "draft-2020-12 root",
            schema: json!({"$schema": "https://json-schema.org/draft/2020-12/schema", "type": "object"}),
            force_draft7: false,
            instance: json!({}),
        },
        IneligibleCase {
            label: "missing $schema without force_draft7",
            schema: json!({"type": "object"}),
            force_draft7: false,
            instance: json!({}),
        },
        IneligibleCase {
            label: "nested $schema",
            schema: json!({
                "$schema": "http://json-schema.org/draft-07/schema#",
                "properties": {"a": {"$schema": "http://json-schema.org/draft-07/schema#", "type": "string"}}
            }),
            force_draft7: false,
            instance: json!({"a": "ok"}),
        },
        IneligibleCase {
            label: "$id scope",
            schema: json!({"$schema": "http://json-schema.org/draft-07/schema#", "$id": "https://example.test/s", "type": "object"}),
            force_draft7: false,
            instance: json!({}),
        },
        IneligibleCase {
            label: "$ref crossing ancestor $id scope",
            schema: json!({
                "$schema": "http://json-schema.org/draft-07/schema#",
                "definitions": {
                    "scoped": {
                        "$id": "https://example.test/scoped.json",
                        "properties": {"inner": {"type": "string"}}
                    }
                },
                "$ref": "#/definitions/scoped/properties/inner"
            }),
            force_draft7: false,
            instance: json!("ok"),
        },
        IneligibleCase {
            label: "$ref with validation sibling",
            schema: json!({
                "$schema": "http://json-schema.org/draft-07/schema#",
                "definitions": {"s": {"type": "string"}},
                "$ref": "#/definitions/s",
                "minLength": 2
            }),
            force_draft7: false,
            instance: json!("a"),
        },
    ]
}

fn ineligible_keyword_cases() -> Vec<IneligibleCase> {
    vec![
        IneligibleCase {
            label: "patternProperties beside additionalProperties",
            schema: json!({
                "$schema": "http://json-schema.org/draft-07/schema#",
                "patternProperties": {"^a": {"type": "integer"}},
                "additionalProperties": false
            }),
            force_draft7: false,
            instance: json!({"a1": 1}),
        },
        IneligibleCase {
            label: "dependencies",
            schema: json!({"$schema": "http://json-schema.org/draft-07/schema#", "dependencies": {"a": ["b"]}}),
            force_draft7: false,
            instance: json!({"a": 1}),
        },
        IneligibleCase {
            label: "minContains",
            schema: json!({"$schema": "http://json-schema.org/draft-07/schema#", "contains": {"type": "integer"}, "minContains": 2}),
            force_draft7: false,
            instance: json!([1, "x"]),
        },
        IneligibleCase {
            label: "uniqueItems",
            schema: json!({"$schema": "http://json-schema.org/draft-07/schema#", "uniqueItems": true}),
            force_draft7: false,
            instance: json!([1, 1]),
        },
        IneligibleCase {
            label: "contentMediaType",
            schema: json!({"$schema": "http://json-schema.org/draft-07/schema#", "contentMediaType": "application/json"}),
            force_draft7: false,
            instance: json!("{}"),
        },
        IneligibleCase {
            label: "contentSchema",
            schema: json!({"$schema": "http://json-schema.org/draft-07/schema#", "contentSchema": {"type": "object"}}),
            force_draft7: false,
            instance: json!("{}"),
        },
        IneligibleCase {
            label: "orphan then without if",
            schema: json!({"$schema": "http://json-schema.org/draft-07/schema#", "then": {"type": "integer"}}),
            force_draft7: false,
            instance: json!("x"),
        },
        IneligibleCase {
            label: "additionalItems without tuple items",
            schema: json!({"$schema": "http://json-schema.org/draft-07/schema#", "items": {"type": "integer"}, "additionalItems": false}),
            force_draft7: false,
            instance: json!([1, 2]),
        },
        IneligibleCase {
            label: "unknown vendor extension",
            schema: json!({"$schema": "http://json-schema.org/draft-07/schema#", "x-custom-rule": true, "type": "object"}),
            force_draft7: false,
            instance: json!({}),
        },
    ]
}

#[test]
fn ineligible_schemas_fall_back_conservatively_to_jsonschema() -> eyre::Result<()> {
    let cases = ineligible_scope_and_dialect_cases()
        .into_iter()
        .chain(ineligible_keyword_cases());

    for IneligibleCase {
        label,
        schema,
        force_draft7,
        instance,
    } in cases
    {
        sim_assert_eq!(
            have: Draft07DagValidator::try_compile(&schema, force_draft7).is_some(),
            want: false,
            "{label}: schema must be ineligible for Draft07DagValidator"
        );
        let reference = if force_draft7 {
            jsonschema::options()
                .with_draft(Draft::Draft7)
                .build(&schema)
        } else {
            jsonschema::validator_for(&schema)
        }
        .map_err(|err| eyre::eyre!("{label}: reference compile failed: {err}"))?;
        let fast = if force_draft7 {
            FastValidator::compile_draft7(&schema, label)?
        } else {
            FastValidator::compile(&schema, label)?
        };
        sim_assert_eq!(
            have: fast.is_valid(&instance),
            want: reference.is_valid(&instance),
            "{label}: fallback verdict mismatch"
        );
    }

    let duplicate_required = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "type": "object",
        "required": ["a", "a"]
    });
    sim_assert_eq!(
        have: Draft07DagValidator::try_compile(&duplicate_required, false).is_some(),
        want: false,
        "duplicate required entries must be ineligible so jsonschema meta-validation rejects them"
    );
    eyre::ensure!(
        FastValidator::compile(&duplicate_required, "duplicate-required").is_err(),
        "duplicate required must fail FastValidator compilation via jsonschema fallback"
    );
    Ok(())
}

#[test]
fn dag_collect_violations_matches_jsonschema_across_edge_cases() -> eyre::Result<()> {
    let schema = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": {
            "alwaysFalse": false,
            "sharedLeaf": {
                "type": "object",
                "required": ["must"],
                "properties": {
                    "a/b~c": {"type": "integer", "minimum": 10}
                },
                "additionalProperties": false
            },
            "branchA": {"allOf": [{"$ref": "#/definitions/sharedLeaf"}]},
            "branchB": {"allOf": [{"$ref": "#/definitions/sharedLeaf"}]}
        },
        "type": "object",
        "minProperties": 1,
        "maxProperties": 5,
        "properties": {
            "diamond": {
                "allOf": [
                    {"$ref": "#/definitions/branchA"},
                    {"$ref": "#/definitions/branchB"}
                ]
            },
            "noPropsClosed": {
                "type": "object",
                "additionalProperties": false
            },
            "emptyPropsClosed": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            },
            "refFalseAddl": {
                "type": "object",
                "additionalProperties": {"$ref": "#/definitions/alwaysFalse"}
            },
            "tupleClosed": {
                "type": "array",
                "minItems": 1,
                "maxItems": 2,
                "items": [{"type": "string"}],
                "additionalItems": false
            },
            "noNames": {
                "type": "object",
                "propertyNames": false
            },
            "falseField": false
        },
        "additionalProperties": false
    });

    let instances = vec![
        json!({}),
        json!({"extra1": 1, "extra2": 2}),
        json!({"diamond": {"a/b~c": 3, "unknown": true}}),
        json!({"noPropsClosed": {"x": 1, "y": "two"}}),
        json!({"emptyPropsClosed": {"x": 1, "y": "two"}}),
        json!({"refFalseAddl": {"k/1~2": "nope"}}),
        json!({"tupleClosed": []}),
        json!({"tupleClosed": [42, "extra", "third"]}),
        json!({"noNames": {"a": 1}}),
        json!({"falseField": null}),
        json!({"a": 1, "b": 2, "c": 3, "d": 4, "e": 5, "f": 6}),
    ];

    assert_matches_jsonschema(&schema, &instances, true)
}
