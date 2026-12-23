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

fn assert_equivalent_with_annotations(
    before: &Value,
    after: &Value,
    instances: &[Value],
) -> eyre::Result<()> {
    let before_v = jsonschema::validator_for(before)?;
    let after_v = jsonschema::validator_for(after)?;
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
    for instance in instances {
        let valid = before_v.is_valid(instance);
        sim_assert_eq!(
            have: after_v.is_valid(instance),
            want: valid,
            "validation disagreement on {instance}"
        );
        if valid {
            sim_assert_eq!(
                have: annotations(&after_v, instance),
                want: annotations(&before_v, instance),
                "annotation disagreement on {instance}"
            );
        }
    }
    Ok(())
}

#[test]
fn conditional_claims_keep_their_annotations_and_the_paths_they_report() -> eyre::Result<()> {
    let before = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": {
            "g1": {"properties": {"mode": {"const": "a"}}, "required": ["mode"], "type": "object"},
            "g2": {"properties": {"flag": {"const": true}}, "required": ["flag"], "type": "object"},
            "note": {"description": "documented rule", "type": "integer"}
        },
        "allOf": [
            {
                "if": {"$ref": "#/definitions/g1"},
                "then": {"not": {"$ref": "#/definitions/g2"}}
            },
            {
                "if": {"allOf": [
                    {"$ref": "#/definitions/g1"},
                    {"not": {"properties": {"sub": {"properties": {"port": {"type": "null"}}}}}}
                ]},
                "then": {"properties": {"sub": {"properties": {"port": {"type": "integer"}}}}}
            },
            {
                "if": {"allOf": [
                    {"$ref": "#/definitions/g2"},
                    {"properties": {"sub": {"properties": {"host": {"minLength": 1}}}}, "required": ["sub"]}
                ]},
                "then": {"properties": {"sub": {"properties": {"host": {"type": "string"}}}}}
            },
            {
                "if": {"$ref": "#/definitions/g1"},
                "then": {"properties": {"documented": {"$ref": "#/definitions/note"}}}
            }
        ]
    });
    let mut after = before.clone();
    let mut anonymous = BTreeMap::from([("g1".into(), Vec::new()), ("g2".into(), Vec::new())]);
    compact(&mut after, &mut anonymous);
    let instances = [
        json!({}),
        json!(null),
        json!(7),
        json!({"mode": "a", "flag": true}),
        json!({"mode": "a", "flag": false, "sub": {"port": 80}, "documented": 3}),
        json!({"mode": "a", "flag": false, "sub": {"port": null}}),
        json!({"mode": "a", "flag": false, "sub": {"port": "bad"}}),
        json!({"mode": "b", "flag": true, "sub": {"host": "ok"}}),
        json!({"mode": "b", "flag": true, "sub": {"host": ""}}),
        json!({"mode": "b", "flag": true, "sub": {"host": 42}}),
        json!({"mode": "b", "flag": true}),
        json!({"mode": "a", "documented": "bad"}),
    ];
    assert_equivalent_with_annotations(&before, &after, &instances)?;
    assert_reports_every_path(&before, &after, &instances)
}

/// Compaction may respell a claim and never moves it: every path the source schema reports for a
/// refused document is still reported.
fn assert_reports_every_path(
    before: &Value,
    after: &Value,
    instances: &[Value],
) -> eyre::Result<()> {
    let before = jsonschema::validator_for(before)?;
    let after = jsonschema::validator_for(after)?;
    let paths = |validator: &jsonschema::Validator, instance: &Value| {
        validator
            .iter_errors(instance)
            .map(|error| error.instance_path().to_string())
            .collect::<BTreeSet<_>>()
    };
    for instance in instances {
        let (reported, kept) = (paths(&before, instance), paths(&after, instance));
        sim_assert_eq!(have: kept.is_empty(), want: reported.is_empty(), "verdict on {instance}");
        let lost = reported
            .difference(&kept)
            .filter(|path| !path.is_empty())
            .collect::<Vec<_>>();
        sim_assert_eq!(have: lost, want: Vec::<&String>::new(), "paths lost for {instance}");
    }
    Ok(())
}

/// The root clause refuses exactly what the located claims refuse. Each claim still reports at
/// its own path, and a test of the claimed value does not separate claims that share a condition.
#[test]
fn a_root_clause_never_absorbs_a_located_claim() -> eyre::Result<()> {
    let on = json!({"properties": {"on": {"const": true}}, "required": ["on"], "type": "object"});
    let named = json!({"properties": {"name": {"minLength": 1}}, "required": ["name"]});
    let text = json!({"properties": {"name": {"type": "string"}}});
    let present = json!({"not": {"properties": {"port": {"type": "null"}}}});
    let number = json!({"properties": {"port": {"type": "integer"}}});
    let deep = json!({"properties": {"sub": {"not": {"properties": {"size": {"const": 0}}}}}, "required": ["sub"]});
    let size = json!({"properties": {"sub": {"properties": {"size": {"type": "integer"}}}}});
    let before = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": {"on": on, "text": text, "number": number},
        "allOf": [
            {"if": {"allOf": [{"$ref": "#/definitions/on"}, named]}, "then": text},
            {"if": {"allOf": [{"$ref": "#/definitions/on"}, present]}, "then": number},
            {"if": {"allOf": [{"$ref": "#/definitions/on"}, deep]}, "then": size},
            {
                "if": {"anyOf": [
                    {"allOf": [
                        {"$ref": "#/definitions/on"},
                        named,
                        {"not": {"$ref": "#/definitions/text"}},
                    ]},
                    {"allOf": [
                        {"$ref": "#/definitions/on"},
                        present,
                        {"not": {"$ref": "#/definitions/number"}},
                    ]},
                ]},
                "then": false,
            },
        ],
    });
    let mut after = before.clone();
    let mut anonymous =
        BTreeMap::from(["on", "text", "number"].map(|name| (name.into(), Vec::new())));
    compact(&mut after, &mut anonymous);
    let instances = [json!(true), json!(false)]
        .into_iter()
        .flat_map(|on| {
            [json!(""), json!("a"), json!(7), json!(null)]
                .into_iter()
                .flat_map(move |name| {
                    let on = on.clone();
                    [json!(null), json!(80), json!("80")].into_iter().flat_map(move |port| {
                        let (on, name) = (on.clone(), name.clone());
                        [json!({}), json!(3), json!({"size": 0}), json!({"size": "1"}), json!({"size": 1})]
                            .into_iter()
                            .map(move |sub| json!({"on": on, "name": name, "port": port, "sub": sub}))
                    })
                })
        })
        .chain([json!({}), json!(7), json!({"on": true}), json!({"on": true, "name": 7})])
        .collect::<Vec<_>>();
    assert_equivalent(&before, &after, &instances)?;
    assert_reports_every_path(&before, &after, &instances)
}

#[test]
fn nested_swapped_if_and_common_branch_arms_factor_exactly() -> eyre::Result<()> {
    let before = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": {
            "a": {"properties": {"a": {"const": 1}}, "required": ["a"], "type": "object"},
            "b": {"properties": {"b": {"const": 1}}, "required": ["b"], "type": "object"},
            "x": {"properties": {"x": {"type": "integer"}}, "required": ["x"], "type": "object"},
            "y": {"properties": {"y": {"type": "string"}}, "required": ["y"], "type": "object"},
            "z": {"properties": {"z": {"type": "boolean"}}, "required": ["z"], "type": "object"},
            "swapped_then": {
                "if": {"$ref": "#/definitions/a"},
                "then": {
                    "if": {"$ref": "#/definitions/b"},
                    "then": {"$ref": "#/definitions/z"},
                    "else": {"$ref": "#/definitions/y"}
                },
                "else": {"$ref": "#/definitions/z"}
            },
            "swapped_else": {
                "if": {"$ref": "#/definitions/a"},
                "then": {"$ref": "#/definitions/z"},
                "else": {
                    "if": {"$ref": "#/definitions/b"},
                    "then": {"$ref": "#/definitions/y"},
                    "else": {"$ref": "#/definitions/z"}
                }
            },
            "common_all": {
                "if": {"$ref": "#/definitions/a"},
                "then": {"allOf": [{"$ref": "#/definitions/x"}, {"$ref": "#/definitions/y"}]},
                "else": {"allOf": [{"$ref": "#/definitions/x"}, {"$ref": "#/definitions/z"}]}
            },
            "common_any": {
                "if": {"$ref": "#/definitions/b"},
                "then": {"anyOf": [{"$ref": "#/definitions/x"}, {"$ref": "#/definitions/y"}]},
                "else": {"anyOf": [{"$ref": "#/definitions/x"}, {"$ref": "#/definitions/z"}]}
            }
        },
        "allOf": [
            {"$ref": "#/definitions/swapped_then"},
            {"$ref": "#/definitions/swapped_else"},
            {"$ref": "#/definitions/common_all"},
            {"$ref": "#/definitions/common_any"}
        ]
    });
    let mut after = before.clone();
    let mut anonymous = BTreeMap::from([
        ("a".into(), Vec::new()),
        ("b".into(), Vec::new()),
        ("x".into(), Vec::new()),
        ("y".into(), Vec::new()),
        ("z".into(), Vec::new()),
        ("swapped_then".into(), Vec::new()),
        ("swapped_else".into(), Vec::new()),
        ("common_all".into(), Vec::new()),
        ("common_any".into(), Vec::new()),
    ]);
    compact(&mut after, &mut anonymous);
    assert!(after.to_string().len() < before.to_string().len());
    let mut instances = vec![json!(null), json!(0), json!([])];
    for a in [0, 1] {
        for b in [0, 1] {
            for x in [json!(1), json!("no")] {
                for y in [json!("s"), json!(0)] {
                    for z in [json!(true), json!(0)] {
                        instances.push(json!({"a": a, "b": b, "x": x, "y": y, "z": z}));
                    }
                }
            }
        }
    }
    assert_equivalent_with_annotations(&before, &after, &instances)
}

#[test]
fn pure_ref_beside_false_in_all_of_collapses_while_annotated_ref_is_preserved() -> eyre::Result<()>
{
    let before = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": {
            "pure": {"type": "string"},
            "annotated": {"description": "kept", "type": "string"}
        },
        "properties": {
            "drop_pure": {"allOf": [{"$ref": "#/definitions/pure"}, false]},
            "keep_ann": {"allOf": [{"$ref": "#/definitions/annotated"}, false]}
        }
    });
    let mut after = before.clone();
    super::simplify_document(&mut after, &BTreeSet::new(), false);
    sim_assert_eq!(have: &after["properties"]["drop_pure"], want: &json!(false));
    sim_assert_eq!(
        have: &after["properties"]["keep_ann"],
        want: &json!({"allOf": [{"$ref": "#/definitions/annotated"}, false]})
    );
    assert_equivalent_with_annotations(
        &before,
        &after,
        &[
            json!({}),
            json!({"drop_pure": "x"}),
            json!({"keep_ann": "x"}),
        ],
    )
}

/// A test at the document root can mean exactly what a located claim means, or imply it. The
/// claim keeps its own spelling, also as a shared definition and beside such a test.
#[test]
fn an_equivalent_test_never_replaces_a_located_claim() -> eyre::Result<()> {
    let definitions = json!({
        "on": {"properties": {"on": {"const": true}}, "required": ["on"], "type": "object"},
        "name_allowed": {"anyOf": [
            {"properties": {"name": {"type": "string"}}},
            {"properties": {"name": {"not": {"minProperties": 1}}}},
        ]},
        "port_refused": {
            "properties": {"port": {"not": {"type": "integer"}}},
            "required": ["port"],
            "type": "object",
        },
        "port_claim": {"properties": {"port": {"type": "integer"}}},
    });
    let on = json!({"$ref": "#/definitions/on"});
    let port_claim = json!({"$ref": "#/definitions/port_claim"});
    let port_allowed = json!({"not": {"$ref": "#/definitions/port_refused"}});
    let before = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": definitions,
        "allOf": [
            {
                "if": on,
                "then": {"properties": {"name": {"anyOf": [
                    {"type": "string"},
                    {"not": {"minProperties": 1}},
                ]}}},
            },
            {"if": {"$ref": "#/definitions/name_allowed"}, "then": port_claim},
            {"if": on, "then": {"allOf": [port_allowed, port_claim]}},
            {
                "if": {"properties": {"size": {"type": "integer"}}, "required": ["size"]},
                "then": {"allOf": [
                    {"properties": {"size": {"type": "string"}}},
                    {"properties": {"port": {"maximum": 90}}},
                ]},
            },
        ],
    });
    let anonymous = ["on", "name_allowed", "port_refused", "port_claim"]
        .map(|name| (name.to_owned(), Vec::new()))
        .into();
    let mut after = before.clone();
    crate::definition_graph::compact_with_canonical_junctions(&mut after, &anonymous, true);
    let mut instances = vec![json!({}), json!(7)];
    for on in [json!(true), json!(false)] {
        for name in [json!("a"), json!({}), json!({"a": 1})] {
            for port in [json!(80), json!(99), json!("80"), json!(null)] {
                for size in [json!(1), json!("1")] {
                    instances.push(json!({"on": on, "name": name, "port": port, "size": size}));
                }
            }
        }
    }
    assert_equivalent(&before, &after, &instances)?;
    assert_reports_every_path(&before, &after, &instances)
}
