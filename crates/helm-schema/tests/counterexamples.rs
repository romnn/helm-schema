//! Replays the counterexample corpus, `testdata/counterexamples`: each values file must get the
//! verdict its folder names from pinned Helm, and from the schema generated for its chart, at the
//! corpus's Kubernetes release and at the one a user gets by default.

use std::fs;
use std::path::{Path, PathBuf};

use color_eyre::eyre::{self, WrapErr as _};
use helm_schema::generation::{AuthoringPolicy, DeclaredTypes};
use helm_schema::provider::DEFAULT_KUBERNETES_VERSION;
use helm_schema_test_support::helm::adjudication::{KUBERNETES_RELEASE, PinnedHelmChart};
use helm_schema_test_support::helm::invocation::HelmRunner;
use helm_schema_test_support::helm::kubernetes_version::chart_kubernetes_version;

use judged_chart::{Kubernetes, Verdicts};

#[path = "common/judged_chart.rs"]
mod judged_chart;

/// The folders of a case's values files, with the verdict each one names.
const VERDICTS: [(&str, bool, bool); 3] = [
    ("accept", true, false),
    ("reject", false, false),
    ("lint-open", true, true),
];

/// A Kubernetes release the cases are replayed at.
struct Release {
    name: &'static str,
    /// The `--kube-version` Helm renders with, or none for the corpus's choice for the chart.
    kube_version: Option<&'static str>,
    kubernetes: &'static Kubernetes,
}

#[test]
fn every_counterexample_gets_the_verdict_of_its_folder() -> eyre::Result<()> {
    let root = test_util::workspace_testdata().join("counterexamples");
    let mut releases = Vec::new();
    for (name, kube_version) in [
        (KUBERNETES_RELEASE, None),
        (
            DEFAULT_KUBERNETES_VERSION,
            Some(DEFAULT_KUBERNETES_VERSION.trim_start_matches('v')),
        ),
    ] {
        releases.push(Release {
            name,
            kube_version,
            kubernetes: Kubernetes::shared(name)?,
        });
    }
    let mut failures = Vec::new();
    for case in sorted_entries(&root)? {
        if case.is_dir() {
            for release in &releases {
                replay(&case, release, &mut failures)
                    .wrap_err_with(|| format!("{} at {}", case.display(), release.name))?;
            }
        }
    }
    eyre::ensure!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}

fn replay(case: &Path, release: &Release, failures: &mut Vec<String>) -> eyre::Result<()> {
    let Release {
        name,
        kube_version,
        kubernetes,
    } = release;
    let runner = HelmRunner::shared()?;
    let chart_dir = case.join("chart");
    let version = match kube_version {
        Some(version) => version,
        None => chart_kubernetes_version(&chart_dir)?,
    };
    let chart = PinnedHelmChart::prepare_for_explicit_versions(runner, &chart_dir)?;
    // A default's type is policy, not Helm's verdict (ADR 0043).
    let authoring = AuthoringPolicy {
        declared_types: DeclaredTypes::Annotate,
        ..Default::default()
    };
    let compiled = kubernetes.generated_schema(&chart_dir, authoring, false)?;
    for (folder, expected, lint_open) in VERDICTS {
        if lint_open && !case.join(folder).exists() {
            continue;
        }
        let documents = sorted_entries(&case.join(folder))?;
        eyre::ensure!(!documents.is_empty(), "{folder}/ holds no values file");
        for document in documents {
            let probe = chart.adjudicate_file(&fs::read(&document)?, version)?;
            let (Verdicts { helm, schema }, lint) = kubernetes
                .judge(runner, &chart, version, probe, &compiled)
                .wrap_err_with(|| document.display().to_string())?;
            for (judge, accepted) in [("Helm", helm), ("the schema", schema)] {
                if accepted != expected {
                    failures.push(format!(
                        "{} at {name}: {judge} says accept={accepted}",
                        document.display()
                    ));
                }
            }
            match (lint_open, lint) {
                (false, Some(evidence)) => failures.push(format!(
                    "{} at {name}: lint-only schema refusal; evidence={}",
                    document.display(),
                    evidence.display()
                )),
                (true, None) => failures.push(format!(
                    "{} at {name}: expected an open lint-only refusal",
                    document.display()
                )),
                (false, None) | (true, Some(_)) => {}
            }
        }
    }
    Ok(())
}

fn sorted_entries(directory: &Path) -> eyre::Result<Vec<PathBuf>> {
    let mut entries = fs::read_dir(directory)
        .wrap_err_with(|| directory.display().to_string())?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<Vec<_>, _>>()?;
    entries.sort();
    Ok(entries)
}
