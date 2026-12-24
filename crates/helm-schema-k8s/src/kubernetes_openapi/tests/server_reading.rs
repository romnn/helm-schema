use std::fs;
use std::path::PathBuf;

use color_eyre::eyre;
use serde_json::{Value, json};
use test_util::prelude::sim_assert_eq;

use super::read_as_api_server;

/// A place admits null unless it is a property its object requires, which holds through a
/// reference too: the required one names a copy of the definition that refuses null. A type that
/// declares its fields has no others, unless it says that it keeps them.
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
                "raw": {"type": "null"},
            },
        },
        "Extension": {"type": "object"},
        "Preserving": {
            "type": "object",
            "properties": {},
            "x-kubernetes-preserve-unknown-fields": true,
        },
        "Probe": {"type": "object", "properties": {"path": {"type": "string"}}},
    }});
    let probe = |declared: Value| {
        json!({
            "type": declared,
            "properties": {"path": {"type": ["string", "null"]}},
            "additionalProperties": false,
        })
    };
    let read = read_as_api_server(published);
    sim_assert_eq!(have: read, want: json!({"definitions": {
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
                "raw": {"type": "null"},
            },
            "additionalProperties": false,
        },
        "Extension": {"type": ["object", "null"]},
        "Preserving": {
            "type": ["object", "null"],
            "properties": {},
            "x-kubernetes-preserve-unknown-fields": true,
        },
        "Probe": probe(json!(["object", "null"])),
        "Probe@required": probe(json!("object")),
    }}));
    sim_assert_eq!(have: read_as_api_server(read.clone()), want: read);
}

/// The bundled documents of every release and flavour, by path.
fn bundled_documents() -> eyre::Result<Vec<(PathBuf, Value)>> {
    let bundle = test_util::workspace_testdata()
        .join("provider-bundle/kubernetes-json-schema-cache/default");
    let mut documents = Vec::new();
    for release in fs::read_dir(bundle)? {
        for document in fs::read_dir(release?.path())? {
            let path = document?.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                let document = serde_json::from_slice(&fs::read(&path)?)?;
                documents.push((path, document));
            }
        }
    }
    Ok(documents)
}

/// The standalone-strict flavour spells both rules out itself, and reading any document again
/// changes nothing, so a document means the same however often and in whichever flavour it is read.
#[test]
fn the_reading_is_idempotent_and_leaves_the_standalone_strict_flavour_alone() -> eyre::Result<()> {
    let mut standalone_strict = 0;
    for (path, published) in bundled_documents()? {
        let read = read_as_api_server(published.clone());
        assert!(
            read_as_api_server(read.clone()) == read,
            "{} changes when it is read again",
            path.display()
        );
        if path
            .parent()
            .is_some_and(|release| release.ends_with("v1.29.0-standalone-strict"))
        {
            assert!(read == published, "{} changed", path.display());
            standalone_strict += 1;
        }
    }
    sim_assert_eq!(have: standalone_strict, want: 36);
    Ok(())
}
