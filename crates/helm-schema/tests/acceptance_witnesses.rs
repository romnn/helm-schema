//! Recheck previously adjudicated corpus documents independently of probe discovery.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use color_eyre::eyre::{self, WrapErr as _};
use helm_schema_test_support::acceptance::adjudicate::{
    KubernetesDelta, LintDelta, classify_lint_execution, kubernetes_delta, relative_lint_verdict,
    schema_free_lint_rejects,
};
use helm_schema_test_support::acceptance::{
    discovery::{HelmChartDir, read_chart_schema_fixture},
    screen::LintSchemas,
};
use helm_schema_test_support::consume::{ARTIFACTS_ENV, consume};
use helm_schema_test_support::helm::adjudication::{
    KUBERNETES_RELEASE, OfflineKubernetesValidator, PinnedHelmChart, RENDER_NAMESPACE,
    SECOND_RENDER_NAMESPACE,
};
use helm_schema_test_support::helm::invocation::HelmRunner;
use helm_schema_test_support::helm::lint::LintClassification;
use helm_schema_test_support::registry::{ArtifactId, ChartId};
use helm_schema_test_support::source_digest::sha256_hex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use test_util::helm_values::{AcceptanceDocument, AcceptanceInputs, ValuesError};
use test_util::prelude::sim_assert_eq;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Suite {
    helm_version: String,
    kubernetes_release: String,
    witnesses: Vec<Witness>,
    roster: Vec<RosterEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Witness {
    chart: String,
    document_kind: AcceptanceDocument,
    overlay: Value,
    kube_version: String,
    document_sha256: String,
    adjudication: Adjudication,
    provenance: Vec<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Adjudication {
    decision: Decision,
    observations: [Observation; 2],
}

impl Adjudication {
    fn decide(observations: &[Observation; 2]) -> eyre::Result<Decision> {
        let [first, second] = observations;
        sim_assert_eq!(have: first.namespace, want: RENDER_NAMESPACE);
        sim_assert_eq!(have: second.namespace, want: SECOND_RENDER_NAMESPACE);
        let first = first.decision()?;
        let second = second.decision()?;
        Ok(if first.accepts() == second.accepts() {
            first
        } else {
            Decision::EnvironmentDependent
        })
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Decision {
    Accepts,
    HelmAborts,
    LintRejects,
    KubernetesRejects,
    EnvironmentDependent,
}

impl Decision {
    fn accepts(self) -> bool {
        matches!(self, Self::Accepts | Self::EnvironmentDependent)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    namespace: String,
    helm_template_exit: i32,
    helm_template_diagnostic_sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    helm_lint: Option<LintReceipt>,
    kubernetes: Option<KubernetesReceipt>,
}

impl Observation {
    fn decision(&self) -> eyre::Result<Decision> {
        eyre::ensure!(
            self.kubernetes.is_some() == (self.helm_template_exit == 0),
            "Kubernetes receipt presence disagrees with Helm template exit"
        );
        let lint = self.helm_lint.as_ref().map(|receipt| receipt.relative);
        if lint == Some(LintDelta::Rejected) {
            return Ok(Decision::LintRejects);
        }
        let Some(kubernetes) = &self.kubernetes else {
            return Ok(Decision::HelmAborts);
        };
        if kubernetes.relative == KubernetesDelta::NewViolations {
            return Ok(Decision::KubernetesRejects);
        }
        eyre::ensure!(
            kubernetes.relative != KubernetesDelta::Uncertain
                && lint != Some(LintDelta::InheritedFailure),
            "witness has no decisive verdict in {}",
            self.namespace
        );
        Ok(Decision::Accepts)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct LintReceipt {
    exit: i32,
    relative: LintDelta,
    diagnostic_sha256: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct KubernetesReceipt {
    relative: KubernetesDelta,
    diagnostic_sha256: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RosterEntry {
    chart: String,
    document_kind: AcceptanceDocument,
    document_sha256: String,
    class: FailureClass,
    provenance: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    owner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    decision: Option<String>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum FailureClass {
    Slice3Exception,
    Step5bException,
    KnownFalseAcceptance,
    KnownFalseRejection,
}

impl FailureClass {
    fn approved(self) -> bool {
        matches!(self, Self::Slice3Exception | Self::Step5bException)
    }

    fn oracle_accepts(self) -> bool {
        matches!(self, Self::KnownFalseRejection)
    }
}

#[derive(Default)]
struct Report {
    inapplicable: usize,
    rostered: usize,
    approved: usize,
    unrostered: usize,
    stale: usize,
    failures: Vec<String>,
}

impl Report {
    fn record(
        &mut self,
        witness: &Witness,
        label: &str,
        candidate_accepts: bool,
        roster: Option<&RosterEntry>,
    ) -> eyre::Result<()> {
        let decision = witness.adjudication.decision;
        let details = || {
            format!(
                "{label} document={} schema_accepts={candidate_accepts} decision={decision:?} source={:?}",
                witness.document_sha256, witness.provenance,
            )
        };
        match (candidate_accepts != decision.accepts(), roster) {
            (true, Some(row)) => {
                self.rostered += 1;
                self.approved += usize::from(row.class.approved());
                eprintln!(
                    "WITNESS_ROSTERED {} roster={}",
                    details(),
                    serde_json::to_string(row)?
                );
            }
            (false, Some(row)) => {
                self.stale += 1;
                self.failures.push(format!(
                    "WITNESS_STALE {} remove roster={}",
                    details(),
                    serde_json::to_string(row)?
                ));
            }
            (true, None) => {
                self.unrostered += 1;
                self.failures
                    .push(format!("WITNESS_MISMATCH {}", details()));
            }
            (false, None) => {}
        }
        Ok(())
    }
}

#[test]
fn frozen_acceptance_witness_failures_match_roster() -> eyre::Result<()> {
    let candidate_dump = std::env::var_os("SCHEMA_ACCEPTANCE_CANDIDATE_DUMP").map(PathBuf::from);
    let has_producer = std::env::var_os(ARTIFACTS_ENV).is_some();
    let suite = read_suite()?;
    let live = if std::env::var("ADJUDICATE_WITH_HELM").as_deref() == Ok("1") {
        Some(LiveOracle::new()?)
    } else {
        None
    };
    let roster = index_roster(&suite)?;
    let mut charts = BTreeMap::<&str, Vec<&Witness>>::new();
    for witness in &suite.witnesses {
        charts.entry(&witness.chart).or_default().push(witness);
    }
    let mut seen_roster = BTreeSet::new();
    let mut report = Report::default();
    for (chart, witnesses) in charts {
        let chart_id = ChartId::from_relative_path(chart)
            .ok_or_else(|| eyre::eyre!("unregistered witness chart {chart}"))?;
        let chart_dir = HelmChartDir::stage(chart)?;
        let inputs = AcceptanceInputs::load(chart_dir.path())?;
        let artifact = ArtifactId::Chart(chart_id);
        let schema = if let Some(dump) = &candidate_dump {
            read_candidate(&dump.join(artifact.spec().dump_name))?
        } else {
            let schema = if has_producer {
                consume(artifact)?
            } else {
                read_chart_schema_fixture(chart)?
            };
            LintSchemas::compile(&json!({}), &schema, None)?
        };
        let prepared = live
            .as_ref()
            .map(|live| {
                PinnedHelmChart::prepare_for_explicit_versions(live.runner, chart_dir.path())
            })
            .transpose()?;
        for witness in witnesses {
            let label = format!(
                "{chart} {:?} kube={} overlay={}",
                witness.document_kind, witness.kube_version, witness.overlay
            );
            let key = (chart, witness.document_sha256.as_str());
            let roster_entry = roster.get(&key).copied();
            let composed = match inputs.compose(witness.overlay.clone(), witness.document_kind) {
                Err(ValuesError::NotValidated(reason)) => {
                    report.inapplicable += 1;
                    eprintln!("WITNESS_NOT_VALIDATED {label}: {reason}");
                    if roster_entry.is_some_and(|row| row.document_kind == witness.document_kind) {
                        report.stale += 1;
                        report.failures.push(format!(
                            "WITNESS_STALE {label} document={} is no longer validated: {reason}",
                            witness.document_sha256,
                        ));
                    }
                    continue;
                }
                result => result.wrap_err_with(|| format!("compose {label}"))?,
            };
            let digest = sha256_hex(&serde_json::to_vec(&composed.root)?);
            if let (Some(live), Some(prepared)) = (&live, &prepared)
                && let Err(error) = live.refresh(prepared, witness, &digest)
            {
                report
                    .failures
                    .push(format!("WITNESS_REFRESH_FAILED {label}: {error:#}"));
            }
            if witness.document_sha256 != digest {
                report.failures.push(format!(
                    "WITNESS_DOCUMENT_CHANGED {label} coalesced to {digest}, expected {}",
                    witness.document_sha256,
                ));
                continue;
            }
            if let Some(row) = roster_entry
                && (row.document_kind != witness.document_kind || !seen_roster.insert(key))
            {
                continue;
            }
            let judgment = schema.profiles.judge_document(&composed.root);
            report.record(witness, &label, judgment.candidate_accepts, roster_entry)?;
        }
    }
    if let Some(live) = live {
        live.kubernetes.verify_bundles_unchanged()?;
    }
    eprintln!(
        "Frozen acceptance witnesses: {} checked, {} not validated, {} rostered open documents ({} approved), {} unrostered observations, {} stale documents, {} failures",
        suite.witnesses.len() - report.inapplicable,
        report.inapplicable,
        report.rostered,
        report.approved,
        report.unrostered,
        report.stale,
        report.failures.len(),
    );
    eyre::ensure!(report.failures.is_empty(), "{}", report.failures.join("\n"));
    Ok(())
}

fn read_suite() -> eyre::Result<Suite> {
    let suite: Suite = serde_json::from_str(include_str!(
        "../../../testdata/acceptance-witnesses/witnesses.json"
    ))?;
    sim_assert_eq!(have: suite.helm_version, want: "4.2.3");
    sim_assert_eq!(have: suite.kubernetes_release, want: KUBERNETES_RELEASE);
    eyre::ensure!(!suite.witnesses.is_empty(), "empty witness suite");
    for witness in &suite.witnesses {
        let adjudication = &witness.adjudication;
        let decision = Adjudication::decide(&adjudication.observations)
            .wrap_err_with(|| format!("{} {}", witness.chart, witness.document_sha256))?;
        sim_assert_eq!(have: adjudication.decision, want: decision);
        let [first, second] = &adjudication.observations;
        eyre::ensure!(
            first.helm_lint.is_some() == second.helm_lint.is_some()
                && (witness.document_kind == AcceptanceDocument::Template
                    || first.helm_lint.is_some()),
            "missing lint evidence for {} {}",
            witness.chart,
            witness.document_sha256
        );
    }
    Ok(suite)
}

fn index_roster(suite: &Suite) -> eyre::Result<BTreeMap<(&str, &str), &RosterEntry>> {
    let mut indexed = BTreeMap::new();
    for row in &suite.roster {
        let key = (row.chart.as_str(), row.document_sha256.as_str());
        eyre::ensure!(
            indexed.insert(key, row).is_none(),
            "duplicate roster entry {key:?}"
        );
        let mut has_document_kind = false;
        for witness in &suite.witnesses {
            if (witness.chart.as_str(), witness.document_sha256.as_str()) != key {
                continue;
            }
            has_document_kind |= row.document_kind == witness.document_kind;
            eyre::ensure!(
                row.class.oracle_accepts() == witness.adjudication.decision.accepts(),
                "wrong roster verdict for {key:?}"
            );
        }
        eyre::ensure!(
            has_document_kind,
            "roster entry {key:?} has no witness of kind {:?}",
            row.document_kind
        );
    }
    Ok(indexed)
}

fn read_candidate(path: &Path) -> eyre::Result<LintSchemas> {
    let bytes = fs::read(path).wrap_err_with(|| format!("read {}", path.display()))?;
    let schema = serde_json::from_slice(&bytes)?;
    LintSchemas::compile(&json!({}), &schema, Some(path))
        .wrap_err_with(|| format!("verify and compile {}", path.display()))
}

struct LiveOracle {
    runner: &'static HelmRunner,
    kubernetes: OfflineKubernetesValidator,
}

impl LiveOracle {
    fn new() -> eyre::Result<Self> {
        eyre::ensure!(
            std::env::var_os("SCHEMA_HELM_INVOCATION_CACHE").is_none(),
            "unset SCHEMA_HELM_INVOCATION_CACHE to refresh witness receipts"
        );
        let bundle = test_util::workspace_testdata().join("provider-bundle");
        Ok(Self {
            runner: HelmRunner::shared()?,
            kubernetes: OfflineKubernetesValidator::with_crd_catalog(
                &bundle.join("kubernetes-json-schema-cache"),
                &bundle.join("crds-catalog-cache"),
                KUBERNETES_RELEASE,
            )?,
        })
    }

    fn refresh(
        &self,
        chart: &PinnedHelmChart,
        witness: &Witness,
        digest: &str,
    ) -> eyre::Result<()> {
        let values = serde_json::to_vec(&witness.overlay)?;
        let version = &witness.kube_version;
        let lint = witness.adjudication.observations[0].helm_lint.is_some();
        let (first, first_evidence) = self.observe(chart, &values, version, lint)?;
        let (second, second_evidence) =
            self.observe(chart.second_namespace(), &values, version, lint)?;
        let observations = [first, second];
        let decision = Adjudication::decide(&observations)?;
        let adjudication = Adjudication {
            decision,
            observations,
        };
        eprintln!(
            "WITNESS_RECEIPT {}",
            json!({
                "chart": witness.chart,
                "document_kind": witness.document_kind,
                "kube_version": version,
                "overlay": witness.overlay,
                "document_sha256": digest,
                "adjudication": adjudication,
                "evidence": [first_evidence, second_evidence],
            })
        );
        eyre::ensure!(
            decision == witness.adjudication.decision,
            "adjudication changed from {:?} to {decision:?}: {}",
            witness.adjudication.decision,
            first_evidence.display()
        );
        Ok(())
    }

    fn observe(
        &self,
        chart: &PinnedHelmChart,
        values: &[u8],
        version: &str,
        lint: bool,
    ) -> eyre::Result<(Observation, PathBuf)> {
        let probe = chart.adjudicate_file(values, version)?;
        let kubernetes = if probe.rendered.success() {
            let comparison = self
                .kubernetes
                .compare_with_defaults_at(chart, &probe, version)?;
            let relative = kubernetes_delta(&comparison);
            let diagnostic = json!({
                "new": comparison.new_violations.iter().map(ToString::to_string).collect::<Vec<_>>(),
                "inherited": comparison.inherited_violations.iter().map(ToString::to_string).collect::<Vec<_>>(),
                "uncertain": comparison.uncertain,
            });
            Some(KubernetesReceipt {
                relative,
                diagnostic_sha256: sha256_hex(&serde_json::to_vec(&diagnostic)?),
            })
        } else {
            None
        };
        let helm_lint = lint
            .then(|| observe_lint(chart, values, version))
            .transpose()?;
        Ok((
            Observation {
                namespace: chart.namespace().to_owned(),
                helm_template_exit: probe.rendered.exit_code,
                helm_template_diagnostic_sha256: sha256_hex(&probe.rendered.stderr),
                helm_lint,
                kubernetes,
            },
            probe.evidence_dir,
        ))
    }
}

fn observe_lint(
    chart: &PinnedHelmChart,
    values: &[u8],
    version: &str,
) -> eyre::Result<LintReceipt> {
    let defaults = chart.adjudicate_schema_free_lint(b"{}", version)?;
    let defaults = classify_lint_execution(&defaults.execution)?;
    schema_free_lint_rejects(&defaults)?;
    let control_errors = match defaults {
        LintClassification::Reject { errors } => {
            errors.into_iter().map(|error| error.diagnostic).collect()
        }
        _ => BTreeSet::new(),
    };
    let probe = chart.adjudicate_schema_free_lint(values, version)?;
    let execution = probe.execution;
    let relative = relative_lint_verdict(&classify_lint_execution(&execution)?, &control_errors)?;
    let mut diagnostic = execution.stdout;
    diagnostic.extend_from_slice(&execution.stderr);
    Ok(LintReceipt {
        exit: execution.exit_code,
        relative,
        diagnostic_sha256: sha256_hex(&diagnostic),
    })
}
