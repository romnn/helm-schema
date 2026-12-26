//! The release-definitions derivation reproduces upstream's standalone-strict documents, both read
//! as the API server reads an object.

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

/// `schema` without what never changes what it accepts: annotation keywords, and null among the
/// types beside an `enum` that does not list it.
fn validating(schema: &Value) -> Value {
    match schema {
        Value::Object(node) => {
            let mut kept = Map::new();
            for (keyword, value) in node {
                if keyword == "description" || keyword == "$schema" || keyword.starts_with("x-") {
                    continue;
                }
                let refuses_null = node
                    .get("enum")
                    .and_then(Value::as_array)
                    .is_some_and(|constants| !constants.contains(&Value::Null));
                if refuses_null
                    && keyword == "type"
                    && let Some([declared, null]) = value.as_array().map(Vec::as_slice)
                    && null == "null"
                {
                    kept.insert(keyword.clone(), declared.clone());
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

/// `schema` without null at a quantity or an int-or-string, whichever way it is spelled: among the
/// types of the alternatives, as upstream publishes it, or beside them, as the provider reads it.
fn without_null_at_alternatives(schema: &Value) -> Value {
    match schema {
        Value::Object(node) => {
            if node.len() == 1
                && let Some([quantity, null]) = node
                    .get("anyOf")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                && quantity.get("oneOf").is_some()
                && *null == json!({"type": "null"})
            {
                return without_null_at_alternatives(quantity);
            }
            let one_type =
                |alternative: &Value| match alternative.get("type").and_then(Value::as_array) {
                    Some(types) if types.len() == 2 && types.contains(&json!("null")) => {
                        let mut alternative = alternative.clone();
                        if let Some(declared) = alternative.get_mut("type") {
                            *declared = types
                                .iter()
                                .find(|declared| *declared != "null")
                                .cloned()
                                .unwrap_or_default();
                        }
                        alternative
                    }
                    _ => alternative.clone(),
                };
            node.iter()
                .map(|(keyword, value)| {
                    let value = match value {
                        Value::Array(alternatives) if keyword == "oneOf" => {
                            alternatives.iter().map(one_type).collect()
                        }
                        value => without_null_at_alternatives(value),
                    };
                    (keyword.clone(), value)
                })
                .collect()
        }
        Value::Array(items) => items.iter().map(without_null_at_alternatives).collect(),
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

/// The schema that the pinned document of a kind gives when the provider reads it.
fn read_pinned(
    provider: &KubernetesJsonSchemaProvider,
    api_version: &str,
    kind: &str,
) -> eyre::Result<Value> {
    let resource = ResourceRef::concrete(api_version.to_string(), kind.to_string());
    let ReleaseDefinition { release: _, source } = provider
        .release_definition(&resource)
        .ok_or_else(|| eyre::eyre!("{api_version}/{kind} is not readable"))?;
    let ReleaseSchemaSource::Document(document) = source else {
        eyre::bail!("{api_version}/{kind} has no document");
    };
    let mut schema = document.into_schema();
    // A volume and a claim need a size in an object of their own. The catalog cannot say so: its
    // definition of a claim is that of a claim template, too, which may lack one.
    for sizes in ["/capacity", "/resources/properties/requests"] {
        let sizes = format!("/properties/spec/properties{sizes}");
        if let Some(Value::Object(sizes)) = schema.pointer_mut(&sizes)
            && sizes.get("required") == Some(&json!(["storage"]))
        {
            sizes.remove("required");
            sizes.remove("properties");
        }
    }
    Ok(schema)
}

/// Derives every kind pinned in `directory`, and counts them.
fn compare_with_pinned(
    provider: &KubernetesJsonSchemaProvider,
    directory: &Path,
) -> eyre::Result<usize> {
    let release = directory
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_eyre("the pinned release has no name")?;
    let cache = test_util::scratch::ScratchDir::new("pinned-release")?;
    let documents = cache.path().join("default").join(release);
    fs::create_dir_all(&documents)?;
    let pinned_provider = KubernetesJsonSchemaProvider::new(release)
        .with_cache_dir(cache.path())
        .with_allow_download(false);
    let mut compared = 0;
    let mut entries: Vec<_> = fs::read_dir(directory)?.collect::<Result<_, _>>()?;
    entries.sort_by_key(fs::DirEntry::path);
    for entry in entries {
        let path = entry.path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let published: Value = serde_json::from_slice(&fs::read(&path)?)?;
        let [identity] = published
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
        fs::copy(&path, documents.join(entry.file_name()))?;
        let derived = derived(provider, &api_version, field("kind"))?;
        let pinned = read_pinned(&pinned_provider, &api_version, field("kind"))?;
        let pinned = validating(&pinned);
        // The reading differs from the published text in nothing else than null at alternatives.
        sim_assert_eq!(
            have: without_null_at_alternatives(&pinned),
            want: without_null_at_alternatives(&validating(&published))
        );
        sim_assert_eq!(have: validating(&derived), want: pinned);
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
