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
                "surge": {"oneOf": [{"type": "string"}, {"type": "integer"}]},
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
    sim_assert_eq!(have: read_as_api_server(published, Some((1, 29))), want: json!({"definitions": {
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
                "port": {"oneOf": [{"type": "string"}, {"type": "integer"}]},
                "surge": {"anyOf": [
                    {"oneOf": [{"type": "string"}, {"type": "integer"}]},
                    {"type": "null"},
                ]},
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

/// The standalone-strict flavour spells both rules out itself, except where null meets
/// alternatives. The server also checks storage sizes and the name of a Service.
#[test]
fn standalone_strict_needs_only_server_checks_and_null_repairs() -> eyre::Result<()> {
    fn without_alternatives(schema: &Value) -> Value {
        match schema {
            Value::Object(members)
                if members.contains_key("oneOf") || members.contains_key("anyOf") =>
            {
                Value::Null
            }
            Value::Object(members) => members
                .iter()
                .map(|(key, member)| (key.clone(), without_alternatives(member)))
                .collect(),
            Value::Array(items) => items.iter().map(without_alternatives).collect(),
            _ => schema.clone(),
        }
    }
    let testdata = test_util::workspace_testdata();
    let mut documents = 0;
    for release in [
        "provider-bundle/kubernetes-json-schema-cache/default/v1.29.0-standalone-strict",
        "upstream-strict-schemas/v1.35.0-standalone-strict",
    ] {
        for document in fs::read_dir(testdata.join(release))? {
            let path = document?.path();
            let is_sized = path
                .file_stem()
                .is_some_and(|name| name.to_string_lossy().starts_with("persistentvolume"));
            if is_sized || path.extension().is_none_or(|extension| extension != "json") {
                continue;
            }
            let published: Value = serde_json::from_slice(&fs::read(&path)?)?;
            let version = release.rsplit('/').next().unwrap_or_default();
            let target = crate::K8sVersionChain::new(vec![version.into()], None).target();
            let actual = read_as_api_server(published.clone(), target);
            let mut expected = published;
            if path
                .file_name()
                .is_some_and(|name| name == "service-v1.json")
            {
                let name = &mut expected["properties"]["metadata"]["properties"]["name"];
                name["pattern"] = match target {
                    Some((1, 29)) => json!("^([a-z]([-a-z0-9]*[a-z0-9])?)?$"),
                    Some((1, 35)) => json!("^([a-z0-9]([-a-z0-9]*[a-z0-9])?)?$"),
                    _ => eyre::bail!("unexpected Service target {target:?}"),
                };
                name["maxLength"] = json!(63);
            }
            assert!(
                without_alternatives(&actual) == without_alternatives(&expected),
                "{} changed",
                path.display()
            );
            documents += 1;
        }
    }
    sim_assert_eq!(have: documents, want: 38);
    Ok(())
}

/// Only the object's name has to fit the Service alphabet and length.
/// A generated prefix can end in a dash and a port has its own naming rules.
#[test]
fn service_name_is_a_dns_1035_label() {
    let published = json!({
        "x-kubernetes-group-version-kind": [{"group": "", "version": "v1", "kind": "Service"}],
        "properties": {
            "metadata": {"properties": {
                "name": {"type": "string"},
                "generateName": {"type": "string"}
            }},
            "spec": {"properties": {"name": {"type": "string"}}}
        }
    });
    sim_assert_eq!(have: read_as_api_server(published, Some((1, 29))), want: json!({
        "x-kubernetes-group-version-kind": [{"group": "", "version": "v1", "kind": "Service"}],
        "additionalProperties": false,
        "properties": {
            "metadata": {"additionalProperties": false, "properties": {
                "name": {
                    "type": ["string", "null"],
                    "pattern": "^([a-z]([-a-z0-9]*[a-z0-9])?)?$",
                    "maxLength": 63
                },
                "generateName": {"type": ["string", "null"]}
            }},
            "spec": {"additionalProperties": false, "properties": {"name": {"type": ["string", "null"]}}}
        }
    }));
}

#[test]
fn service_name_does_not_constrain_shared_metadata() {
    let name = "io.k8s.apimachinery.pkg.apis.meta.v1.ObjectMeta";
    let service = json!({
        "x-kubernetes-group-version-kind": [{"group": "", "version": "v1", "kind": "Service"}],
        "properties": {"metadata": {"$ref": format!("#/definitions/{name}")}}
    });
    let published = json!({"definitions": {
        "io.k8s.api.core.v1.Service": service,
        (name): {"properties": {"name": {"type": "string"}}}
    }});
    let schema = read_as_api_server(published, Some((1, 29)));
    let definitions = &schema["definitions"];
    let reference = &definitions["io.k8s.api.core.v1.Service"]["properties"]["metadata"]["$ref"];
    sim_assert_eq!(have: reference, want: &json!(format!("#/definitions/{name}@service")));
    sim_assert_eq!(
        have: &definitions[format!("{name}@service")]["properties"]["name"],
        want: &json!({
            "type": ["string", "null"],
            "pattern": "^([a-z]([-a-z0-9]*[a-z0-9])?)?$",
            "maxLength": 63
        })
    );
    sim_assert_eq!(
        have: &definitions[name]["properties"]["name"],
        want: &json!({"type": ["string", "null"]})
    );
}

#[test]
fn service_declarations_in_lists_and_named_definitions() {
    let service = json!({
        "x-kubernetes-group-version-kind": [{"group": "", "version": "v1", "kind": "Service"}],
        "properties": {"metadata": {"properties": {"name": {"type": "string"}}}}
    });
    let published = json!({
        "properties": {"items": {"items": service}},
        "definitions": {"Item": service}
    });
    let schema = read_as_api_server(published, Some((1, 29)));
    for resource in [
        &schema["properties"]["items"]["items"],
        &schema["definitions"]["Item"],
    ] {
        sim_assert_eq!(have: &resource["properties"]["metadata"]["properties"]["name"]["maxLength"], want: &json!(63));
    }
}

#[test]
fn service_target_controls_fallback() -> eyre::Result<()> {
    use crate::{K8sSchemaProvider, K8sVersionChain, KubernetesJsonSchemaProvider};
    use helm_schema_core::{ResourceRef, YamlPath};

    let mut provider = KubernetesJsonSchemaProvider::new("v1.29.0-standalone-strict")
        .with_cache_dir(
            test_util::workspace_testdata().join("provider-bundle/kubernetes-json-schema-cache"),
        )
        .with_allow_download(false);
    for (target, digit) in [
        ("v1.28.0", Some(false)),
        ("v1.33.0", Some(false)),
        ("v1.34.0", Some(true)),
        ("v1.35.0", Some(true)),
        ("v1.36.0", None),
    ] {
        provider.versions = K8sVersionChain::new(
            vec![target.into(), "v1.29.0-standalone-strict".into()],
            None,
        );
        let schema = provider
            .lookup(
                &ResourceRef::concrete("v1".into(), "Service".into()),
                &YamlPath(vec!["metadata".into(), "name".into()]),
            )
            .into_schema_fragment()
            .ok_or_else(|| eyre::eyre!("no Service for {target}"))?;
        let name = schema.schema();
        let Some(digit) = digit else {
            assert!(name.get("pattern").is_none() && name.get("maxLength").is_none());
            continue;
        };
        sim_assert_eq!(have: name.get("maxLength"), want: Some(&json!(63)), "{target}");
        let pattern = name
            .get("pattern")
            .and_then(Value::as_str)
            .and_then(helm_schema_core::compiled_regex)
            .ok_or_else(|| eyre::eyre!("missing name pattern for {target}"))?;
        for (word, valid) in [
            ("7up", digit),
            ("7", digit),
            ("a-7", true),
            ("a", true),
            ("bad.name", false),
            ("ABC", false),
            ("-a", false),
            ("a-", false),
        ] {
            sim_assert_eq!(have: pattern.is_match(word), want: valid, "{target} {word}");
        }
    }
    Ok(())
}
