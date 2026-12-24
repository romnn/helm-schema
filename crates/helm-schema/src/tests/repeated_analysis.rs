//! A schema depends on its chart alone (ADR 0063): what the process analysed before, in which
//! order and on which thread, changes no byte.
//!
//! These charts are too small to reach a work limit, so this law held even while a cache handed one
//! analysis the predicates of another; of the corpus, gitea and redmine changed. The cause itself is
//! pinned by `a_placement_shares_no_predicate_node_with_an_earlier_analysis` in helm-schema-ir.

use std::path::{Path, PathBuf};

use color_eyre::eyre::{self, WrapErr as _};
use test_util::prelude::sim_assert_eq;
use vfs::{PhysicalFS, VfsPath};

use crate::AnalysisSession;
use crate::generation::{AuthoringPolicy, GenerateOptions, SchemaProfile};
use crate::provider::ProviderOptions;

#[test]
fn a_chart_gets_the_same_bytes_whatever_was_analysed_before_it() -> eyre::Result<()> {
    let charts = charts()?;
    let mut alone = Vec::with_capacity(charts.len());
    for chart in &charts {
        alone.extend(on_a_fresh_thread(std::slice::from_ref(chart))?);
    }
    // Forwards, and then backwards on the same thread: the last chart follows itself, and every
    // other one follows both orders.
    let there_and_back: Vec<_> = charts.iter().chain(charts.iter().rev()).cloned().collect();
    let expected: Vec<_> = alone.iter().chain(alone.iter().rev()).cloned().collect();
    for ((chart, have), want) in there_and_back
        .iter()
        .zip(on_a_fresh_thread(&there_and_back)?)
        .zip(expected)
    {
        sim_assert_eq!(have: have, want: want, "{}", chart.display());
    }
    Ok(())
}

/// The charts of the counterexample corpus: small, and each with a shape that needed care.
fn charts() -> eyre::Result<Vec<PathBuf>> {
    let mut charts = Vec::new();
    for case in std::fs::read_dir(test_util::workspace_testdata().join("counterexamples"))? {
        let chart = case?.path().join("chart");
        if chart.is_dir() {
            charts.push(chart);
        }
    }
    charts.sort();
    eyre::ensure!(!charts.is_empty(), "the counterexample corpus is empty");
    Ok(charts)
}

/// The schemas of `charts`, generated one after the other on one new thread.
fn on_a_fresh_thread(charts: &[PathBuf]) -> eyre::Result<Vec<String>> {
    std::thread::scope(|scope| {
        scope
            .spawn(|| charts.iter().map(|chart| generate(chart)).collect())
            .join()
            .map_err(|_| eyre::eyre!("the analysis panicked"))
    })?
}

fn generate(chart: &Path) -> eyre::Result<String> {
    let bundle = test_util::workspace_testdata().join("provider-bundle");
    let session = AnalysisSession::new(GenerateOptions {
        chart_source: VfsPath::new(PhysicalFS::new(chart)).into(),
        include_tests: false,
        include_subchart_values: true,
        values_files: Vec::new(),
        infer_required: false,
        emission: SchemaProfile::Full.into(),
        authoring: AuthoringPolicy::default(),
        provider: ProviderOptions {
            k8s_versions: vec!["v1.29.0-standalone-strict".to_string()],
            k8s_schema_cache_dir: Some(bundle.join("kubernetes-json-schema-cache")),
            crd_catalog_cache_dir: Some(bundle.join("crds-catalog-cache")),
            allow_net: false,
            ..Default::default()
        },
    });
    let schema = session
        .into_generated_schema()
        .wrap_err_with(|| chart.display().to_string())?
        .schema;
    Ok(schema.to_string())
}
