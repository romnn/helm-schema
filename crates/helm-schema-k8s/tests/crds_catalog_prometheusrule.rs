//! CRD-catalog schema lookup regression for `PrometheusRule`.

use color_eyre::eyre::{self, OptionExt as _};
use helm_schema_core::{ResourceRef, YamlPath};
use helm_schema_k8s::{CrdsCatalogSchemaProvider, K8sSchemaProvider, LocalSchemaProvider};
use test_util::scratch::ScratchDir;

/// Shared provider fixtures for K8s integration tests.
pub mod common;
use common::bundled_crd_provider;

fn make_temp_dir(group_dir: &str) -> eyre::Result<std::path::PathBuf> {
    let dir = ScratchDir::new("crds-catalog-test")?.keep();
    std::fs::create_dir_all(dir.join(group_dir))?;
    Ok(dir)
}

fn materialize_schema_for_resource(
    provider: &impl K8sSchemaProvider,
    resource: &ResourceRef,
) -> Option<serde_json::Value> {
    provider
        .lookup(resource, &YamlPath(Vec::new()))
        .into_schema_fragment()
        .map(helm_schema_core::ProviderSchemaFragment::into_schema)
}

#[test]
fn materialize_prometheusrule() -> eyre::Result<()> {
    let provider = bundled_crd_provider();

    let r = ResourceRef::concrete(
        "monitoring.coreos.com/v1".to_string(),
        "PrometheusRule".to_string(),
    );

    let upstream_materialized =
        materialize_schema_for_resource(&provider, &r).expect("materialize");

    let relative_path = "monitoring.coreos.com/prometheusrule_v1.json";
    let cached = provider.cache_dir.join("default").join(relative_path);
    assert!(
        cached.exists(),
        "expected schema to be cached at {cached:?}"
    );

    let root_dir = make_temp_dir("monitoring.coreos.com")?;
    std::fs::copy(&cached, root_dir.join(relative_path)).expect("copy cached schema");

    let local_provider = LocalSchemaProvider::new(&root_dir);
    let local_materialized =
        materialize_schema_for_resource(&local_provider, &r).expect("materialize");

    let interval = "/properties/spec/properties/groups/items/properties/interval";
    assert!(
        jsonschema::validator_for(
            upstream_materialized
                .pointer(interval)
                .ok_or_eyre("catalog interval")?
        )?
        .is_valid(&serde_json::Value::Null)
    );
    assert!(
        !jsonschema::validator_for(
            local_materialized
                .pointer(interval)
                .ok_or_eyre("override interval")?
        )?
        .is_valid(&serde_json::Value::Null)
    );
    Ok(())
}

#[test]
fn prometheusrule_leaf_schema_rules_items() -> eyre::Result<()> {
    let provider = bundled_crd_provider();

    let r = ResourceRef::concrete(
        "monitoring.coreos.com/v1".to_string(),
        "PrometheusRule".to_string(),
    );

    let path = YamlPath(vec![
        "spec".to_string(),
        "groups[*]".to_string(),
        "rules[*]".to_string(),
    ]);

    let upstream_leaf = provider
        .lookup(&r, &path)
        .into_schema_fragment()
        .expect("leaf schema");

    let relative_path = "monitoring.coreos.com/prometheusrule_v1.json";
    let cached = provider.cache_dir.join("default").join(relative_path);
    assert!(
        cached.exists(),
        "expected schema to be cached at {cached:?}"
    );

    let root_dir = make_temp_dir("monitoring.coreos.com")?;
    std::fs::copy(&cached, root_dir.join(relative_path)).expect("copy cached schema");

    let local_provider = LocalSchemaProvider::new(&root_dir);
    let local_leaf = local_provider
        .lookup(&r, &path)
        .into_schema_fragment()
        .expect("leaf schema");

    for leaf in [upstream_leaf, local_leaf] {
        let validator = jsonschema::validator_for(leaf.schema())?;
        assert!(validator.is_valid(&serde_json::json!({"expr":"up", "record":"jobs"})));
        assert!(!validator.is_valid(&serde_json::json!({"record":"jobs"})));
    }
    Ok(())
}

#[test]
fn cached_crd_root_lookup_resolves() {
    let provider = bundled_crd_provider();

    // Force the cache to populate first.
    let r = ResourceRef::concrete(
        "monitoring.coreos.com/v1".to_string(),
        "PrometheusRule".to_string(),
    );
    let _ = materialize_schema_for_resource(&provider, &r);

    assert!(matches!(
        provider.lookup(&r, &YamlPath(Vec::new())),
        helm_schema_k8s::ProviderLookupResult::Found { .. }
    ));
}

/// Built-in K8s API groups stay skipped — there's no point downloading
/// `apps/v1/Deployment` from the CRDs catalog (it 404s) and accidentally
/// shadowing the upstream K8s `OpenAPI` provider for these.
#[test]
fn relative_path_skips_built_in_k8s_groups() {
    let provider = CrdsCatalogSchemaProvider::new();
    for built_in in [
        ("apps/v1", "Deployment"),
        ("batch/v1", "Job"),
        ("autoscaling/v2", "HorizontalPodAutoscaler"),
        ("policy/v1", "PodDisruptionBudget"),
        ("extensions/v1beta1", "Ingress"),
    ] {
        let (api_version, kind) = built_in;
        let r = ResourceRef::concrete(api_version.to_string(), kind.to_string());
        assert!(matches!(
            provider.lookup(&r, &YamlPath(Vec::new())),
            helm_schema_k8s::ProviderLookupResult::NotOwned
        ));
    }
}
