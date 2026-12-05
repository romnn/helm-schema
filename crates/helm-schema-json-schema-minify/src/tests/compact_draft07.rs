use std::collections::{BTreeMap, BTreeSet};

use color_eyre::eyre;
use serde_json::{Value, json};
use test_util::prelude::sim_assert_eq;

use super::compact;
use crate::DefinitionOrigin;

fn assert_equivalent(before: &Value, after: &Value, instances: &[Value]) -> eyre::Result<()> {
    let before_v = jsonschema::validator_for(before)?;
    let after_v = jsonschema::validator_for(after)?;
    for instance in instances {
        sim_assert_eq!(
            have: after_v.is_valid(instance),
            want: before_v.is_valid(instance),
            "disagreement on instance {instance}"
        );
    }
    Ok(())
}

#[test]
fn algebraic_rewrites_preserve_draft07_semantics() -> eyre::Result<()> {
    let before = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": {
            "c1": { "properties": { "a": { "const": 1 } }, "required": ["a"], "type": "object" },
            "c2": { "properties": { "b": { "const": 2 } }, "required": ["b"], "type": "object" },
            "c3": { "properties": { "c": { "const": 3 } }, "required": ["c"], "type": "object" },
            "chain": {
                "if": { "$ref": "#/definitions/c1" },
                "then": {
                    "if": { "$ref": "#/definitions/c2" },
                    "then": { "properties": { "x": { "type": "integer" } }, "required": ["x"], "type": "object" },
                    "else": { "$ref": "#/definitions/c3" }
                },
                "else": { "$ref": "#/definitions/c3" }
            },
            "neg_pair": {
                "allOf": [
                    { "if": { "$ref": "#/definitions/c1" }, "then": false },
                    { "if": { "$ref": "#/definitions/c2" }, "then": false }
                ]
            },
            "prop_or": {
                "anyOf": [
                    { "type": "object", "required": ["k"], "properties": { "k": { "const": "x" } } },
                    { "type": "object", "required": ["k"], "properties": { "k": { "const": "y" } } }
                ]
            },
            "prop_and": {
                "allOf": [
                    { "type": "object", "required": ["m"], "properties": { "m": { "type": "string" } } },
                    { "type": "object", "required": ["n"], "properties": { "n": { "type": "integer" } } }
                ]
            }
        },
        "additionalProperties": {},
        "allOf": [
            { "if": { "$ref": "#/definitions/c1" }, "then": { "$ref": "#/definitions/chain" } },
            { "if": { "$ref": "#/definitions/c2" }, "then": { "$ref": "#/definitions/neg_pair" } },
            { "if": { "$ref": "#/definitions/c3" }, "then": { "$ref": "#/definitions/prop_or" } },
            { "if": { "required": ["check"] }, "then": { "$ref": "#/definitions/prop_and" } }
        ]
    });
    let mut anonymous = BTreeMap::<String, Vec<DefinitionOrigin>>::from([
        ("c1".into(), Vec::new()),
        ("c2".into(), Vec::new()),
        ("c3".into(), Vec::new()),
        ("chain".into(), Vec::new()),
        ("neg_pair".into(), Vec::new()),
        ("prop_or".into(), Vec::new()),
        ("prop_and".into(), Vec::new()),
    ]);
    let mut after = before.clone();
    compact(&mut after, &mut anonymous);
    assert!(after.to_string().len() < before.to_string().len());
    assert!(after.get("additionalProperties").is_none());

    let instances = [
        json!({}),
        json!({ "a": 1, "b": 2, "x": 10 }),
        json!({ "a": 1, "b": 2, "x": "bad" }),
        json!({ "a": 1, "b": 9, "c": 3 }),
        json!({ "a": 1, "b": 9 }),
        json!({ "b": 2 }),
        json!({ "c": 3, "k": "x" }),
        json!({ "c": 3, "k": "y" }),
        json!({ "c": 3, "k": "z" }),
        json!({ "c": 3 }),
        json!({ "check": true, "m": "ok", "n": 1 }),
        json!({ "check": true, "m": "ok" }),
        json!({ "check": true, "m": 1, "n": 1 }),
        json!(null),
        json!(42),
    ];
    assert_equivalent(&before, &after, &instances)
}

#[test]
fn distributive_factoring_and_subsumption_preserve_addressed_definitions() -> eyre::Result<()> {
    let gate = json!({ "$ref": "#/definitions/shared-gate" });
    let choices = json!([
        { "allOf": [gate, { "minimum": 10 }] },
        { "allOf": [gate, { "maximum": 2 }] },
        { "allOf": [gate, { "const": 5 }] },
        { "allOf": [gate, { "const": 5 }, { "multipleOf": 5 }] }
    ]);
    let before = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": {
            "shared-gate": { "type": "integer" },
            "addressed": { "anyOf": choices }
        },
        "properties": {
            "factored": { "anyOf": choices },
            "arm": { "$ref": "#/definitions/addressed/anyOf/1" }
        }
    });
    let mut anonymous = BTreeMap::<String, Vec<DefinitionOrigin>>::from([
        ("shared-gate".into(), Vec::new()),
        ("addressed".into(), Vec::new()),
    ]);
    let mut after = before.clone();
    compact(&mut after, &mut anonymous);
    sim_assert_eq!(
        have: after["definitions"]["addressed"]["anyOf"].as_array().map(Vec::len),
        want: Some(4)
    );
    assert!(after.to_string().len() < before.to_string().len());

    let instances: Vec<Value> = [2, 3, 5, 9, 10]
        .into_iter()
        .flat_map(|arm| {
            [
                json!(2),
                json!(3),
                json!(5),
                json!(9),
                json!(10),
                json!(10.5),
            ]
            .into_iter()
            .map(move |factored| json!({ "factored": factored, "arm": arm }))
        })
        .collect();
    assert_equivalent(&before, &after, &instances)
}

#[test]
fn recursive_definitions_are_never_inlined() -> eyre::Result<()> {
    let before = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": {
            "node": {
                "type": "object",
                "properties": {
                    "next": { "$ref": "#/definitions/node" }
                }
            }
        },
        "$ref": "#/definitions/node"
    });
    let mut anonymous = BTreeMap::from([("node".into(), Vec::new())]);
    let mut after = before.clone();
    compact(&mut after, &mut anonymous);
    assert_equivalent(
        &before,
        &after,
        &[
            json!({}),
            json!({ "next": { "next": {} } }),
            json!({ "next": 5 }),
        ],
    )
}

#[test]
fn chained_inlining_never_leaves_dangling_references() -> eyre::Result<()> {
    // `a` precedes `b` alphabetically and references `b`; both are single-use.
    let before = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": {
            "a": { "allOf": [{ "$ref": "#/definitions/b" }, { "minimum": 1 }] },
            "b": { "allOf": [{ "$ref": "#/definitions/c" }, { "maximum": 10 }] },
            "c": { "type": "integer" }
        },
        "properties": {
            "x": { "$ref": "#/definitions/a" }
        }
    });
    let mut anonymous = BTreeMap::from([
        ("a".into(), Vec::new()),
        ("b".into(), Vec::new()),
        ("c".into(), Vec::new()),
    ]);
    let mut after = before.clone();
    compact(&mut after, &mut anonymous);
    assert_equivalent(
        &before,
        &after,
        &[
            json!({ "x": 5 }),
            json!({ "x": 0 }),
            json!({ "x": 11 }),
            json!({ "x": "bad" }),
        ],
    )
}

#[test]
fn distributive_factoring_stays_within_json_recursion_limit() -> eyre::Result<()> {
    let mut defs = serde_json::Map::new();
    let mut anonymous = BTreeMap::new();
    for i in 0..50usize {
        let name = format!("helm-condition-leaf-{i}");
        defs.insert(
            name.clone(),
            json!({ "type": "object", "required": [format!("k{i}")] }),
        );
        anonymous.insert(name, Vec::new());
    }
    let mut arms = Vec::new();
    for i in 0..45usize {
        let mut conj = Vec::new();
        for j in 0..=i {
            conj.push(json!({ "$ref": format!("#/definitions/helm-condition-leaf-{j}") }));
        }
        conj.push(json!({ "type": "object", "required": [format!("tail{i}")] }));
        arms.push(json!({ "allOf": conj }));
    }
    let mut schema = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "type": "object",
        "anyOf": arms,
        "definitions": defs,
    });
    let before = schema.clone();
    compact(&mut schema, &mut anonymous);
    let serialized = serde_json::to_vec(&schema)?;
    let reparsed: Value = serde_json::from_slice(&serialized)?;
    assert_equivalent(
        &before,
        &reparsed,
        &[
            json!({ "k0": 1, "tail0": 1 }),
            json!({ "k0": 1 }),
            json!({}),
        ],
    )
}

#[test]
fn required_paths_and_their_complements_handle_missing_and_nonobject_instances() -> eyre::Result<()>
{
    let path = json!({
        "type": "object", "required": ["a"], "properties": {"a": {
            "type": "object", "required": ["b"], "properties": {"b": {"const": 7}}
        }}
    });
    let missing_or_wrong =
        json!({"properties": {"a": {"properties": {"b": {"not": {"const": 7}}}}}});
    for (original, compacted, complemented) in [
        (path.clone(), json!({"not": missing_or_wrong}), false),
        (json!({"not": path}), missing_or_wrong, true),
    ] {
        let before = json!({"$schema": "http://json-schema.org/draft-07/schema#", "definitions": {}, "properties": {"probe": original}});
        let mut after = before.clone();
        super::paths::compact(&mut after, &BTreeSet::new());
        sim_assert_eq!(have: &after["properties"]["probe"], want: &compacted);
        let validator = jsonschema::validator_for(&after)?;
        for (value, matches) in [
            (json!({"a":{"b":7}}), true),
            (json!({"a":{"b":null}}), false),
            (json!({"a":{}}), false),
            (json!({"a":false}), false),
            (json!({}), false),
            (json!([]), false),
            (Value::Null, false),
        ] {
            let instance = json!({"probe": value});
            sim_assert_eq!(have: validator.is_valid(&instance), want: matches != complemented);
            assert_equivalent(&before, &after, &[instance])?;
        }
    }
    Ok(())
}

#[test]
fn an_overlay_reuses_only_assertions_and_descriptions_at_the_same_unconditional_path()
-> eyre::Result<()> {
    let base = json!({"description": "Threshold", "type": "integer"});
    let before = json!({
        "$schema": "http://json-schema.org/draft-07/schema#", "definitions": {},
        "properties": {"limit": base, "mode": {"const": "active"}},
        "allOf": [{"if": {"required": ["mode"]}, "then": {"properties": {
            "limit": {"type": "integer", "minimum": 3, "description": "Threshold"},
            "other": {"type": "integer", "description": "Threshold"}
        }}}]
    });
    let mut after = before.clone();
    super::paths::compact(&mut after, &BTreeSet::new());
    let mut expected = before.clone();
    expected["allOf"][0]["then"]["properties"]["limit"] = json!({"minimum": 3});
    sim_assert_eq!(have: &after, want: &expected);
    assert_equivalent(
        &before,
        &after,
        &[
            json!({"limit": 1}),
            json!({"mode": "active", "limit": 1}),
            json!({"mode": "inactive", "limit": 5}),
            json!({"mode": "active", "limit": 4}),
            json!({"mode": "active", "other": "no"}),
            json!({"limit": null}),
            json!(false),
        ],
    )
}

#[test]
fn positive_property_annotations_and_addressed_definitions_keep_their_locations() {
    let before = json!({
        "$schema":"http://json-schema.org/draft-07/schema#",
        "definitions":{
            "note":{"description":"Read me", "type":"number"},
            "also":{"$ref":"#/definitions/note"},
            "guard":{"type":"object","required":["key"],"properties":{"key":{"const":1}}}
        },
        "properties":{
            "positive":{"type":"object","required":["value"],"properties":{"value":{"$ref":"#/definitions/also"}}},
            "addressed":{"$ref":"#/definitions/guard/properties/key"},
            "data":{"const":{"type":"object","required":["key"],"properties":{"key":false}}}
        }
    });
    let mut after = before.clone();
    super::paths::compact(&mut after, &BTreeSet::from(["guard".into()]));
    sim_assert_eq!(have: after, want: before);
}

#[test]
fn an_accepting_alternative_keeps_inline_and_referenced_property_descriptions() -> eyre::Result<()>
{
    let before = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": {"note": {"description": "Set a label", "type": "string"}},
        "type": "object",
        "anyOf": [
            {"properties": {"namespace": {}}},
            {"properties": {"enabled": {"description": "Enable monitoring"}}},
            {"properties": {"label": {"$ref": "#/definitions/note"}}}
        ]
    });
    let mut after = before.clone();
    super::compact_property_tests(&mut after);
    super::simplify_document(&mut after, &BTreeSet::new(), true);
    let arms = after["anyOf"].as_array().expect("alternatives");
    assert!(
        arms.iter()
            .any(|arm| arm.pointer("/properties/enabled/description")
                == Some(&json!("Enable monitoring")))
    );
    assert!(
        arms.iter()
            .any(|arm| arm.pointer("/properties/label/$ref") == Some(&json!("#/definitions/note")))
    );
    assert_equivalent(
        &before,
        &after,
        &[
            json!({}),
            json!({"label": 3}),
            json!({"enabled": true}),
            json!(false),
        ],
    )
}
