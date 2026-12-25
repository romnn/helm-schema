use std::fs;

use color_eyre::eyre;
use serde_json::{Value, json};
use test_util::prelude::sim_assert_eq;

use super::read_as_api_server;

/// A place admits null unless it is a property its object requires, which holds through a
/// reference too: the required one names a copy of the definition that refuses null. A type that
/// declares its fields has no others.
#[test]
fn a_document_reads_as_the_api_server_reads_an_object() {
    let published = json!({"definitions": {
        "Container": {
            "type": "object",
            "required": ["name", "port", "probe"],
            "properties": {
                "name": {"type": "string"},
                "image": {"type": "string"},
                "args": {"type": "array", "items": {"type": "string"}},
                "labels": {"type": "object", "additionalProperties": {"type": "string"}},
                "port": {"oneOf": [{"type": "string"}, {"type": "integer"}]},
                "probe": {"$ref": "#/definitions/Probe"},
                "startup": {"$ref": "#/definitions/Probe"},
            },
        },
        "Extension": {"type": "object"},
        "Probe": {"type": "object", "properties": {"path": {"type": "string"}}},
    }});
    let probe = |declared: Value| {
        json!({
            "type": declared,
            "properties": {"path": {"type": ["string", "null"]}},
            "additionalProperties": false,
        })
    };
    sim_assert_eq!(have: read_as_api_server(published), want: json!({"definitions": {
        "Container": {
            "type": ["object", "null"],
            "required": ["name", "port", "probe"],
            "properties": {
                "name": {"type": "string"},
                "image": {"type": ["string", "null"]},
                "args": {"type": ["array", "null"], "items": {"type": ["string", "null"]}},
                "labels": {
                    "type": ["object", "null"],
                    "additionalProperties": {"type": ["string", "null"]},
                },
                "port": {"oneOf": [{"type": ["string", "null"]}, {"type": ["integer", "null"]}]},
                "probe": {"$ref": "#/definitions/Probe@required"},
                "startup": {"$ref": "#/definitions/Probe"},
            },
            "additionalProperties": false,
        },
        "Extension": {"type": ["object", "null"]},
        "Probe": probe(json!(["object", "null"])),
        "Probe@required": probe(json!("object")),
    }}));
}

/// The standalone-strict flavour spells both rules out itself.
#[test]
fn the_reading_leaves_the_standalone_strict_flavour_alone() -> eyre::Result<()> {
    let testdata = test_util::workspace_testdata();
    let mut documents = 0;
    for release in [
        "provider-bundle/kubernetes-json-schema-cache/default/v1.29.0-standalone-strict",
        "upstream-strict-schemas/v1.35.0-standalone-strict",
    ] {
        for document in fs::read_dir(testdata.join(release))? {
            let path = document?.path();
            if path.extension().is_none_or(|extension| extension != "json") {
                continue;
            }
            let published: Value = serde_json::from_slice(&fs::read(&path)?)?;
            assert!(
                read_as_api_server(published.clone()) == published,
                "{} changed",
                path.display()
            );
            documents += 1;
        }
    }
    sim_assert_eq!(have: documents, want: 40);
    Ok(())
}
