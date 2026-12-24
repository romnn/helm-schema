//! Replays the counterexample corpus, `testdata/counterexamples`: each values file must get the
//! verdict its folder names from pinned Helm, and from the schema generated for its chart, at the
//! corpus's Kubernetes release and at the one a user gets by default.

use std::fs;
use std::path::{Path, PathBuf};

use color_eyre::eyre::{self, OptionExt as _, WrapErr as _};
use helm_schema::AnalysisSession;
use helm_schema::generation::{AuthoringPolicy, DeclaredTypes, GenerateOptions, SchemaProfile};
use helm_schema::provider::{DEFAULT_KUBERNETES_VERSION, ProviderOptions};
use helm_schema_test_support::helm::adjudication::{
    KUBERNETES_RELEASE, KubernetesVerdict, OfflineKubernetesValidator, PinnedHelmChart,
};
use helm_schema_test_support::helm::invocation::HelmRunner;
use helm_schema_test_support::helm::kubernetes_version::chart_kubernetes_version;
use vfs::{PhysicalFS, VfsPath};

/// The folders of a case's values files, with the verdict each one names.
const VERDICTS: [(&str, bool); 2] = [("accept", true), ("reject", false)];

/// A Kubernetes release the cases are replayed at.
struct Release {
    /// The `--k8s-version` the schema is generated with.
    name: &'static str,
    /// The `--kube-version` Helm renders with, or none for the corpus's choice for the chart.
    kube_version: Option<&'static str>,
    kubernetes: OfflineKubernetesValidator,
}

#[test]
fn every_counterexample_gets_the_verdict_of_its_folder() -> eyre::Result<()> {
    let root = test_util::workspace_testdata().join("counterexamples");
    let bundle = test_util::workspace_testdata().join("provider-bundle");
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
            kubernetes: OfflineKubernetesValidator::with_crd_catalog(
                &bundle.join("kubernetes-json-schema-cache"),
                &bundle.join("crds-catalog-cache"),
                name,
            )?,
        });
    }
    let mut failures = Vec::new();
    for case in sorted_entries(&root)? {
        if case.is_dir() {
            for release in &releases {
                replay(&case, &bundle, release, &mut failures)
                    .wrap_err_with(|| format!("{} at {}", case.display(), release.name))?;
            }
        }
    }
    eyre::ensure!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}

fn replay(
    case: &Path,
    bundle: &Path,
    release: &Release,
    failures: &mut Vec<String>,
) -> eyre::Result<()> {
    let runner = HelmRunner::shared()?;
    let chart_dir = case.join("chart");
    let version = match release.kube_version {
        Some(version) => version,
        None => chart_kubernetes_version(&chart_dir)?,
    };
    let chart = PinnedHelmChart::prepare_for_explicit_versions(runner, &chart_dir)?;
    let schema = jsonschema::validator_for(&generate(&chart_dir, bundle, release.name)?)?;
    for (folder, expected) in VERDICTS {
        let documents = sorted_entries(&case.join(folder))?;
        eyre::ensure!(!documents.is_empty(), "{folder}/ holds no values file");
        for document in documents {
            let probe = chart.adjudicate_file(&fs::read(&document)?, version)?;
            let helm = probe.rendered.success()
                && match release
                    .kubernetes
                    .validate(runner, &probe.rendered.stdout)?
                {
                    KubernetesVerdict::Valid => true,
                    KubernetesVerdict::Invalid(_) => false,
                    KubernetesVerdict::Uncertain(reasons) => {
                        eyre::bail!("{}: undecided: {reasons:?}", document.display())
                    }
                };
            if helm != expected {
                failures.push(format!(
                    "{} at {}: Helm says accept={helm}",
                    document.display(),
                    release.name
                ));
            }
            let values = probe
                .values
                .ok_or_eyre("Helm could not coalesce the values")?;
            let accepted = schema.is_valid(values.as_json());
            if accepted != expected {
                failures.push(format!(
                    "{} at {}: the schema says accept={accepted}",
                    document.display(),
                    release.name
                ));
            }
        }
    }
    Ok(())
}

fn generate(
    chart: &Path,
    bundle: &Path,
    kubernetes_version: &str,
) -> eyre::Result<serde_json::Value> {
    let session = AnalysisSession::new(GenerateOptions {
        chart_source: VfsPath::new(PhysicalFS::new(chart)).into(),
        include_tests: false,
        include_subchart_values: false,
        values_files: Vec::new(),
        infer_required: false,
        emission: SchemaProfile::Full.into(),
        authoring: AuthoringPolicy {
            // A default's type is policy, not Helm's verdict (ADR 0043).
            declared_types: DeclaredTypes::Annotate,
            ..Default::default()
        },
        provider: ProviderOptions {
            k8s_versions: vec![kubernetes_version.to_string()],
            k8s_schema_cache_dir: Some(bundle.join("kubernetes-json-schema-cache")),
            crd_catalog_cache_dir: Some(bundle.join("crds-catalog-cache")),
            allow_net: false,
            ..Default::default()
        },
    });
    Ok(session.into_generated_schema()?.schema)
}

fn sorted_entries(directory: &Path) -> eyre::Result<Vec<PathBuf>> {
    let mut entries = fs::read_dir(directory)
        .wrap_err_with(|| directory.display().to_string())?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<Vec<_>, _>>()?;
    entries.sort();
    Ok(entries)
}
