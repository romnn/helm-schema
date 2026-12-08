//! Canonical metadata integration tests.

use helm_schema_json_schema_walk::{
    ReferenceSiblings, SchemaMetadataIndex, SchemaValueMetadata, canonical_json_string,
    visit_subschemas, visit_subschemas_mut,
};
use serde_json::{Value, json};
use test_util::prelude::sim_assert_eq;

fn assert_exact_lengths(value: &Value, index: &SchemaMetadataIndex) {
    sim_assert_eq!(
        have: index.get(value).map(|metadata| metadata.canonical().byte_len()),
        want: Some(canonical_json_string(value).len())
    );
    match value {
        Value::Array(items) => {
            for item in items {
                assert_exact_lengths(item, index);
            }
        }
        Value::Object(object) => {
            for value in object.values() {
                assert_exact_lengths(value, index);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

#[test]
fn metadata_lengths_match_canonical_serialization() {
    let schema = json!({
        "allOf": [
            { "const": "quote: \"; control: \n; unicode: π" },
            { "enum": [null, true, false, -12.5, 42] }
        ],
        "properties": {
            "nested": {
                "items": { "type": ["string", "null"] },
                "type": "array"
            }
        }
    });
    let index = SchemaMetadataIndex::new(&schema);

    assert_exact_lengths(&schema, &index);
}

#[test]
fn unsafe_scope_follows_schema_positions_not_data_payloads() {
    let schema = json!({
        "properties": {
            "safe": {
                "examples": [{ "$id": "ordinary data" }],
                "type": "object"
            },
            "unsafe": {
                "allOf": [{ "$id": "nested schema scope" }]
            }
        }
    });
    let index = SchemaMetadataIndex::new(&schema);
    let safe = schema.pointer("/properties/safe");
    let unsafe_schema = schema.pointer("/properties/unsafe");

    sim_assert_eq!(
        have: safe.and_then(|value| index.get(value)).map(SchemaValueMetadata::contains_unsafe_reference_scope_keyword),
        want: Some(false)
    );
    sim_assert_eq!(
        have: unsafe_schema.and_then(|value| index.get(value)).map(SchemaValueMetadata::contains_unsafe_reference_scope_keyword),
        want: Some(true)
    );
    sim_assert_eq!(
        have: index.get(&schema).map(SchemaValueMetadata::contains_unsafe_reference_scope_keyword),
        want: Some(true)
    );
}

#[test]
fn reference_sibling_scopes_remain_visible_in_metadata() {
    let schema = json!({
        "$ref": "#/$defs/target",
        "properties": {"scoped": {"$id": "nested.json"}}
    });
    let index = SchemaMetadataIndex::new(&schema);
    sim_assert_eq!(
        have: index.get(&schema).map(SchemaValueMetadata::contains_unsafe_reference_scope_keyword),
        want: Some(true)
    );
}

#[test]
fn complete_child_visitors_keep_reference_leaf_policy_explicit() {
    let mut schema = json!({
        "$ref": "#/$defs/target",
        "properties": {"value": {"type": "string"}},
        "examples": [{"type": "integer"}]
    });
    let mut legacy = Vec::new();
    visit_subschemas(&schema, ReferenceSiblings::Skip, &mut |child| {
        legacy.push(child.clone());
    });
    sim_assert_eq!(have: legacy, want: Vec::<Value>::new());
    let mut complete = Vec::new();
    visit_subschemas(&schema, ReferenceSiblings::Visit, &mut |child| {
        complete.push(child.clone());
    });
    sim_assert_eq!(have: complete, want: vec![json!({"type": "string"})]);
    visit_subschemas_mut(&mut schema, ReferenceSiblings::Visit, &mut |child| {
        *child = json!({"type": "boolean"});
    });
    sim_assert_eq!(have: schema, want: json!({
        "$ref": "#/$defs/target",
        "properties": {"value": {"type": "boolean"}},
        "examples": [{"type": "integer"}]
    }));
}

#[test]
fn canonical_json_sorts_nested_objects_and_preserves_array_order() -> Result<(), serde_json::Error>
{
    let want = r#"{"a":[{"a":1,"z":0},2,1],"z":{"a":"line\n","b":true}}"#;
    let unsorted = r#"{"z":{"b":true,"a":"line\n"},"a":[{"z":0,"a":1},2,1]}"#;
    for input in [want, unsorted] {
        let value: Value = serde_json::from_str(input)?;
        sim_assert_eq!(have: canonical_json_string(&value), want: want);
    }
    Ok(())
}

#[test]
fn schema_objects_index_and_compact_byte_len_match_full_index() {
    let schema = json!({
        "allOf": [
            { "const": "quote: \"; control: \n; unicode: π" },
            { "enum": [null, true, false, -12.5, 0, 42, -999_999_999] }
        ],
        "properties": {
            "nested": {
                "items": { "type": ["string", "null"] },
                "type": "array"
            },
            "ref_leaf": { "$ref": "#/definitions/foo" },
            "ref_ext": { "$ref": "external.json" },
            "t_null": { "type": "null" },
            "t_bool": { "type": "boolean" },
            "t_int": { "type": "integer" },
            "t_num": { "type": "number" },
            "t_str": { "type": "string" },
            "t_arr": { "type": "array" },
            "t_obj": { "type": "object" },
            "t_custom": { "type": "custom" }
        }
    });
    let full = SchemaMetadataIndex::new(&schema);
    let objects_only = SchemaMetadataIndex::new_schema_objects(&schema);
    for ptr in [
        "",
        "/allOf/0",
        "/allOf/1",
        "/properties/nested",
        "/properties/nested/items",
        "/properties/ref_leaf",
        "/properties/ref_ext",
        "/properties/t_null",
        "/properties/t_bool",
        "/properties/t_int",
        "/properties/t_num",
        "/properties/t_str",
        "/properties/t_arr",
        "/properties/t_obj",
        "/properties/t_custom",
    ] {
        let node = schema.pointer(ptr);
        sim_assert_eq!(
            have: node.and_then(|v| objects_only.get(v)),
            want: node.and_then(|v| full.get(v))
        );
        sim_assert_eq!(
            have: node.map(helm_schema_json_schema_walk::compact_json_byte_len),
            want: node.map(|v| canonical_json_string(v).len())
        );
    }
}
