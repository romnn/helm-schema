use std::collections::BTreeMap;

use color_eyre::eyre::{self, OptionExt as _};
use serde_json::{Value, json};
use test_util::prelude::sim_assert_eq;

use crate::{
    HELM_MAX_CHART_FILE_BYTES, compact_for_helm, compact_for_wrapper, deliver_for_helm,
    restore_helm_pointers, shorten_definition_names,
};

fn assert_wrapped_root(shipped: &Value) -> eyre::Result<&Value> {
    let root_keys: Vec<&str> = shipped
        .as_object()
        .ok_or_eyre("root object expected")?
        .keys()
        .map(String::as_str)
        .collect();
    sim_assert_eq!(have: root_keys, want: vec!["$ref", "$schema", "definitions"]);
    sim_assert_eq!(have: shipped.get("$ref"), want: Some(&json!("#d-root")));
    let root_body = shipped
        .pointer("/definitions/d-root")
        .ok_or_eyre("wrapped root definition expected")?;
    sim_assert_eq!(have: root_body.get("$id"), want: Some(&json!("#d-root")));
    Ok(root_body)
}

fn repeated(schema: &mut Value) {
    let literal = "x".repeat(HELM_MAX_CHART_FILE_BYTES / 2);
    schema["properties"]["left"] = json!({"const":literal});
    schema["properties"]["right"] = json!({"const":literal});
}

#[test]
fn sharing_keeps_draft_seven_verdicts() -> eyre::Result<()> {
    let mut schema = json!({
        "$schema":"http://json-schema.org/draft-07/schema#",
        "title":"keep", "$comment":"keep", "x-kubernetes-map-type":"atomic", "default":{},
        "definitions":{"payload":{"allOf":[
            {"properties":{"value":{"type":"integer"},"empty":{}}},
            {"anyOf":[{"not":{"required":["flag"]}},{"required":["value"]}]},
            {"not":{"const":{"$ref":"#a"}}}
        ]}},
        "properties":{
            "a":{"$ref":"#/definitions/payload"},
            "b":{"$ref":"#/definitions/payload"},
            "strict":{"properties":{"keep":{}},"additionalProperties":false}
        }
    });
    repeated(&mut schema);
    let output = compact_for_helm(&schema);
    assert!(output.shared && !output.omitted_descriptions);
    let shared = output.schema;
    let root_body = assert_wrapped_root(&shared)?;
    for key in ["title", "$comment", "default", "x-kubernetes-map-type"] {
        sim_assert_eq!(have: root_body.get(key), want: schema.get(key));
    }
    assert!(root_body.pointer("/properties/a/$id").is_some());
    assert!(root_body.pointer("/properties/b/$ref").is_some());
    sim_assert_eq!(have: &compact_for_helm(&schema).schema, want: &shared);
    let before = jsonschema::validator_for(&schema)?;
    let after = jsonschema::validator_for(&shared)?;
    let mut pointers = shared.clone();
    restore_helm_pointers(&mut pointers);
    let restored = jsonschema::validator_for(&pointers)?;
    for instance in [
        json!({}),
        json!({"a":{"value":1}}),
        json!({"b":{"value":"x"}}),
        json!({"b":{"flag":false}}),
        json!({"b":{"flag":null,"value":0}}),
        json!({"b":{"$ref":"#a"}}),
        json!({"strict":{"keep":[]}}),
        json!({"strict":{"other":true}}),
        json!({"a":null,"b":false}),
    ] {
        sim_assert_eq!(have: restored.is_valid(&instance), want: before.is_valid(&instance), "{instance}");
        sim_assert_eq!(have: after.is_valid(&instance), want: before.is_valid(&instance), "{instance}");
    }
    Ok(())
}

#[test]
fn recursion_stays_local_and_interior_targets_do_not_move() -> eyre::Result<()> {
    let mut schema = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": {
            "alias": {"$ref": "#/definitions/link"},
            "link": {"properties": {
                "data": {"type": "integer"},
                "other": {"$ref": "#/definitions/alias"},
                "next": {"$ref": "#/definitions/link"}
            }}
        },
        "properties": {"start": {"$ref": "#/definitions/alias"}}
    });
    repeated(&mut schema);
    let mut shared = compact_for_helm(&schema).schema;
    assert!(serde_json::to_vec(&shared)?.len() < HELM_MAX_CHART_FILE_BYTES);
    sim_assert_eq!(have: shared.get("$ref"), want: Some(&json!("#d-root")));
    let start = &shared["definitions"]["d-root"]["properties"]["start"];
    assert!(start["$id"].is_string());
    sim_assert_eq!(have: &start["properties"]["next"]["$ref"], want: &start["$id"]);
    sim_assert_eq!(have: &start["properties"]["other"]["$ref"], want: &start["$id"]);
    restore_helm_pointers(&mut shared);
    let validator = jsonschema::validator_for(&shared)?;
    assert!(validator.is_valid(&json!({"start":{"next":{"data":0}}})));
    assert!(!validator.is_valid(&json!({"start":{"next":{"data":false}}})));
    assert!(!validator.is_valid(&json!({"start":{"other":{"data":false}}})));

    schema["properties"]["target"] = json!({"$ref": "#/definitions/link/properties/data"});
    sim_assert_eq!(have: compact_for_helm(&schema), want: crate::shorten_definition_names(&schema));
    Ok(())
}

#[test]
fn automatic_output_tries_the_original_keys_and_finds_repeats_after_stripping() -> eyre::Result<()>
{
    let mut schema = json!({
        "$schema":"http://json-schema.org/draft-07/schema#",
        "$id":"https://example.org/values",
        "definitions":{"":{"type":"integer"}},
        "properties":{"value":{"$ref":"#/definitions/"},"pad":{"const":""}}
    });
    let room = HELM_MAX_CHART_FILE_BYTES - 1 - serde_json::to_vec(&schema)?.len();
    schema["properties"]["pad"]["const"] = json!("x".repeat(room));
    let original = compact_for_helm(&schema);
    assert!(!original.shortened && original.readable_names.is_empty());
    sim_assert_eq!(have: &original.schema, want: &schema);

    schema["properties"] = json!({"value":{"type":"integer"}});
    repeated(&mut schema);
    for key in ["left", "right"] {
        schema["properties"][key]["description"] = json!(key);
    }
    let copy = compact_for_helm(&schema);
    assert!(copy.omitted_descriptions && !copy.shared);
    assert!(serde_json::to_vec(&copy.schema)?.len() < HELM_MAX_CHART_FILE_BYTES);
    sim_assert_eq!(have: &copy.schema["$id"], want: &schema["$id"]);
    Ok(())
}

#[test]
fn only_draft_seven_schema_positions_can_name_a_shared_rule() -> eyre::Result<()> {
    let rule = json!({"type":"string","maxLength":32});
    let mut schema = json!({
        "$schema":"http://json-schema.org/draft-07/schema#",
        "definitions":{"text":rule},
        "properties":{"value":{"properties":{"name":{"$ref":"#/definitions/text"},"alias":{"$ref":"#/definitions/text"}}}},
        "unevaluatedProperties":rule, "dependentSchemas":{"value": rule}, "contentSchema":rule,
        "unevaluatedItems":rule, "prefixItems":[rule], "examples":[rule],
        "dependencies":{"value":["name"]}
    });
    repeated(&mut schema);
    let bytes = serde_json::to_vec(&compact_for_helm(&schema).schema)?;
    assert!(bytes.len() < HELM_MAX_CHART_FILE_BYTES);
    let mut shipped: Value = serde_json::from_slice(&bytes)?;
    let root_body = shipped
        .pointer("/definitions/d-root")
        .ok_or_eyre("wrapped root definition expected")?;
    for key in [
        "unevaluatedProperties",
        "dependentSchemas",
        "contentSchema",
        "unevaluatedItems",
        "prefixItems",
        "examples",
        "dependencies",
    ] {
        sim_assert_eq!(have: root_body.get(key), want: schema.get(key), "{key}");
    }
    restore_helm_pointers(&mut shipped);
    let validator = jsonschema::validator_for(&shipped)?;
    assert!(validator.is_valid(&json!({"name":true,"value":{"name":"ok","alias":"ok"}})));
    assert!(!validator.is_valid(&json!({"name":true,"value":{"name":1}})));
    Ok(())
}

#[test]
fn local_names_and_definition_keys_are_distinct_targets() -> eyre::Result<()> {
    let mut schema = json!({
        "$schema":"http://json-schema.org/draft-07/schema#",
        "definitions":{"a":{"type":"integer"}},
        "properties":{
            "other/~ %":{"$id":"#a","type":"string"},
            "value":{"$ref":"#/definitions/a"},
            "alias":{"$ref":"#a"}
        },
        "contentSchema":{"$id":"#a","type":"boolean"}
    });
    restore_helm_pointers(&mut schema);
    sim_assert_eq!(have: schema.pointer("/properties/alias/$ref"), want: Some(&json!("#/properties/other~1~0%20%25")));
    sim_assert_eq!(have: schema.pointer("/contentSchema/$id"), want: Some(&json!("#a")));
    let validator = jsonschema::validator_for(&schema)?;
    assert!(validator.is_valid(&json!({"value":1, "alias":"txt"})));
    assert!(!validator.is_valid(&json!({"value":"txt"})));
    assert!(!validator.is_valid(&json!({"alias":1})));
    Ok(())
}

#[test]
fn descriptions_are_optional_only_if_the_copy_fits() -> eyre::Result<()> {
    let mut schema = json!({
        "$schema":"http://json-schema.org/draft-07/schema#",
        "title":"keep", "description":"",
        "properties":{"description":{"type":"string"}}
    });
    let count = HELM_MAX_CHART_FILE_BYTES - serde_json::to_vec(&schema)?.len();
    schema["description"] = json!("x".repeat(count));
    let wrapper = compact_for_wrapper(&schema);
    assert!(!wrapper.omitted_descriptions && !wrapper.shared);
    let cli = compact_for_helm(&schema);
    assert!(cli.omitted_descriptions && !cli.shared);
    assert!(cli.schema.pointer("/properties/description").is_some());
    schema["definitions"] = json!({"unused":false,"number":{"type":"integer"}});
    schema["properties"]["value"] = json!({"$ref":"#/definitions/number","type":"string"});
    let copy = compact_for_helm(&schema);
    assert!(copy.omitted_descriptions && !copy.shared);
    assert!(copy.schema.pointer("/properties/value/type").is_some());
    schema["properties"]["reserved"] = json!({"const":"y".repeat(HELM_MAX_CHART_FILE_BYTES)});
    let oversized = compact_for_helm(&schema);
    assert!(!oversized.omitted_descriptions && !oversized.shared);
    sim_assert_eq!(have: oversized.schema.get("title"), want: schema.get("title"));
    sim_assert_eq!(have: oversized.schema.get("description"), want: schema.get("description"));
    Ok(())
}

#[test]
fn a_root_reference_can_reach_its_sibling_definitions() {
    let mut schema = json!({
        "$schema":"http://json-schema.org/draft-07/schema#",
        "$ref":"#a",
        "definitions":{"text":{"$id":"#a","type":"string"}}
    });
    restore_helm_pointers(&mut schema);
    sim_assert_eq!(have: schema.get("$ref"), want: Some(&json!("#/definitions/text")));
}

/// Collects every `($id, path)` and `($ref, path)` pair at JSON Schema positions.
fn collect_anchors_and_refs(
    value: &Value,
    path: &str,
    ids: &mut BTreeMap<String, String>,
    refs: &mut BTreeMap<String, String>,
) {
    if let Value::Object(object) = value {
        if let Some(id) = object.get("$id").and_then(Value::as_str) {
            ids.insert(path.to_owned(), id.to_owned());
        }
        if let Some(reference) = object.get("$ref").and_then(Value::as_str) {
            refs.insert(path.to_owned(), reference.to_owned());
        }
        for (key, child) in object {
            if matches!(key.as_str(), "const" | "enum" | "default" | "examples") {
                continue;
            }
            collect_anchors_and_refs(child, &format!("{path}/{key}"), ids, refs);
        }
    } else if let Value::Array(items) = value {
        for (index, item) in items.iter().enumerate() {
            collect_anchors_and_refs(item, &format!("{path}/{index}"), ids, refs);
        }
    }
}

#[test]
fn oversized_pretty_jumps_directly_to_first_use_with_descriptions() -> eyre::Result<()> {
    // Pretty JSON exceeds 5 MiB while compact-readable and short-defs would both fit.
    // The automatic ladder must skip both slower intermediate forms and emit first-use directly.
    let mut properties = serde_json::Map::new();
    for index in 0..2_000 {
        properties.insert(
            format!("field_{index:04}"),
            json!({
                "allOf": [
                    { "$ref": "#/definitions/values~1very.long.readable.definition.name.for.positive.port" },
                    { "description": "Port number kept when first-use fits." }
                ]
            }),
        );
    }
    let schema = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "$comment": "x".repeat(4_800_000),
        "description": "Root description kept when first-use fits.",
        "definitions": {
            "values/very.long.readable.definition.name.for.positive.port": {
                "type": "integer",
                "minimum": 1,
                "maximum": 65_535,
                "description": "Valid TCP port."
            }
        },
        "properties": properties
    });
    let pretty_len = serde_json::to_vec_pretty(&schema)?.len() + 1;
    let compact_readable_len = serde_json::to_vec(&schema)?.len() + 1;
    let short_defs_len = serde_json::to_vec(&shorten_definition_names(&schema).schema)?.len() + 1;
    assert!(
        pretty_len > HELM_MAX_CHART_FILE_BYTES,
        "pretty={pretty_len}"
    );
    assert!(
        compact_readable_len <= HELM_MAX_CHART_FILE_BYTES,
        "compact_readable={compact_readable_len}"
    );

    let delivered = deliver_for_helm(&schema)?;
    assert!(delivered.compacted);
    assert!(delivered.shared);
    assert!(!delivered.omitted_descriptions);
    assert!(delivered.bytes.len() < short_defs_len);
    assert!(delivered.bytes.len() < compact_readable_len);

    let shipped: Value = serde_json::from_slice(&delivered.bytes)?;
    let root_body = assert_wrapped_root(&shipped)?;
    let defs = shipped
        .get("definitions")
        .and_then(Value::as_object)
        .ok_or_eyre("expected wrapped root definition")?;
    sim_assert_eq!(have: defs.len(), want: 1);
    sim_assert_eq!(have: root_body.get("description"), want: schema.get("description"));
    sim_assert_eq!(have: &shipped, want: &compact_for_helm(&schema).schema);
    sim_assert_eq!(have: &shipped, want: &compact_for_wrapper(&schema).schema);

    let mut restored = shipped;
    restore_helm_pointers(&mut restored);
    let before = jsonschema::validator_for(&schema)?;
    let after = jsonschema::validator_for(&restored)?;
    for instance in [
        json!({}),
        json!({"field_0000": 80, "field_1999": 443}),
        json!({"field_0000": 0}),
        json!({"field_1999": 70_000}),
        json!({"field_1000": "80"}),
    ] {
        sim_assert_eq!(have: after.is_valid(&instance), want: before.is_valid(&instance), "{instance}");
    }
    Ok(())
}

fn wrap_chain(prefix: &str, levels: usize, inner: Value) -> Value {
    let mut node = inner;
    for level in (0..levels).rev() {
        node = json!({ "properties": { format!("{prefix}{level:02}"): node } });
    }
    node
}

fn wrap_instance_chain(prefix: &str, levels: usize, inner: Value) -> Value {
    let mut node = inner;
    for level in (0..levels).rev() {
        node = json!({ format!("{prefix}{level:02}"): node });
    }
    node
}

#[test]
fn first_use_preserves_dollar_id_properties_literal_data_and_nested_definitions() -> eyre::Result<()>
{
    // Build two 50-level chains with distinct wrapper keys so emission splits at depth 48 into
    // root `definitions`, placing `sharedLeaf`'s `$id` inside one definition and referencing it
    // from another definition by plain name.
    let deep_first = wrap_chain(
        "a",
        50,
        json!({ "properties": { "leafFirst": { "$ref": "#/definitions/sharedLeaf" } } }),
    );
    let deep_second = wrap_chain(
        "b",
        50,
        json!({ "properties": { "leafSecond": { "$ref": "#/definitions/sharedLeaf" } } }),
    );
    let mut schema = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": {
            "sharedLeaf": { "type": "integer", "minimum": 1, "maximum": 65535 },
            "sharedText": { "type": "string", "minLength": 2, "maxLength": 32 }
        },
        "properties": {
            "$id": { "$ref": "#/definitions/sharedText" },
            "$ref": { "$ref": "#/definitions/sharedText" },
            "otherText": { "$ref": "#/definitions/sharedText" },
            "literalConst": { "const": { "$id": "#a", "$ref": "#a", "type": "boolean" } },
            "literalEnum": { "enum": [{ "$id": "#a", "type": "boolean" }, "ok"] },
            "literalDefault": { "type": "object", "default": { "$id": "#ghost", "$ref": "#ghost" } },
            "literalExamples": { "type": "object", "examples": [{ "$id": "#ghost", "$ref": "#ghost" }] },
            "deepFirst": deep_first,
            "deepSecond": deep_second
        }
    });
    repeated(&mut schema);

    let delivered = deliver_for_helm(&schema)?;
    assert!(delivered.shared && delivered.bytes.len() <= HELM_MAX_CHART_FILE_BYTES);
    let shipped: Value = serde_json::from_slice(&delivered.bytes)?;
    let root_body = assert_wrapped_root(&shipped)?;
    for ptr in [
        "/properties/$id/$id",
        "/properties/$ref/$ref",
        "/properties/otherText/$ref",
    ] {
        assert!(root_body.pointer(ptr).is_some(), "missing {ptr}");
    }
    let defs = shipped
        .get("definitions")
        .and_then(Value::as_object)
        .ok_or_eyre("expected wrapped root and depth-break definitions")?;
    assert!(defs.len() >= 3);
    let depth_defs: serde_json::Map<String, Value> = defs
        .iter()
        .filter(|(key, _)| key.as_str() != "d-root")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let (mut def_ids, mut def_refs) = (BTreeMap::new(), BTreeMap::new());
    collect_anchors_and_refs(&Value::Object(depth_defs), "", &mut def_ids, &mut def_refs);
    let nested_leaf_anchor = def_ids
        .iter()
        .find(|(path, _)| path.ends_with("/properties/leafFirst"))
        .map(|(_, id)| id.clone())
        .ok_or_eyre("expected shared leaf anchor inside a definition")?;
    assert!(
        def_refs
            .values()
            .any(|reference| reference == &nested_leaf_anchor)
    );
    for keyword in [
        "literalConst",
        "literalEnum",
        "literalDefault",
        "literalExamples",
    ] {
        sim_assert_eq!(
            have: root_body.pointer(&format!("/properties/{keyword}")),
            want: schema.pointer(&format!("/properties/{keyword}")),
            "{keyword}"
        );
    }

    let mut restored = shipped;
    restore_helm_pointers(&mut restored);
    let before = jsonschema::validator_for(&schema)?;
    let after = jsonschema::validator_for(&restored)?;
    let deep_good = wrap_instance_chain("b", 50, json!({ "leafSecond": 80 }));
    let deep_bad = wrap_instance_chain("b", 50, json!({ "leafSecond": 0 }));
    for instance in [
        json!({
            "$id": "ok",
            "$ref": "ok",
            "otherText": "ok",
            "literalConst": { "$id": "#a", "$ref": "#a", "type": "boolean" },
            "literalEnum": "ok",
            "deepSecond": deep_good
        }),
        json!({ "$id": "x" }),
        json!({ "$ref": 123 }),
        json!({ "otherText": "x" }),
        json!({ "deepSecond": deep_bad }),
    ] {
        sim_assert_eq!(have: after.is_valid(&instance), want: before.is_valid(&instance), "{instance}");
    }
    Ok(())
}

#[test]
fn first_use_is_deterministic_and_keeps_anchor_names_stable_under_small_edits() -> eyre::Result<()>
{
    let mut definitions = serde_json::Map::new();
    let mut properties = serde_json::Map::new();
    for rule_index in 0..16 {
        let def_name = format!("values/rule_{rule_index:02}");
        definitions.insert(
            def_name.clone(),
            json!({
                "type": "object",
                "properties": {
                    "code": { "type": "integer", "minimum": rule_index, "maximum": rule_index + 100 },
                    "label": { "type": "string", "minLength": rule_index + 1 }
                }
            }),
        );
        for use_index in 0..4 {
            properties.insert(
                format!("r{rule_index:02}_u{use_index}"),
                json!({ "$ref": format!("#/definitions/{}", def_name.replace('/', "~1")) }),
            );
        }
    }
    let mut base = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": definitions,
        "properties": properties
    });
    repeated(&mut base);

    // Two runs must produce byte-identical output.
    let first_run = deliver_for_helm(&base)?;
    let second_run = deliver_for_helm(&base)?;
    sim_assert_eq!(have: first_run.bytes, want: second_run.bytes);

    // Add one new repeated rule (used 10 times) and one unshared leaf property.
    let mut edited = base;
    let added_rule = json!({
        "type": "object",
        "properties": {
            "timeoutSeconds": { "type": "integer", "minimum": 1, "maximum": 3600 }
        }
    });
    for index in 0..10 {
        edited["properties"][format!("zzzAdded_{index:02}")] = added_rule.clone();
    }
    edited["properties"]["zzzLeafFlag"] = json!({ "type": "boolean" });

    let edited_run = deliver_for_helm(&edited)?;
    let base_schema: Value = serde_json::from_slice(&first_run.bytes)?;
    let edited_schema: Value = serde_json::from_slice(&edited_run.bytes)?;
    let (mut base_ids, mut base_refs) = (BTreeMap::new(), BTreeMap::new());
    let (mut edited_ids, mut edited_refs) = (BTreeMap::new(), BTreeMap::new());
    collect_anchors_and_refs(&base_schema, "", &mut base_ids, &mut base_refs);
    collect_anchors_and_refs(&edited_schema, "", &mut edited_ids, &mut edited_refs);

    assert!(!base_ids.is_empty() && !base_refs.is_empty());
    for (path, id) in &base_ids {
        sim_assert_eq!(have: edited_ids.get(path), want: Some(id), "anchor moved or renamed at {path}");
    }
    for (path, reference) in &base_refs {
        sim_assert_eq!(have: edited_refs.get(path), want: Some(reference), "ref renamed at {path}");
    }
    Ok(())
}

#[test]
fn wrapped_root_keeps_only_schema_ref_and_definitions_and_preserves_metadata() -> eyre::Result<()> {
    let mut schema = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "title": "Chart values",
        "description": "Top-level chart configuration.",
        "x-helm-schema-generated": true,
        "x-helm-schema-policy": { "requested-profile": "full" },
        "type": "object",
        "properties": {
            "a": { "type": "integer", "minimum": 1, "maximum": 65_535 },
            "b": { "type": "integer", "minimum": 1, "maximum": 65_535 }
        }
    });
    repeated(&mut schema);

    let delivered = deliver_for_helm(&schema)?;
    assert!(delivered.compacted && delivered.shared);
    let shipped: Value = serde_json::from_slice(&delivered.bytes)?;
    let root_body = assert_wrapped_root(&shipped)?;
    for key in [
        "title",
        "description",
        "x-helm-schema-generated",
        "x-helm-schema-policy",
    ] {
        sim_assert_eq!(have: root_body.get(key), want: schema.get(key), "{key}");
    }

    let mut restored = shipped;
    restore_helm_pointers(&mut restored);
    sim_assert_eq!(
        have: restored.get("$ref"),
        want: Some(&json!("#/definitions/d-root"))
    );
    let before = jsonschema::validator_for(&schema)?;
    let after = jsonschema::validator_for(&restored)?;
    for instance in [
        json!({}),
        json!({"a": 80, "b": 443}),
        json!({"a": 0}),
        json!({"b": "80"}),
    ] {
        sim_assert_eq!(
            have: after.is_valid(&instance),
            want: before.is_valid(&instance),
            "{instance}"
        );
    }
    Ok(())
}
