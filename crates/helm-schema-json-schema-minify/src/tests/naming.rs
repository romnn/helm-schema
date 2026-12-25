use std::collections::{BTreeMap, BTreeSet};

use color_eyre::eyre::{self, OptionExt as _};
use serde_json::{Map, Value, json};
use test_util::prelude::sim_assert_eq;

use super::minimize;
use crate::{
    DefinitionNames, DefinitionOrigin, expand_short_definition_names, minimize_schema,
    name_definitions, rename_definitions, restore_definition_pointers, shorten_definition_names,
};

/// An object schema large enough that two uses are worth extracting.
fn record(label: &str, fields: &[&str]) -> Value {
    let mut properties = Map::new();
    for field in fields {
        properties.insert(
            (*field).to_string(),
            json!({ "const": format!("{label}-{field}") }),
        );
    }
    json!({
        "additionalProperties": false,
        "description": format!("The {label} record."),
        "properties": properties,
        "type": "object"
    })
}

fn definitions(schema: &Value) -> BTreeMap<String, Value> {
    schema
        .get("$defs")
        .and_then(Value::as_object)
        .map(|definitions| {
            definitions
                .iter()
                .map(|(name, body)| (name.clone(), body.clone()))
                .collect()
        })
        .unwrap_or_default()
}

fn reference_at<'a>(schema: &'a Value, pointer: &str) -> Option<&'a str> {
    schema.pointer(pointer)?.get("$ref")?.as_str()
}

fn origin(provider: &str, document: &str, pointer: &str) -> DefinitionOrigin {
    DefinitionOrigin {
        provider: provider.to_string(),
        document: document.to_string(),
        pointer: pointer.to_string(),
    }
}

/// Private handles as a generator hands them over: two provider definitions
/// with recorded origins, one shared payload without one.
fn handles() -> BTreeMap<String, Vec<DefinitionOrigin>> {
    BTreeMap::from([
        (
            "providerSource_k8s_0123456789ab".to_string(),
            vec![origin(
                "k8s",
                "_definitions.json",
                "/definitions/io.k8s.api.core.v1.SecurityContext",
            )],
        ),
        (
            "providerSchema1".to_string(),
            vec![
                origin(
                    "crd",
                    "monitoring.coreos.com/prometheus_v1.json",
                    "/properties/spec/properties/containers/items",
                ),
                origin(
                    "crd",
                    "monitoring.coreos.com/alertmanager_v1.json",
                    "/properties/spec/properties/containers/items",
                ),
            ],
        ),
        ("providerShared1".to_string(), Vec::new()),
        ("7".to_string(), Vec::new()),
        ("8".to_string(), Vec::new()),
        ("9".to_string(), Vec::new()),
    ])
}

/// A document over those handles: a named helper, a quoted property name,
/// and references below `items`, `anyOf`, `additionalProperties` and
/// `patternProperties`.
fn handle_document() -> Value {
    json!({
        "$defs": {
            "helm-double-quoted-safe": {
                "anyOf": [{ "type": "string" }, { "items": { "$ref": "#/$defs/9" } }]
            },
            "providerSource_k8s_0123456789ab": {
                "properties": { "capabilities": { "$ref": "#/$defs/7" } }
            },
            "providerSchema1": {
                "properties": { "securityContext": { "$ref": "#/$defs/providerSource_k8s_0123456789ab" } }
            },
            "providerShared1": { "properties": { "drop": { "$ref": "#/$defs/8" } } },
            "7": { "properties": { "add": { "$ref": "#/$defs/8" } } },
            "8": { "items": { "type": "string" }, "type": "array" },
            "9": { "type": "integer" }
        },
        "properties": {
            "web": {
                "properties": {
                    "sidecars": { "items": { "$ref": "#/$defs/providerSchema1" } },
                    "app.kubernetes.io/name": { "$ref": "#/$defs/providerShared1" }
                }
            },
            "api": {
                "anyOf": [
                    { "type": "null" },
                    { "additionalProperties": { "$ref": "#/$defs/7" } }
                ],
                "patternProperties": { "^x-": { "$ref": "#/$defs/helm-double-quoted-safe" } }
            }
        },
        "type": "object"
    })
}

/// `handle_document` with every definition key and reference renamed.
fn renamed_document(names: &[(&str, &str)]) -> Value {
    let mut document = handle_document();
    let renames = names
        .iter()
        .map(|(handle, name)| ((*handle).to_string(), (*name).to_string()))
        .collect();
    rename_definitions(&mut document, &renames);
    document
}

#[test]
fn source_names_are_recorded_origins_or_the_smallest_referencing_path() {
    let mut schema = handle_document();

    name_definitions(&mut schema, &handles(), DefinitionNames::Source);

    // The k8s pointer names an OpenAPI type; the CRD definition takes the
    // smaller of its two origins; `7` is referenced from `values/api…` below
    // an `anyOf` index and from inside the k8s type, whose path is stable;
    // `8` is reached only through anonymous definitions and takes the
    // smaller of their paths; `9` sits below an index in the named helper
    // and constrains no path, so it is named by its type below that ancestor.
    sim_assert_eq!(
        have: schema,
        want: renamed_document(&[
            ("providerSource_k8s_0123456789ab", "k8s/io.k8s.api.core.v1.SecurityContext"),
            (
                "providerSchema1",
                "crd/monitoring.coreos.com/alertmanager_v1/spec.containers@items"
            ),
            ("providerShared1", "values/web.'app.kubernetes.io/name'"),
            ("7", "k8s/io.k8s.api.core.v1.SecurityContext.capabilities"),
            ("8", "k8s/io.k8s.api.core.v1.SecurityContext.capabilities.add"),
            ("9", "helm-double-quoted-safe/integer"),
        ])
    );
}

#[test]
fn destination_names_are_the_first_reference_in_canonical_order() {
    let mut schema = handle_document();

    name_definitions(&mut schema, &handles(), DefinitionNames::Destination);

    // Keys are visited in sorted order, so `api` comes before `web`, and a
    // definition's references are visited only after the whole document.
    sim_assert_eq!(
        have: schema,
        want: renamed_document(&[
            ("7", "api@anyOf(1)@additionalProperties"),
            ("providerShared1", "web.'app.kubernetes.io/name'"),
            ("providerSchema1", "web.sidecars@items"),
            ("8", "api@anyOf(1)@additionalProperties.add"),
            ("9", "helm-double-quoted-safe@anyOf(1)@items"),
            ("providerSource_k8s_0123456789ab", "web.sidecars@items.securityContext"),
        ])
    );
}

#[test]
fn readable_names_resolve_as_references() -> eyre::Result<()> {
    let mut schema = handle_document();
    name_definitions(&mut schema, &handles(), DefinitionNames::Source);
    let validator = jsonschema::validator_for(&schema)?;

    assert!(validator.is_valid(&json!({ "web": { "app.kubernetes.io/name": { "drop": ["a"] } } })));
    assert!(!validator.is_valid(&json!({ "web": { "app.kubernetes.io/name": { "drop": [1] } } })));
    assert!(!validator.is_valid(&json!({ "api": { "x-a": [true] } })));
    Ok(())
}

#[test]
fn naming_is_deterministic_and_independent_of_key_order() -> eyre::Result<()> {
    let forward: Value = serde_json::from_str(indoc::indoc! {r##"
        {"properties": {"a": {"properties": {"x": {"$ref": "#/$defs/1"}}}, "b": {"$ref": "#/$defs/1"}},
         "$defs": {"1": {"type": "string"}}}
    "##})?;
    let backward: Value = serde_json::from_str(indoc::indoc! {r##"
        {"$defs": {"1": {"type": "string"}},
         "properties": {"b": {"$ref": "#/$defs/1"}, "a": {"properties": {"x": {"$ref": "#/$defs/1"}}}}}
    "##})?;
    let anonymous = BTreeMap::from([("1".to_string(), Vec::new())]);
    for policy in [DefinitionNames::Source, DefinitionNames::Destination] {
        let mut runs = Vec::new();
        for document in [&forward, &forward, &backward] {
            let mut schema = document.clone();
            name_definitions(&mut schema, &anonymous, policy);
            runs.push(schema);
        }
        sim_assert_eq!(have: &runs[1], want: &runs[0]);
        sim_assert_eq!(have: &runs[2], want: &runs[0]);
        sim_assert_eq!(have: definitions(&runs[0]).into_keys().collect::<Vec<_>>(), want: vec![match policy {
            DefinitionNames::Source => "values/a.x".to_string(),
            DefinitionNames::Destination => "a.x".to_string(),
        }]);
    }
    Ok(())
}

#[test]
fn an_unrelated_values_edit_keeps_existing_names() {
    let alpha = record("alpha", &["one", "two", "three"]);
    let beta = record("beta", &["one", "two", "three", "four", "five"]);
    let before = minimize(json!({
        "properties": { "left": alpha, "right": alpha, "x": beta, "y": beta },
        "type": "object"
    }));
    // A new repeated record and a new plain property, elsewhere in values.
    let gamma = record("gamma", &["one", "two", "three", "four"]);
    let after = minimize(json!({
        "properties": {
            "left": alpha, "right": alpha, "x": beta, "y": beta,
            "zeta": { "properties": { "g1": gamma, "g2": gamma, "count": { "type": "integer" } } }
        },
        "type": "object"
    }));

    let after_definitions = definitions(&after);
    sim_assert_eq!(
        have: after_definitions.keys().cloned().collect::<Vec<_>>(),
        want: vec!["values/left", "values/x", "values/zeta.g1"]
    );
    for (name, body) in definitions(&before) {
        sim_assert_eq!(have: after_definitions.get(&name), want: Some(&body));
    }
}

#[test]
fn an_earlier_use_of_a_provider_type_keeps_its_source_name() {
    let document = |uses: &[&str]| {
        let mut properties = Map::new();
        for name in uses {
            properties.insert(
                (*name).to_string(),
                json!({ "$ref": "#/$defs/providerSource_k8s_0123456789ab" }),
            );
        }
        json!({
            "$defs": { "providerSource_k8s_0123456789ab": { "type": "object" } },
            "properties": properties
        })
    };
    let anonymous = BTreeMap::from([(
        "providerSource_k8s_0123456789ab".to_string(),
        vec![origin(
            "k8s",
            "_definitions.json",
            "/definitions/io.k8s.api.core.v1.Container",
        )],
    )]);
    let name = |uses: &[&str], policy| {
        let mut schema = document(uses);
        name_definitions(&mut schema, &anonymous, policy);
        definitions(&schema).into_keys().collect::<Vec<_>>()
    };

    let source = vec!["k8s/io.k8s.api.core.v1.Container".to_string()];
    sim_assert_eq!(have: name(&["web"], DefinitionNames::Source), want: source.clone());
    sim_assert_eq!(have: name(&["api", "web"], DefinitionNames::Source), want: source);
    // A destination name follows the first use instead.
    sim_assert_eq!(have: name(&["web"], DefinitionNames::Destination), want: vec!["web".to_string()]);
    sim_assert_eq!(
        have: name(&["api", "web"], DefinitionNames::Destination),
        want: vec!["api".to_string()]
    );
}

#[test]
fn minimized_output_is_pinned() {
    let alpha = record("alpha", &["one", "two", "three"]);
    let beta = record("beta", &["one", "two", "three", "four", "five"]);
    let after = minimize(json!({
        "properties": { "left": alpha, "right": alpha, "x": beta, "y": beta, "z": beta },
        "type": "object"
    }));

    sim_assert_eq!(
        have: after,
        want: json!({
            "$defs": { "values/left": alpha, "values/x": beta },
            "properties": {
                "left": { "$ref": "#/$defs/values~1left" },
                "right": { "$ref": "#/$defs/values~1left" },
                "x": { "$ref": "#/$defs/values~1x" },
                "y": { "$ref": "#/$defs/values~1x" },
                "z": { "$ref": "#/$defs/values~1x" }
            },
            "type": "object"
        })
    );
}

#[test]
fn cycle_through_a_named_helper_keeps_its_names() {
    let helper_reference = json!({ "$ref": "#/$defs/helm-double-quoted-safe" });
    let helper = |pattern: &str| {
        json!({
            "anyOf": [
                { "type": ["boolean", "integer", "null", "number"] },
                { "pattern": pattern, "type": "string" },
                { "additionalProperties": helper_reference, "type": "object" },
                { "items": helper_reference, "type": "array" }
            ]
        })
    };
    let document = |helper: Value, extra: Option<Value>| {
        let mut properties = Map::new();
        for name in ["a", "b", "c", "d"] {
            properties.insert(name.to_string(), helper_reference.clone());
        }
        if let Some(extra) = extra {
            for name in ["s", "t", "u", "v", "w", "x", "y", "z"] {
                properties.insert(name.to_string(), extra.clone());
            }
        }
        json!({
            "$defs": { "helm-double-quoted-safe": helper },
            "properties": properties,
            "type": "object"
        })
    };

    let before = minimize(document(helper("^[a-z]*$"), None));
    let inserted = minimize(document(
        helper("^[a-z]*$"),
        Some(record("beta", &["one", "two", "three", "four", "five"])),
    ));
    let helper_edited = minimize(document(helper("^[A-Z]*$"), None));

    // The helper reference also occurs inside the helper, but only below an
    // `anyOf` index, which is not a stable name.
    let name = Some("#/$defs/values~1a");
    sim_assert_eq!(have: reference_at(&before, "/properties/a"), want: name);
    sim_assert_eq!(have: reference_at(&inserted, "/properties/a"), want: name);
    sim_assert_eq!(have: reference_at(&helper_edited, "/properties/a"), want: name);
    assert!(definitions(&before).contains_key("helm-double-quoted-safe"));
}

#[test]
fn extracting_an_inline_child_keeps_the_parent_name() {
    let child = record("child", &["one", "two", "three"]);
    let parent = json!({
        "properties": { "inner": child, "label": { "const": "parent label text" } },
        "type": "object"
    });
    // The child occurs once per parent use: it stays inline.
    let inline = minimize(json!({
        "properties": { "a": parent, "b": parent },
        "type": "object"
    }));
    // Two more uses make the child worth extracting inside the parent body.
    let extracted = minimize(json!({
        "properties": { "a": parent, "b": parent, "c": child, "d": child },
        "type": "object"
    }));

    sim_assert_eq!(
        have: definitions(&inline).into_keys().collect::<Vec<_>>(),
        want: vec!["values/a"]
    );
    sim_assert_eq!(
        have: definitions(&extracted).into_keys().collect::<Vec<_>>(),
        want: vec!["values/a", "values/a.inner"]
    );
}

#[test]
fn private_handles_decide_extraction_before_their_final_names_apply() {
    let document = |name: &str| {
        let property = json!({
            "allOf": [{ "$ref": format!("#/$defs/{}", name.replace('/', "~1")) }],
            "description": "short"
        });
        json!({
            "$defs": { name: { "type": "string" } },
            "properties": { "a": property, "b": property }
        })
    };
    let readable = "k8s/io.k8s.apimachinery.pkg.util.intstr.IntOrString";
    let anonymous = BTreeMap::from([(
        "p1".to_string(),
        vec![origin(
            "k8s",
            "_definitions.json",
            "/definitions/io.k8s.apimachinery.pkg.util.intstr.IntOrString",
        )],
    )]);

    // Measured with the private handle, sharing the two uses does not pay,
    // so the final name only replaces the handle.
    sim_assert_eq!(
        have: minimize_schema(document("p1"), &anonymous, DefinitionNames::Source),
        want: document(readable)
    );
    // Measured with the readable spelling, the same subtree would move.
    let shared = minimize(document(readable));
    sim_assert_eq!(have: reference_at(&shared, "/properties/a"), want: Some("#/$defs/values~1a"));
}

#[test]
fn naming_skips_absent_handles_and_suffixes_taken_names() {
    let mut schema = json!({
        "$defs": {
            "p1": { "type": "string" },
            "p2": { "type": "null" },
            "values/b": { "type": "boolean" }
        },
        "properties": {
            "a": { "$ref": "#/$defs/p1" },
            "b": { "$ref": "#/$defs/p2" },
            "c": { "$ref": "#/$defs/values~1b" }
        }
    });
    let anonymous = BTreeMap::from([
        ("p1".to_string(), Vec::new()),
        ("p2".to_string(), Vec::new()),
        ("p3".to_string(), Vec::new()),
    ]);

    name_definitions(&mut schema, &anonymous, DefinitionNames::Source);

    sim_assert_eq!(
        have: schema,
        want: json!({
            "$defs": {
                "values/a": { "type": "string" },
                "values/b@2": { "type": "null" },
                "values/b": { "type": "boolean" }
            },
            "properties": {
                "a": { "$ref": "#/$defs/values~1a" },
                "b": { "$ref": "#/$defs/values~1b@2" },
                "c": { "$ref": "#/$defs/values~1b" }
            }
        })
    );
}

/// A readable document with self and mutual cycles, escaped names, a pointer
/// suffix, a `$ref` sibling, and `$ref`-looking data.
fn readable_document() -> Value {
    json!({
        "$defs": {
            "values/cycle": { "items": { "$ref": "#/$defs/values~1cycle" }, "type": "array" },
            "c~d": { "properties": { "next": { "$ref": "#/$defs/values~1mutual" } } },
            "values/mutual": {
                "properties": { "back": { "$ref": "#/$defs/c~0d" } },
                "default": { "$ref": "#/$defs/values~1mutual" }
            },
            "values/leaf": { "properties": { "name": { "type": "string" } } }
        },
        "properties": {
            "cycle": { "$ref": "#/$defs/values~1cycle" },
            "mutual": { "$ref": "#/$defs/c~0d" },
            "leaf": { "$ref": "#/$defs/values~1leaf/properties/name" },
            "leaf2": { "$ref": "#/$defs/values~1leaf" },
            "leaf3": { "$ref": "#/$defs/values~1leaf", "description": "A sibling annotation." },
            "data": { "examples": [{ "$ref": "#/$defs/values~1leaf" }], "const": "#/$defs/values~1leaf" }
        }
    })
}

/// `schema` with a description that brings its short pointer form to `size` bytes.
fn padded(mut schema: Value, size: usize) -> eyre::Result<Value> {
    schema["description"] = json!("");
    let short = serde_json::to_vec(&shorten_definition_names(&schema).schema)?;
    let padding = size
        .checked_sub(short.len())
        .ok_or_eyre("larger than the requested size")?;
    schema["description"] = json!("x".repeat(padding));
    Ok(schema)
}

/// `schema` without the padding, so that a failure prints a readable difference.
fn unpadded(mut schema: Value) -> Value {
    if let Some(root) = schema.as_object_mut() {
        root.remove("description");
    }
    schema
}

#[test]
fn definitions_get_names_only_where_pointers_exceed_helms_limit() -> eyre::Result<()> {
    let schema = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": { "answer": { "const": 42 } },
        "properties": { "answer": { "$ref": "#/definitions/answer" } }
    });
    // The file ends with a newline, which Helm counts too.
    let largest = padded(schema.clone(), crate::HELM_MAX_CHART_FILE_BYTES - 1)?;
    sim_assert_eq!(
        have: unpadded(shorten_definition_names(&largest).schema),
        want: json!({
            "$schema": "http://json-schema.org/draft-07/schema#",
            "definitions": { "1": { "const": 42 } },
            "properties": { "answer": { "$ref": "#/definitions/1" } }
        })
    );
    let too_large = padded(schema, crate::HELM_MAX_CHART_FILE_BYTES)?;
    sim_assert_eq!(
        have: unpadded(shorten_definition_names(&too_large).schema),
        want: json!({
            "$schema": "http://json-schema.org/draft-07/schema#",
            "definitions": { "a": { "$id": "#a", "const": 42 } },
            "properties": { "answer": { "$ref": "#a" } }
        })
    );
    Ok(())
}

/// Recursive, nested, unused, boolean and `$ref`-only definitions, a pointer
/// below a definition, and names inside data and as property names.
fn document_with_every_kind_of_definition() -> Value {
    json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": {
            "values/pair": {
                "properties": {
                    "enabled": { "const": true },
                    "next": { "$ref": "#/definitions/values~1pair" },
                    "other": { "$ref": "#/definitions/values~1other" }
                },
                "required": ["enabled"]
            },
            "values/other": { "properties": { "pair": { "$ref": "#/definitions/values~1pair" } } },
            "values/alias": { "$ref": "#/definitions/values~1other", "description": "Ignored." },
            "values/nested": {
                "definitions": { "inner": { "type": "string" } },
                "properties": { "inner": { "$ref": "#/definitions/values~1nested/definitions/inner" } }
            },
            "values/never": false,
            "values/unused": { "type": "null" }
        },
        "properties": {
            "left": { "$ref": "#/definitions/values~1pair" },
            "right": { "$ref": "#/definitions/values~1pair", "description": "Beside a reference." },
            "enabled": { "$ref": "#/definitions/values~1pair/properties/enabled" },
            "alias": { "$ref": "#/definitions/values~1alias" },
            "never": { "$ref": "#/definitions/values~1never" },
            "$ref": { "$ref": "#/definitions/values~1pair" },
            "$id": { "type": "string" },
            "data": {
                "const": { "$ref": "#/definitions/values~1pair" },
                "default": { "$id": "#a", "$ref": "#a" },
                "enum": [{ "$ref": "#/definitions/values~1pair" }, "#a"],
                "examples": [{ "$ref": "#/definitions/a" }],
                "description": "#/definitions/values~1pair"
            }
        }
    })
}

#[test]
fn a_schema_above_helms_limit_names_its_definitions() -> eyre::Result<()> {
    let readable = padded(
        document_with_every_kind_of_definition(),
        crate::HELM_MAX_CHART_FILE_BYTES,
    )?;
    let shortened = shorten_definition_names(&readable);

    sim_assert_eq!(
        have: shortened.readable_names.clone(),
        want: [
            ("a", "values/pair"),
            ("b", "values/other"),
            ("c", "values/alias"),
            ("d", "values/nested"),
            ("e", "values/never"),
            ("f", "values/unused"),
        ]
        .map(|(short, readable)| (short.to_string(), readable.to_string()))
        .into_iter()
        .collect::<BTreeMap<_, _>>()
    );
    // Draft-07 ignores an `$id` beside a `$ref`, so `c` keeps its pointer, as
    // do the boolean `e` and the locations below a definition.
    sim_assert_eq!(
        have: unpadded(shortened.schema.clone()),
        want: json!({
            "$schema": "http://json-schema.org/draft-07/schema#",
            "definitions": {
                "a": {
                    "$id": "#a",
                    "properties": {
                        "enabled": { "const": true },
                        "next": { "$ref": "#a" },
                        "other": { "$ref": "#b" }
                    },
                    "required": ["enabled"]
                },
                "b": { "$id": "#b", "properties": { "pair": { "$ref": "#a" } } },
                "c": { "$ref": "#b", "description": "Ignored." },
                "d": {
                    "$id": "#d",
                    "definitions": { "inner": { "type": "string" } },
                    "properties": { "inner": { "$ref": "#/definitions/d/definitions/inner" } }
                },
                "e": false,
                "f": { "$id": "#f", "type": "null" }
            },
            "properties": {
                "left": { "$ref": "#a" },
                "right": { "$ref": "#a", "description": "Beside a reference." },
                "enabled": { "$ref": "#/definitions/a/properties/enabled" },
                "alias": { "$ref": "#/definitions/c" },
                "never": { "$ref": "#/definitions/e" },
                "$ref": { "$ref": "#a" },
                "$id": { "type": "string" },
                "data": {
                    "const": { "$ref": "#/definitions/values~1pair" },
                    "default": { "$id": "#a", "$ref": "#a" },
                    "enum": [{ "$ref": "#/definitions/values~1pair" }, "#a"],
                    "examples": [{ "$ref": "#/definitions/a" }],
                    "description": "#/definitions/values~1pair"
                }
            }
        })
    );
    Ok(())
}

#[test]
fn named_definitions_come_back_as_pointers_and_as_the_readable_document() -> eyre::Result<()> {
    let readable = padded(
        document_with_every_kind_of_definition(),
        crate::HELM_MAX_CHART_FILE_BYTES,
    )?;
    let shortened = shorten_definition_names(&readable);

    let mut pointers = shortened.schema.clone();
    restore_definition_pointers(&mut pointers);
    let mut short_keys = readable.clone();
    rename_definitions(
        &mut short_keys,
        &shortened
            .readable_names
            .iter()
            .map(|(short, readable)| (readable.clone(), short.clone()))
            .collect(),
    );
    sim_assert_eq!(have: unpadded(pointers.clone()), want: unpadded(short_keys));

    for mut restored in [shortened.schema, pointers] {
        rename_definitions(&mut restored, &shortened.readable_names);
        sim_assert_eq!(have: unpadded(restored), want: unpadded(readable.clone()));
    }
    Ok(())
}

#[test]
fn a_schema_with_identifiers_or_another_dialect_gets_no_names() -> eyre::Result<()> {
    let references = json!({
        "a": { "$ref": "#/definitions/leaf" },
        "b": { "$ref": "#/definitions/leaf" }
    });
    let root_identifier = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "$id": "https://example.invalid/values.schema.json",
        "definitions": { "leaf": { "type": "string" } },
        "properties": references
    });
    let second_container = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "$defs": { "other": { "type": "string" } },
        "definitions": { "leaf": { "type": "string" } },
        "properties": references
    });
    let later_dialect = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "definitions": { "leaf": { "type": "string" } },
        "properties": references
    });
    let no_dialect = json!({
        "definitions": { "leaf": { "type": "string" } },
        "properties": references
    });
    for schema in [root_identifier, second_container, later_dialect, no_dialect] {
        let large = padded(schema, crate::HELM_MAX_CHART_FILE_BYTES)?;
        let shortened = shorten_definition_names(&large);
        let mut want = large;
        rename_definitions(
            &mut want,
            &BTreeMap::from([("leaf".to_string(), "1".to_string())]),
        );
        sim_assert_eq!(have: unpadded(shortened.schema), want: unpadded(want));
    }
    Ok(())
}

#[test]
fn names_a_document_brings_along_stay() {
    let own_names = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": { "leaf": { "$id": "#leaf", "type": "string" } },
        "properties": { "a": { "$ref": "#leaf" } }
    });
    let shortened = shorten_definition_names(&own_names);
    assert!(!shortened.shortened);
    sim_assert_eq!(have: shortened.schema, want: own_names);

    // Neither names its definition after its key.
    let unrelated = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": {
            "a": { "$id": "#other", "type": "string" },
            "b": { "$id": "https://example.invalid/b.json", "type": "string" }
        },
        "properties": { "a": { "$ref": "#other" } }
    });
    let mut restored = unrelated.clone();
    restore_definition_pointers(&mut restored);
    sim_assert_eq!(have: restored, want: unrelated);
}

#[test]
fn shortening_is_a_bijection_that_inverts_to_the_readable_document() -> eyre::Result<()> {
    let readable = readable_document();
    let shortened = shorten_definition_names(&readable);
    assert!(shortened.shortened);

    // Total coverage, unique destinations, equal definition counts.
    sim_assert_eq!(
        have: shortened.readable_names.values().cloned().collect::<BTreeSet<_>>(),
        want: definitions(&readable).into_keys().collect::<BTreeSet<_>>()
    );
    sim_assert_eq!(
        have: shortened.readable_names.len(),
        want: definitions(&readable).len()
    );
    sim_assert_eq!(
        have: definitions(&shortened.schema).len(),
        want: definitions(&readable).len()
    );

    // The most referenced definition gets the shortest name.
    sim_assert_eq!(
        have: &shortened.schema,
        want: &json!({
            "$defs": {
                "1": { "properties": { "name": { "type": "string" } } },
                "2": { "properties": { "next": { "$ref": "#/$defs/4" } } },
                "3": { "items": { "$ref": "#/$defs/3" }, "type": "array" },
                "4": {
                    "properties": { "back": { "$ref": "#/$defs/2" } },
                    "default": { "$ref": "#/$defs/values~1mutual" }
                }
            },
            "properties": {
                "cycle": { "$ref": "#/$defs/3" },
                "mutual": { "$ref": "#/$defs/2" },
                "leaf": { "$ref": "#/$defs/1/properties/name" },
                "leaf2": { "$ref": "#/$defs/1" },
                "leaf3": { "$ref": "#/$defs/1", "description": "A sibling annotation." },
                "data": { "examples": [{ "$ref": "#/$defs/values~1leaf" }], "const": "#/$defs/values~1leaf" }
            }
        })
    );

    // Every rewritten reference resolves in the shortened document.
    for pointer in [
        "/properties/cycle",
        "/properties/mutual",
        "/properties/leaf",
        "/properties/leaf3",
        "/$defs/3/items",
        "/$defs/2/properties/next",
        "/$defs/4/properties/back",
    ] {
        let reference =
            reference_at(&shortened.schema, pointer).ok_or_eyre("reference expected")?;
        let target = reference
            .strip_prefix('#')
            .ok_or_eyre("local reference expected")?;
        assert!(
            shortened.schema.pointer(target).is_some(),
            "{reference} dangles"
        );
    }

    let mut restored = shortened.schema;
    rename_definitions(&mut restored, &shortened.readable_names);
    sim_assert_eq!(have: restored, want: readable);
    Ok(())
}

#[test]
fn shortening_decodes_encoded_references_and_abstains_on_others() {
    let external = json!({
        "$defs": { "values/leaf": { "type": "string" } },
        "properties": { "a": { "$ref": "other.json#/$defs/values~1leaf" } }
    });
    let encoded = json!({
        "$defs": { "values/leaf": { "type": "string" } },
        "properties": { "a": { "$ref": "#/%24defs/values~1leaf" } }
    });
    let dangling = json!({
        "$defs": { "values/leaf": { "type": "string" } },
        "properties": { "a": { "$ref": "#/$defs/1" } }
    });
    // `$dynamicRef` to a JSON Pointer behaves like `$ref`, which the rename
    // would leave dangling.
    let dynamic = json!({
        "$defs": { "values/long-name": { "type": "string" } },
        "properties": { "a": { "$dynamicRef": "#/$defs/values~1long-name" } }
    });
    // A fragment-only `$id` names a location, not a new resource, so the
    // reference below it still resolves against the root.
    let fragment_identifier = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "definitions": {},
        "$defs": { "values/long-name": { "type": "string" } },
        "properties": {
            "a": { "$id": "#entry", "properties": { "b": { "$ref": "#/$defs/values~1long-name" } } }
        }
    });
    let nested_resource = json!({
        "$defs": { "values/leaf": { "type": "string" } },
        "properties": {
            "a": { "$ref": "#/$defs/values~1leaf" },
            "b": { "$id": "nested.json", "$defs": { "values/leaf": {} }, "$ref": "#/$defs/values~1leaf" }
        }
    });
    let anchor = json!({
        "$defs": { "values/long-name": { "$anchor": "leaf", "type": "string" } },
        "properties": { "a": { "$ref": "#leaf" } }
    });

    // A percent-encoded pointer is decoded and rewritten, not skipped.
    sim_assert_eq!(
        have: shorten_definition_names(&encoded).schema,
        want: json!({
            "$defs": { "1": { "type": "string" } },
            "properties": { "a": { "$ref": "#/$defs/1" } }
        })
    );
    for schema in [
        external,
        dangling,
        dynamic,
        fragment_identifier,
        nested_resource,
        anchor,
    ] {
        let shortened = shorten_definition_names(&schema);
        assert!(!shortened.shortened);
        sim_assert_eq!(have: shortened.readable_names, want: BTreeMap::new());
        sim_assert_eq!(have: shortened.schema, want: schema);
    }
}

#[test]
fn shortening_reports_no_change_for_absent_or_already_short_names() {
    for schema in [
        json!({ "type": "string" }),
        json!({ "$defs": {} }),
        json!({ "$defs": { "1": { "type": "string" } }, "$ref": "#/$defs/1" }),
    ] {
        let output = shorten_definition_names(&schema);
        assert!(!output.shortened);
        sim_assert_eq!(have: output.schema, want: schema);
    }
}

#[test]
fn helm_errors_translate_back_to_readable_names() -> eyre::Result<()> {
    let readable_names = BTreeMap::from([
        (
            "2b".to_string(),
            "k8s/io.k8s.api.core.v1.Probe.exec".to_string(),
        ),
        ("1".to_string(), "values/web".to_string()),
    ]);
    // Recorded from `helm lint` (Helm v4.3.0) on a shortened schema.
    let helm_error = indoc::indoc! {r#"
        [ERROR] templates/: values don't meet the specifications of the schema(s) in the following chart(s):
        refchk:
        "file:///values.schema.json#/$defs/2b" is not valid against metaschema: jsonschema validation failed with 'http://json-schema.org/draft-07/schema#'
        - at '/pattern': '^(?=x)' is not valid regex: error parsing regexp: invalid or unsupported Perl syntax: `(?=`
        json-pointer in "file:///values.schema.json#/$defs/1/properties/a" not found; $defs/21 and $defs/1b stay
    "#};

    sim_assert_eq!(
        have: String::from_utf8(expand_short_definition_names(helm_error.as_bytes(), helm_schema_json_schema_walk::DefinitionsKeyword::Defs, &readable_names))?,
        want: indoc::indoc! {r#"
            [ERROR] templates/: values don't meet the specifications of the schema(s) in the following chart(s):
            refchk:
            "file:///values.schema.json#/$defs/k8s~1io.k8s.api.core.v1.Probe.exec" is not valid against metaschema: jsonschema validation failed with 'http://json-schema.org/draft-07/schema#'
            - at '/pattern': '^(?=x)' is not valid regex: error parsing regexp: invalid or unsupported Perl syntax: `(?=`
            json-pointer in "file:///values.schema.json#/$defs/values~1web/properties/a" not found; $defs/21 and $defs/1b stay
        "#}
        .to_string()
    );
    Ok(())
}

#[test]
fn only_complete_definition_tokens_translate() {
    let readable_names = BTreeMap::from([("1".to_string(), "values/web".to_string())]);
    let unchanged: [&[u8]; 11] = [
        b"#/$defs/1-extra",
        b"#/$defs/1b",
        b"#/$defs/1~0x",
        b"#/$defs/1%20x",
        b"#/$defs/1.x",
        b"#/$defs/1+foo",
        b"#/$defs/1:x",
        b"#/$defs/1@x",
        "#/$defs/1\u{e9}".as_bytes(),
        b"#/properties/$defs/1",
        b"$defs/1",
    ];
    for text in unchanged {
        sim_assert_eq!(have: expand_short_definition_names(text, helm_schema_json_schema_walk::DefinitionsKeyword::Defs, &readable_names), want: text.to_vec());
    }
    let log = b"'#/$defs/1' \"#/$defs/1/$defs/1\"\r\n\xff#/$defs/1";
    sim_assert_eq!(
        have: expand_short_definition_names(log, helm_schema_json_schema_walk::DefinitionsKeyword::Defs, &readable_names),
        want: b"'#/$defs/values~1web' \"#/$defs/values~1web/$defs/1\"\r\n\xff#/$defs/values~1web".to_vec()
    );
}

/// A document whose root `allOf` holds guard fragments, each used twice so
/// the minifier extracts it.
fn guarded(arms: &[Value]) -> Value {
    let mut all_of = Vec::new();
    for arm in arms {
        all_of.push(arm.clone());
        all_of.push(json!({ "not": arm }));
    }
    json!({
        "$defs": { "t": { "not": { "const": false } } },
        "allOf": all_of,
        "properties": { "agents": { "type": "object" } },
        "type": "object"
    })
}

fn guard(flag: &str, field: &str) -> Value {
    json!({
        "if": {
            "properties": {
                "agents": {
                    "properties": { flag: { "$ref": "#/$defs/t" }, "mode": { "const": "fast" } },
                    "required": [flag]
                }
            },
            "required": ["agents"]
        },
        "then": {
            "properties": {
                "agents": {
                    "properties": { field: { "minLength": 12, "type": "string" } },
                    "required": [field]
                }
            }
        }
    })
}

#[test]
fn guard_fragments_are_named_by_what_they_test_and_constrain() {
    let with_shared_truthy = |arms: &[Value]| {
        let mut schema = guarded(arms);
        schema["properties"]["shared"] = json!({"$ref": "#/$defs/t"});
        schema
    };
    let before = minimize(with_shared_truthy(&[guard("enabled", "image")]));
    // An unrelated guard inserted before it shifts every `allOf` index.
    let after = minimize(with_shared_truthy(&[
        guard("debug", "logLevel"),
        guard("enabled", "image"),
    ]));

    let name = "when/agents.enabled:t+agents.mode=fast/then/agents.image";
    sim_assert_eq!(
        have: definitions(&before).into_keys().collect::<Vec<_>>(),
        want: vec!["t".to_string(), name.to_string()]
    );
    let after_definitions = definitions(&after);
    sim_assert_eq!(
        have: after_definitions.keys().cloned().collect::<Vec<_>>(),
        want: vec![
            "t".to_string(),
            "when/agents.debug:t+agents.mode=fast/then/agents.logLevel".to_string(),
            name.to_string(),
        ]
    );
    sim_assert_eq!(have: after_definitions.get(name), want: definitions(&before).get(name));
}

#[test]
fn equal_meanings_are_ordered_by_content_not_by_handle_or_position() {
    let short = json!({ "properties": { "a": { "maxLength": 3 } } });
    let long = json!({ "properties": { "a": { "maxLength": 300 } } });
    // The same two fragments under swapped handles and arm positions.
    let document = |first: &Value, second: &Value| {
        json!({
            "$defs": { "1": first, "2": second },
            "anyOf": [{ "$ref": "#/$defs/1" }, { "$ref": "#/$defs/2" }]
        })
    };
    let anonymous = BTreeMap::from([("1".to_string(), Vec::new()), ("2".to_string(), Vec::new())]);
    let names = |mut schema: Value| {
        name_definitions(&mut schema, &anonymous, DefinitionNames::Source);
        definitions(&schema)
    };

    let want = BTreeMap::from([
        ("constrains/a".to_string(), long.clone()),
        ("constrains/a@2".to_string(), short.clone()),
    ]);
    sim_assert_eq!(have: names(document(&short, &long)), want: want.clone());
    sim_assert_eq!(have: names(document(&long, &short)), want: want);
}

#[test]
fn meaning_names_state_operators_and_count_long_lists() {
    let mut properties = Map::new();
    for index in 0..12 {
        properties.insert(format!("field{index:02}"), json!({ "type": "integer" }));
    }
    let wide = json!({ "properties": properties, "required": ["extra"] });
    let fragment = json!({
        "properties": {
            "kind": { "enum": ["a", "b c", 3, true, null] },
            "mode": { "not": { "const": "off" } },
            "nested": { "items": { "properties": { "name": { "const": "x" } } } }
        }
    });
    let mut schema = json!({
        "$defs": { "1": wide, "2": fragment },
        "anyOf": [{ "$ref": "#/$defs/1" }, { "$ref": "#/$defs/2" }]
    });
    let anonymous = BTreeMap::from([("1".to_string(), Vec::new()), ("2".to_string(), Vec::new())]);

    name_definitions(&mut schema, &anonymous, DefinitionNames::Source);

    sim_assert_eq!(
        have: definitions(&schema).into_keys().collect::<Vec<_>>(),
        want: vec![
            "constrains/extra?+field00+field01+field02+field03+field04+field05+field06+field07+field08+3more",
            "constrains/kind=a,'b(20)c',3,+2more+mode!=off+nested@items.name=x",
        ]
    );
}

#[test]
fn each_meaning_walk_enters_a_shared_definition_once_at_its_first_path() {
    let shared = json!({ "properties": { "x": { "const": 1 } } });
    let mut schema = json!({
        "$defs": {
            "1": shared,
            "2": { "properties": { "a": { "$ref": "#/$defs/1" }, "b": { "$ref": "#/$defs/1" } } },
            "3": { "properties": { "b": { "$ref": "#/$defs/1" } } },
            "4": {
                "if": { "properties": { "k": { "$ref": "#/$defs/1" } } },
                "then": { "properties": { "m": { "$ref": "#/$defs/1" } } }
            }
        },
        "anyOf": [{ "$ref": "#/$defs/2" }, { "$ref": "#/$defs/3" }, { "$ref": "#/$defs/4" }]
    });
    let anonymous = ["1", "2", "3", "4"]
        .into_iter()
        .map(|handle| (handle.to_string(), Vec::new()))
        .collect::<BTreeMap<_, _>>();

    name_definitions(&mut schema, &anonymous, DefinitionNames::Source);

    // `b` adds nothing new once `1` was entered below `a`, so it stands as
    // itself; another definition's walk enters `1` afresh; `then` shares the
    // walk of `if`.
    sim_assert_eq!(
        have: definitions(&schema).into_keys().collect::<Vec<_>>(),
        want: vec![
            "constrains/a.x=1+b",
            "constrains/b.x=1",
            "constrains/x=1",
            "when/k.x=1/then/m",
        ]
    );
}

#[test]
fn a_meaning_walk_reads_at_most_its_budget_of_schema_objects() {
    let arms = (0..5000)
        .map(|index| json!({ "properties": { format!("p{index:04}"): { "const": 1 } } }))
        .collect::<Vec<_>>();
    let mut schema = json!({
        "$defs": { "1": { "anyOf": arms } },
        "anyOf": [{ "$ref": "#/$defs/1" }]
    });
    let anonymous = BTreeMap::from([("1".to_string(), Vec::new())]);

    name_definitions(&mut schema, &anonymous, DefinitionNames::Source);

    // The root and 1,999 arms with their property take 3,999 objects; the
    // 2,000th arm is the last, its property path without the value.
    sim_assert_eq!(
        have: definitions(&schema).into_keys().collect::<Vec<_>>(),
        want: vec![
            "constrains/p0000=1+p0001=1+p0002=1+p0003=1+p0004=1+p0005=1+p0006=1+p0007=1+p0008=1+p0009=1+1990more",
        ]
    );
}

#[test]
fn long_values_and_names_are_cut() -> eyre::Result<()> {
    let mut deep = json!({ "const": "x".repeat(50) });
    for level in 0..30 {
        deep = json!({ "properties": { format!("level{level:02}"): deep } });
    }
    let mut schema = json!({
        "$defs": { "1": deep },
        "anyOf": [{ "$ref": "#/$defs/1" }]
    });
    let anonymous = BTreeMap::from([("1".to_string(), Vec::new())]);

    name_definitions(&mut schema, &anonymous, DefinitionNames::Source);

    let names = definitions(&schema).into_keys().collect::<Vec<_>>();
    let [name] = names.as_slice() else {
        eyre::bail!("one definition expected: {names:?}");
    };
    sim_assert_eq!(have: name.chars().count(), want: 200);
    assert!(name.starts_with("constrains/level29.level28."), "{name}");
    assert!(name.ends_with("..."), "{name}");

    let mut short = json!({
        "$defs": { "1": { "properties": { "config": { "const": "y".repeat(50) } } } },
        "anyOf": [{ "$ref": "#/$defs/1" }]
    });
    name_definitions(&mut short, &anonymous, DefinitionNames::Source);
    sim_assert_eq!(
        have: definitions(&short).into_keys().collect::<Vec<_>>(),
        want: vec![format!("constrains/config='{}...'", "y".repeat(20))]
    );
    Ok(())
}

#[test]
fn leaves_are_named_by_what_they_are() {
    let leaves = [
        json!({ "type": "string", "format": "uri", "description": "Image repository to pull from." }),
        json!({ "type": "integer", "description": "Replica count, e.g. 3" }),
        json!({ "type": "string", "pattern": "^[a-z0-9]([-a-z0-9]*[a-z0-9])?$" }),
        json!({ "not": { "type": "null" } }),
        json!({ "anyOf": [{ "type": "string" }, { "$ref": "#/$defs/t" }] }),
        json!({ "type": ["integer", "string"], "enum": [1, "one"] }),
        json!({ "minimum": 1, "maximum": 9 }),
    ];
    let mut definitions = Map::new();
    let mut arms = Vec::new();
    for (index, leaf) in leaves.iter().enumerate() {
        definitions.insert(format!("{}", index + 1), leaf.clone());
        arms.push(json!({ "$ref": format!("#/$defs/{}", index + 1) }));
    }
    definitions.insert("t".to_string(), json!({ "not": { "const": false } }));
    let mut schema = json!({ "$defs": definitions, "properties": { "web": { "anyOf": arms } } });
    let anonymous = (1..=leaves.len())
        .map(|index| (index.to_string(), Vec::new()))
        .collect::<BTreeMap<_, _>>();

    name_definitions(&mut schema, &anonymous, DefinitionNames::Source);

    sim_assert_eq!(
        have: definitions_of(&schema),
        want: vec![
            "t",
            "values/web/anyOf/:t+string",
            "values/web/integer,string=1,one",
            "values/web/integer;replica-count-e-g-3",
            "values/web/keywords/maximum+minimum",
            "values/web/not/null",
            "values/web/string:uri;image-repository-to-pull",
            "values/web/string;pattern-a-z0-9-a-z0-9",
        ]
    );
}

fn definitions_of(schema: &Value) -> Vec<String> {
    definitions(schema).into_keys().collect()
}

#[test]
fn definition_names_with_pointer_and_percent_characters_round_trip() -> eyre::Result<()> {
    let name = "values/a~b%c d";
    let reference = helm_schema_json_schema_walk::DefinitionsKeyword::Defs.reference(name);
    sim_assert_eq!(have: reference.as_str(), want: "#/$defs/values~1a~0b%25c%20d");
    let parsed = helm_schema_json_schema_walk::parse_definition_reference(&reference)
        .ok_or_eyre("the built reference parses")?;
    sim_assert_eq!(have: parsed.name.as_str(), want: name);
    sim_assert_eq!(have: parsed.suffix.as_str(), want: "");

    let mut schema = json!({
        "$defs": { "p1": { "type": "string" } },
        "properties": { "a": { "$ref": "#/$defs/p1" } }
    });
    rename_definitions(
        &mut schema,
        &BTreeMap::from([("p1".to_string(), name.to_string())]),
    );
    sim_assert_eq!(have: reference_at(&schema, "/properties/a"), want: Some(reference.as_str()));
    let pointer = helm_schema_json_schema_walk::local_reference_fragment(&reference)
        .ok_or_eyre("a local reference")?;
    sim_assert_eq!(have: schema.pointer(&pointer), want: Some(&json!({ "type": "string" })));
    let validator = jsonschema::validator_for(&schema)?;
    assert!(validator.is_valid(&json!({ "a": "text" })));
    assert!(!validator.is_valid(&json!({ "a": 1 })));
    Ok(())
}
