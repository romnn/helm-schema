//! Structural CRDs have the same create contract in a chart and the catalog.

use color_eyre::eyre::{self, OptionExt as _};
use helm_schema_core::{ResourceRef, YamlPath};
use helm_schema_k8s::{
    ChartLocalCrdSchemaProvider, CrdsCatalogSchemaProvider, K8sSchemaProvider, LocalSchemaUniverse,
    default_source_id, resource_schemas_from_crd_document_with_source,
};
use serde_json::json;
use test_util::prelude::sim_assert_eq;
use test_util::scratch::ScratchDir;

#[test]
fn crd_members_are_checked_after_pruning_and_defaulting() -> eyre::Result<()> {
    let schema = json!({
        "type":"object", "required":["spec"], "properties":{"spec":{
            "type":"object", "required":["id","enabled","count"], "properties":{
                "id":{"type":"string"},
                "checked":{"type":"object", "properties":{"a":{"type":"string"},"b":{"type":"string"}},
                    "x-kubernetes-validations":[{"rule":"has(self.a)"}]},
                "observed":{"type":"object","properties":{"a":{"type":"string"}},
                    "x-kubernetes-validations":[{"rule":"self == oldSelf"}]},
                "enabled":{"type":"boolean","default":false},
                "count":{"type":"integer","default":null},
                "scheme":{"type":"string","enum":["http","https"]},
                "kept":{"type":"string","nullable":true,"enum":["yes"]},
                "labels":{"type":"object","additionalProperties":{"type":"string"}},
                "defaults":{"type":"array","items":{"type":"string","default":"value"}},
                "maybe":{"type":"string","nullable":true,"enum":[null,"yes"]},
                "list":{"type":"array","allOf":[{"minItems":1}],"items":{"type":"string"}},
                "bad":{"type":"object","additionalProperties":{"type":"string","default":"x","minLength":2}},
                "limited":{"type":"object","maxProperties":1,"required":["a"],"properties":{
                    "a":{"type":"string","default":"auto"},"b":{"type":"string"}}},
                "mixed":{"type":"object","properties":{
                    "a":{"type":"string","default":"auto"},"b":{"type":"string"}},
                    "oneOf":[{"required":["a"]},{"required":["b"],"properties":{"a":{"enum":["manual"]}}}]},
                "one":{"type":"object","minProperties":1,"additionalProperties":{"type":"integer"}},
                "choice":{"type":"object","properties":{"a":{"type":"string"},"b":{"type":"string"}},
                    "oneOf":[{"required":["a"]},{"required":["b"]}]}
            }
        }}
    });
    let scratch = ScratchDir::new("crd-members")?;
    let directory = scratch.path().join(default_source_id()).join("example.com");
    std::fs::create_dir_all(&directory)?;
    std::fs::write(
        directory.join("widget_v1.json"),
        serde_json::to_vec(&schema)?,
    )?;
    let catalog = CrdsCatalogSchemaProvider::new()
        .with_cache_dir(scratch.path().to_path_buf())
        .with_allow_download(false);
    let mut universe = LocalSchemaUniverse::default();
    let crd = json!({
        "apiVersion":"apiextensions.k8s.io/v1","kind":"CustomResourceDefinition",
        "spec":{"group":"example.com","names":{"kind":"Widget"},
            "versions":[{"name":"v1","schema":{"openAPIV3Schema":schema}}]}
    });
    for doc in resource_schemas_from_crd_document_with_source(&crd, "chart", "widget.yaml") {
        universe.insert_resource_schema(doc);
    }
    let local = ChartLocalCrdSchemaProvider::new(universe);
    let resource = ResourceRef::concrete("example.com/v1".into(), "Widget".into());
    for provider in [&catalog as &dyn K8sSchemaProvider, &local] {
        let accepts = |path: &[&str], value| -> eyre::Result<bool> {
            let path = YamlPath(path.iter().map(ToString::to_string).collect());
            let fragment = provider
                .lookup(&resource, &path)
                .into_schema_fragment()
                .ok_or_eyre("missing CRD field")?;
            Ok(jsonschema::validator_for(fragment.schema())?.is_valid(&value))
        };
        for (path, value, valid) in [
            (vec!["spec", "scheme"], json!(null), true),
            (vec!["spec", "scheme"], json!("ftp"), false),
            (vec!["spec", "scheme"], json!(""), false),
            (vec!["spec", "kept"], json!(null), false),
            (vec!["spec", "labels", "priority"], json!(null), true),
            (vec!["spec", "labels", "priority"], json!(3), false),
            (vec!["spec", "maybe"], json!(null), false),
            (vec!["spec", "maybe"], json!(false), false),
            (vec!["spec", "defaults[*]"], json!(null), true),
            (vec!["spec", "list[*]"], json!(null), false),
            (vec!["spec", "id"], json!(null), false),
            (vec!["spec", "checked", "a"], json!(null), false),
            (vec!["spec", "checked", "b"], json!(null), true),
            (vec!["spec", "observed", "a"], json!(null), false),
            (vec!["spec", "enabled"], json!(null), true),
            (vec!["spec"], json!({"id":"a","count":1}), true),
            (
                vec!["spec"],
                json!({"id":"a","count":0,"enabled":null}),
                true,
            ),
            (vec!["spec"], json!({"id":"a","count":null}), false),
            (vec!["spec"], json!({"count":1}), false),
            (vec!["spec", "one"], json!({"k":null}), false),
            (vec!["spec", "choice"], json!({"a":null}), false),
            (vec!["spec", "choice", "a"], json!(null), false),
            (vec!["spec", "mixed"], json!({"b":"x"}), true),
            (vec!["spec", "limited"], json!({"b":"x"}), false),
            (vec!["spec", "bad", "key"], json!(null), false),
            (vec!["spec", "list[*]"], json!(false), false),
            (vec!["spec", "choice"], json!({"a":"one","b":"two"}), false),
            (vec!["spec", "one", "a"], json!(null), false),
            (vec!["spec", "one"], json!({"b":0}), true),
        ] {
            sim_assert_eq!(have: accepts(&path, value.clone())?, want: valid, "{path:?} {value}");
        }
    }
    Ok(())
}
