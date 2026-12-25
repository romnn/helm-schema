//! Cache layout marker contract tests.

use std::fs;
use std::sync::Arc;
use test_util::prelude::sim_assert_eq;
use test_util::scratch::ScratchDir;

use color_eyre::eyre;
use helm_schema_k8s::{
    CACHE_LAYOUT_VERSION, Diagnostic, DiagnosticSink, K8sSchemaProvider,
    KubernetesJsonSchemaProvider, LAYOUT_MARKER_FILENAME, ProviderLookupResult,
};

/// Shared provider fixtures for K8s integration tests.
pub mod common;
use common::{MockFetcher, MockResponse};

fn tmp_dir(label: &str) -> eyre::Result<std::path::PathBuf> {
    Ok(ScratchDir::new(label)?.keep())
}

#[test]
fn an_older_layout_is_neither_read_nor_deleted() -> eyre::Result<()> {
    // The layout before per-source folders: `<root>/<version>/<file>`, no marker.
    let root = tmp_dir("older-layout")?;
    let older = root.join("v1.35.0/service-v1.json");
    fs::create_dir_all(root.join("v1.35.0"))?;
    fs::write(&older, r#"{"type":"object"}"#)?;

    let provider = KubernetesJsonSchemaProvider::new("v1.35.0")
        .with_cache_dir(root.clone())
        .with_allow_download(false);
    let resource = helm_schema_core::ResourceRef::concrete("v1".to_string(), "Service".to_string());
    let answer = provider.lookup(&resource, &helm_schema_core::YamlPath(Vec::new()));

    assert!(
        matches!(answer, ProviderLookupResult::NotOwned),
        "the older layout answered: {answer:?}"
    );
    sim_assert_eq!(have: fs::read_to_string(&older)?, want: r#"{"type":"object"}"#);
    Ok(())
}

#[test]
fn a_file_named_like_the_marker_is_left_alone() -> eyre::Result<()> {
    let root = tmp_dir("marker-name-taken")?;
    let taken = root.join(LAYOUT_MARKER_FILENAME);
    fs::write(&taken, "not a version\n")?;

    let provider = KubernetesJsonSchemaProvider::new("v1.35.0")
        .with_cache_dir(root)
        .with_allow_download(false);
    let resource = helm_schema_core::ResourceRef::concrete("v1".to_string(), "Service".to_string());
    let _ = provider.lookup(&resource, &helm_schema_core::YamlPath(Vec::new()));

    sim_assert_eq!(have: fs::read_to_string(&taken)?, want: "not a version\n");
    Ok(())
}

#[test]
fn an_empty_root_gets_the_marker() -> eyre::Result<()> {
    let root = tmp_dir("empty-k8s")?;
    let provider = KubernetesJsonSchemaProvider::new("v1.35.0")
        .with_cache_dir(root.clone())
        .with_allow_download(false);
    let resource = helm_schema_core::ResourceRef::concrete("v1".to_string(), "Service".to_string());
    let _ = provider.lookup(&resource, &helm_schema_core::YamlPath(Vec::new()));

    sim_assert_eq!(
        have: fs::read_to_string(root.join(LAYOUT_MARKER_FILENAME))?,
        want: format!("{CACHE_LAYOUT_VERSION}\n")
    );
    Ok(())
}

#[test]
fn forward_incompat_cache_emits_diagnostic() -> eyre::Result<()> {
    // Companion to `cache_layout_version_newer_marker_refuses_mutation`
    // that asserts the diagnostic shape (on_disk_marker > compiled).
    let root = tmp_dir("forward-incompat-diag")?;
    fs::write(
        root.join(LAYOUT_MARKER_FILENAME),
        format!("{}\n", CACHE_LAYOUT_VERSION + 999),
    )
    .expect("seed marker");

    let mock = Arc::new(MockFetcher::new().with_default(MockResponse::NotFound));
    let diagnostics = DiagnosticSink::new();
    let provider = KubernetesJsonSchemaProvider::new("v1.35.0")
        .with_cache_dir(root.clone())
        .with_allow_download(true)
        .with_fetcher(mock)
        .with_diagnostic_sink(diagnostics.clone());

    let resource = helm_schema_core::ResourceRef::concrete("v1".to_string(), "Service".to_string());
    let _ = provider.lookup(&resource, &helm_schema_core::YamlPath(Vec::new()));

    let snapshot = diagnostics.snapshot();
    let payload = snapshot
        .iter()
        .find_map(|d| match d {
            Diagnostic::CacheLayoutForwardIncompatible {
                cache_root,
                on_disk_marker,
                compiled_marker,
            } => Some((cache_root.clone(), *on_disk_marker, *compiled_marker)),
            _ => None,
        })
        .expect("CacheLayoutForwardIncompatible must be present");
    sim_assert_eq!(have: payload.0, want: root.display().to_string());
    sim_assert_eq!(have: payload.1, want: CACHE_LAYOUT_VERSION + 999);
    sim_assert_eq!(have: payload.2, want: CACHE_LAYOUT_VERSION);
    Ok(())
}

#[test]
fn cache_forward_incompat_one_root_does_not_block_other() -> eyre::Result<()> {
    use helm_schema_k8s::{Chain, CrdsCatalogSchemaProvider};

    // K8s root: forward-incompat. CRD root: empty.
    let k8s_root = tmp_dir("forward-block-k8s")?;
    let crd_root = tmp_dir("forward-block-crd")?;
    fs::write(
        k8s_root.join(LAYOUT_MARKER_FILENAME),
        format!("{}\n", CACHE_LAYOUT_VERSION + 1),
    )
    .expect("seed forward marker");

    // CRD has the schema we'll ask for.
    let mock = Arc::new(MockFetcher::new().with_body(
        "https://raw.githubusercontent.com/datreeio/CRDs-catalog/main/monitoring.coreos.com/servicemonitor_v1.json",
        r#"{"type":"object","properties":{"spec":{"type":"object"}}}"#.as_bytes().to_vec(),
    ));
    let diagnostics = DiagnosticSink::new();
    let k8s_provider = KubernetesJsonSchemaProvider::new("v1.35.0")
        .with_cache_dir(k8s_root.clone())
        .with_allow_download(true)
        .with_fetcher(mock.clone())
        .with_diagnostic_sink(diagnostics.clone());
    let crd_provider = CrdsCatalogSchemaProvider::new()
        .with_cache_dir(crd_root.clone())
        .with_allow_download(true)
        .with_fetcher(mock)
        .with_diagnostic_sink(diagnostics.clone());

    let chain = Chain::new(vec![Box::new(crd_provider), Box::new(k8s_provider)])
        .with_diagnostic_sink(diagnostics.clone());

    // First, probe a K8s resource so K8s's layout check fires
    // (forward-incompat marker → diagnostic + NotOwned).
    let _ = chain.schema_fragment_for_resource_path(
        &helm_schema_core::ResourceRef::concrete("v1".to_string(), "Service".to_string()),
        &helm_schema_core::YamlPath(Vec::new()),
    );

    // Then, probe a CRD resource — K8s is forward-incompat, but CRD
    // resolution must still succeed.
    let schema = chain.schema_fragment_for_resource_path(
        &helm_schema_core::ResourceRef::concrete(
            "monitoring.coreos.com/v1".to_string(),
            "ServiceMonitor".to_string(),
        ),
        &helm_schema_core::YamlPath(Vec::new()),
    );
    assert!(
        schema.is_some(),
        "CRD must still resolve despite forward-incompat K8s root"
    );
    let snapshot = diagnostics.snapshot();
    let k8s_incompat = snapshot
        .iter()
        .filter(|d| {
            matches!(
                d,
                Diagnostic::CacheLayoutForwardIncompatible { cache_root, .. }
                    if cache_root == &k8s_root.display().to_string()
            )
        })
        .count();
    let crd_incompat = snapshot
        .iter()
        .filter(|d| {
            matches!(
                d,
                Diagnostic::CacheLayoutForwardIncompatible { cache_root, .. }
                    if cache_root == &crd_root.display().to_string()
            )
        })
        .count();
    sim_assert_eq!(
        have: k8s_incompat,
        want: 1,
        "K8s root must emit exactly one forward-incompat"
    );
    sim_assert_eq!(have: crd_incompat, want: 0, "no forward-incompat for CRD root");
    Ok(())
}

#[test]
fn override_dir_gets_no_marker() -> eyre::Result<()> {
    use helm_schema_k8s::{Chain, CrdsCatalogSchemaProvider, LocalSchemaProvider};

    let override_dir = tmp_dir("override-untouched")?;
    let cache_dir = tmp_dir("override-cache")?;

    // Hand-maintained override schema.
    fs::create_dir_all(override_dir.join("g.io")).expect("override group dir");
    fs::write(
        override_dir.join("g.io/foo_v1alpha1.json"),
        r#"{"type":"object","properties":{"spec":{"type":"object"}}}"#,
    )
    .expect("seed override");

    let mock = Arc::new(MockFetcher::new().with_default(MockResponse::NotFound));
    let diagnostics = DiagnosticSink::new();
    let crd = CrdsCatalogSchemaProvider::new()
        .with_cache_dir(cache_dir.clone())
        .with_allow_download(true)
        .with_fetcher(mock)
        .with_diagnostic_sink(diagnostics.clone());
    let local = LocalSchemaProvider::new(override_dir.clone());
    let chain =
        Chain::new(vec![Box::new(local), Box::new(crd)]).with_diagnostic_sink(diagnostics.clone());

    // Trigger the layout check by probing any CRD-shaped resource.
    let _ = chain.schema_fragment_for_resource_path(
        &helm_schema_core::ResourceRef::concrete(
            "monitoring.coreos.com/v1".to_string(),
            "ServiceMonitor".to_string(),
        ),
        &helm_schema_core::YamlPath(Vec::new()),
    );

    // Override file is untouched.
    assert!(
        override_dir.join("g.io/foo_v1alpha1.json").exists(),
        "override file must stay"
    );
    // The cache dir was used, so the check ran.
    assert!(cache_dir.join(LAYOUT_MARKER_FILENAME).exists());
    // No marker was written to the override dir.
    assert!(
        !override_dir.join(LAYOUT_MARKER_FILENAME).exists(),
        "override dir must not gain a CACHE_LAYOUT_VERSION marker"
    );
    Ok(())
}

#[test]
fn cache_layout_version_newer_marker_refuses_mutation() -> eyre::Result<()> {
    let root = tmp_dir("forward-incompat")?;
    fs::write(
        root.join(LAYOUT_MARKER_FILENAME),
        format!("{}\n", CACHE_LAYOUT_VERSION + 999),
    )
    .expect("seed forward-incompat marker");

    let mock = Arc::new(MockFetcher::new().with_default(MockResponse::NotFound));
    let diagnostics = DiagnosticSink::new();
    let provider = KubernetesJsonSchemaProvider::new("v1.35.0")
        .with_cache_dir(root.clone())
        .with_allow_download(true)
        .with_fetcher(mock.clone())
        .with_diagnostic_sink(diagnostics.clone());

    let resource = helm_schema_core::ResourceRef::concrete("v1".to_string(), "Service".to_string());
    let _ = provider.lookup(&resource, &helm_schema_core::YamlPath(Vec::new()));

    // The marker is untouched and still the only entry: no lookup left a trace.
    let entries = fs::read_dir(&root)?
        .map(|entry| Ok(entry?.file_name()))
        .collect::<std::io::Result<Vec<_>>>()?;
    sim_assert_eq!(have: entries, want: vec![std::ffi::OsString::from(LAYOUT_MARKER_FILENAME)]);
    sim_assert_eq!(
        have: fs::read_to_string(root.join(LAYOUT_MARKER_FILENAME))?,
        want: format!("{}\n", CACHE_LAYOUT_VERSION + 999)
    );

    let diagnostics = diagnostics.snapshot();
    assert!(
        diagnostics.iter().any(|d| matches!(
            d,
            Diagnostic::CacheLayoutForwardIncompatible { cache_root, .. }
                if cache_root == &root.display().to_string()
        )),
        "expected forward-incompatible diagnostic; got {diagnostics:?}"
    );
    Ok(())
}
