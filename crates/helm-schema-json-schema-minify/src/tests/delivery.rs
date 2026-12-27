use color_eyre::eyre;
use serde_json::{Value, json};
use test_util::prelude::sim_assert_eq;

use crate::{
    HELM_MAX_CHART_FILE_BYTES, compact_for_helm, compact_for_wrapper, restore_helm_pointers,
};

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
    for key in ["title", "$comment", "default", "x-kubernetes-map-type"] {
        sim_assert_eq!(have: shared.get(key), want: schema.get(key));
    }
    assert!(shared.pointer("/properties/a/$id").is_some());
    assert!(shared.pointer("/properties/b/$ref").is_some());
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
    let start = &shared["properties"]["start"];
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
    for key in [
        "unevaluatedProperties",
        "dependentSchemas",
        "contentSchema",
        "unevaluatedItems",
        "prefixItems",
        "examples",
        "dependencies",
    ] {
        sim_assert_eq!(have: shipped.get(key), want: schema.get(key), "{key}");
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
