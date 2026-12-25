//! The release-definitions derivation reproduces upstream's standalone-strict documents.

use std::fs;
use std::path::Path;

use color_eyre::eyre::{self, OptionExt as _};
use helm_schema::provider::DEFAULT_KUBERNETES_VERSION;
use helm_schema_core::ResourceRef;
use helm_schema_k8s::{KubernetesJsonSchemaProvider, ReleaseDefinition, ReleaseSchemaSource};
use jsonschema::Draft;
use serde_json::{Map, Value, json};
use test_util::prelude::sim_assert_eq;

use crate::helm::adjudication::{KUBERNETES_RELEASE, ResourceSchema};
use crate::helm::assertion_identity::{canonical_schema_location, verify_registry_integrity};
use crate::helm::definitions::{catalog_definitions, derive, resource_schema};

const ANONYMOUS_SCHEMA_URI: &str = "https://helm-schema.invalid/resource";

/// A release of the vendored bundle. It keeps v1.29.0 only as its API catalog, and v1.35.0 as
/// plain documents, which refer to the catalog, too.
fn bundled_release(release: &str) -> KubernetesJsonSchemaProvider {
    KubernetesJsonSchemaProvider::new(release)
        .with_cache_dir(
            test_util::workspace_testdata().join("provider-bundle/kubernetes-json-schema-cache"),
        )
        .with_allow_download(false)
}

/// The derivation of what the product's resolver finds declaring the kind: its plain document,
/// or else a definition of the release catalog.
fn derived(
    provider: &KubernetesJsonSchemaProvider,
    api_version: &str,
    kind: &str,
) -> eyre::Result<Value> {
    let resource = ResourceRef::concrete(api_version.to_string(), kind.to_string());
    let ReleaseDefinition { release, source } = provider
        .release_definition(&resource)
        .ok_or_else(|| eyre::eyre!("the release does not declare {api_version}/{kind}"))?;
    match source {
        ReleaseSchemaSource::Document(document) => {
            let (_, document) = document.into_source_parts();
            let document = document.ok_or_eyre("the document has no source")?;
            let catalog = provider
                .release_catalog(&release)
                .ok_or_eyre("the bundle has no release catalog")?;
            catalog_definitions(&catalog)
                .and_then(|definitions| derive(definitions, document.source_schema()))
        }
        ReleaseSchemaSource::Catalog {
            catalog,
            definitions,
        } => {
            let [definition] = definitions.as_slice() else {
                eyre::bail!("{api_version}/{kind} is declared by {definitions:?}");
            };
            resource_schema(&catalog, definition)
        }
    }
    .map_err(|error| eyre::eyre!(error))
}

/// `schema` without annotation keywords, which never change what a schema accepts.
fn validating(schema: &Value) -> Value {
    match schema {
        Value::Object(node) => {
            let mut kept = Map::new();
            for (keyword, value) in node {
                if keyword == "description" || keyword == "$schema" || keyword.starts_with("x-") {
                    continue;
                }
                let value = if keyword == "properties"
                    && let Value::Object(properties) = value
                {
                    Value::Object(
                        properties
                            .iter()
                            .map(|(name, schema)| (name.clone(), validating(schema)))
                            .collect(),
                    )
                } else {
                    validating(value)
                };
                kept.insert(keyword.clone(), value);
            }
            Value::Object(kept)
        }
        Value::Array(items) => Value::Array(items.iter().map(validating).collect()),
        other => other.clone(),
    }
}

/// Every standalone-strict schema of the corpus's release that the bundle pins is exactly what the
/// derivation yields from that release's definitions, so a kind the bundle omits is judged by the
/// same rules.
#[test]
fn derived_schemas_equal_every_pinned_standalone_strict_schema() -> eyre::Result<()> {
    let pinned = test_util::workspace_testdata()
        .join("provider-bundle/kubernetes-json-schema-cache/default")
        .join(KUBERNETES_RELEASE);
    sim_assert_eq!(have: compare_with_pinned(&bundled_release("v1.29.0"), &pinned)?, want: 36);
    Ok(())
}

/// The same holds at the release a user gets by default, whose plain documents are expanded.
#[test]
fn derived_schemas_equal_the_pinned_ones_of_the_default_release() -> eyre::Result<()> {
    let pinned = test_util::workspace_testdata()
        .join("upstream-strict-schemas")
        .join(format!("{DEFAULT_KUBERNETES_VERSION}-standalone-strict"));
    let provider = bundled_release(DEFAULT_KUBERNETES_VERSION);
    sim_assert_eq!(have: compare_with_pinned(&provider, &pinned)?, want: 4);
    Ok(())
}

/// Derives every kind pinned in `directory`, and counts them.
fn compare_with_pinned(
    provider: &KubernetesJsonSchemaProvider,
    directory: &Path,
) -> eyre::Result<usize> {
    let mut compared = 0;
    let mut entries: Vec<_> = fs::read_dir(directory)?.collect::<Result<_, _>>()?;
    entries.sort_by_key(fs::DirEntry::path);
    for entry in entries {
        let path = entry.path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let pinned: Value = serde_json::from_slice(&fs::read(&path)?)?;
        let [identity] = pinned
            .get("x-kubernetes-group-version-kind")
            .and_then(Value::as_array)
            .ok_or_eyre("pinned schema lacks its group-version-kind")?
            .as_slice()
        else {
            eyre::bail!("{} pins several kinds", path.display());
        };
        let field = |name: &str| identity.get(name).and_then(Value::as_str).unwrap_or("");
        let api_version = match field("group") {
            "" => field("version").to_string(),
            group => format!("{group}/{}", field("version")),
        };
        let derived = derived(provider, &api_version, field("kind"))?;
        sim_assert_eq!(have: validating(&derived), want: validating(&pinned));
        compared += 1;
    }
    Ok(compared)
}

/// The CRD the standalone bundle omits derives with its recursion kept as local references,
/// compiles, and types annotations as strings.
#[test]
fn the_custom_resource_definition_kind_derives_a_recursive_strict_schema() -> eyre::Result<()> {
    let schema = derived(
        &bundled_release("v1.29.0"),
        "apiextensions.k8s.io/v1",
        "CustomResourceDefinition",
    )?;
    let local: Vec<&str> = schema
        .get("definitions")
        .and_then(Value::as_object)
        .ok_or_eyre("recursion left no local definitions")?
        .keys()
        .map(String::as_str)
        .collect();
    sim_assert_eq!(
        have: local,
        want: vec!["io.k8s.apiextensions-apiserver.pkg.apis.apiextensions.v1.JSONSchemaProps"],
    );
    verify_registry_integrity(&schema, Draft::Draft7, ANONYMOUS_SCHEMA_URI)?;
    let compiled = ResourceSchema::compile(&schema, Draft::Draft7)?;
    let crd = |annotations: Value, property: Value| {
        json!({
            "apiVersion": "apiextensions.k8s.io/v1",
            "kind": "CustomResourceDefinition",
            "metadata": {"name": "widgets.example.test", "annotations": annotations},
            "spec": {
                "group": "example.test",
                "names": {"kind": "Widget", "plural": "widgets"},
                "scope": "Namespaced",
                "versions": [{
                    "name": "v1", "served": true, "storage": true,
                    "schema": {"openAPIV3Schema": {
                        "type": "object",
                        "properties": {"spec": {"type": "object", "properties": {"size": property}}},
                    }},
                }],
            },
        })
    };
    let errors = |document: &Value| -> eyre::Result<Vec<String>> {
        let mut found = Vec::new();
        for error in compiled.validator.iter_errors(document) {
            let location =
                canonical_schema_location(&compiled.registry, ANONYMOUS_SCHEMA_URI, &error)?;
            found.push(format!("{} @ {location}", error.instance_path()));
        }
        Ok(found)
    };
    let valid = crd(
        json!({"helm.sh/resource-policy": "keep"}),
        json!({"type": "integer"}),
    );
    sim_assert_eq!(have: errors(&valid)?, want: Vec::<String>::new());
    let boolean_annotation = crd(json!({"unknown": true}), json!({"type": "integer"}));
    sim_assert_eq!(
        have: errors(&boolean_annotation)?,
        want: vec![format!(
            "/metadata/annotations/unknown @ {ANONYMOUS_SCHEMA_URI}#/properties/metadata/properties/annotations/additionalProperties/type"
        )],
    );
    // Nested JSONSchemaProps are strict too: an undeclared keyword is an unknown field.
    let unknown_keyword = crd(json!({}), json!({"type": "integer", "bogus": 1}));
    // The nested property recurses into the local JSONSchemaProps definition.
    sim_assert_eq!(
        have: errors(&unknown_keyword)?,
        want: vec![format!(
            "/spec/versions/0/schema/openAPIV3Schema/properties/spec/properties/size @ \
             {ANONYMOUS_SCHEMA_URI}#/definitions/\
             io.k8s.apiextensions-apiserver.pkg.apis.apiextensions.v1.JSONSchemaProps/\
             additionalProperties"
        )],
    );
    Ok(())
}
