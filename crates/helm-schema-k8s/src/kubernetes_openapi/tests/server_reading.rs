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

/// Walks an inline standalone document alongside the raw published release catalog and applies
/// only the independently listed valid-zero removals.
fn apply_expected_valid_zeros(
    inline: &mut Value,
    declaration: &Value,
    declaration_name: Option<&str>,
    catalog: &Value,
) {
    const EXPECTED: [(&str, &str); 18] = [
        ("io.k8s.api.core.v1.HTTPHeader", "value"),
        ("io.k8s.api.core.v1.Sysctl", "value"),
        ("io.k8s.api.core.v1.ISCSIVolumeSource", "lun"),
        ("io.k8s.api.core.v1.ISCSIPersistentVolumeSource", "lun"),
        ("io.k8s.api.core.v1.ScaleIOVolumeSource", "secretRef"),
        (
            "io.k8s.api.core.v1.ScaleIOPersistentVolumeSource",
            "secretRef",
        ),
        ("io.k8s.api.core.v1.PreferredSchedulingTerm", "preference"),
        ("io.k8s.api.core.v1.LimitRangeSpec", "limits"),
        ("io.k8s.api.apps.v1.StatefulSetSpec", "serviceName"),
        ("io.k8s.api.apps.v1.ControllerRevision", "revision"),
        ("io.k8s.api.batch.v1.PodFailurePolicy", "rules"),
        ("io.k8s.api.discovery.v1.EndpointSlice", "endpoints"),
        ("io.k8s.api.networking.v1.NetworkPolicySpec", "podSelector"),
        ("io.k8s.api.rbac.v1.RoleRef", "apiGroup"),
        ("io.k8s.api.storage.v1.CSIDriver", "spec"),
        ("io.k8s.api.storage.v1.CSINode", "spec"),
        ("io.k8s.api.storage.v1.CSINodeSpec", "drivers"),
        (
            "io.k8s.apiextensions-apiserver.pkg.apis.apiextensions.v1.CustomResourceDefinitionVersion",
            "served",
        ),
    ];

    let resolved_name = declaration
        .get("$ref")
        .and_then(Value::as_str)
        .and_then(|reference| reference.strip_prefix("#/definitions/"))
        .or(declaration_name);
    let source = resolved_name
        .and_then(|name| catalog.get("definitions").and_then(|defs| defs.get(name)))
        .unwrap_or(declaration);

    if let Some(type_name) = resolved_name
        && let Some((_, optional)) = EXPECTED.iter().find(|(owner, _)| *owner == type_name)
        && let Value::Object(object) = inline
    {
        if let Some(Value::Array(required)) = object.get_mut("required") {
            required.retain(|name| name != optional);
            if required.is_empty() {
                object.remove("required");
            }
        }
        if let Some(Value::Object(property)) = object
            .get_mut("properties")
            .and_then(Value::as_object_mut)
            .and_then(|fields| fields.get_mut(*optional))
            && let Some(declared) = property.get_mut("type")
            && declared.is_string()
        {
            *declared = json!([declared.take(), "null"]);
        }
    }

    if let Some(Value::Object(fields)) = inline.get_mut("properties") {
        for (name, field) in fields {
            if let Some(source_field) = source.get("properties").and_then(|props| props.get(name)) {
                apply_expected_valid_zeros(field, source_field, None, catalog);
            }
        }
    }
    if let Some(items) = inline.get_mut("items")
        && let Some(source_items) = source.get("items")
    {
        apply_expected_valid_zeros(items, source_items, None, catalog);
    }
}

/// The standalone-strict flavour spells both rules out itself, except where null meets
/// alternatives.
/// The server also checks storage sizes, Service names, and selected fields whose zero value is
/// valid or defaulted.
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
    for (release, catalog_path) in [
        (
            "provider-bundle/kubernetes-json-schema-cache/default/v1.29.0-standalone-strict",
            "provider-bundle/kubernetes-json-schema-cache/default/v1.29.0/_definitions.json",
        ),
        (
            "upstream-strict-schemas/v1.35.0-standalone-strict",
            "provider-bundle/kubernetes-json-schema-cache/default/v1.35.0/_definitions.json",
        ),
    ] {
        let raw_catalog: Value = serde_json::from_slice(&fs::read(testdata.join(catalog_path))?)?;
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
            let (root_name, root_schema) = raw_catalog["definitions"]
                .as_object()
                .and_then(|defs| {
                    defs.iter().find(|(_, schema)| {
                        schema.get("x-kubernetes-group-version-kind")
                            == expected.get("x-kubernetes-group-version-kind")
                    })
                })
                .ok_or_else(|| eyre::eyre!("missing catalog type for {}", path.display()))?;
            apply_expected_valid_zeros(&mut expected, root_schema, Some(root_name), &raw_catalog);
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

fn valid_zero_test_catalog() -> Value {
    json!({"definitions": {
        "io.k8s.api.core.v1.HTTPHeader": {
            "required": ["name", "value"],
            "properties": {"name": {"type": "string"}, "value": {"type": "string"}}
        },
        "example.HTTPHeader": {
            "required": ["name", "value"],
            "properties": {"name": {"type": "string"}, "value": {"type": "string"}}
        },
        "io.k8s.api.rbac.v1.RoleRef": {
            "required": ["apiGroup", "kind", "name"],
            "properties": {
                "apiGroup": {"type": "string"},
                "kind": {"type": "string"},
                "name": {"type": "string"}
            }
        },
        "io.k8s.api.storage.v1.CSIDriver": {
            "required": ["spec"],
            "properties": {"spec": {"$ref": "#/definitions/io.k8s.api.storage.v1.CSIDriverSpec"}}
        },
        "io.k8s.api.storage.v1.CSIDriverSpec": {
            "type": "object",
            "properties": {"attachRequired": {"type": "boolean"}}
        },
        "io.k8s.api.storage.v1.CSINode": {
            "required": ["spec"],
            "properties": {"spec": {"$ref": "#/definitions/io.k8s.api.storage.v1.CSINodeSpec"}}
        },
        "io.k8s.api.storage.v1.CSINodeSpec": {
            "type": "object",
            "required": ["drivers"],
            "properties": {"drivers": {"type": "array", "items": {"type": "object"}}}
        },
        "io.k8s.api.apps.v1.ControllerRevision": {
            "required": ["revision"],
            "properties": {"revision": {"type": "integer"}}
        },
        "io.k8s.apiextensions-apiserver.pkg.apis.apiextensions.v1.CustomResourceDefinitionVersion": {
            "required": ["name", "served", "storage"],
            "properties": {
                "name": {"type": "string"},
                "served": {"type": "boolean"},
                "storage": {"type": "boolean"}
            }
        },
        "io.k8s.api.scheduling.v1.PriorityClass": {
            "required": ["value"],
            "properties": {"value": {"type": "integer"}}
        },
        "io.k8s.api.discovery.v1.ForZone": {
            "required": ["name"],
            "properties": {"name": {"type": "string"}}
        },
        "io.k8s.api.storage.v1.TokenRequest": {
            "required": ["audience"],
            "properties": {"audience": {"type": "string"}}
        },
        "io.k8s.api.batch.v1.PodFailurePolicyOnPodConditionsPattern": {
            "required": ["status", "type"],
            "properties": {"status": {"type": "string"}, "type": {"type": "string"}}
        },
        "io.k8s.api.core.v1.ContainerPort": {
            "required": ["containerPort"],
            "properties": {"containerPort": {"type": "integer"}}
        },
        "io.k8s.api.core.v1.ServicePort": {
            "required": ["port"],
            "properties": {"port": {"type": "integer"}}
        }
    }})
}

fn assert_relaxed_catalog_release(defs: &Value, target: Option<(u32, u32)>) {
    let crd_version =
        "io.k8s.apiextensions-apiserver.pkg.apis.apiextensions.v1.CustomResourceDefinitionVersion";
    for (owner, want_required, field, field_type) in [
        (
            "io.k8s.api.core.v1.HTTPHeader",
            Some(json!(["name"])),
            "value",
            "string",
        ),
        (
            "io.k8s.api.rbac.v1.RoleRef",
            Some(json!(["kind", "name"])),
            "apiGroup",
            "string",
        ),
        (
            "io.k8s.api.storage.v1.CSINodeSpec",
            None,
            "drivers",
            "array",
        ),
        (
            "io.k8s.api.apps.v1.ControllerRevision",
            None,
            "revision",
            "integer",
        ),
        (
            crd_version,
            Some(json!(["name", "storage"])),
            "served",
            "boolean",
        ),
    ] {
        sim_assert_eq!(have: defs[owner].get("required"), want: want_required.as_ref(), "{target:?} {owner}");
        sim_assert_eq!(have: &defs[owner]["properties"][field]["type"], want: &json!([field_type, "null"]), "{target:?} {owner}.{field}");
    }
    for (owner, target_def) in [
        (
            "io.k8s.api.storage.v1.CSIDriver",
            "io.k8s.api.storage.v1.CSIDriverSpec",
        ),
        (
            "io.k8s.api.storage.v1.CSINode",
            "io.k8s.api.storage.v1.CSINodeSpec",
        ),
    ] {
        sim_assert_eq!(have: defs[owner].get("required"), want: None, "{target:?} {owner}");
        sim_assert_eq!(
            have: &defs[owner]["properties"]["spec"]["$ref"],
            want: &json!(format!("#/definitions/{target_def}")),
            "{target:?} {owner}"
        );
        assert!(
            defs.get(format!("{target_def}@required")).is_none(),
            "{target:?}: optional spec on {owner} must not spawn a required copy"
        );
    }
}

fn assert_kept_required_catalog_release(defs: &Value, target: Option<(u32, u32)>) {
    let crd_version =
        "io.k8s.apiextensions-apiserver.pkg.apis.apiextensions.v1.CustomResourceDefinitionVersion";
    for (owner, kept_required, field, field_type) in [
        (
            "example.HTTPHeader",
            json!(["name", "value"]),
            "value",
            "string",
        ),
        (
            "io.k8s.api.scheduling.v1.PriorityClass",
            json!(["value"]),
            "value",
            "integer",
        ),
        (
            "io.k8s.api.discovery.v1.ForZone",
            json!(["name"]),
            "name",
            "string",
        ),
        (
            "io.k8s.api.storage.v1.TokenRequest",
            json!(["audience"]),
            "audience",
            "string",
        ),
        (
            "io.k8s.api.batch.v1.PodFailurePolicyOnPodConditionsPattern",
            json!(["status", "type"]),
            "status",
            "string",
        ),
        (
            crd_version,
            json!(["name", "storage"]),
            "storage",
            "boolean",
        ),
        (
            "io.k8s.api.core.v1.ContainerPort",
            json!(["containerPort"]),
            "containerPort",
            "integer",
        ),
        (
            "io.k8s.api.core.v1.ServicePort",
            json!(["port"]),
            "port",
            "integer",
        ),
    ] {
        sim_assert_eq!(have: &defs[owner]["required"], want: &kept_required, "{target:?} {owner}");
        sim_assert_eq!(have: &defs[owner]["properties"][field]["type"], want: &json!(field_type), "{target:?} {owner}.{field}");
    }
}

/// Verified releases relax only the fields whose zero is unconditionally accepted or defaulted.
/// Conditional fields, unrelated groups, and unknown releases keep the published required rule.
#[test]
fn valid_zeros_relax_for_verified_releases_and_keep_conditional_fields_required() {
    let catalog = valid_zero_test_catalog();
    let crd_version =
        "io.k8s.apiextensions-apiserver.pkg.apis.apiextensions.v1.CustomResourceDefinitionVersion";

    for target in [Some((1, 28)), Some((1, 29)), Some((1, 35))] {
        let schema = read_as_api_server(catalog.clone(), target);
        assert_relaxed_catalog_release(&schema["definitions"], target);
        assert_kept_required_catalog_release(&schema["definitions"], target);
    }

    // Unknown releases keep the published required lists unchanged.
    for target in [Some((1, 27)), Some((1, 36)), None] {
        let defs = &read_as_api_server(catalog.clone(), target)["definitions"];
        for (owner, kept) in [
            ("io.k8s.api.core.v1.HTTPHeader", json!(["name", "value"])),
            (
                "io.k8s.api.rbac.v1.RoleRef",
                json!(["apiGroup", "kind", "name"]),
            ),
            ("io.k8s.api.storage.v1.CSIDriver", json!(["spec"])),
            (crd_version, json!(["name", "served", "storage"])),
        ] {
            sim_assert_eq!(have: &defs[owner]["required"], want: &kept, "{target:?} {owner}");
        }
    }
}

fn nested_inline_document(group: &str, kind: &str, path: &str, leaf: Value) -> Value {
    let mut document = json!({
        "x-kubernetes-group-version-kind": [{"group": group, "version": "v1", "kind": kind}]
    });
    let mut cursor = &mut document;
    for key in path.split('/').filter(|segment| !segment.is_empty()) {
        cursor = &mut cursor[key];
    }
    *cursor = leaf;
    document
}

fn assert_inline_valid_zero_case(
    group: &str,
    kind: &str,
    path: &str,
    published_leaf: &Value,
    relaxed_leaf: &Value,
) {
    let document = nested_inline_document(group, kind, path, published_leaf.clone());
    for target in [Some((1, 29)), Some((1, 35))] {
        let actual = read_as_api_server(document.clone(), target);
        sim_assert_eq!(have: actual.pointer(path), want: Some(relaxed_leaf), "{target:?} {kind}");
    }
    let unknown = read_as_api_server(document, Some((1, 36)));
    sim_assert_eq!(
        have: unknown.pointer(path).and_then(|leaf| leaf.get("required")),
        want: published_leaf.get("required"),
        "1.36 {kind}"
    );
    let custom = nested_inline_document("example.org", kind, path, published_leaf.clone());
    let custom_actual = read_as_api_server(custom, Some((1, 29)));
    sim_assert_eq!(
        have: custom_actual.pointer(path).and_then(|leaf| leaf.get("required")),
        want: published_leaf.get("required"),
        "example.org {kind}"
    );
}

/// Inline standalone documents reach the same valid-zero rules through the single walk,
/// including `ReplicaSet`, `ReplicationController`, `PodTemplate`, `RoleBinding`,
/// `ClusterRoleBinding`, `CustomResourceDefinition`, and list items.
#[test]
fn inline_resources_use_the_same_walk_for_valid_zeros() {
    let header = json!({"required": ["name", "value"], "properties": {"name": {"type": "string"}, "value": {"type": "string"}}});
    let relaxed_header = json!({"required": ["name"], "additionalProperties": false, "properties": {"name": {"type": "string"}, "value": {"type": ["string", "null"]}}});
    let role_ref = json!({"required": ["apiGroup", "kind", "name"], "properties": {"apiGroup": {"type": "string"}, "kind": {"type": "string"}, "name": {"type": "string"}}});
    let relaxed_role_ref = json!({"required": ["kind", "name"], "additionalProperties": false, "properties": {"apiGroup": {"type": ["string", "null"]}, "kind": {"type": "string"}, "name": {"type": "string"}}});
    let crd_version = json!({"required": ["name", "served", "storage"], "properties": {"name": {"type": "string"}, "served": {"type": "boolean"}, "storage": {"type": "boolean"}}});
    let relaxed_crd_version = json!({"required": ["name", "storage"], "additionalProperties": false, "properties": {"name": {"type": "string"}, "served": {"type": ["boolean", "null"]}, "storage": {"type": "boolean"}}});
    let probe_headers = "/properties/spec/properties/containers/items/properties/readinessProbe/properties/httpGet/properties/httpHeaders/items";

    assert_inline_valid_zero_case(
        "apps",
        "ReplicaSet",
        &format!("/properties/spec/properties/template{probe_headers}"),
        &header,
        &relaxed_header,
    );
    assert_inline_valid_zero_case(
        "",
        "ReplicationController",
        &format!("/properties/spec/properties/template{probe_headers}"),
        &header,
        &relaxed_header,
    );
    assert_inline_valid_zero_case(
        "",
        "PodTemplate",
        &format!("/properties/template{probe_headers}"),
        &header,
        &relaxed_header,
    );
    assert_inline_valid_zero_case(
        "rbac.authorization.k8s.io",
        "RoleBinding",
        "/properties/roleRef",
        &role_ref,
        &relaxed_role_ref,
    );
    assert_inline_valid_zero_case(
        "rbac.authorization.k8s.io",
        "ClusterRoleBinding",
        "/properties/roleRef",
        &role_ref,
        &relaxed_role_ref,
    );
    assert_inline_valid_zero_case(
        "apiextensions.k8s.io",
        "CustomResourceDefinition",
        "/properties/spec/properties/versions/items",
        &crd_version,
        &relaxed_crd_version,
    );

    // List items carrying a built-in resource identity inherit the same walk.
    let pod_in_list = json!({"properties": {"items": {"type": "array", "items": nested_inline_document("", "Pod", probe_headers, header)}}});
    let list_path = format!("/properties/items/items{probe_headers}");
    for target in [Some((1, 29)), Some((1, 35))] {
        let actual = read_as_api_server(pod_in_list.clone(), target);
        sim_assert_eq!(have: actual.pointer(&list_path), want: Some(&relaxed_header), "{target:?} PodList");
    }

    // Conditional inline fields stay required on both 1.29 and 1.35.
    let priority_class = json!({
        "x-kubernetes-group-version-kind": [{"group": "scheduling.k8s.io", "version": "v1", "kind": "PriorityClass"}],
        "required": ["value"],
        "properties": {"value": {"type": "integer"}}
    });
    for target in [Some((1, 29)), Some((1, 35))] {
        let actual = read_as_api_server(priority_class.clone(), target);
        sim_assert_eq!(have: actual.get("required"), want: Some(&json!(["value"])), "{target:?}");
        sim_assert_eq!(have: &actual["properties"]["value"]["type"], want: &json!("integer"), "{target:?}");
    }
}

#[test]
fn reading_the_catalog_preserves_references_into_all_of() {
    let published = json!({
        "$ref": "#/definitions/Composite/allOf/0",
        "definitions": {
            "Composite": {
                "allOf": [{"type": "string"}],
            },
        },
    });
    sim_assert_eq!(have: read_as_api_server(published.clone(), None), want: published);
}
