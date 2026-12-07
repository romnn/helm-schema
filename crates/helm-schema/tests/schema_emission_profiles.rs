//! Monotonicity and semantic-oracle harness for schema emission profiles.

use color_eyre::eyre::{self, OptionExt as _, WrapErr as _};
use serde::Serialize;
use serde_json::json;
use std::path::PathBuf;
use test_util::prelude::sim_assert_eq;
use test_util::scratch::ScratchDir;

mod acceptance_intake;
mod roster_generator_support;

use helm_schema_test_support::acceptance::adjudicate as lint_adjudication;
use helm_schema_test_support::acceptance::discovery as harness;
use helm_schema_test_support::acceptance::pool as helm_pool;
use helm_schema_test_support::acceptance::screen as lint_probes;
use helm_schema_test_support::acceptance::{
    AcceptanceComparison, AcceptanceResult, AdjudicatedProbe, AdjudicationFailure, ChartCost,
    ChartInputs, ComparedChart, ComparisonConfig, DeclaredTypesAnnotation, FailureKind,
    HelmAdjudicationCoverage, HelmFlipVerdict, LiveChart, LoadedInputs, ObservedFalseAcceptance,
    ObservedUndecidedAcceptance, PoolReport, Replay, ScreenedChart, compare_charts, fold_results,
};
use lint_adjudication::{
    adjudicate_flip, adjudicate_lint_flip, adjudicate_probe_group, adjudicate_round74_flip,
    attribute_to_declared_types, chart_recipe, declared_types_attribution,
};
use lint_probes::{LintSchemas, ScreenedProbe, probe_groups, screen_chart};

#[path = "common/lint_lane_tests.rs"]
mod lint_lane_tests;

#[path = "common/lint_identity_tests.rs"]
mod lint_identity_tests;

#[path = "common/lint_completeness_tests.rs"]
mod lint_completeness_tests;

#[path = "common/lint_applicability_tests.rs"]
mod lint_applicability_tests;

use helm_schema_test_support::helm::adjudication as helm_adjudication;
use helm_schema_test_support::helm::invocation as helm_invocation;
use helm_schema_test_support::{generate, registry};

#[path = "common/known_false_acceptances.rs"]
mod known_false_acceptances;

#[path = "common/inherited_failure_tests.rs"]
mod inherited_failure_tests;

#[path = "common/known_inherited_failures.rs"]
mod known_inherited_failures;

#[path = "common/known_undecided_acceptances.rs"]
mod known_undecided_acceptances;

use helm_adjudication::{KubernetesVerdict, OfflineKubernetesValidator, PinnedHelmChart};
use helm_pool::PoolLimits;
use known_false_acceptances::{
    Baseline, ContextFalseAcceptance, ExactFalseAcceptance, Family,
    KNOWN_CONTEXT_FALSE_ACCEPTANCES, KNOWN_EXACT_FALSE_ACCEPTANCES, KNOWN_FALSE_ACCEPTANCES,
    KnownFalseAcceptances, Probe, ROSTER_BASELINE, Rejection,
};
use known_inherited_failures::{
    InheritedFailureScope, KNOWN_INHERITED_FAILURES, KnownInheritedFailure,
    validate_inherited_failures_with_scope,
};
use known_undecided_acceptances::{
    ContextUndecidedAcceptance, ExactUndecidedAcceptance, KNOWN_CONTEXT_UNDECIDED_ACCEPTANCES,
    KNOWN_EXACT_UNDECIDED_ACCEPTANCES, KNOWN_UNDECIDED_ACCEPTANCES, KnownUndecidedAcceptances,
};

use harness::{
    ContractVerdict, ControlCategory, HelmChartDir, ProbeCoverage, ProbeInstance, ProbeValuesFile,
    ProfileSchemas, SemanticControl, Transport, UnreachableProbe, generate_profile_outputs,
    generate_profile_schema, generate_profile_schemas, read_chart_schema_fixture,
    read_coalesced_defaults, round_robin_base_probes, sparse_override,
    sparse_override_for_composed, structural_probe_battery, structural_probe_battery_with_coverage,
    validate_probe_coverage,
};

// The roster's case matcher is this battery's own naming rule: the witness
// gate shares the roster data, not the battery's case spelling.

/// Whether the battery case `case` (`{chart}: {probe}`) is `probe` of
/// `chart`, plain or as the payload of a targeted guard probe.
pub(crate) fn names(chart: &str, probe: &Probe, case: &str) -> bool {
    let Some(name) = case
        .strip_prefix(chart)
        .and_then(|rest| rest.strip_prefix(": "))
    else {
        return false;
    };
    let assignment = format!("{} <- {}", probe.path, probe.value);
    name == assignment || name.ends_with(&format!("[targeted: {assignment}]"))
}

impl KnownFalseAcceptances {
    /// Whether this group lists `case`, failing by `rejection` behind a
    /// `baseline` rejection.
    pub(crate) fn lists(&self, case: &str, rejection: Rejection, baseline: Baseline) -> bool {
        self.rejection == rejection
            && self.baseline == baseline
            && self
                .probes
                .iter()
                .any(|probe| names(self.chart, probe, case))
    }
}

impl KnownUndecidedAcceptances {
    /// Whether this group lists `case`, left undecided for exactly
    /// `uncertain`.
    pub(crate) fn lists(&self, case: &str, uncertain: &[String]) -> bool {
        self.uncertain == uncertain
            && self
                .probes
                .iter()
                .any(|probe| names(self.chart, probe, case))
    }
}

#[derive(Debug, Serialize)]
struct ProbeCoverageReport {
    baseline_ref: String,
    charts: Vec<ProbeCoverage>,
    helm_adjudication: HelmAdjudicationCoverage,
}

impl ProbeCoverageReport {
    fn write_and_validate(&self, charts_checked: usize, probes_checked: usize) -> eyre::Result<()> {
        let report_path = coverage_report_path()?;
        if let Some(parent) = report_path.parent() {
            std::fs::create_dir_all(parent)
                .wrap_err_with(|| format!("create {}", parent.display()))?;
        }
        let mut bytes = serde_json::to_vec_pretty(self).wrap_err("serialize probe coverage")?;
        bytes.push(b'\n');
        std::fs::write(&report_path, bytes)
            .wrap_err_with(|| format!("write {}", report_path.display()))?;
        eyre::ensure!(charts_checked > 0, "no charts checked");
        for chart in &self.charts {
            validate_probe_coverage(chart)?;
        }
        AcceptanceComparison::validate_lint_coverages(
            &self.charts,
            self.helm_adjudication.enabled,
        )?;
        eprintln!(
            "charts_checked={charts_checked} probes_checked={probes_checked} lint_documents={} lint_flips={}",
            self.charts
                .iter()
                .filter_map(|chart| chart.lint.as_ref())
                .map(lint_probes::LintCoverage::probes)
                .sum::<usize>(),
            self.charts
                .iter()
                .filter_map(|chart| chart.lint.as_ref())
                .flat_map(|lint| lint.documents.values())
                .map(|counts| counts.flips)
                .sum::<usize>()
        );
        Ok(())
    }
}

// A non-zero allowance must land before the live run whose widening relies on it.
const PREREGISTERED_ACCEPTANCE_FLIP_ALLOWANCE: usize = 0;

/// Adjudicates screened flips live with the pinned Helm when set.
const ADJUDICATE_WITH_HELM_VAR: &str = "ADJUDICATE_WITH_HELM";
/// The commit whose fixtures are the baseline.
const BASELINE_REF_VAR: &str = "SCHEMA_ACCEPTANCE_BASELINE_REF";
/// The producer dump the candidate schemas are read from.
const CANDIDATE_DUMP_VAR: &str = "SCHEMA_ACCEPTANCE_CANDIDATE_DUMP";
/// Skips the pre-registered flip count when every flip is matched.
const ALLOW_MATCHED_FLIPS_VAR: &str = "SCHEMA_ACCEPTANCE_ALLOW_MATCHED_FLIPS";
/// Restricts the battery to one fixture stem.
const CHART_VAR: &str = "SCHEMA_ACCEPTANCE_CHART";
/// Where the probe coverage report is written.
const COVERAGE_REPORT_VAR: &str = "SCHEMA_PROBE_COVERAGE_REPORT";
/// Where the per-chart Helm cost report is written, if anywhere.
const INVOCATION_REPORT_VAR: &str = "SCHEMA_HELM_INVOCATION_REPORT";
/// The chart directory of an external schema pair.
const EXTERNAL_CHART_VAR: &str = "SCHEMA_ACCEPTANCE_EXTERNAL_CHART";
/// The baseline schema file of an external schema pair.
const BASELINE_SCHEMA_VAR: &str = "SCHEMA_ACCEPTANCE_BASELINE_SCHEMA";
/// The candidate schema file of an external schema pair.
const CANDIDATE_SCHEMA_VAR: &str = "SCHEMA_ACCEPTANCE_CANDIDATE_SCHEMA";
/// The directory of legacy lean schemas the lean transition compares against.
const LEGACY_LEAN_SCHEMA_DIR_VAR: &str = "LEGACY_LEAN_SCHEMA_DIR";
/// Overrides the offline Kubernetes schema bundle the adjudication validates against.
const K8S_CACHE_VAR: &str = "SCHEMA_ACCEPTANCE_K8S_CACHE";
/// Restricts the lean-profile dump ([`test_util::SCHEMA_DUMP_VAR`]) to one chart.
const DUMP_CHART_VAR: &str = "SCHEMA_DUMP_CHART";

/// Whether screened flips are adjudicated live with the pinned Helm.
fn adjudicates_live() -> bool {
    std::env::var_os(ADJUDICATE_WITH_HELM_VAR).is_some()
}

fn baseline_ref() -> eyre::Result<String> {
    std::env::var(BASELINE_REF_VAR)
        .wrap_err_with(|| format!("{BASELINE_REF_VAR} must name the comparison commit"))
}

fn coverage_report_path() -> eyre::Result<std::path::PathBuf> {
    std::env::var_os(COVERAGE_REPORT_VAR)
        .map(std::path::PathBuf::from)
        .ok_or_else(|| eyre::eyre!("{COVERAGE_REPORT_VAR} must name the report file"))
}

/// The rows of `roster` on an adjudicated chart that this run did not
/// observe failing alike. A row whose probe is unreachable cannot be
/// observed and is kept.
fn false_acceptance_rows_not_observed(
    coverage: &HelmAdjudicationCoverage,
    roster: &[KnownFalseAcceptances],
) -> Vec<String> {
    let mut fixed = Vec::new();
    for group in roster {
        if !coverage.charts_adjudicated.contains(group.chart) {
            continue;
        }
        for probe in group.probes {
            let observed = coverage.false_acceptances.iter().any(|observed| {
                observed.rejection == group.rejection
                    && observed.baseline == group.baseline
                    && names(group.chart, probe, &observed.case)
            });
            let unreachable = coverage
                .unreachable_cases
                .iter()
                .any(|case| names(group.chart, probe, case));
            if unreachable {
                eprintln!(
                    "UNOBSERVABLE roster row (its probe is unreachable): {}: {} <- {}",
                    group.chart, probe.path, probe.value
                );
            } else if !observed {
                fixed.push(format!(
                    "{}: {} <- {} ({:?}, {:?}, {:?})",
                    group.chart,
                    probe.path,
                    probe.value,
                    group.rejection,
                    group.baseline,
                    group.family
                ));
            }
        }
    }
    fixed
}

/// `; evidence=<dir>` naming the preserved copy of an observed cell's
/// evidence, which a failing gate reports; empty without evidence.
fn preserved_evidence(evidence: Option<&PathBuf>) -> String {
    match evidence {
        Some(evidence) => format!(
            "; evidence={}",
            helm_invocation::preserve_failure(evidence).display()
        ),
        None => String::new(),
    }
}

/// Every problem with the adjudicated outcomes: unaccounted flips, and
/// accepted cells Kubernetes cannot decide or Helm or Kubernetes reject that
/// the rosters do not list, or that they list but that no longer fail alike
/// on a chart this run adjudicated.
fn validate_helm_adjudication_coverage(
    coverage: &HelmAdjudicationCoverage,
    roster: &[KnownFalseAcceptances],
    undecided_roster: &[KnownUndecidedAcceptances],
) -> eyre::Result<()> {
    validate_helm_adjudication_coverage_with_rosters(
        coverage,
        roster,
        undecided_roster,
        KNOWN_CONTEXT_FALSE_ACCEPTANCES,
        KNOWN_CONTEXT_UNDECIDED_ACCEPTANCES,
        ExactRosters {
            false_acceptances: KNOWN_EXACT_FALSE_ACCEPTANCES,
            undecided_acceptances: KNOWN_EXACT_UNDECIDED_ACCEPTANCES,
        },
    )
}

#[derive(Clone, Copy, Default)]
struct ExactRosters<'a> {
    false_acceptances: &'a [ExactFalseAcceptance],
    undecided_acceptances: &'a [ExactUndecidedAcceptance],
}

fn helm_outcome_accounting_problems(coverage: &HelmAdjudicationCoverage) -> Vec<String> {
    let mut problems = Vec::new();
    let outcomes = coverage.flips_adjudicated
        + coverage.screened_flips_collapsed
        + coverage.adjudication_failures.len();
    if coverage.enabled && coverage.screened_flips != outcomes {
        problems.push(format!(
            "screened flip outcome accounting mismatch: {coverage:?}"
        ));
    }
    if coverage.flips_adjudicated
        != coverage.tightenings_matched_lint_rejection
            + coverage.loosenings_matched_lint_validation
            + coverage.tightenings_matched_helm_abort
            + coverage.tightenings_matched_kubernetes_rejection
            + coverage.tightenings_attributed_to_declared_types.len()
            + coverage.loosenings_matched_kubernetes_validation
            + coverage.loosenings_matched_defaults_violations
            + coverage.loosenings_with_uncertain_kubernetes.len()
            + coverage.false_acceptances.len()
    {
        problems.push(format!(
            "adjudicated flip outcome accounting mismatch: {coverage:?}"
        ));
    }
    problems
}

fn validate_helm_adjudication_coverage_with_contexts(
    coverage: &HelmAdjudicationCoverage,
    roster: &[KnownFalseAcceptances],
    undecided_roster: &[KnownUndecidedAcceptances],
    contextual_false: &[ContextFalseAcceptance],
    contextual_undecided: &[ContextUndecidedAcceptance],
) -> eyre::Result<()> {
    validate_helm_adjudication_coverage_with_rosters(
        coverage,
        roster,
        undecided_roster,
        contextual_false,
        contextual_undecided,
        ExactRosters::default(),
    )
}

#[derive(Clone, Copy)]
struct KnownDeclaredTypesTightening {
    chart: &'static str,
    probe: &'static str,
    owner: &'static str,
    observed_on: &'static str,
}

impl KnownDeclaredTypesTightening {
    fn lists(&self, case: &str) -> bool {
        case == format!("{}: {}", self.chart, self.probe)
    }
}

/// Shrink-only roster of declared-types tightenings observed against `ROSTER_BASELINE` or an
/// external baseline. Unrostered or over-cap `TighteningMatchedDeclaredTypesPolicy` flips fail
/// adjudication on both `round74` and `external`.
const KNOWN_DECLARED_TYPES_TIGHTENINGS: &[KnownDeclaredTypesTightening] = &[
    KnownDeclaredTypesTightening {
        chart: "kube-prometheus-stack",
        probe: "defaultRules.appNamespacesOperator <- empty object item",
        owner: "USER-approved deferral (2026-12-07): a declared string default (ADR 0043) receives a non-string; Helm renders it as text the offline Kubernetes schema accepts. Decide ADR 0043 vs Kubernetes server-side formats (metadata.namespace DNS label) before merge to main",
        observed_on: "textcap + merge-1 + merge-1-fix on e9389f27",
    },
    KnownDeclaredTypesTightening {
        chart: "kube-prometheus-stack",
        probe: "defaultRules.appNamespacesOperator <- number",
        owner: "USER-approved deferral (2026-12-07): a declared string default (ADR 0043) receives a non-string; Helm renders it as text the offline Kubernetes schema accepts. Decide ADR 0043 vs Kubernetes server-side formats (metadata.namespace DNS label) before merge to main",
        observed_on: "textcap + merge-1 + merge-1-fix on e9389f27",
    },
    KnownDeclaredTypesTightening {
        chart: "kube-prometheus-stack",
        probe: "defaultRules.appNamespacesOperator <- true",
        owner: "USER-approved deferral (2026-12-07): a declared string default (ADR 0043) receives a non-string; Helm renders it as text the offline Kubernetes schema accepts. Decide ADR 0043 vs Kubernetes server-side formats (metadata.namespace DNS label) before merge to main",
        observed_on: "textcap + merge-1 + merge-1-fix on e9389f27",
    },
    KnownDeclaredTypesTightening {
        chart: "kube-prometheus-stack",
        probe: "defaultRules.appNamespacesOperator <- unknown object member",
        owner: "USER-approved deferral (2026-12-07): a declared string default (ADR 0043) receives a non-string; Helm renders it as text the offline Kubernetes schema accepts. Decide ADR 0043 vs Kubernetes server-side formats (metadata.namespace DNS label) before merge to main",
        observed_on: "textcap + merge-1 + merge-1-fix on e9389f27",
    },
    KnownDeclaredTypesTightening {
        chart: "kube-prometheus-stack",
        probe: "defaultRules.appNamespacesTarget <- empty array",
        owner: "USER-approved deferral (2026-12-07): a declared string default (ADR 0043) receives a non-string; Helm renders it as text the offline Kubernetes schema accepts. Decide ADR 0043 vs Kubernetes server-side formats (metadata.namespace DNS label) before merge to main",
        observed_on: "textcap + merge-1 + merge-1-fix on e9389f27",
    },
    KnownDeclaredTypesTightening {
        chart: "kube-prometheus-stack",
        probe: "defaultRules.appNamespacesTarget <- empty object",
        owner: "USER-approved deferral (2026-12-07): a declared string default (ADR 0043) receives a non-string; Helm renders it as text the offline Kubernetes schema accepts. Decide ADR 0043 vs Kubernetes server-side formats (metadata.namespace DNS label) before merge to main",
        observed_on: "textcap + merge-1 + merge-1-fix on e9389f27",
    },
    KnownDeclaredTypesTightening {
        chart: "kube-prometheus-stack",
        probe: "defaultRules.appNamespacesTarget <- empty object item",
        owner: "USER-approved deferral (2026-12-07): a declared string default (ADR 0043) receives a non-string; Helm renders it as text the offline Kubernetes schema accepts. Decide ADR 0043 vs Kubernetes server-side formats (metadata.namespace DNS label) before merge to main",
        observed_on: "textcap + merge-1 + merge-1-fix on e9389f27",
    },
    KnownDeclaredTypesTightening {
        chart: "kube-prometheus-stack",
        probe: "defaultRules.appNamespacesTarget <- false",
        owner: "USER-approved deferral (2026-12-07): a declared string default (ADR 0043) receives a non-string; Helm renders it as text the offline Kubernetes schema accepts. Decide ADR 0043 vs Kubernetes server-side formats (metadata.namespace DNS label) before merge to main",
        observed_on: "textcap + merge-1 + merge-1-fix on e9389f27",
    },
    KnownDeclaredTypesTightening {
        chart: "kube-prometheus-stack",
        probe: "defaultRules.appNamespacesTarget <- integer",
        owner: "USER-approved deferral (2026-12-07): a declared string default (ADR 0043) receives a non-string; Helm renders it as text the offline Kubernetes schema accepts. Decide ADR 0043 vs Kubernetes server-side formats (metadata.namespace DNS label) before merge to main",
        observed_on: "textcap + merge-1 + merge-1-fix on e9389f27",
    },
    KnownDeclaredTypesTightening {
        chart: "kube-prometheus-stack",
        probe: "defaultRules.appNamespacesTarget <- number",
        owner: "USER-approved deferral (2026-12-07): a declared string default (ADR 0043) receives a non-string; Helm renders it as text the offline Kubernetes schema accepts. Decide ADR 0043 vs Kubernetes server-side formats (metadata.namespace DNS label) before merge to main",
        observed_on: "textcap + merge-1 + merge-1-fix on e9389f27",
    },
    KnownDeclaredTypesTightening {
        chart: "kube-prometheus-stack",
        probe: "defaultRules.appNamespacesTarget <- true",
        owner: "USER-approved deferral (2026-12-07): a declared string default (ADR 0043) receives a non-string; Helm renders it as text the offline Kubernetes schema accepts. Decide ADR 0043 vs Kubernetes server-side formats (metadata.namespace DNS label) before merge to main",
        observed_on: "textcap + merge-1 + merge-1-fix on e9389f27",
    },
    KnownDeclaredTypesTightening {
        chart: "kube-prometheus-stack",
        probe: "defaultRules.appNamespacesTarget <- unknown object member",
        owner: "USER-approved deferral (2026-12-07): a declared string default (ADR 0043) receives a non-string; Helm renders it as text the offline Kubernetes schema accepts. Decide ADR 0043 vs Kubernetes server-side formats (metadata.namespace DNS label) before merge to main",
        observed_on: "textcap + merge-1 + merge-1-fix on e9389f27",
    },
    KnownDeclaredTypesTightening {
        chart: "kube-prometheus-stack",
        probe: "namespaceOverride <- unknown object member",
        owner: "USER-approved deferral (2026-12-07): a declared string default (ADR 0043) receives a non-string; Helm renders it as text the offline Kubernetes schema accepts. Decide ADR 0043 vs Kubernetes server-side formats (metadata.namespace DNS label) before merge to main",
        observed_on: "textcap + merge-1 + merge-1-fix on e9389f27",
    },
];
const MAX_DECLARED_TYPES_TIGHTENINGS: usize = KNOWN_DECLARED_TYPES_TIGHTENINGS.len();

#[derive(Clone, Copy)]
enum DeclaredTypesPolicy<'a> {
    /// Enforce exact roster membership and cap on `tightenings_attributed_to_declared_types`.
    Rostered {
        roster: &'a [KnownDeclaredTypesTightening],
        cap: usize,
        check_stale: bool,
    },
    /// Used only by synthetic flip-accounting unit helpers without a declared-types roster.
    UncheckedForAccountingTests,
}

#[derive(Clone, Copy)]
struct AdjudicationPolicy<'a> {
    inherited_failures: &'a [KnownInheritedFailure],
    inherited_scope: InheritedFailureScope,
    false_acceptances: &'a [KnownFalseAcceptances],
    undecided_acceptances: &'a [KnownUndecidedAcceptances],
    context_false_acceptances: &'a [ContextFalseAcceptance],
    context_undecided_acceptances: &'a [ContextUndecidedAcceptance],
    exact: ExactRosters<'a>,
    declared_types: DeclaredTypesPolicy<'a>,
}

impl AdjudicationPolicy<'static> {
    fn round74() -> Self {
        Self {
            inherited_failures: KNOWN_INHERITED_FAILURES,
            inherited_scope: InheritedFailureScope::Complete,
            false_acceptances: KNOWN_FALSE_ACCEPTANCES,
            undecided_acceptances: KNOWN_UNDECIDED_ACCEPTANCES,
            context_false_acceptances: KNOWN_CONTEXT_FALSE_ACCEPTANCES,
            context_undecided_acceptances: KNOWN_CONTEXT_UNDECIDED_ACCEPTANCES,
            exact: ExactRosters {
                false_acceptances: KNOWN_EXACT_FALSE_ACCEPTANCES,
                undecided_acceptances: KNOWN_EXACT_UNDECIDED_ACCEPTANCES,
            },
            declared_types: DeclaredTypesPolicy::Rostered {
                roster: KNOWN_DECLARED_TYPES_TIGHTENINGS,
                cap: MAX_DECLARED_TYPES_TIGHTENINGS,
                check_stale: true,
            },
        }
    }

    /// An external pair does not compare against `ROSTER_BASELINE`, so the
    /// baseline-relative false/undecided rosters never apply; a registered
    /// corpus chart still shares `KNOWN_INHERITED_FAILURES` for observed
    /// chart and oracle failures, and declared-types tightenings remain gated
    /// by the same roster and cap discipline as `round74`.
    fn external(registered_corpus_chart: bool) -> Self {
        Self {
            inherited_failures: if registered_corpus_chart {
                KNOWN_INHERITED_FAILURES
            } else {
                &[]
            },
            inherited_scope: InheritedFailureScope::ObservedOnly,
            false_acceptances: &[],
            undecided_acceptances: &[],
            context_false_acceptances: &[],
            context_undecided_acceptances: &[],
            exact: ExactRosters::default(),
            declared_types: DeclaredTypesPolicy::Rostered {
                roster: if registered_corpus_chart {
                    KNOWN_DECLARED_TYPES_TIGHTENINGS
                } else {
                    &[]
                },
                cap: if registered_corpus_chart {
                    MAX_DECLARED_TYPES_TIGHTENINGS
                } else {
                    0
                },
                check_stale: false,
            },
        }
    }
}

fn validate_adjudication_outcomes(
    context: &str,
    screening_failures: &[String],
    coverage: &HelmAdjudicationCoverage,
    flips_len: usize,
    policy: &AdjudicationPolicy<'_>,
) -> eyre::Result<usize> {
    eyre::ensure!(
        screening_failures.is_empty(),
        "{context} Helm adjudication failures:\n{}",
        screening_failures.join("\n")
    );
    let inherited_oracle_false_acceptances = if coverage.enabled {
        validate_inherited_failures_with_scope(
            coverage,
            policy.inherited_failures,
            policy.inherited_scope,
        )?
    } else {
        eyre::ensure!(
            coverage.adjudication_failures.is_empty(),
            "{context} Helm adjudication failures:\n{:?}",
            coverage.adjudication_failures
        );
        0
    };
    eyre::ensure!(
        coverage.flips_adjudicated == flips_len,
        "{context} flips were not all live-adjudicated: {coverage:?}"
    );
    validate_helm_adjudication_coverage_with_policy(coverage, policy)?;
    Ok(inherited_oracle_false_acceptances)
}

fn validate_helm_adjudication_coverage_with_rosters(
    coverage: &HelmAdjudicationCoverage,
    roster: &[KnownFalseAcceptances],
    undecided_roster: &[KnownUndecidedAcceptances],
    contextual_false: &[ContextFalseAcceptance],
    contextual_undecided: &[ContextUndecidedAcceptance],
    exact: ExactRosters<'_>,
) -> eyre::Result<()> {
    validate_helm_adjudication_coverage_with_policy(
        coverage,
        &AdjudicationPolicy {
            inherited_failures: KNOWN_INHERITED_FAILURES,
            inherited_scope: InheritedFailureScope::Complete,
            false_acceptances: roster,
            undecided_acceptances: undecided_roster,
            context_false_acceptances: contextual_false,
            context_undecided_acceptances: contextual_undecided,
            exact,
            declared_types: DeclaredTypesPolicy::UncheckedForAccountingTests,
        },
    )
}

fn validate_helm_adjudication_coverage_with_policy(
    coverage: &HelmAdjudicationCoverage,
    policy: &AdjudicationPolicy<'_>,
) -> eyre::Result<()> {
    let &AdjudicationPolicy {
        inherited_failures,
        inherited_scope: _,
        false_acceptances: roster,
        undecided_acceptances: undecided_roster,
        context_false_acceptances: contextual_false,
        context_undecided_acceptances: contextual_undecided,
        exact:
            ExactRosters {
                false_acceptances: exact_false,
                undecided_acceptances: exact_undecided,
            },
        declared_types,
    } = policy;
    let mut problems = helm_outcome_accounting_problems(coverage);
    for observed in &coverage.loosenings_with_uncertain_kubernetes {
        let listed = undecided_roster
            .iter()
            .any(|group| group.lists(&observed.case, &observed.uncertain))
            || context_undecided_lists(contextual_undecided, observed)?
            || exact_undecided.iter().any(|row| row.lists(observed));
        if !listed {
            problems.push(format!(
                "accepted cell whose changed resources Kubernetes could not decide, missing \
                 from KNOWN_UNDECIDED_ACCEPTANCES: {} ({:?}){}",
                observed.case,
                observed.uncertain,
                preserved_evidence(observed.evidence.as_ref())
            ));
        }
    }
    for observed in &coverage.false_acceptances {
        let listed = roster
            .iter()
            .any(|group| group.lists(&observed.case, observed.rejection, observed.baseline))
            || context_false_is_known(contextual_false, inherited_failures, observed)?
            || exact_false.iter().any(|row| row.lists(observed));
        if !listed {
            problems.push(format!(
                "false acceptance missing from KNOWN_FALSE_ACCEPTANCES: {} ({:?}, {:?}){}",
                observed.case,
                observed.rejection,
                observed.baseline,
                preserved_evidence(observed.evidence.as_ref())
            ));
        }
    }
    let mut fixed = false_acceptance_rows_not_observed(coverage, roster);
    fixed.extend(exact_rows_not_observed(
        coverage,
        exact_false,
        exact_undecided,
    ));
    for group in undecided_roster {
        if !coverage.charts_adjudicated.contains(group.chart) {
            continue;
        }
        for probe in group.probes {
            let observed = coverage
                .loosenings_with_uncertain_kubernetes
                .iter()
                .any(|observed| {
                    group.uncertain == observed.uncertain.as_slice()
                        && names(group.chart, probe, &observed.case)
                });
            if !observed {
                fixed.push(format!(
                    "{}: {} <- {} (undecided: {:?})",
                    group.chart, probe.path, probe.value, group.uncertain
                ));
            }
        }
    }
    fixed.extend(context_rows_not_observed(
        coverage,
        contextual_false,
        contextual_undecided,
    )?);
    validate_declared_types_tightenings(coverage, declared_types, &mut problems, &mut fixed);
    if !fixed.is_empty() {
        problems.push(format!(
            "roster entries that no longer fail alike; remove or re-adjudicate them: {fixed:?}"
        ));
    }
    eyre::ensure!(problems.is_empty(), "{}", problems.join("\n"));
    Ok(())
}

fn validate_declared_types_tightenings(
    coverage: &HelmAdjudicationCoverage,
    policy: DeclaredTypesPolicy<'_>,
    problems: &mut Vec<String>,
    fixed: &mut Vec<String>,
) {
    let DeclaredTypesPolicy::Rostered {
        roster,
        cap,
        check_stale,
    } = policy
    else {
        return;
    };
    let mut identities = std::collections::BTreeSet::new();
    for row in roster {
        if !identities.insert((row.chart, row.probe)) {
            problems.push(format!(
                "duplicate declared-types tightening entry: {}: {}",
                row.chart, row.probe
            ));
        }
        if row.owner.trim().is_empty() || row.observed_on.trim().is_empty() {
            problems.push(format!(
                "declared-types tightening entry has no owner or observation: {}: {}",
                row.chart, row.probe
            ));
        }
    }
    if coverage.tightenings_attributed_to_declared_types.len() > cap {
        problems.push(format!(
            "declared-types tightenings exceed cap ({} > {cap}): {:?}",
            coverage.tightenings_attributed_to_declared_types.len(),
            coverage.tightenings_attributed_to_declared_types
        ));
    }
    for case in &coverage.tightenings_attributed_to_declared_types {
        if !roster.iter().any(|row| row.lists(case)) {
            problems.push(format!(
                "declared-types tightening missing from KNOWN_DECLARED_TYPES_TIGHTENINGS: {case}"
            ));
        }
    }
    if check_stale {
        for row in roster {
            if coverage.charts_adjudicated.contains(row.chart)
                && !coverage
                    .tightenings_attributed_to_declared_types
                    .iter()
                    .any(|case| row.lists(case))
            {
                fixed.push(format!("{}: {} (declared types)", row.chart, row.probe));
            }
        }
    }
}

impl ExactFalseAcceptance {
    fn lists(&self, observed: &ObservedFalseAcceptance) -> bool {
        !self.probe.starts_with("document=")
            && observed.case == format!("{}: {}", self.chart, self.probe)
            && self.rejection == observed.rejection
            && self.baseline == observed.baseline
    }
}

impl ExactUndecidedAcceptance {
    fn lists(&self, observed: &ObservedUndecidedAcceptance) -> bool {
        !self.probe.starts_with("document=")
            && observed.case == format!("{}: {}", self.chart, self.probe)
            && self.uncertain == observed.uncertain.as_slice()
    }
}

fn exact_rows_not_observed(
    coverage: &HelmAdjudicationCoverage,
    false_roster: &[ExactFalseAcceptance],
    undecided_roster: &[ExactUndecidedAcceptance],
) -> Vec<String> {
    let mut fixed = Vec::new();
    for row in false_roster {
        let case = format!("{}: {}", row.chart, row.probe);
        if coverage.charts_adjudicated.contains(row.chart)
            && !coverage.unreachable_cases.contains(&case)
            && !coverage.false_acceptances.iter().any(|observed| {
                observed.case == case
                    && observed.rejection == row.rejection
                    && observed.baseline == row.baseline
            })
        {
            fixed.push(format!(
                "{case} ({:?}, {:?}, {:?})",
                row.rejection, row.baseline, row.family
            ));
        }
    }
    for row in undecided_roster {
        let case = format!("{}: {}", row.chart, row.probe);
        if coverage.charts_adjudicated.contains(row.chart)
            && !coverage
                .loosenings_with_uncertain_kubernetes
                .iter()
                .any(|observed| {
                    observed.case == case && observed.uncertain.as_slice() == row.uncertain
                })
        {
            fixed.push(format!("{case} (undecided: {:?})", row.uncertain));
        }
    }
    fixed
}

fn context_false_is_known(
    rows: &[ContextFalseAcceptance],
    inherited_failures: &[KnownInheritedFailure],
    observed: &ObservedFalseAcceptance,
) -> eyre::Result<bool> {
    for row in rows {
        if row.selector.case(row.chart)? == observed.case
            && row.rejection == observed.rejection
            && row.baseline == observed.baseline
        {
            return Ok(true);
        }
    }
    known_inherited_failures::oracle_false_acceptance_is_listed(inherited_failures, observed)
}

fn context_undecided_lists(
    rows: &[ContextUndecidedAcceptance],
    observed: &ObservedUndecidedAcceptance,
) -> eyre::Result<bool> {
    for row in rows {
        if row.selector.case(row.chart)? == observed.case
            && row.uncertain == observed.uncertain.as_slice()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn context_rows_not_observed(
    coverage: &HelmAdjudicationCoverage,
    contextual_false: &[ContextFalseAcceptance],
    contextual_undecided: &[ContextUndecidedAcceptance],
) -> eyre::Result<Vec<String>> {
    let mut fixed = Vec::new();
    for row in contextual_false {
        let case = row.selector.case(row.chart)?;
        if coverage.examined_contexts.contains(&case)
            && !coverage.false_acceptances.iter().any(|observed| {
                observed.case == case
                    && observed.rejection == row.rejection
                    && observed.baseline == row.baseline
            })
        {
            fixed.push(format!(
                "{case} ({:?}, {:?}, {:?})",
                row.rejection, row.baseline, row.family
            ));
        }
    }
    for row in contextual_undecided {
        let case = row.selector.case(row.chart)?;
        if coverage.examined_contexts.contains(&case)
            && !coverage
                .loosenings_with_uncertain_kubernetes
                .iter()
                .any(|observed| {
                    observed.case == case && observed.uncertain.as_slice() == row.uncertain
                })
        {
            fixed.push(format!("{case} (undecided: {:?})", row.uncertain));
        }
    }
    Ok(fixed)
}

#[test]
fn matched_flip_validation_accepts_confirmed_outcomes() -> eyre::Result<()> {
    let mut coverage = HelmAdjudicationCoverage::default();
    for verdict in [
        HelmFlipVerdict::TighteningMatchedHelmAbort,
        HelmFlipVerdict::TighteningMatchedKubernetesRejection,
        HelmFlipVerdict::TighteningMatchedDeclaredTypesPolicy,
        HelmFlipVerdict::LooseningMatchedKubernetesValidation,
        HelmFlipVerdict::LooseningMatchedDefaultsViolations,
    ] {
        coverage.record_verdict(verdict, "confirmed".to_string(), None);
        validate_helm_adjudication_coverage(&coverage, &[], &[])?;
    }
    Ok(())
}

/// A loosening is matched only by complete evidence: a changed resource
/// Kubernetes cannot decide leaves the acceptance unproved.
#[test]
fn uncertain_loosening_is_not_matched_by_the_render() {
    let mut coverage = HelmAdjudicationCoverage::default();
    coverage.record_verdict(
        HelmFlipVerdict::LooseningWithUncertainKubernetes(vec!["reason".to_string()]),
        "uncertain".to_string(),
        None,
    );
    assert!(validate_helm_adjudication_coverage(&coverage, &[], &[]).is_err());
}

#[test]
fn namespace_uncertainty_requires_an_exact_undecided_roster_row() -> eyre::Result<()> {
    use lint_adjudication::NAMESPACE_UNCERTAINTY;
    let mut coverage = HelmAdjudicationCoverage::default();
    coverage.charts_adjudicated.insert("chart".to_string());
    coverage.record_verdict(
        HelmFlipVerdict::EnvironmentDependentAcceptance(vec![NAMESPACE_UNCERTAINTY.to_string()]),
        "chart: payload <- true".to_string(),
        None,
    );
    assert!(validate_helm_adjudication_coverage(&coverage, &[], &[]).is_err());
    let row = KnownUndecidedAcceptances {
        chart: "chart",
        uncertain: &[NAMESPACE_UNCERTAINTY],
        probes: &[Probe {
            path: "payload",
            value: "true",
        }],
    };
    validate_helm_adjudication_coverage(&coverage, &[], &[row])?;
    let wrong = KnownUndecidedAcceptances {
        chart: "chart",
        uncertain: &["environment-dependent acceptance"],
        probes: &[Probe {
            path: "payload",
            value: "true",
        }],
    };
    assert!(validate_helm_adjudication_coverage(&coverage, &[], &[wrong]).is_err());
    Ok(())
}

/// The undecided roster lists an accepted cell only with the exact
/// uncertainty the adjudicator reported for it, and a listed cell of an
/// adjudicated chart that is no longer undecided alike must be removed.
#[test]
fn known_undecided_acceptances_are_matched_exactly() -> eyre::Result<()> {
    const PROBES: &[Probe] = &[Probe {
        path: "a",
        value: "true",
    }];
    const WITH_FIXED: &[Probe] = &[
        Probe {
            path: "a",
            value: "true",
        },
        Probe {
            path: "fixed",
            value: "true",
        },
    ];
    let group = |chart, uncertain, probes| KnownUndecidedAcceptances {
        chart,
        uncertain,
        probes,
    };
    let mut coverage = HelmAdjudicationCoverage::default();
    coverage.charts_adjudicated.insert("chart".to_string());
    coverage.record_verdict(
        HelmFlipVerdict::LooseningWithUncertainKubernetes(vec![
            "document 1: example.test/v1/Kind name: pinned CRD schema not found".to_string(),
        ]),
        "chart: a <- true".to_string(),
        None,
    );
    let reported: &[&str] = &["document 1: example.test/v1/Kind name: pinned CRD schema not found"];
    validate_helm_adjudication_coverage(&coverage, &[], &[group("chart", reported, PROBES)])?;
    // A chart this run did not adjudicate keeps its entries.
    validate_helm_adjudication_coverage(
        &coverage,
        &[],
        &[
            group("chart", reported, PROBES),
            group("other", reported, WITH_FIXED),
        ],
    )?;
    let other_reason: &[&str] =
        &["document 1: example.test/v1/Other name: pinned CRD schema not found"];
    let with_more: &[&str] = &[
        "document 1: example.test/v1/Kind name: pinned CRD schema not found",
        "document 2: example.test/v1/Other name: pinned CRD schema not found",
    ];
    for roster in [
        vec![group("chart", other_reason, PROBES)],
        vec![group("chart", with_more, PROBES)],
        vec![group("other", reported, PROBES)],
        vec![group("chart", reported, WITH_FIXED)],
    ] {
        assert!(validate_helm_adjudication_coverage(&coverage, &[], &roster).is_err());
    }
    // An undecided acceptance is no false acceptance: the false-acceptance
    // roster does not list it.
    let false_acceptances = [KnownFalseAcceptances {
        chart: "chart",
        rejection: Rejection::KubernetesRejects,
        baseline: Baseline::RejectsItsDefaults,
        family: Family::Unfiled,
        probes: PROBES,
    }];
    assert!(validate_helm_adjudication_coverage(&coverage, &false_acceptances, &[]).is_err());
    Ok(())
}

#[test]
fn probe_coverage_validation_rejects_synthetic_truncation() {
    let coverage = ProbeCoverage {
        label: "synthetic truncation".to_string(),
        base_candidates: 2,
        base_emitted: 1,
        base_dropped: 1,
        third_level_candidates: 2,
        third_level_emitted: 1,
        third_level_dropped: 1,
        total_emitted: 2,
        ..ProbeCoverage::default()
    };

    assert!(validate_probe_coverage(&coverage).is_err());
}

#[test]
fn probe_coverage_validation_rejects_target_only_battery() {
    let coverage = ProbeCoverage {
        label: "synthetic target-only battery".to_string(),
        total_emitted: 1,
        ..ProbeCoverage::default()
    };

    assert!(validate_probe_coverage(&coverage).is_err());
}

/// Unreachable composed probes leave the battery, but at least half of a
/// chart's composed probes must stay reachable.
#[test]
fn probe_coverage_validation_holds_the_reachable_floor() {
    let coverage = |composed: usize, unreachable: usize| ProbeCoverage {
        label: "synthetic reachability".to_string(),
        base_candidates: 1,
        base_emitted: 1,
        total_emitted: 1 + composed,
        composed_probes: composed,
        unreachable_probes: (0..unreachable)
            .map(|index| UnreachableProbe {
                probe: format!("probe {index}"),
                reason: "synthetic".to_string(),
            })
            .collect(),
        ..ProbeCoverage::default()
    };
    assert!(validate_probe_coverage(&coverage(1, 1)).is_ok());
    assert!(validate_probe_coverage(&coverage(17, 9)).is_ok());
    assert!(validate_probe_coverage(&coverage(17, 10)).is_err());
    assert!(validate_probe_coverage(&coverage(0, 1)).is_err());
}

#[test]
fn capped_base_probes_visit_every_bucket_before_repeating() {
    let mut buckets = std::collections::BTreeMap::new();
    buckets.insert(
        ("alpha".to_string(), 0),
        vec![
            ("alpha-0-first".to_string(), ProbeInstance::Defaults),
            ("alpha-0-second".to_string(), ProbeInstance::Defaults),
        ],
    );
    buckets.insert(
        ("alpha".to_string(), 1),
        vec![("alpha-1-first".to_string(), ProbeInstance::Defaults)],
    );
    buckets.insert(
        ("beta".to_string(), 0),
        vec![
            ("beta-0-first".to_string(), ProbeInstance::Defaults),
            ("beta-0-second".to_string(), ProbeInstance::Defaults),
        ],
    );

    let labels = round_robin_base_probes(Vec::new(), buckets)
        .into_iter()
        .map(|(label, _)| label)
        .collect::<Vec<_>>();

    sim_assert_eq!(
        have: labels,
        want: vec![
            "alpha-0-first",
            "alpha-1-first",
            "beta-0-first",
            "alpha-0-second",
            "beta-0-second",
        ]
    );
}

#[test]
fn helm_adjudication_validation_rejects_unregistered_accepted_abort() {
    let mut coverage = HelmAdjudicationCoverage::default();
    coverage.record_verdict(
        HelmFlipVerdict::CandidateAcceptsHelmAborts,
        "chart: probe".to_string(),
        None,
    );

    assert!(validate_helm_adjudication_coverage(&coverage, &[], &[]).is_err());
}

#[test]
fn helm_adjudication_records_each_outcome_once() {
    let mut coverage = HelmAdjudicationCoverage::default();
    for (verdict, accepted) in [
        (HelmFlipVerdict::Collapsed, None),
        (HelmFlipVerdict::TighteningMatchedHelmAbort, Some(false)),
        (
            HelmFlipVerdict::TighteningMatchedKubernetesRejection,
            Some(false),
        ),
        (
            HelmFlipVerdict::TighteningMatchedDeclaredTypesPolicy,
            Some(false),
        ),
        (
            HelmFlipVerdict::LooseningMatchedKubernetesValidation,
            Some(true),
        ),
        (
            HelmFlipVerdict::LooseningMatchedDefaultsViolations,
            Some(true),
        ),
        (
            HelmFlipVerdict::LooseningWithUncertainKubernetes(vec!["reason".to_string()]),
            Some(true),
        ),
        (HelmFlipVerdict::CandidateAcceptsHelmAborts, Some(true)),
        (
            HelmFlipVerdict::CandidateAcceptsKubernetesRejects,
            Some(true),
        ),
        (
            HelmFlipVerdict::UninformativeBaselineFalseAcceptance(Rejection::HelmAborts),
            Some(true),
        ),
    ] {
        sim_assert_eq!(have: coverage.record_verdict(verdict, "case".to_string(), None), want: accepted);
    }
    sim_assert_eq!(have: json!(coverage), want: json!({
        "adjudication_failures": [],
        "enabled": false, "screening_is_exact": false, "screened_flips": 0,
        "screened_flips_collapsed": 1, "flips_adjudicated": 9,
        "tightenings_matched_helm_abort": 1, "tightenings_matched_kubernetes_rejection": 1,
        "tightenings_matched_lint_rejection": 0, "loosenings_matched_lint_validation": 0,
        "loosenings_matched_kubernetes_validation": 1,
        "loosenings_matched_defaults_violations": 1,
        "tightenings_attributed_to_declared_types": ["case"],
        "loosenings_with_uncertain_kubernetes": [{ "case": "case", "uncertain": ["reason"] }],
        "charts_adjudicated": [],
        "unreachable_cases": [],
        // Recording a verdict alone names no fallback release; the fold counts those.
        "verdicts_decided_at_fallback_releases": 0, "fallback_release_verdicts": [],
        "false_acceptances": [
            {
                "case": "case", "rejection": "HelmAborts",
                "baseline": "RejectsUnlikeItsDefaults",
            },
            {
                "case": "case", "rejection": "KubernetesRejects",
                "baseline": "RejectsUnlikeItsDefaults",
            },
            { "case": "case", "rejection": "HelmAborts", "baseline": "RejectsItsDefaults" },
        ]
    }));
}

const ROSTER_LISTED: &[Probe] = &[
    Probe {
        path: "a.b",
        value: "non-coercible string",
    },
    Probe {
        path: "c",
        value: "non-coercible string",
    },
];
const ROSTER_WITH_FIXED: &[Probe] = &[
    Probe {
        path: "a.b",
        value: "non-coercible string",
    },
    Probe {
        path: "c",
        value: "non-coercible string",
    },
    Probe {
        path: "fixed",
        value: "non-coercible string",
    },
];
const ROSTER_INFORMED: &[Probe] = &[Probe {
    path: "d",
    value: "null deletion",
}];

fn roster_group(
    chart: &'static str,
    rejection: Rejection,
    baseline: Baseline,
    probes: &'static [Probe],
) -> KnownFalseAcceptances {
    KnownFalseAcceptances {
        chart,
        rejection,
        baseline,
        family: Family::Unfiled,
        probes,
    }
}

/// Helm aborts behind a baseline rejecting `chart`'s own defaults alike.
fn uninformed_group(probes: &'static [Probe]) -> KnownFalseAcceptances {
    roster_group(
        "chart",
        Rejection::HelmAborts,
        Baseline::RejectsItsDefaults,
        probes,
    )
}

/// Helm aborts behind a baseline rejecting unlike its defaults.
fn informed_group(probes: &'static [Probe]) -> KnownFalseAcceptances {
    roster_group(
        "chart",
        Rejection::HelmAborts,
        Baseline::RejectsUnlikeItsDefaults,
        probes,
    )
}

/// A roster row whose probe no values file reaches cannot be observed, so
/// it is kept rather than reported as fixed.
#[test]
fn an_unreachable_roster_row_is_not_reported_fixed() -> eyre::Result<()> {
    let mut coverage = HelmAdjudicationCoverage::default();
    coverage.charts_adjudicated.insert("chart".to_string());
    let roster = [uninformed_group(ROSTER_LISTED)];
    assert!(validate_helm_adjudication_coverage(&coverage, &roster, &[]).is_err());
    for probe in ROSTER_LISTED {
        coverage.unreachable_cases.push(format!(
            "chart: root guard 0 satisfied [targeted: {} <- {}]",
            probe.path, probe.value
        ));
    }
    validate_helm_adjudication_coverage(&coverage, &roster, &[])
}

/// The roster matches each false acceptance by chart, probe, rejection and
/// how the baseline rejected it, and a probe of an adjudicated chart that no
/// longer fails alike must be removed.
#[test]
fn known_false_acceptances_are_matched_by_the_roster() -> eyre::Result<()> {
    let mut coverage = HelmAdjudicationCoverage::default();
    coverage.charts_adjudicated.insert("chart".to_string());
    for case in [
        "chart: a.b <- non-coercible string",
        "chart: root guard 1 satisfied [targeted: c <- non-coercible string]",
    ] {
        coverage.record_verdict(
            HelmFlipVerdict::UninformativeBaselineFalseAcceptance(Rejection::HelmAborts),
            case.to_string(),
            None,
        );
    }
    coverage.record_verdict(
        HelmFlipVerdict::CandidateAcceptsHelmAborts,
        "chart: d <- null deletion".to_string(),
        None,
    );
    validate_helm_adjudication_coverage(
        &coverage,
        &[
            uninformed_group(ROSTER_LISTED),
            informed_group(ROSTER_INFORMED),
        ],
        &[],
    )?;
    // A chart this run did not adjudicate keeps its entries.
    validate_helm_adjudication_coverage(
        &coverage,
        &[
            uninformed_group(ROSTER_LISTED),
            informed_group(ROSTER_INFORMED),
            roster_group(
                "other",
                Rejection::HelmAborts,
                Baseline::RejectsItsDefaults,
                ROSTER_WITH_FIXED,
            ),
        ],
        &[],
    )?;
    for roster in [
        vec![uninformed_group(ROSTER_LISTED)],
        vec![
            uninformed_group(&ROSTER_LISTED[..1]),
            informed_group(ROSTER_INFORMED),
        ],
        vec![
            roster_group(
                "chart",
                Rejection::KubernetesRejects,
                Baseline::RejectsItsDefaults,
                ROSTER_LISTED,
            ),
            informed_group(ROSTER_INFORMED),
        ],
        // A cell behind a baseline with its own violations is not the
        // uninformed baseline's, and the reverse.
        vec![
            uninformed_group(ROSTER_LISTED),
            uninformed_group(ROSTER_INFORMED),
        ],
        vec![
            informed_group(ROSTER_LISTED),
            informed_group(ROSTER_INFORMED),
        ],
        vec![
            uninformed_group(ROSTER_WITH_FIXED),
            informed_group(ROSTER_INFORMED),
        ],
    ] {
        assert!(validate_helm_adjudication_coverage(&coverage, &roster, &[]).is_err());
    }
    Ok(())
}

#[test]
fn composed_probe_sparse_override_round_trips_null_deletion_and_replacement() -> eyre::Result<()> {
    let defaults = serde_json::json!({
        "guard": true,
        "nested": { "deleted": "x", "kept": 1 },
        "scalar": "old",
    });
    let composed = serde_json::json!({
        "guard": false,
        "nested": { "kept": 1, "added": 2 },
        "scalar": { "replacement": true },
    });
    let patch = sparse_override_for_composed(&defaults, &composed)
        .ok_or_eyre("different documents must produce an override")?;
    sim_assert_eq!(
        have: test_util::helm_values::coalesce_tables(&patch, &defaults),
        want: composed
    );
    Ok(())
}

/// Screening composes a sparse override the way Helm's `CoalesceTables`
/// does: a null deletes the default it meets, and a null with no default
/// stays in the document the schema validates.
#[test]
fn a_null_override_without_a_default_stays_in_the_screened_document() -> eyre::Result<()> {
    let profiles = ProfileSchemas::compile(
        &json!({}),
        &json!({"properties": {"absent": {"type": "string"}, "present": {"type": "integer"}}}),
        json!({"present": 1}),
    )?;
    sim_assert_eq!(
        have: profiles.verdicts(&ProbeInstance::SparseOverride(json!({"present": null}))),
        want: (true, true)
    );
    sim_assert_eq!(
        have: profiles.verdicts(&ProbeInstance::SparseOverride(json!({"absent": null}))),
        want: (true, false)
    );
    Ok(())
}

/// A composed probe reaches Helm through the override that separates it
/// from the defaults; a document no override reaches is unreachable.
#[test]
fn a_composed_probe_helm_cannot_reach_is_unreachable() -> eyre::Result<()> {
    let chart = test_util::workspace_testdata().join("helm-values/nulls");
    let defaults = test_util::helm_values::coalesce_chart_values(&chart, json!({}))?;
    let mut deleted = defaults.clone();
    deleted
        .as_object_mut()
        .ok_or_eyre("defaults are a map")?
        .remove("owned");
    sim_assert_eq!(
        have: ProbeInstance::Coalesced(deleted).helm_values_file(&chart, &defaults)?,
        want: ProbeValuesFile::Reachable(json!({"owned": null}))
    );
    // Helm deletes a key a null override meets, so no values file holds it null.
    let mut nulled = defaults.clone();
    nulled
        .as_object_mut()
        .ok_or_eyre("defaults are a map")?
        .insert("owned".to_string(), serde_json::Value::Null);
    assert!(matches!(
        ProbeInstance::Coalesced(nulled).helm_values_file(&chart, &defaults)?,
        ProbeValuesFile::Unreachable(_)
    ));
    Ok(())
}

/// Once an override reaches a subchart, Helm keeps that subchart's null
/// defaults (spinnaker's `minio.makeBucketJob.annotations`), which its
/// defaults document drops. A probe that differs from the document Helm
/// composes only by those nulls reaches Helm as that document, so the
/// roster's spinnaker `minio.ingress.enabled <- true` witness is observed
/// instead of labelled unreachable.
#[test]
fn a_composed_probe_reaches_helm_with_the_null_defaults_it_keeps() -> eyre::Result<()> {
    let chart = test_util::workspace_testdata().join("charts/spinnaker");
    let defaults = test_util::helm_values::coalesce_chart_values(&chart, json!({}))?;
    let mut composed = defaults.clone();
    *composed
        .pointer_mut("/minio/ingress/enabled")
        .ok_or_eyre("minio declares ingress.enabled")? = json!(true);
    let values = json!({"minio": {"ingress": {"enabled": true}}});
    let document = test_util::helm_values::coalesce_chart_values(&chart, values.clone())?;
    sim_assert_eq!(
        have: document.pointer("/minio/makeBucketJob/annotations"),
        want: Some(&serde_json::Value::Null)
    );
    sim_assert_eq!(
        have: ProbeInstance::Coalesced(composed).helm_values_file(&chart, &defaults)?,
        want: ProbeValuesFile::ReachableAs { values, document }
    );
    Ok(())
}

/// Writes the per-chart cost report `SCHEMA_HELM_INVOCATION_REPORT` names, if any.
fn write_invocation_report(costs: &[ChartCost], pool: Option<&PoolReport>) -> eyre::Result<()> {
    let Some(path) = std::env::var_os(INVOCATION_REPORT_VAR) else {
        return Ok(());
    };
    let path = std::path::PathBuf::from(path);
    let mut bytes = serde_json::to_vec_pretty(&json!({ "pool": pool, "charts": costs }))?;
    bytes.push(b'\n');
    std::fs::write(&path, bytes).wrap_err_with(|| format!("write {}", path.display()))
}

const LEAN_FIXTURE_CHARTS: &[&str] = &[
    "schema-emission-controls",
    "schema-emission-local-kind",
    "schema-emission-temporal-wrapper",
    "schema-emission-unconditional-fail",
];

/// A bijective definition rename and whitespace removal preserve every corpus contract.
#[test]
#[ignore = "maintenance: corpus-wide default output equivalence"]
fn pretty_and_compact_short_output_accept_the_same_corpus_probes() -> eyre::Result<()> {
    use helm_schema::output::{serialize_default_schema_json, shorten_definition_names};
    use helm_schema_json_schema_minify::rename_definitions;

    let mut probes_checked = 0;
    let mut compacted_charts = Vec::new();
    for &chart_id in registry::ChartId::CORPUS {
        let chart = chart_id.relative_path();
        let readable = read_chart_schema_fixture(chart)?;
        let pretty_bytes = serde_json::to_vec_pretty(&readable)?;
        let pretty: serde_json::Value = serde_json::from_slice(&pretty_bytes)?;
        let shortened = shorten_definition_names(&readable);
        let compact_bytes = serde_json::to_vec(&shortened.schema)?;
        let compact: serde_json::Value = serde_json::from_slice(&compact_bytes)?;

        // Restoring the names must recover the entire schema, including annotations.
        let mut restored = compact.clone();
        rename_definitions(&mut restored, &shortened.readable_names);
        sim_assert_eq!(have: restored, want: readable);
        let output = serialize_default_schema_json(&readable)?;
        if output.compacted {
            compacted_charts.push(chart);
        }
        let default_schema: serde_json::Value = serde_json::from_slice(&output.bytes)?;
        sim_assert_eq!(have: &default_schema, want: if output.compacted { &compact } else { &pretty });

        // Reuse the acceptance battery's Helm-coalesced defaults and null-deletion probes.
        let defaults = read_coalesced_defaults(chart)?;
        let comparison = ProfileSchemas::compile(&pretty, &compact, defaults.clone())?;
        let probes = structural_probe_battery(chart, &defaults, &[&pretty, &compact])?;
        for (name, probe) in &probes {
            let (before, after) = comparison.verdicts(probe);
            eyre::ensure!(
                before == after,
                "output acceptance changed: {chart}: {name}"
            );
        }
        probes_checked += probes.len();
        eprintln!(
            "OUTPUT_EQUIVALENCE {chart}: pretty={} compact={} default={} compacted={} probes={}",
            pretty_bytes.len() + 1,
            compact_bytes.len() + 1,
            output.bytes.len(),
            output.compacted,
            probes.len()
        );
    }
    compacted_charts.sort_unstable();
    sim_assert_eq!(
        have: compacted_charts,
        want: ["gitea", "kube-prometheus-stack", "milvus", "oncall", "openebs"]
    );
    eprintln!(
        "OUTPUT_EQUIVALENCE charts={} probes={probes_checked} flips=0",
        registry::ChartId::CORPUS.len()
    );
    Ok(())
}

#[test]
fn lean_profile_schemas_match_their_separate_fixture_lane() -> eyre::Result<()> {
    let _guard = test_util::builder().with_tracing(false).build()?;
    let dump_chart = std::env::var(DUMP_CHART_VAR).ok();
    let schema_dump = std::env::var(test_util::SCHEMA_DUMP_VAR).is_ok();
    let has_corpus_artifacts =
        std::env::var_os(helm_schema_test_support::consume::ARTIFACTS_ENV).is_some();
    for chart in LEAN_FIXTURE_CHARTS {
        if dump_chart
            .as_deref()
            .is_some_and(|selected| selected != *chart)
        {
            continue;
        }
        let lean = if !schema_dump
            && has_corpus_artifacts
            && let Some(&lean_id) = registry::LeanId::ALL
                .iter()
                .find(|lean_id| lean_id.chart() == *chart)
        {
            helm_schema_test_support::consume(registry::ArtifactId::Lean(lean_id))?
        } else {
            generate_profile_schema(chart, helm_schema::generation::SchemaProfile::Lean)?
        };
        let fixture_path = test_util::workspace_testdata()
            .join("emission-profile-schemas/lean")
            .join(format!("{chart}.schema.json"));
        if schema_dump {
            std::fs::create_dir_all(test_util::scratch::target_dir().join("schema-dump"))
                .wrap_err("create schema dump root")?;
            let dump_path = test_util::scratch::target_dir()
                .join("schema-dump")
                .join(format!(
                    "helm-schema.emission-profile.lean.{chart}.schema.json"
                ));
            let mut bytes = serde_json::to_vec_pretty(&lean).wrap_err("serialize lean schema")?;
            bytes.push(b'\n');
            std::fs::write(&dump_path, bytes)
                .wrap_err_with(|| format!("write {}", dump_path.display()))?;
            continue;
        }
        let expected: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&fixture_path)
                .wrap_err_with(|| format!("read {}", fixture_path.display()))?,
        )
        .wrap_err_with(|| format!("parse {}", fixture_path.display()))?;
        sim_assert_eq!(
            have: lean,
            want: expected,
            "{chart}: lean profile fixture mismatch"
        );
    }
    Ok(())
}

#[test]
fn current_profiles_obey_monotonicity_and_semantic_controls() -> eyre::Result<()> {
    let _guard = test_util::builder().with_tracing(false).build()?;
    let defaults = read_coalesced_defaults("schema-emission-controls")?;
    let (full, lean) = generate_profile_schemas("schema-emission-controls")?;
    let profiles = ProfileSchemas::compile(&full, &lean, defaults.clone())?;

    let controls = semantic_controls();

    profiles.assert_controls(&controls)?;
    let mut probes =
        structural_probe_battery("schema-emission-controls", &defaults, &[&full, &lean])?;
    probes.extend(controls.iter().map(|control| {
        (
            format!("semantic control: {}", control.name),
            control.instance.clone(),
        )
    }));
    profiles.assert_monotone(
        probes
            .iter()
            .map(|(name, instance)| (name.as_str(), instance)),
    )?;

    Ok(())
}

/// The widened helper's verdicts equal Helm's in every adjacent input state: `b64enc` aborts on the
/// absent default focus and on the integer 7, and every selected string renders whatever the guard
/// flag holds (transfer/probes/t3-structural-helper-widening.txt).
#[test]
fn structural_helper_widening_matches_helm_in_all_adjacent_input_states() -> eyre::Result<()> {
    let full = generate_profile_schema(
        "structural-helper-widening",
        helm_schema::generation::SchemaProfile::Full,
    )?;
    let defaults = read_coalesced_defaults("structural-helper-widening")?;
    let schemas = ProfileSchemas::compile(&full, &full, defaults)?;
    let verdicts = [
        ProbeInstance::Defaults,
        ProbeInstance::SparseOverride(json!({ "focus": 7 })),
        ProbeInstance::SparseOverride(json!({ "focus": "selected" })),
        ProbeInstance::SparseOverride(json!({
            "focus": "selected",
            "guard": { "deep": { "flag": null } }
        })),
        ProbeInstance::SparseOverride(json!({
            "focus": "selected",
            "guard": { "deep": { "flag": "wrong-default-type" } }
        })),
        ProbeInstance::SparseOverride(json!({
            "focus": "selected",
            "guard": { "deep": { "flag": 1 } }
        })),
    ]
    .iter()
    .map(|probe| schemas.verdicts(probe).0)
    .collect::<Vec<_>>();

    sim_assert_eq!(have: verdicts, want: vec![false, false, true, true, true, true]);
    Ok(())
}

#[test]
fn lean_profile_obeys_the_middle_point_fact_floor() -> eyre::Result<()> {
    let _guard = test_util::builder().with_tracing(false).build()?;
    for chart in [
        "schema-emission-controls",
        "schema-emission-local-kind",
        "schema-emission-temporal-wrapper",
    ] {
        let (full, lean) = generate_profile_outputs(chart)?;
        eyre::ensure!(
            full.emission_report.facts.selected == full.emission_report.facts.lowered,
            "full drops a fact for {chart}"
        );
        for class in [
            helm_schema::generation::EmissionClassKind::OrdinaryRoot,
            helm_schema::generation::EmissionClassKind::KindPartitionRoot,
            helm_schema::generation::EmissionClassKind::KindPartitionLocal,
            helm_schema::generation::EmissionClassKind::TerminalAlways,
            helm_schema::generation::EmissionClassKind::TerminalGuarded,
        ] {
            eyre::ensure!(
                lean.emission_report.counts_for_class(class).selected == 0,
                "lean selects {class:?} facts for {chart}"
            );
        }
        let mandatory = lean
            .emission_report
            .counts_for_class(helm_schema::generation::EmissionClassKind::Mandatory);
        eyre::ensure!(
            mandatory.dropped == 0,
            "lean drops mandatory facts for {chart}"
        );
        let local = lean
            .emission_report
            .counts_for_class(helm_schema::generation::EmissionClassKind::OrdinaryLocal);
        eyre::ensure!(
            local.selected == local.lowered,
            "lean drops local conditional facts for {chart}"
        );
    }
    Ok(())
}

#[test]
fn unconditional_fail_is_an_independent_terminal_tooth() -> eyre::Result<()> {
    let _guard = test_util::builder().with_tracing(false).build()?;
    let chart = "schema-emission-unconditional-fail";
    let defaults = read_coalesced_defaults(chart)?;
    let (full, lean) = generate_profile_outputs(chart)?;
    let fixture = read_chart_schema_fixture(chart)?;

    sim_assert_eq!(have: &full.schema, want: &fixture);
    let full_validator = jsonschema::validator_for(&full.schema)?;
    for instance in [
        serde_json::Value::Null,
        json!(false),
        json!(0),
        json!("value"),
        json!([]),
        json!({}),
        json!({ "enabled": true }),
    ] {
        eyre::ensure!(
            !full_validator.is_valid(&instance),
            "full accepted {instance} despite the unconditional terminal"
        );
    }
    eyre::ensure!(
        full.emission_report.facts.lowered == 1 && full.emission_report.facts.selected == 1,
        "full must report one unconditional terminal fact"
    );
    eyre::ensure!(
        lean.emission_report.facts.lowered == 1 && lean.emission_report.facts.selected == 0,
        "legacy lean must drop the unconditional terminal fact"
    );

    let profiles = ProfileSchemas::compile(&full.schema, &lean.schema, defaults)?;
    let controls = [SemanticControl {
        name: "unconditional fail",
        category: ControlCategory::RemovedTooth,
        instance: ProbeInstance::Defaults,
        transport: Transport::ValuesFileJson,
        contract: ContractVerdict::Reject("the chart always aborts rendering"),
        lean_accepts: true,
        rationale: "terminal-clauses off soundly removes an always-false constraint",
    }];
    profiles.assert_controls(&controls)?;
    profiles.assert_monotone(
        controls
            .iter()
            .map(|control| (control.name, &control.instance)),
    )?;
    Ok(())
}

fn semantic_controls() -> Vec<SemanticControl> {
    let mut controls = provider_controls();
    controls.extend(conditional_controls());
    controls.extend(partition_controls());
    controls
}

fn provider_controls() -> Vec<SemanticControl> {
    use ContractVerdict::{Accept, Reject};
    use ControlCategory::{PositiveControl, RetainedTooth};
    use Transport::{Set, SetString, ValuesFileJson};

    vec![
        control(
            "valid composed defaults",
            PositiveControl,
            ProbeInstance::Defaults,
            ValuesFileJson,
            Accept,
            true,
            "renderable defaults remain inside the lint floor",
        ),
        control(
            "provider-backed replica integer",
            RetainedTooth,
            sparse_override(&["replicas"], json!(3)),
            Set,
            Accept,
            true,
            "an integer reaches the Deployment replica sink",
        ),
        control(
            "coercible replica spelling",
            RetainedTooth,
            sparse_override(&["replicas"], json!("3")),
            SetString,
            Accept,
            true,
            "an unquoted numeric string renders as an integer token",
        ),
        control(
            "non-coercible provider replica",
            RetainedTooth,
            sparse_override(&["replicas"], json!("three")),
            ValuesFileJson,
            Reject("rendered Deployment replicas is not an integer"),
            false,
            "unconditional provider typing survives every profile",
        ),
    ]
}

fn conditional_controls() -> Vec<SemanticControl> {
    use ContractVerdict::{Accept, Reject};
    use ControlCategory::{PositiveControl, RetainedTooth};
    use Transport::ValuesFileJson;

    vec![
        control(
            "required value deletion",
            RetainedTooth,
            sparse_override(&["requiredText"], json!(null)),
            ValuesFileJson,
            Reject("required aborts template rendering"),
            true,
            "today's lean profile intentionally drops terminal clauses",
        ),
        control(
            "version pattern near miss",
            RetainedTooth,
            sparse_override(&["version"], json!("v1")),
            ValuesFileJson,
            Reject("the chart rejects a non-matching version"),
            false,
            "the unguarded pattern is mandatory and survives every profile",
        ),
        control(
            "matching version",
            PositiveControl,
            sparse_override(&["version"], json!("v1.0")),
            ValuesFileJson,
            Accept,
            true,
            "both profiles accept a matching version",
        ),
        control(
            "nil-safe object host deletion",
            PositiveControl,
            sparse_override(&["host"], json!(null)),
            ValuesFileJson,
            Accept,
            true,
            "a dropped conditional must not retain a stricter object host",
        ),
        control(
            "disabled dependency ignores a wrong replica kind",
            PositiveControl,
            ProbeInstance::SparseOverride(
                json!({ "worker": { "enabled": false, "replicas": "three" } }),
            ),
            ValuesFileJson,
            Accept,
            true,
            "the dependency does not render while its condition is false",
        ),
        control(
            "enabled dependency rejects a wrong replica kind",
            RetainedTooth,
            ProbeInstance::SparseOverride(
                json!({ "worker": { "enabled": true, "replicas": "three" } }),
            ),
            ValuesFileJson,
            Reject("the enabled worker renders invalid replicas"),
            false,
            "the middle-point lean contract retains dependency-local provider typing",
        ),
    ]
}

fn partition_controls() -> Vec<SemanticControl> {
    use ContractVerdict::{Accept, Reject};
    use ControlCategory::{PositiveControl, RemovedTooth};
    use Transport::ValuesFileJson;

    vec![
        control(
            "ConfigMap branch rejects a Service spelling",
            RemovedTooth,
            ProbeInstance::SparseOverride(
                json!({ "local": { "kind": "ConfigMap", "setting": "ClusterIP" } }),
            ),
            ValuesFileJson,
            Reject("ConfigMap immutable must be a boolean"),
            true,
            "lean deletes local kind-partition refinements",
        ),
        control(
            "Service branch accepts its own spelling",
            PositiveControl,
            ProbeInstance::SparseOverride(
                json!({ "local": { "kind": "Service", "setting": "ClusterIP" } }),
            ),
            ValuesFileJson,
            Accept,
            true,
            "the adjacent kind branch remains renderable",
        ),
        control(
            "unknown dynamic provider kind",
            PositiveControl,
            sparse_override(&["dynamic", "kind"], json!("FutureKind")),
            ValuesFileJson,
            Accept,
            true,
            "provider uncertainty must not become a rejection",
        ),
    ]
}

fn control(
    name: &'static str,
    category: ControlCategory,
    instance: ProbeInstance,
    transport: Transport,
    contract: ContractVerdict,
    lean_accepts: bool,
    rationale: &'static str,
) -> SemanticControl {
    SemanticControl {
        name,
        category,
        instance,
        transport,
        contract,
        lean_accepts,
        rationale,
    }
}

#[test]
fn lean_profile_keeps_nil_safe_host_relaxation() -> eyre::Result<()> {
    let _guard = test_util::builder().with_tracing(false).build()?;
    let defaults = read_coalesced_defaults("schema-emission-controls")?;
    let (full, lean) = generate_profile_schemas("schema-emission-controls")?;
    let profiles = ProfileSchemas::compile(&full, &lean, defaults)?;
    let probe = sparse_override(&["host"], json!(null));

    let (full_accepts, lean_accepts) = profiles.verdicts(&probe);
    eyre::ensure!(full_accepts, "full must accept the nil-safe host deletion");
    eyre::ensure!(
        lean_accepts,
        "lean retained a strict object host after dropping its conditional arm"
    );
    Ok(())
}

#[test]
fn temporal_wrapper_pairwise_matrix_is_monotone() -> eyre::Result<()> {
    let _guard = test_util::builder().with_tracing(false).build()?;
    let chart = "schema-emission-temporal-wrapper";
    let defaults = read_coalesced_defaults(chart)?;
    let (full, lean) = generate_profile_schemas(chart)?;
    let profiles = ProfileSchemas::compile(&full, &lean, defaults)?;

    let replica_values = [
        json!(null),
        json!(0),
        json!(1),
        json!(1.5),
        json!("3"),
        json!("three"),
        json!([]),
        json!({}),
    ];
    let label_values = [
        json!(null),
        json!({}),
        json!({ "app": "temporal" }),
        json!({ "app": 3 }),
        json!([]),
    ];
    let mut probes = vec![("defaults".to_string(), ProbeInstance::Defaults)];
    for replica in replica_values {
        for labels in &label_values {
            probes.push((
                format!("replica={replica}, podLabels={labels}"),
                ProbeInstance::SparseOverride(json!({
                    "temporal": {
                        "server": {
                            "replicaCount": replica,
                            "podLabels": labels,
                        }
                    }
                })),
            ));
        }
    }

    profiles.assert_monotone(
        probes
            .iter()
            .map(|(name, instance)| (name.as_str(), instance)),
    )?;
    profiles.assert_controls(&[
        SemanticControl {
            name: "temporal defaults",
            category: ControlCategory::PositiveControl,
            instance: ProbeInstance::Defaults,
            transport: Transport::ValuesFileJson,
            contract: ContractVerdict::Accept,
            lean_accepts: true,
            rationale: "the pinned wrapper defaults render and must satisfy both profiles",
        },
        SemanticControl {
            name: "temporal replicaCount non-coercible spelling",
            category: ControlCategory::RetainedTooth,
            instance: sparse_override(&["temporal", "server", "replicaCount"], json!("three")),
            transport: Transport::ValuesFileJson,
            contract: ContractVerdict::Reject("Deployment replicas is not an integer"),
            lean_accepts: false,
            rationale: "the middle-point lean contract retains dependency-local provider typing",
        },
        SemanticControl {
            name: "temporal replicaCount with inert web annotations",
            category: ControlCategory::RetainedTooth,
            instance: ProbeInstance::SparseOverride(json!({
                "temporal": {
                    "server": { "replicaCount": "three" },
                    "web": { "service": { "annotations": { "example.com/probe": "inert" } } },
                }
            })),
            transport: Transport::ValuesFileJson,
            contract: ContractVerdict::Reject("Deployment replicas is not an integer"),
            lean_accepts: false,
            rationale: "Helm 4.2.3 renders string replicas in all four server Deployments",
        },
    ])?;
    Ok(())
}

#[test]
#[ignore = "line false rejection: the declared default asserts before an earlier tpl writer; waiting for read-identity-preserving effects (ADR 0072 §5)"]
fn temporal_wrapper_accepts_replica_count_overwritten_by_web_annotation() -> eyre::Result<()> {
    let _guard = test_util::builder().with_tracing(false).build()?;
    let chart = "schema-emission-temporal-wrapper";
    let defaults = read_coalesced_defaults(chart)?;
    let (full, lean) = generate_profile_schemas(chart)?;
    let profiles = ProfileSchemas::compile(&full, &lean, defaults)?;

    profiles.assert_controls(&[SemanticControl {
        name: "temporal replicaCount overwritten by web annotation tpl",
        category: ControlCategory::PositiveControl,
        instance: ProbeInstance::SparseOverride(json!({
            "temporal": {
                "server": { "replicaCount": "three" },
                "web": {
                    "service": {
                        "annotations": {
                            "example.com/probe": r#"{{- $_ := set .Values.server "replicaCount" 3 -}}inert"#,
                        },
                    },
                },
            }
        })),
        transport: Transport::ValuesFileJson,
        contract: ContractVerdict::Accept,
        lean_accepts: true,
        rationale: "Helm 4.2.3 renders integer replicas in all four server Deployments",
    }])
}

#[test]
fn structural_battery_preserves_helm_v4_dependency_roots() -> eyre::Result<()> {
    let chart = "schema-emission-temporal-wrapper";
    let defaults = read_coalesced_defaults(chart)?;
    let probes = structural_probe_battery(chart, &defaults, &[])?;

    let retained = probes
        .iter()
        .find_map(|(name, probe)| (name == "all declared keys deleted").then_some(probe));
    let Some(ProbeInstance::Composed {
        document: retained, ..
    }) = retained
    else {
        return Err(eyre::eyre!("all-declared-keys probe missing"));
    };
    assert!(
        retained.get("temporal").is_some(),
        "Helm v4 refills the dependency root after a parent null deletion"
    );
    assert!(probes.iter().all(|(_, probe)| {
        !matches!(
            probe,
            ProbeInstance::Composed { values, document: _ }
                if values.get("temporal").is_some_and(serde_json::Value::is_null)
        )
    }));
    Ok(())
}

#[test]
fn structural_battery_preserves_unlisted_vendored_dependency_roots() -> eyre::Result<()> {
    let chart = "schema-emission-unlisted-dependency";
    let defaults = json!({ "vendored": { "enabled": true } });
    let probes = structural_probe_battery(chart, &defaults, &[])?;

    let retained = probes
        .iter()
        .find_map(|(name, probe)| (name == "all declared keys deleted").then_some(probe));
    let Some(ProbeInstance::Composed {
        document: retained, ..
    }) = retained
    else {
        return Err(eyre::eyre!("all-declared-keys probe missing"));
    };
    // Receipt, Helm v4.2.3 dumping `.Values` for `{}`:
    // `{"vendored":{"enabled":true,"global":{}}}`.
    sim_assert_eq!(
        have: retained.get("vendored"),
        want: Some(&json!({ "enabled": true, "global": {} }))
    );
    sim_assert_eq!(
        have: probes.iter().any(|(_, probe)| matches!(
            probe,
            ProbeInstance::Composed { values, document: _ }
                if values.get("vendored").is_some_and(serde_json::Value::is_null)
        )),
        want: false
    );
    Ok(())
}

#[test]
fn structural_battery_samples_depth_three_and_guard_states() -> eyre::Result<()> {
    let chart = "schema-emission-controls";
    let defaults = read_coalesced_defaults(chart)?;
    let (full, lean) = generate_profile_schemas(chart)?;
    let (probes, coverage) =
        structural_probe_battery_with_coverage(chart, &defaults, &[&full, &lean])?;

    eyre::ensure!(
        probes
            .iter()
            .any(|(name, _)| name == "host.nested.value <- null deletion [depth 3]"),
        "the depth-three deletion lane did not reach host.nested.value"
    );
    eyre::ensure!(
        probes
            .iter()
            .any(|(name, _)| name.starts_with("root guard ")
                && name.contains(" satisfied [targeted:")),
        "the guard-state lane produced no satisfying witness"
    );
    eyre::ensure!(
        probes
            .iter()
            .any(|(name, _)| name.starts_with("root guard ")
                && name.contains(" violated [targeted:")),
        "the guard-state lane produced no violating witness"
    );
    eyre::ensure!(
        coverage.guard_pairs_emitted > 0
            && coverage.guards_discovered
                == coverage.guards_attempted + coverage.guards_skipped_by_cap,
        "guard coverage accounting is incomplete: {coverage:?}"
    );
    Ok(())
}

#[test]
fn guard_battery_synthesizes_composite_guard_and_payload_states() -> eyre::Result<()> {
    let chart = ScratchDir::new("composite-guard-states")?;
    std::fs::write(
        chart.path().join("Chart.yaml"),
        indoc::indoc! {"
            apiVersion: v2
            name: composite
            version: 0.1.0
        "},
    )?;
    std::fs::write(
        chart.path().join("values.yaml"),
        indoc::indoc! {"
            enabled: false
            payload: valid
        "},
    )?;
    let inputs = test_util::helm_values::AcceptanceInputs::load(chart.path())?;
    let schema = json!({
        "allOf": [{
            "if": {
                "properties": { "enabled": { "const": true } },
                "required": ["enabled"],
                "type": "object",
            },
            "then": {
                "properties": { "payload": { "type": "string" } },
                "required": ["payload"],
                "type": "object",
            },
        }],
    });
    let mut coverage = harness::ProbeCoverage::default();

    let probes = harness::guard_state_probes(&inputs, &[&schema], &mut coverage)?;

    sim_assert_eq!(have: coverage.guard_pairs_emitted, want: 1);
    sim_assert_eq!(have: coverage.composite_pairs_emitted, want: 1);
    eyre::ensure!(
        probes
            .iter()
            .filter(|(name, _)| name.contains("[composite "))
            .count()
            == 2,
        "composite witnesses were not emitted as a guard-state pair: {probes:?}"
    );
    Ok(())
}

/// A parent chart whose dependency `collector` is gated by the condition
/// `collectors.collector.enabled`, off by default, outside the dependency's values.
fn write_condition_gated_chart(root: &std::path::Path) -> eyre::Result<()> {
    std::fs::create_dir_all(root.join("charts/collector"))?;
    std::fs::write(
        root.join("Chart.yaml"),
        indoc::indoc! {"
            apiVersion: v2
            name: parent
            version: 0.1.0
            dependencies:
              - name: collector
                version: 0.1.0
                condition: collectors.collector.enabled
        "},
    )?;
    std::fs::write(
        root.join("values.yaml"),
        indoc::indoc! {"
            collectors:
              collector:
                enabled: false
        "},
    )?;
    std::fs::write(
        root.join("charts/collector/Chart.yaml"),
        indoc::indoc! {"
            apiVersion: v2
            name: collector
            version: 0.1.0
        "},
    )?;
    std::fs::write(root.join("charts/collector/values.yaml"), "replicas: 1\n")?;
    Ok(())
}

/// Helm enables a dependency whose condition lives outside the dependency's
/// own values (falco's `collectors.kubernetes.enabled` gates
/// `k8s-metacollector`) and coalesces its defaults in, and a deleted
/// condition keeps it enabled. Receipt, Helm v4.2.3 dumping `.Values` for
/// this chart: `{}` gives `{"collectors":{"collector":{"enabled":false}}}`,
/// `{"collectors":{"collector":{"enabled":true}}}` gives
/// `{"collector":{"global":{},"replicas":1},"collectors":{"collector":{"enabled":true}}}`
/// and `{"collectors":null}` gives `{"collector":{"global":{},"replicas":1}}`.
/// Every composed probe is a document Helm composes from a values file, so
/// none is unreachable.
#[test]
fn composed_probes_are_the_documents_helm_composes_through_dependency_conditions()
-> eyre::Result<()> {
    let chart = ScratchDir::new("composed-probe-conditions")?;
    let root = chart.path();
    write_condition_gated_chart(root)?;
    let schema = json!({
        "allOf": [{
            "if": {
                "properties": {
                    "collectors": {
                        "properties": {
                            "collector": {
                                "properties": { "enabled": { "const": true } },
                                "required": ["enabled"],
                                "type": "object",
                            },
                        },
                        "required": ["collector"],
                        "type": "object",
                    },
                },
                "required": ["collectors"],
                "type": "object",
            },
            "then": {
                "properties": {
                    "collector": {
                        "properties": { "replicas": { "type": "integer" } },
                        "required": ["replicas"],
                        "type": "object",
                    },
                },
                "required": ["collector"],
                "type": "object",
            },
        }],
    });
    let chart_dir = root.to_str().ok_or_eyre("scratch chart path is UTF-8")?;
    let defaults = read_coalesced_defaults(chart_dir)?;
    sim_assert_eq!(
        have: defaults.clone(),
        want: json!({"collectors": {"collector": {"enabled": false}}})
    );
    let profiles = ProfileSchemas::compile(&schema, &schema, defaults.clone())?;
    let (probes, mut coverage) =
        structural_probe_battery_with_coverage(chart_dir, &defaults, &[&schema])?;
    let document = |name: &str| {
        probes
            .iter()
            .find(|(probe, _)| probe == name)
            .map(|(_, probe)| profiles.composed(probe))
    };
    let satisfied =
        document("root guard 0 satisfied [targeted: collectors.collector.enabled <- true]");
    let all_deleted = document("all declared keys deleted");
    let screened = lint_probes::screen_template_probes(
        root,
        &profiles,
        &defaults,
        probes,
        &mut coverage,
        false,
        None,
    )?;
    sim_assert_eq!(have: coverage.unreachable_probes, want: Vec::<UnreachableProbe>::new());
    sim_assert_eq!(have: screened.failures, want: Vec::<String>::new());
    sim_assert_eq!(
        have: satisfied,
        want: Some(json!({
            "collector": {"global": {}, "replicas": 1},
            "collectors": {"collector": {"enabled": true}},
        }))
    );
    sim_assert_eq!(
        have: all_deleted,
        want: Some(json!({"collector": {"global": {}, "replicas": 1}}))
    );
    Ok(())
}

#[test]
fn falcofloor_one_verdict_per_values_file() -> eyre::Result<()> {
    let chart = ScratchDir::new("probe-one-verdict")?;
    let root = chart.path();
    write_condition_gated_chart(root)?;
    let chart_dir = root.to_str().ok_or_eyre("scratch chart path is UTF-8")?;
    let defaults = read_coalesced_defaults(chart_dir)?;
    let baseline = json!({"if": {"required": ["collectors"]}, "then": true});
    let candidate = json!({"not": {"required": ["collector"]}});
    let profiles = ProfileSchemas::compile(&baseline, &candidate, defaults.clone())?;
    let (probes, mut coverage) =
        structural_probe_battery_with_coverage(chart_dir, &defaults, &[&baseline, &candidate])?;
    let mut verdicts = Vec::new();
    let mut record = |witness: helm_schema_test_support::acceptance::ScreenedWitness| {
        if witness.probe.overlay == json!({"collectors": null}) {
            verdicts.push((
                witness.composed,
                witness.baseline_accepts,
                witness.candidate_accepts,
            ));
        }
        Ok(())
    };
    lint_probes::screen_template_probes(
        root,
        &profiles,
        &defaults,
        probes,
        &mut coverage,
        false,
        Some(("1.29.0", &mut record)),
    )?;
    sim_assert_eq!(
        have: verdicts,
        want: vec![(json!({"collector": {"global": {}, "replicas": 1}}), true, false)]
    );
    Ok(())
}

fn write_nested_alias(root: &std::path::Path) -> eyre::Result<()> {
    let collector = root.join("charts/collector");
    std::fs::write(
        collector.join("Chart.yaml"),
        indoc::indoc! {"
            apiVersion: v2
            name: collector
            version: 0.1.0
            dependencies:
              - name: worker
                version: 0.1.0
                alias: slot
        "},
    )?;
    let worker = collector.join("charts/worker");
    std::fs::create_dir_all(&worker)?;
    std::fs::write(
        worker.join("Chart.yaml"),
        indoc::indoc! {"
            apiVersion: v2
            name: worker
            version: 0.1.0
        "},
    )?;
    Ok(())
}

#[test]
fn falcofloor_screens_reachable_side_of_composite_abort() -> eyre::Result<()> {
    let chart = ScratchDir::new("probe-composite-abort")?;
    let root = chart.path();
    write_condition_gated_chart(root)?;
    write_nested_alias(root)?;
    let inputs = test_util::helm_values::AcceptanceInputs::load(root)?;
    let schema = json!({
        "if": {"properties": {"collectors": {"properties": {
            "collector": {"properties": {"enabled": {"const": true}}, "required": ["enabled"]}
        }, "required": ["collector"]}}, "required": ["collectors"]},
        "then": {"properties": {"collector": {"properties": {"slot": {"type": "object"}}}}}
    });
    let mut coverage = ProbeCoverage::default();
    let probes = harness::guard_state_probes(&inputs, &[&schema], &mut coverage)?;
    let chart_dir = root.to_str().ok_or_eyre("scratch chart path is UTF-8")?;
    let defaults = read_coalesced_defaults(chart_dir)?;
    let candidate =
        json!({"properties": {"collector": {"properties": {"slot": {"type": "object"}}}}});
    let profiles = ProfileSchemas::compile(&schema, &candidate, defaults.clone())?;
    let screened = lint_probes::screen_template_probes(
        root,
        &profiles,
        &defaults,
        probes,
        &mut coverage,
        true,
        None,
    )?;
    sim_assert_eq!(
        have: screened.screened.into_iter().map(|probe| probe.overlay).collect::<Vec<_>>(),
        want: vec![json!({"collector": {"slot": false}})]
    );
    sim_assert_eq!(have: coverage.inapplicable_probes.len(), want: 1);
    assert!(coverage.composite_search_aborts > 0);
    sim_assert_eq!(have: screened.probes_checked, want: 4);
    sim_assert_eq!(have: coverage.composed_probes, want: 3);
    sim_assert_eq!(have: screened.failures, want: Vec::<String>::new());
    sim_assert_eq!(have: coverage.unreachable_probes, want: Vec::<UnreachableProbe>::new());
    Ok(())
}

#[test]
fn falcofloor_counts_guard_search_aborts() -> eyre::Result<()> {
    let chart = ScratchDir::new("probe-guard-search-abort")?;
    write_condition_gated_chart(chart.path())?;
    let inputs = test_util::helm_values::AcceptanceInputs::load(chart.path())?;
    let schema = json!({"if": {"required": ["collector"]}, "then": true});
    let mut coverage = ProbeCoverage::default();
    harness::guard_state_probes(&inputs, &[&schema], &mut coverage)?;
    sim_assert_eq!(have: coverage.guard_pairs_emitted, want: 1);
    assert!(coverage.guard_witness_aborts > 0);
    Ok(())
}

#[test]
fn falcofloor_counts_all_declared_keys_deleted_abort() -> eyre::Result<()> {
    let chart = ScratchDir::new("probe-all-deleted-abort")?;
    let root = chart.path();
    write_condition_gated_chart(root)?;
    write_nested_alias(root)?;
    std::fs::write(
        root.join("values.yaml"),
        indoc::indoc! {"
            collectors:
              collector:
                enabled: false
            collector:
              slot: false
        "},
    )?;
    let chart_dir = root.to_str().ok_or_eyre("scratch chart path is UTF-8")?;
    let defaults = read_coalesced_defaults(chart_dir)?;
    let (probes, mut coverage) = structural_probe_battery_with_coverage(chart_dir, &defaults, &[])?;
    let schema = json!(true);
    let profiles = ProfileSchemas::compile(&schema, &schema, defaults.clone())?;
    let screened = lint_probes::screen_template_probes(
        root,
        &profiles,
        &defaults,
        probes,
        &mut coverage,
        false,
        None,
    )?;
    sim_assert_eq!(have: screened.probes_checked, want: 26);
    sim_assert_eq!(have: coverage.base_emitted + coverage.third_level_emitted, want: screened.probes_checked);
    sim_assert_eq!(have: coverage.duplicate_probes, want: 1);
    sim_assert_eq!(have: coverage.total_emitted, want: screened.probes_checked);
    let abort = coverage
        .inapplicable_probes
        .first()
        .ok_or_eyre("missing all-keys-deleted abort")?;
    sim_assert_eq!(have: abort.probe.as_str(), want: "all declared keys deleted");
    sim_assert_eq!(have: &abort.values, want: &json!({"collectors": null}));
    assert!(abort.reason.contains("type mismatch on slot"));
    Ok(())
}

#[test]
fn falcofloor_replay_recomposes_the_saved_overlay() -> eyre::Result<()> {
    use helm_schema_test_support::acceptance::ScreenedWitness;
    use helm_schema_test_support::value_algebra_diff::{
        compare::{ChartIdentity, replay_witness, witness_record},
        history::BlobStore,
    };
    let chart = ScratchDir::new("probe-replay-composition")?;
    let root = chart.path();
    write_condition_gated_chart(root)?;
    let overlay = json!({"collectors": null});
    let document = json!({"collector": {"global": {}, "replicas": 1}});
    let witness = ScreenedWitness {
        chart: "parent".into(),
        probe: ScreenedProbe {
            name: "collectors <- null deletion".into(),
            overlay: overlay.clone(),
            document: None,
        },
        instance: Some(ProbeInstance::Composed {
            values: overlay,
            document: document.clone(),
        }),
        composed: document,
        kubernetes_version: "1.29.0".into(),
        baseline_accepts: true,
        candidate_accepts: true,
        screened: false,
        transition: false,
        candidate_violations: Vec::new(),
    };
    let identity = ChartIdentity {
        chart_input_sha256: "a".repeat(64),
        recipe_sha256: "b".repeat(64),
        defaults: json!({"collectors": {"collector": {"enabled": false}}}),
    };
    let blobs = BlobStore::new(root.join("blobs"));
    let record = witness_record(&witness, &identity, &blobs, "attempt:test")?;
    record.verify(&blobs)?;
    let schema = json!(true);
    let profiles = ProfileSchemas::compile(&schema, &schema, identity.defaults)?;
    let lint = LintSchemas::compile(&schema, &schema, None)?;
    let rebuilt = replay_witness(&record, &blobs)?;
    lint_probes::rejudge(root, &profiles, &lint, &mut None, rebuilt.clone())?;

    std::fs::write(root.join("charts/collector/values.yaml"), "replicas: 2\n")?;
    let error = lint_probes::rejudge(root, &profiles, &lint, &mut None, rebuilt)
        .err()
        .ok_or_eyre("a change in the composed document must invalidate replay")?;
    assert!(error.to_string().contains("composes to another document"));
    Ok(())
}

#[test]
fn archive_dependency_depth_ignores_a_leading_current_directory_component() {
    sim_assert_eq!(
        have: harness::archive_entry_depth(std::path::Path::new("./vendored/Chart.yaml")),
        want: 2
    );
    sim_assert_eq!(
        have: harness::archive_entry_depth(std::path::Path::new("vendored/Chart.yaml")),
        want: 2
    );
}

#[test]
fn ordinary_kind_partition_evidence_keeps_the_complete_range_domain() -> eyre::Result<()> {
    let chart = "schema-emission-kind-range";
    let defaults = read_coalesced_defaults(chart)?;
    let (full, lean) = generate_profile_schemas(chart)?;
    let profiles = ProfileSchemas::compile(&full, &lean, defaults)?;

    for (name, probe) in [
        (
            "integer range",
            sparse_override(&["entries"], serde_json::json!(2)),
        ),
        (
            "map range",
            sparse_override(&["entries"], serde_json::json!({ "configured": "value" })),
        ),
    ] {
        let (full_accepts, lean_accepts) = profiles.verdicts(&probe);
        eyre::ensure!(
            full_accepts && lean_accepts,
            "{name} must survive both the selected and ordinary projections: full={full_accepts}, lean={lean_accepts}"
        );
    }
    Ok(())
}

#[test]
#[ignore = "maintenance: records Step 2 Temporal policy measurements"]
fn temporal_middle_policy_measurements() -> eyre::Result<()> {
    let _guard = test_util::builder().with_tracing(false).build()?;
    let full_session = harness::profile_session(
        "schema-emission-temporal-wrapper",
        helm_schema::generation::SchemaProfile::Full,
        false,
    );
    let lean_session = harness::profile_session(
        "schema-emission-temporal-wrapper",
        helm_schema::generation::SchemaProfile::Lean,
        false,
    );
    let full = full_session.generated_schema()?;
    let lean = lean_session.generated_schema()?;
    let emit_request = helm_schema::output::EmitRequest {
        reference_policy: helm_schema::output::ReferencePolicy::SelfContained,
        output: helm_schema::output::OutputPipelineOptions {
            strip_descriptions: false,
            minimize: true,
            definition_names: helm_schema::output::DefinitionNames::Source,
        },
    };
    let full_schema = full_session.emit(emit_request)?;
    let lean_schema = lean_session.emit(emit_request)?;
    let mut full_bytes = Vec::new();
    let full_metrics = helm_schema::output::write_schema_json(
        &mut full_bytes,
        &full_schema,
        helm_schema::output::JsonOutputFormat::Compact,
    )?;
    let mut lean_bytes = Vec::new();
    let lean_metrics = helm_schema::output::write_schema_json(
        &mut lean_bytes,
        &lean_schema,
        helm_schema::output::JsonOutputFormat::Compact,
    )?;
    let lean_budget_limit = 9 * 1024 * 1024 / 2;
    eyre::ensure!(
        lean_metrics.serialized_bytes < lean_budget_limit,
        "Temporal lean output is {} bytes, over the {lean_budget_limit}-byte budget",
        lean_metrics.serialized_bytes,
    );
    eprintln!(
        "full={full_metrics:?} lean={lean_metrics:?} lean_budget_bytes={} lean_budget_limit={}",
        lean_metrics.serialized_bytes, lean_budget_limit,
    );
    for class in [
        helm_schema::generation::EmissionClassKind::Mandatory,
        helm_schema::generation::EmissionClassKind::OrdinaryRoot,
        helm_schema::generation::EmissionClassKind::OrdinaryLocal,
        helm_schema::generation::EmissionClassKind::KindPartitionRoot,
        helm_schema::generation::EmissionClassKind::KindPartitionLocal,
        helm_schema::generation::EmissionClassKind::TerminalAlways,
        helm_schema::generation::EmissionClassKind::TerminalGuarded,
    ] {
        let counts = full.emission_report.counts_for_class(class);
        let lean_counts = lean.emission_report.counts_for_class(class);
        eprintln!(
            "class={class:?} lowered={} full_selected={} lean_selected={} delta={}",
            counts.lowered,
            counts.selected,
            lean_counts.selected,
            counts.selected - lean_counts.selected
        );
    }
    eprintln!(
        "full_canonical={:?} full_mandatory={:?} lean_canonical={:?} lean_mandatory={:?}",
        full.emission_report.canonicalization,
        full.emission_report.mandatory_outcomes,
        lean.emission_report.canonicalization,
        lean.emission_report.mandatory_outcomes,
    );
    Ok(())
}

#[test]
fn local_kind_partition_is_a_local_policy_fact() -> eyre::Result<()> {
    let _guard = test_util::builder().with_tracing(false).build()?;
    let chart = "schema-emission-local-kind";
    let defaults = read_coalesced_defaults(chart)?;
    let (full, lean) = generate_profile_schemas(chart)?;
    let profiles = ProfileSchemas::compile(&full, &lean, defaults)?;
    let controls = [
        SemanticControl {
            name: "Deployment accepts Deployment strategy",
            category: ControlCategory::PositiveControl,
            instance: ProbeInstance::Defaults,
            transport: Transport::ValuesFileJson,
            contract: ContractVerdict::Accept,
            lean_accepts: true,
            rationale: "the selected provider arm owns the Deployment strategy shape",
        },
        SemanticControl {
            name: "Deployment rejects StatefulSet strategy",
            category: ControlCategory::RemovedTooth,
            instance: ProbeInstance::SparseOverride(json!({
                "workload": {
                    "kind": "Deployment",
                    "strategy": { "rollingUpdate": { "partition": 1 } },
                }
            })),
            transport: Transport::ValuesFileJson,
            contract: ContractVerdict::Reject(
                "Deployment strategy has no rollingUpdate.partition member",
            ),
            lean_accepts: true,
            rationale: "today's lean profile drops every conditional partition",
        },
        SemanticControl {
            name: "StatefulSet accepts StatefulSet strategy",
            category: ControlCategory::PositiveControl,
            instance: ProbeInstance::SparseOverride(json!({
                "workload": {
                    "kind": "StatefulSet",
                    "strategy": { "rollingUpdate": { "partition": 1 } },
                }
            })),
            transport: Transport::ValuesFileJson,
            contract: ContractVerdict::Accept,
            lean_accepts: true,
            rationale: "the adjacent local partition remains renderable",
        },
    ];

    profiles.assert_controls(&controls)?;
    profiles.assert_monotone(
        controls
            .iter()
            .map(|control| (control.name, &control.instance)),
    )?;
    Ok(())
}

#[test]
#[ignore = "maintenance: compares current full and lean fixtures with a baseline ref"]
fn early_provider_definition_pruning_is_acceptance_equivalent() -> eyre::Result<()> {
    let _guard = test_util::builder().with_tracing(false).build()?;
    let (charts_checked, probes_checked, flips, _) = corpus_acceptance_flips()?;
    eyre::ensure!(
        flips.is_empty(),
        "step 3 changed fixture acceptance:\n{}",
        flips.join("\n")
    );
    eprintln!("charts_checked={charts_checked} probes_checked={probes_checked} flips=0");
    Ok(())
}

#[test]
#[ignore = "maintenance: compares the Round 68 dump with its baseline ref"]
fn round68_fixture_flips_match_the_helm_adjudicated_list() -> eyre::Result<()> {
    let _guard = test_util::builder().with_tracing(false).build()?;
    let (charts_checked, probes_checked, flips, _) = corpus_acceptance_flips()?;
    let expected = vec![
        "airflow: fullnameOverride <- false: before=false, after=true",
        "airflow: fullnameOverride <- true: before=false, after=true",
        "airflow: fullnameOverride <- integer: before=false, after=true",
        "airflow: fullnameOverride <- number: before=false, after=true",
        "airflow: fullnameOverride <- empty array: before=false, after=true",
        "airflow: fullnameOverride <- empty object item: before=false, after=true",
        "airflow: fullnameOverride <- empty object: before=false, after=true",
        "airflow: fullnameOverride <- unknown object member: before=false, after=true",
        "metallb: fullnameOverride <- false: before=false, after=true",
        "metallb: fullnameOverride <- integer: before=false, after=true",
        "metallb: fullnameOverride <- empty array: before=false, after=true",
        "metallb: fullnameOverride <- empty object: before=false, after=true",
        "traefik: namespaceOverride <- false: before=false, after=true",
        "traefik: namespaceOverride <- integer: before=false, after=true",
        "traefik: namespaceOverride <- empty array: before=false, after=true",
        "traefik: namespaceOverride <- empty object: before=false, after=true",
    ]
    .into_iter()
    .map(str::to_string)
    .collect::<Vec<_>>();
    sim_assert_eq!(have: flips, want: expected);
    eprintln!("charts_checked={charts_checked} probes_checked={probes_checked} flips=16");
    Ok(())
}

#[test]
#[ignore = "maintenance: compares the Round 69 dump with its baseline ref"]
fn round69_override_bundling_is_corpus_acceptance_equivalent() -> eyre::Result<()> {
    let _guard = test_util::builder().with_tracing(false).build()?;
    let (charts_checked, probes_checked, flips, _) = corpus_acceptance_flips()?;
    eyre::ensure!(
        flips.is_empty(),
        "round 69 changed fixture acceptance:\n{}",
        flips.join("\n")
    );
    eprintln!("charts_checked={charts_checked} probes_checked={probes_checked} flips=0");
    Ok(())
}

#[test]
#[ignore = "maintenance: compares the Round 70 dump with its baseline ref"]
fn round70_partition_and_canonicalization_changes_are_acceptance_equivalent() -> eyre::Result<()> {
    let _guard = test_util::builder().with_tracing(false).build()?;
    let (charts_checked, probes_checked, flips, _) = corpus_acceptance_flips()?;
    eyre::ensure!(
        flips.is_empty(),
        "round 70 changed fixture acceptance:\n{}",
        flips.join("\n")
    );
    eprintln!("charts_checked={charts_checked} probes_checked={probes_checked} flips=0");
    Ok(())
}

#[test]
#[ignore = "maintenance: retro-adjudicates the Round 70 oauth2-proxy schema change"]
fn round70_oauth2_proxy_tpl_change_kept_the_eager_string_tooth() -> eyre::Result<()> {
    let baseline = read_schema_at_ref(
        "34e58cc",
        "testdata/chart-corpus-schemas/oauth2-proxy.schema.json",
    )?;
    let current = read_chart_schema_fixture("oauth2-proxy")?;
    let defaults = read_coalesced_defaults("oauth2-proxy")?;
    let transition = ProfileSchemas::compile(&baseline, &current, defaults)?;

    for (name, probe) in [
        (
            "selected non-string tpl fallback",
            sparse_override(&["global", "imageRegistry"], serde_json::Value::from(7)),
        ),
        (
            "eager non-string tpl fallback behind a live primary",
            ProbeInstance::SparseOverride(json!({
                "image": { "registry": "quay.io" },
                "global": { "imageRegistry": 7 },
            })),
        ),
    ] {
        sim_assert_eq!(
            have: transition.verdicts(&probe),
            want: (false, false),
            "{name} must remain rejected by the unconditional tpl program contract"
        );
    }
    Ok(())
}

#[test]
#[ignore = "maintenance: compares the Round 72 dump with its baseline ref"]
fn round72_pipeline_changes_are_acceptance_equivalent() -> eyre::Result<()> {
    let _guard = test_util::builder().with_tracing(false).build()?;
    let (charts_checked, probes_checked, flips, _) = corpus_acceptance_flips()?;
    eyre::ensure!(
        flips.is_empty(),
        "round 72 changed fixture acceptance:\n{}",
        flips.join("\n")
    );
    eprintln!("charts_checked={charts_checked} probes_checked={probes_checked} flips=0");
    Ok(())
}

#[test]
#[ignore = "maintenance: compares the Round 73 dump and records probe coverage"]
fn round73_fixture_flips_are_adjudicated_and_probe_caps_are_disclosed() -> eyre::Result<()> {
    let _guard = test_util::builder().with_tracing(false).build()?;
    let AcceptanceComparison {
        charts_checked,
        probes_checked,
        flips,
        coverage,
        screening_failures,
        helm_adjudication,
        costs: _,
        pool: _,
        adjudications: _,
    } = corpus_acceptance_comparison()?;
    let baseline_ref = baseline_ref()?;
    let report = ProbeCoverageReport {
        baseline_ref,
        charts: coverage,
        helm_adjudication,
    };
    report.write_and_validate(charts_checked, probes_checked)?;
    eyre::ensure!(
        screening_failures.is_empty() && report.helm_adjudication.adjudication_failures.is_empty(),
        "Round 73 Helm adjudication failures:\n{}\n{:?}",
        screening_failures.join("\n"),
        report.helm_adjudication.adjudication_failures
    );
    validate_helm_adjudication_coverage(
        &report.helm_adjudication,
        KNOWN_FALSE_ACCEPTANCES,
        KNOWN_UNDECIDED_ACCEPTANCES,
    )?;
    eyre::ensure!(
        flips.is_empty(),
        "round 73 changed fixture acceptance:\n{}",
        flips.join("\n")
    );
    eprintln!("charts_checked={charts_checked} probes_checked={probes_checked} flips=0");
    Ok(())
}

/// Why a live battery cannot certify the rosters and the inherited failures.
///
/// The false-acceptance rosters' rows are flips against [`ROSTER_BASELINE`]
/// and unobservable against any other baseline.
/// Some inherited failures are composed only from the context roster import,
/// so they cannot recur without it.
fn live_battery_problems(baseline: &str, context_roster: Option<&std::ffi::OsStr>) -> Vec<String> {
    let mut problems = Vec::new();
    if baseline != ROSTER_BASELINE {
        problems.push(format!(
            "the false-acceptance rosters are adjudicated against {ROSTER_BASELINE}; a live \
             battery against {baseline} observes none of their rows. Run it with \
             SCHEMA_ACCEPTANCE_BASELINE_REF={ROSTER_BASELINE}"
        ));
    }
    if context_roster.is_none() {
        problems.push(format!(
            "some inherited failures are composed only from the imported context roster, so a \
             live battery without it reports every one of them stale. Set {} to the sweep's \
             context-roster.json",
            lint_probes::CONTEXT_ROSTER_VAR
        ));
    }
    problems
}

/// Refuses a live battery that cannot certify the rosters and the inherited
/// failures, before any Helm work can fail first and mask the refusal.
fn live_battery_preflight() -> eyre::Result<()> {
    let baseline_ref = baseline_ref()?;
    let resolved = std::process::Command::new("git")
        .args([
            "rev-parse",
            "--verify",
            &format!("{baseline_ref}^{{commit}}"),
        ])
        .output()
        .wrap_err_with(|| format!("resolve {baseline_ref}"))?;
    eyre::ensure!(resolved.status.success(), "cannot resolve {baseline_ref}");
    let problems = live_battery_problems(
        String::from_utf8(resolved.stdout)?.trim(),
        std::env::var_os(lint_probes::CONTEXT_ROSTER_VAR).as_deref(),
    );
    eyre::ensure!(problems.is_empty(), "{}", problems.join("\n"));
    Ok(())
}

/// A same-code baseline screens no flips, so every roster row would look
/// fixed; without the context roster, every inherited failure composed only
/// from it would look stale. The battery refuses both up front instead.
#[test]
fn a_live_battery_needs_the_roster_baseline_and_the_context_roster() {
    let roster = Some(std::ffi::OsStr::new("/sweep/context-roster.json"));
    sim_assert_eq!(have: live_battery_problems(ROSTER_BASELINE, roster), want: Vec::<String>::new());
    let other = "c02c01f8975fe799a0670720df87db3fed94eb7f";
    sim_assert_eq!(have: live_battery_problems(other, roster).len(), want: 1);
    let missing = live_battery_problems(ROSTER_BASELINE, None);
    sim_assert_eq!(have: missing.len(), want: 1);
    assert!(
        missing
            .iter()
            .all(|problem| problem.contains(lint_probes::CONTEXT_ROSTER_VAR))
    );
    sim_assert_eq!(have: live_battery_problems(other, None).len(), want: 2);
}

/// The live battery itself refuses to start without the context roster, and
/// refuses before it needs Helm, a candidate dump or any chart.
#[test]
fn the_live_battery_entry_point_refuses_a_run_without_the_context_roster() -> eyre::Result<()> {
    let mut battery = std::process::Command::new(std::env::current_exe()?);
    battery
        .args([
            "round74_fixture_flips_are_adjudicated_and_probe_caps_are_enforced",
            "--exact",
            "--ignored",
            "--nocapture",
        ])
        .env(ADJUDICATE_WITH_HELM_VAR, "1")
        .env(BASELINE_REF_VAR, "HEAD")
        .env_remove(lint_probes::CONTEXT_ROSTER_VAR)
        .env_remove(CANDIDATE_DUMP_VAR)
        .env_remove(CHART_VAR)
        // The child would otherwise open or truncate an inherited trace before its preflight.
        .env_remove("HELM_SCHEMA_TRACE_OUTPUT");
    // A preflight regression reaching Helm must not wait out Helm's own timeouts.
    let output = helm_invocation::output_within(
        &mut battery,
        std::time::Duration::from_secs(60),
        "the live battery entry point",
    )?;
    let stdout = String::from_utf8(output.stdout)?;
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stdout.contains("running 1 test"), "{stdout}");
    assert!(!output.status.success(), "{stdout}\n{stderr}");
    assert!(
        stderr.contains(&format!(
            "Set {} to the sweep's context-roster.json",
            lint_probes::CONTEXT_ROSTER_VAR
        )),
        "{stderr}"
    );
    Ok(())
}

#[test]
#[ignore = "maintenance: compares the Round 74 dump and records probe coverage"]
fn round74_fixture_flips_are_adjudicated_and_probe_caps_are_enforced() -> eyre::Result<()> {
    let _guard = test_util::builder().with_tracing(false).build()?;
    helm_schema_test_support::init_perfetto_from_env()?;
    if adjudicates_live() {
        live_battery_preflight()?;
        // The shared runner checks the pinned Helm release once per process.
        helm_invocation::HelmRunner::shared()?;
    }
    let AcceptanceComparison {
        charts_checked,
        probes_checked,
        flips,
        coverage,
        screening_failures,
        helm_adjudication,
        costs,
        pool,
        adjudications: _,
    } = corpus_acceptance_comparison()?;
    write_invocation_report(&costs, pool.as_ref())?;
    let baseline_ref = baseline_ref()?;
    let report = ProbeCoverageReport {
        baseline_ref,
        charts: coverage,
        helm_adjudication,
    };
    report.write_and_validate(charts_checked, probes_checked)?;
    // Correctness campaigns permit oracle-matched changes; preservation runs keep their count gate.
    let inherited_oracle_false_acceptances = validate_adjudication_outcomes(
        "Round 74",
        &screening_failures,
        &report.helm_adjudication,
        flips.len(),
        &AdjudicationPolicy::round74(),
    )?;
    let listed_inherited_failures =
        report.helm_adjudication.adjudication_failures.len() + inherited_oracle_false_acceptances;
    if std::env::var_os(ALLOW_MATCHED_FLIPS_VAR).is_none()
        && flips.len() != PREREGISTERED_ACCEPTANCE_FLIP_ALLOWANCE
    {
        let evidence: Vec<String> = report
            .helm_adjudication
            .flip_evidence
            .iter()
            .map(|evidence| {
                helm_invocation::preserve_failure(evidence)
                    .display()
                    .to_string()
            })
            .collect();
        eyre::bail!(
            "fixture acceptance flips differ from the pre-registered count:\n{}\nevidence:\n{}",
            flips.join("\n"),
            evidence.join("\n")
        );
    }
    let deferred_live_audits: usize = report
        .charts
        .iter()
        .filter_map(|chart| chart.lint.as_ref())
        .map(|lint| lint.deferred_live_audits.len())
        .sum();
    eprintln!(
        "charts_checked={charts_checked} probes_checked={probes_checked} flips={} \
         listed_false_acceptances={} listed_undecided_acceptances={} listed_inherited_failures={listed_inherited_failures} \
         deferred_live_audits={deferred_live_audits} fallback_release_verdicts={}",
        flips.len(),
        report.helm_adjudication.false_acceptances.len() - inherited_oracle_false_acceptances,
        report
            .helm_adjudication
            .loosenings_with_uncertain_kubernetes
            .len(),
        report
            .helm_adjudication
            .verdicts_decided_at_fallback_releases
    );
    Ok(())
}

#[test]
#[ignore = "maintenance: compares an external chart schema pair at full probe depth"]
fn external_schema_pair_flips_are_helm_adjudicated() -> eyre::Result<()> {
    let _guard = test_util::builder().with_tracing(false).build()?;
    eyre::ensure!(
        adjudicates_live(),
        "external schema comparison requires {ADJUDICATE_WITH_HELM_VAR}"
    );
    let chart = std::path::PathBuf::from(
        std::env::var_os(EXTERNAL_CHART_VAR)
            .ok_or_else(|| eyre::eyre!("{EXTERNAL_CHART_VAR} must name the chart directory"))?,
    );
    let baseline_bytes = std::fs::read(
        std::env::var_os(BASELINE_SCHEMA_VAR)
            .ok_or_else(|| eyre::eyre!("{BASELINE_SCHEMA_VAR} must name a schema"))?,
    )
    .wrap_err("read external baseline schema")?;
    let baseline: serde_json::Value =
        serde_json::from_slice(&baseline_bytes).wrap_err("parse external baseline schema")?;
    let candidate_bytes = std::fs::read(
        std::env::var_os(CANDIDATE_SCHEMA_VAR)
            .ok_or_else(|| eyre::eyre!("{CANDIDATE_SCHEMA_VAR} must name a schema"))?,
    )
    .wrap_err("read external candidate schema")?;
    let candidate: serde_json::Value =
        serde_json::from_slice(&candidate_bytes).wrap_err("parse external candidate schema")?;
    let defaults = test_util::helm_values::coalesce_chart_values(&chart, json!({}))?;
    let (compared, registered) = external_compared_chart(
        &chart,
        baseline,
        baseline_bytes,
        candidate,
        candidate_bytes,
        defaults,
    )?;
    let charts = vec![compared];
    let config = battery_config(&charts)?;
    let comparison = compare_charts(charts, &config)?;
    validate_external_comparison_for(&comparison, registered)?;
    eprintln!(
        "probes_checked={} flips={}",
        comparison.probes_checked,
        comparison.flips.len()
    );
    for flip in comparison.flips {
        eprintln!("ADJUDICATED {flip}");
    }
    Ok(())
}

/// Identifies `chart_dir` as a registered corpus chart when it resolves inside
/// the workspace's `testdata/charts` directory and matches `ChartId::CORPUS`.
fn registered_corpus_chart(chart_dir: &std::path::Path) -> Option<registry::ChartId> {
    let charts_root = test_util::workspace_testdata()
        .join("charts")
        .canonicalize()
        .ok()?;
    let canonical = chart_dir.canonicalize().ok()?;
    let relative = canonical.strip_prefix(&charts_root).ok()?;
    let relative = relative.to_str()?;
    let chart = registry::ChartId::from_relative_path(relative)?;
    registry::ChartId::CORPUS.contains(&chart).then_some(chart)
}

/// Builds the declared-types attribution harness from a registered artifact's
/// dump name, using the exact recipe that generates that artifact.
fn declared_types_annotation(dump_name: &str) -> Option<DeclaredTypesAnnotation> {
    chart_recipe(dump_name)
        .map(|recipe| DeclaredTypesAnnotation::new(generate::chart_dir(recipe.chart), recipe))
}

fn external_compared_chart(
    chart_dir: &std::path::Path,
    baseline: serde_json::Value,
    baseline_bytes: Vec<u8>,
    candidate: serde_json::Value,
    candidate_bytes: Vec<u8>,
    defaults: serde_json::Value,
) -> eyre::Result<(ComparedChart, Option<registry::ChartId>)> {
    let registered = registered_corpus_chart(chart_dir);
    let chart = chart_dir
        .to_str()
        .ok_or_eyre("external chart path must be UTF-8")?;
    let label = registered.map_or_else(
        || "external".to_string(),
        |id| id.relative_path().to_string(),
    );
    let annotation = registered.and_then(|id| {
        declared_types_annotation(&registry::ArtifactId::Chart(id).spec().dump_name)
    });
    Ok((
        ComparedChart {
            label,
            chart_relative_path: chart.to_string(),
            inputs: ChartInputs::Given {
                baseline,
                baseline_bytes,
                candidate,
                candidate_bytes,
                defaults,
            },
            annotation,
            replay: Replay::default(),
        },
        registered,
    ))
}

fn validate_external_comparison(comparison: &AcceptanceComparison) -> eyre::Result<()> {
    validate_external_comparison_for(comparison, None)
}

fn validate_external_comparison_for(
    comparison: &AcceptanceComparison,
    registered: Option<registry::ChartId>,
) -> eyre::Result<()> {
    comparison.validate_lint_completeness(true)?;
    for coverage in &comparison.coverage {
        validate_probe_coverage(coverage)?;
    }
    validate_adjudication_outcomes(
        "external",
        &comparison.screening_failures,
        &comparison.helm_adjudication,
        comparison.flips.len(),
        &AdjudicationPolicy::external(registered.is_some()),
    )?;
    Ok(())
}

#[test]
#[ignore = "maintenance: requires a complete Helm-ready corpus generation dump"]
fn corpus_dump_schemas_compile_on_two_mib_threads() -> eyre::Result<()> {
    let dump = candidate_dump_dir(std::env::var_os(CANDIDATE_DUMP_VAR))?;
    let manifest = std::fs::File::open(dump.join("manifest.json"))?;
    let manifest: helm_schema_test_support::manifest::Manifest =
        serde_json::from_reader(std::io::BufReader::new(manifest))?;
    let mut checked = 0;
    for artifact in registry::registry() {
        if artifact.id.kind() != registry::ArtifactKind::Chart {
            continue;
        }
        let key = artifact.id.key();
        let helm_ready = manifest
            .artifacts
            .iter()
            .find(|entry| entry.key == key)
            .and_then(|entry| entry.helm_ready.as_ref())
            .ok_or_else(|| eyre::eyre!("missing Helm-ready companion for {key}"))?;
        let shipped = dump.join(&helm_ready.schema.file);
        eyre::ensure!(
            std::fs::metadata(&shipped)?.len()
                <= u64::try_from(helm_schema::output::HELM_MAX_CHART_FILE_BYTES)?,
            "{key} exceeds the Helm chart file limit"
        );
        for path in [dump_artifact_path(&dump, &artifact), shipped] {
            eprintln!("compiling {}", path.display());
            std::thread::Builder::new()
                .stack_size(2 * 1024 * 1024)
                .spawn(move || -> eyre::Result<()> {
                    let bytes = std::fs::read(&path)
                        .wrap_err_with(|| format!("read {}", path.display()))?;
                    let schema: serde_json::Value = serde_json::from_slice(&bytes)
                        .wrap_err_with(|| format!("parse {}", path.display()))?;
                    jsonschema::validator_for(&schema)
                        .wrap_err_with(|| format!("compile {}", path.display()))?;
                    Ok(())
                })?
                .join()
                .map_err(|_| eyre::eyre!("corpus validator worker panicked"))??;
            checked += 1;
        }
    }
    eprintln!("schemas_compiled={checked}");
    Ok(())
}

#[test]
#[ignore = "maintenance: screens two complete corpus generation dumps"]
fn external_corpus_dumps_accept_the_same_probe_documents() -> eyre::Result<()> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const BASELINE_DUMP_VAR: &str = "SCHEMA_ACCEPTANCE_BASELINE_DUMP";
    let baseline = PathBuf::from(std::env::var_os(BASELINE_DUMP_VAR).ok_or_eyre(
        "SCHEMA_ACCEPTANCE_BASELINE_DUMP must name the producer dump of the baseline build",
    )?);
    let candidate = candidate_dump_dir(std::env::var_os(CANDIDATE_DUMP_VAR))?;
    let selected = std::env::var(CHART_VAR).ok();
    let mut charts = Vec::new();
    for artifact in registry::registry() {
        let chart = match artifact.id {
            registry::ArtifactId::Chart(chart) => chart.relative_path(),
            registry::ArtifactId::Lean(lean) => lean.chart(),
            registry::ArtifactId::Template(_)
            | registry::ArtifactId::FinalPolicy(_)
            | registry::ArtifactId::Authoring(_)
            | registry::ArtifactId::Ir(_) => continue,
        };
        if selected
            .as_deref()
            .is_some_and(|selected| selected != chart)
        {
            continue;
        }
        charts.push(external_dump_chart(
            &artifact, chart, &baseline, &candidate,
        )?);
    }
    let observed = Arc::new(AtomicUsize::new(0));
    let differences = Arc::new(AtomicUsize::new(0));
    let mut config = battery_config(&charts)?;
    eyre::ensure!(
        config.kubernetes.is_none(),
        "expected schema-only screening"
    );
    config.witnesses = Some(Arc::new({
        let observed = Arc::clone(&observed);
        let differences = Arc::clone(&differences);
        move |witness| {
            observed.fetch_add(1, Ordering::Relaxed);
            if witness.baseline_accepts != witness.candidate_accepts {
                differences.fetch_add(1, Ordering::Relaxed);
                eprintln!("different verdict for {}", witness.case());
            }
            Ok(())
        }
    }));
    let comparison = compare_charts(charts, &config)?;
    for coverage in &comparison.coverage {
        validate_probe_coverage(coverage)?;
    }
    eyre::ensure!(
        comparison.screening_failures.is_empty(),
        "screening failures: {}",
        comparison.screening_failures.join("\n")
    );
    let differences = differences.load(Ordering::Relaxed);
    eprintln!(
        "charts_checked={} probes_checked={} documents_judged={} verdict_differences={differences} screened_flips={}",
        comparison.coverage.len(),
        comparison.probes_checked,
        observed.load(Ordering::Relaxed),
        comparison.flips.len(),
    );
    for flip in &comparison.flips {
        eprintln!("screening flag {flip}");
    }
    sim_assert_eq!(have: differences, want: 0);
    Ok(())
}

fn external_dump_chart(
    artifact: &registry::ArtifactSpec,
    chart: &'static str,
    baseline: &std::path::Path,
    candidate: &std::path::Path,
) -> eyre::Result<ComparedChart> {
    let baseline_path = dump_artifact_path(baseline, artifact);
    let candidate_path = dump_artifact_path(candidate, artifact);
    let loaded_candidate = candidate_path.clone();
    let load = move || -> eyre::Result<LoadedInputs> {
        eprintln!("screening {chart} from {}", baseline_path.display());
        let baseline_bytes = std::fs::read(&baseline_path)
            .wrap_err_with(|| format!("read {}", baseline_path.display()))?;
        let candidate_bytes = std::fs::read(&loaded_candidate)
            .wrap_err_with(|| format!("read {}", loaded_candidate.display()))?;
        Ok(LoadedInputs {
            baseline: serde_json::from_slice(&baseline_bytes)
                .wrap_err_with(|| format!("parse {}", baseline_path.display()))?,
            candidate: serde_json::from_slice(&candidate_bytes)
                .wrap_err_with(|| format!("parse {}", loaded_candidate.display()))?,
            baseline_bytes,
            candidate_bytes,
            defaults: read_coalesced_defaults(chart)?,
        })
    };
    let inputs = if artifact.target == registry::ArtifactTarget::Internal {
        let LoadedInputs {
            baseline,
            candidate,
            baseline_bytes,
            candidate_bytes,
            defaults,
        } = load()?;
        ChartInputs::Given {
            baseline,
            candidate,
            baseline_bytes,
            candidate_bytes,
            defaults,
        }
    } else {
        ChartInputs::Artifact {
            load: Box::new(load),
            candidate_path,
        }
    };
    Ok(ComparedChart {
        label: artifact.id.key(),
        chart_relative_path: chart.to_owned(),
        inputs,
        annotation: None,
        replay: Replay::default(),
    })
}

fn dump_artifact_path(dump: &std::path::Path, artifact: &registry::ArtifactSpec) -> PathBuf {
    match artifact.target {
        registry::ArtifactTarget::Fixture(_) => dump.join(&artifact.dump_name),
        registry::ArtifactTarget::Internal => dump.join("internal").join(&artifact.dump_name),
    }
}

fn corpus_acceptance_flips() -> eyre::Result<(usize, usize, Vec<String>, Vec<ProbeCoverage>)> {
    let comparison = corpus_acceptance_comparison()?;
    comparison.validate_lint_completeness(comparison.helm_adjudication.enabled)?;
    Ok((
        comparison.charts_checked,
        comparison.probes_checked,
        comparison.flips,
        comparison.coverage,
    ))
}

fn corpus_acceptance_comparison() -> eyre::Result<AcceptanceComparison> {
    let baseline_ref = baseline_ref()?;
    let candidate_dump = candidate_dump_dir(std::env::var_os(CANDIDATE_DUMP_VAR))?;
    let fixture_dir = test_util::workspace_testdata().join("chart-corpus-schemas");
    let mut fixture_paths = std::fs::read_dir(&fixture_dir)
        .wrap_err_with(|| format!("read {}", fixture_dir.display()))?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    fixture_paths.sort();

    let mut charts = Vec::new();
    let chart_filter = std::env::var(CHART_VAR).ok();
    for fixture_path in fixture_paths {
        let Some(filename) = fixture_path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(chart) = filename.strip_suffix(".schema.json") else {
            continue;
        };
        if chart_filter
            .as_deref()
            .is_some_and(|filter| filter != chart)
        {
            continue;
        }
        charts.push(fixture_chart(
            chart.to_string(),
            chart,
            &baseline_ref,
            format!("testdata/chart-corpus-schemas/{filename}"),
            candidate_dump.join(format!("helm-schema.cli.chart-corpus.{chart}.schema.json")),
        ));
    }
    for chart in LEAN_FIXTURE_CHARTS {
        if chart_filter.is_some() {
            continue;
        }
        let filename = format!("{chart}.schema.json");
        charts.push(fixture_chart(
            format!("lean/{chart}"),
            chart,
            &baseline_ref,
            format!("testdata/emission-profile-schemas/lean/{filename}"),
            candidate_dump.join(format!(
                "helm-schema.emission-profile.lean.{chart}.schema.json"
            )),
        ));
    }
    let config = battery_config(&charts)?;
    let mut comparison = compare_charts(charts, &config)?;
    comparison.charts_checked = comparison.coverage.len();
    Ok(comparison)
}

/// The ordinary battery's chart: the committed fixture at `baseline_ref`
/// against the candidate dump's artifact, attributed to the declared-types
/// policy by the candidate's registry recipe, which this build generates.
fn fixture_chart(
    label: String,
    chart: &str,
    baseline_ref: &str,
    relative_path: String,
    candidate_path: PathBuf,
) -> ComparedChart {
    let annotation = candidate_path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(declared_types_annotation);
    let (baseline_ref, chart_name, candidate) = (
        baseline_ref.to_string(),
        chart.to_string(),
        candidate_path.clone(),
    );
    ComparedChart {
        label,
        chart_relative_path: chart.to_string(),
        inputs: ChartInputs::Artifact {
            load: Box::new(move || {
                let baseline_bytes = read_schema_bytes_at_ref(&baseline_ref, &relative_path)?;
                let mut baseline = serde_json::from_slice(&baseline_bytes)?;
                helm_schema_core::normalize_schema_pattern_dialects(&mut baseline);
                let candidate_bytes = std::fs::read(&candidate)
                    .wrap_err_with(|| format!("read {}", candidate.display()))?;
                let candidate_schema = serde_json::from_slice(&candidate_bytes)
                    .wrap_err_with(|| format!("parse {}", candidate.display()))?;
                Ok(LoadedInputs {
                    baseline,
                    baseline_bytes,
                    candidate: candidate_schema,
                    candidate_bytes,
                    defaults: read_coalesced_defaults(&chart_name)?,
                })
            }),
            candidate_path,
        },
        annotation,
        replay: Replay::default(),
    }
}

/// The battery's comparison configuration from its environment: live
/// adjudication against the pinned bundle under `ADJUDICATE_WITH_HELM`, the
/// context roster for exactly `charts`, and the host-sized pool.
fn battery_config(charts: &[ComparedChart]) -> eyre::Result<ComparisonConfig> {
    let selected = charts.iter().map(|chart| chart.label.clone()).collect();
    let contexts = std::env::var_os(lint_probes::CONTEXT_ROSTER_VAR)
        .map(|path| lint_probes::ImportedRoster::read(std::path::Path::new(&path), &selected))
        .transpose()?;
    // Custom resources are judged by the CRD schemas pinned beside the bundle.
    let kubernetes = if adjudicates_live() {
        let cache = std::env::var_os(K8S_CACHE_VAR).map_or_else(
            || test_util::workspace_testdata().join("provider-bundle/kubernetes-json-schema-cache"),
            PathBuf::from,
        );
        Some(OfflineKubernetesValidator::with_crd_catalog(
            &cache,
            &test_util::workspace_testdata().join("provider-bundle/crds-catalog-cache"),
            helm_adjudication::KUBERNETES_RELEASE,
        )?)
    } else {
        None
    };
    Ok(ComparisonConfig {
        kubernetes,
        contexts,
        pool: PoolLimits::from_env()?,
        witnesses: None,
        helm: None,
    })
}

/// Reads a schema fixture as an earlier commit recorded it.
///
/// An earlier commit may carry Go/RE2 pattern spellings that today's strict
/// `u`-mode regex check rejects outright.
/// The schema passes through the same exact respelling that provider
/// ingestion now applies, so it accepts the same values and still compiles.
/// Definition pointers keep the spelling recorded in the fixture.
fn read_schema_at_ref(reference: &str, relative_path: &str) -> eyre::Result<serde_json::Value> {
    let bytes = read_schema_bytes_at_ref(reference, relative_path)?;
    let mut schema = serde_json::from_slice(&bytes)
        .wrap_err_with(|| format!("parse {reference}:{relative_path}"))?;
    helm_schema_core::normalize_schema_pattern_dialects(&mut schema);
    Ok(schema)
}

fn read_schema_bytes_at_ref(reference: &str, relative_path: &str) -> eyre::Result<Vec<u8>> {
    acceptance_intake::read_baseline(reference, relative_path)
}

/// The producer dump the candidate schemas come from. Every mode requires it:
/// the committed fixtures are the candidate's own fallback, so comparing
/// against them screens a schema against itself and proves nothing.
fn candidate_dump_dir(value: Option<std::ffi::OsString>) -> eyre::Result<PathBuf> {
    value.map(PathBuf::from).ok_or_else(|| {
        eyre::eyre!(
            "{CANDIDATE_DUMP_VAR} must name the producer dump of the candidate build; the \
             committed fixtures are not a candidate"
        )
    })
}

#[test]
fn preservation_battery_requires_candidate_dump() {
    assert!(candidate_dump_dir(None).is_err());
    assert!(candidate_dump_dir(Some("/dump".into())).is_ok());
}

/// A loosening is matched only when every new or changed resource is decided
/// and its violations add nothing, counted with multiplicity, to the defaults
/// render's.
#[test]
fn loosenings_need_complete_evidence_beyond_the_defaults_render() -> eyre::Result<()> {
    let source = ScratchDir::new("schema_emission_profiles")?;
    std::fs::create_dir(source.path().join("templates"))?;
    std::fs::write(
        source.path().join("Chart.yaml"),
        indoc::indoc! {"
        apiVersion: v2
        name: oracle-evidence
        version: 0.1.0
    "},
    )?;
    std::fs::write(
        source.path().join("values.yaml"),
        indoc::indoc! {"
        extra: false
        copies: 1
        tag: a
    "},
    )?;
    std::fs::write(
        source.path().join("templates/resources.yaml"),
        indoc::indoc! {r#"
        {{- if .Values.extra }}
        apiVersion: example.test/v1
        kind: Unknown
        metadata:
          name: added
        ---
        {{- end }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: invalid
        data:
          token: true
        {{- range until (int .Values.copies) }}
        ---
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: copy
          labels:
            copies: "{{ $.Values.copies }}"
            tag: "{{ $.Values.tag }}"
        data:
          token: true
        {{- end }}
    "#},
    )?;
    let chart = PinnedHelmChart::prepare(helm_invocation::HelmRunner::shared()?, source.path())?;
    let cache =
        test_util::workspace_testdata().join("provider-bundle/kubernetes-json-schema-cache");
    let kubernetes =
        OfflineKubernetesValidator::new(&cache, helm_adjudication::KUBERNETES_RELEASE)?;
    // The baseline accepts the defaults `{}`, so its rejections are evidence.
    let accept_all = ProfileSchemas::compile(&json!({"maxProperties": 0}), &json!({}), json!({}))?;
    let mut coverage = HelmAdjudicationCoverage::default();

    // A changed resource carrying only the defaults' violation is matched.
    let inherited =
        adjudicate_round74_flip(&chart, &json!({"tag": "b"}), &accept_all, &kubernetes)?;
    sim_assert_eq!(have: inherited, want: HelmFlipVerdict::LooseningMatchedDefaultsViolations);
    coverage.record_verdict(inherited, "inherited".to_string(), None);
    validate_helm_adjudication_coverage(&coverage, &[], &[])?;

    // An added resource without a schema leaves the acceptance unproved, even
    // though the render's proven violations are all the defaults' own.
    let render = chart.adjudicate(&json!({"extra": true}))?;
    assert!(matches!(
        kubernetes.validate(
            helm_invocation::HelmRunner::shared()?,
            &render.rendered.stdout
        )?,
        KubernetesVerdict::Invalid(_)
    ));
    let added = adjudicate_round74_flip(&chart, &json!({"extra": true}), &accept_all, &kubernetes)?;
    sim_assert_eq!(
        have: added,
        want: HelmFlipVerdict::LooseningWithUncertainKubernetes(vec![
            "document 2: example.test/v1/Unknown added: pinned resource schema not found"
                .to_string(),
        ]),
    );
    let mut added_coverage = HelmAdjudicationCoverage::default();
    added_coverage.record_verdict(added, "added".to_string(), None);
    assert!(validate_helm_adjudication_coverage(&added_coverage, &[], &[]).is_err());

    // Two changed copies of one identity inherit the defaults' single violation once.
    sim_assert_eq!(
        have: adjudicate_round74_flip(&chart, &json!({"copies": 2}), &accept_all, &kubernetes)?,
        want: HelmFlipVerdict::CandidateAcceptsKubernetesRejects,
    );
    Ok(())
}

/// A false acceptance missing from the roster fails the final gate with a
/// preserved bundle, and that bundle alone reproduces the case: with the
/// original scratch deleted, rendering its chart copy with its values yields
/// the recorded render.
#[test]
fn an_unlisted_false_acceptance_reports_a_bundle_that_reproduces_it() -> eyre::Result<()> {
    let source = ScratchDir::new("schema_emission_profiles")?;
    std::fs::create_dir(source.path().join("templates"))?;
    std::fs::write(
        source.path().join("Chart.yaml"),
        indoc::indoc! {"
        apiVersion: v2
        name: preserved-evidence
        version: 0.1.0
    "},
    )?;
    std::fs::write(source.path().join("values.yaml"), "name: valid\n")?;
    std::fs::write(
        source.path().join("templates/configmap.yaml"),
        indoc::indoc! {"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: {{ .Values.name }}
    "},
    )?;
    let chart = PinnedHelmChart::prepare(helm_invocation::HelmRunner::shared()?, source.path())?;
    let cache =
        test_util::workspace_testdata().join("provider-bundle/kubernetes-json-schema-cache");
    let kubernetes =
        OfflineKubernetesValidator::new(&cache, helm_adjudication::KUBERNETES_RELEASE)?;
    let string_name = json!({"properties": {"name": {"type": "string"}}});
    let loosening = ProfileSchemas::compile(&string_name, &json!({}), json!({}))?;
    let (verdict, evidence) = adjudicate_flip(
        &chart,
        &json!({"name": true}),
        &loosening,
        &kubernetes,
        None,
    )?;
    sim_assert_eq!(have: verdict.clone(), want: HelmFlipVerdict::CandidateAcceptsKubernetesRejects);

    let mut coverage = HelmAdjudicationCoverage::default();
    coverage.record_verdict(
        verdict,
        "synthetic: name <- true".to_string(),
        Some(evidence.clone()),
    );
    let Err(error) = validate_helm_adjudication_coverage(&coverage, &[], &[]) else {
        eyre::bail!("an unlisted false acceptance passed the gate");
    };
    let scratch_root = test_util::scratch::root().canonicalize()?;
    let bundle = test_util::scratch::evidence_root()
        .join(evidence.canonicalize()?.strip_prefix(&scratch_root)?);
    eyre::ensure!(
        error
            .to_string()
            .contains(&format!("evidence={}", bundle.display())),
        "the gate does not report the preserved bundle {}: {error}",
        bundle.display()
    );

    // Delete the original scratch: the chart's evidence and its prepared trees.
    let original: serde_json::Value = serde_json::from_slice(&std::fs::read(
        evidence
            .parent()
            .ok_or_eyre("probe case has no parent")?
            .join("prepared.json"),
    )?)?;
    for name in ["render", "coalesce"] {
        let tree = original[name]
            .as_str()
            .ok_or_eyre("prepared.json names no tree")?;
        std::fs::remove_dir_all(tree)?;
    }
    std::fs::remove_dir_all(evidence.parent().ok_or_eyre("probe case has no parent")?)?;

    let prepared: serde_json::Value =
        serde_json::from_slice(&std::fs::read(bundle.join("prepared.json"))?)?;
    let render = prepared["render"]
        .as_str()
        .ok_or_eyre("bundle names no render chart")?;
    let kubernetes_version = prepared["kubernetes_version"]
        .as_str()
        .ok_or_eyre("bundle names no Kubernetes version")?;
    let runner = helm_invocation::HelmRunner::shared()?;
    let staged = runner.staging_dir()?;
    test_util::scratch::copy_tree(&bundle.join(render), &staged)?;
    let tree = runner.publish_tree(&staged)?;
    let rerun = ScratchDir::new("schema_emission_profiles")?;
    let values = std::fs::read(bundle.join("values.json"))?;
    runner.template(
        &helm_invocation::TemplateRequest {
            namespace: "default",
            chart: &tree,
            values: &values,
            kubernetes_version,
        },
        rerun.path(),
        "render",
        &helm_invocation::Cacheability::bypass("reproduce a preserved bundle".to_string()),
    )?;
    sim_assert_eq!(
        have: std::fs::read(rerun.path().join("render.yaml"))?,
        want: std::fs::read(bundle.join("render.yaml"))?
    );
    Ok(())
}

#[test]
fn exact_flip_adjudication_uses_coalesced_values_and_kubernetes_evidence() -> eyre::Result<()> {
    let source = ScratchDir::new("schema_emission_profiles")?;
    std::fs::create_dir(source.path().join("templates"))?;
    std::fs::write(
        source.path().join("Chart.yaml"),
        indoc::indoc! {"
        apiVersion: v2
        name: oracle-control
        version: 0.1.0
    "},
    )?;
    std::fs::write(
        source.path().join("values.yaml"),
        indoc::indoc! {"
        name: valid
        filled: true
    "},
    )?;
    std::fs::write(
        source.path().join("templates/configmap.yaml"),
        indoc::indoc! {"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: {{ .Values.name }}
    "},
    )?;
    let chart = PinnedHelmChart::prepare(helm_invocation::HelmRunner::shared()?, source.path())?;
    let cache =
        test_util::workspace_testdata().join("provider-bundle/kubernetes-json-schema-cache");
    let kubernetes =
        OfflineKubernetesValidator::new(&cache, helm_adjudication::KUBERNETES_RELEASE)?;
    let string_name = json!({"properties": {"name": {"type": "string"}}});
    let tightening = ProfileSchemas::compile(&json!({}), &string_name, json!({}))?;

    // Helm parses the manifest, but the rendered boolean violates Kubernetes metadata typing.
    sim_assert_eq!(
        have: adjudicate_round74_flip(&chart, &json!({"name": true}), &tightening, &kubernetes)?,
        want: HelmFlipVerdict::TighteningMatchedKubernetesRejection,
    );
    let loosening = ProfileSchemas::compile(&string_name, &json!({}), json!({}))?;
    sim_assert_eq!(
        have: adjudicate_round74_flip(&chart, &json!({"name": true}), &loosening, &kubernetes)?,
        want: HelmFlipVerdict::CandidateAcceptsKubernetesRejects,
    );

    // Actual chart defaults fill this key even when the screening document did not include it.
    let screened =
        ProfileSchemas::compile(&json!({"required": ["filled"]}), &json!({}), json!({}))?;
    sim_assert_eq!(
        have: adjudicate_round74_flip(&chart, &json!({}), &screened, &kubernetes)?,
        want: HelmFlipVerdict::Collapsed,
    );

    // Neither successful rendering nor a missing provider schema proves a tightening valid.
    let unjustified = ProfileSchemas::compile(&json!({}), &json!(false), json!({}))?;
    assert!(adjudicate_round74_flip(&chart, &json!({}), &unjustified, &kubernetes).is_err());
    let empty_cache = ScratchDir::new("schema_emission_profiles")?;
    let missing =
        OfflineKubernetesValidator::new(empty_cache.path(), helm_adjudication::KUBERNETES_RELEASE)?;
    assert!(
        adjudicate_round74_flip(&chart, &json!({"name": true}), &tightening, &missing).is_err()
    );

    // Rendering alone and complete Kubernetes validation remain distinguishable evidence.
    // The baseline accepts the defaults `{}`, so its rejections are evidence.
    let accept_all = ProfileSchemas::compile(&json!({"maxProperties": 0}), &json!({}), json!({}))?;
    sim_assert_eq!(
        have: adjudicate_round74_flip(&chart, &json!({}), &accept_all, &kubernetes)?,
        want: HelmFlipVerdict::LooseningMatchedKubernetesValidation,
    );
    // Defaults evidence from a different schema bundle cannot make an unknown control usable.
    for overlay in [json!({}), json!({"name": "changed"})] {
        let err = adjudicate_round74_flip(&chart, &overlay, &accept_all, &missing)
            .err()
            .ok_or_eyre("cached defaults concealed the missing provider bundle")?;
        assert!(
            err.to_string()
                .contains("unusable defaults Kubernetes control"),
            "{err:?}"
        );
    }

    // The actual probe aborts even though this chart's unmodified defaults render.
    let invalid_yaml = json!({"name": "["});
    sim_assert_eq!(
        have: adjudicate_round74_flip(&chart, &invalid_yaml, &unjustified, &kubernetes)?,
        want: HelmFlipVerdict::TighteningMatchedHelmAbort,
    );
    sim_assert_eq!(
        have: adjudicate_round74_flip(&chart, &invalid_yaml, &accept_all, &kubernetes)?,
        want: HelmFlipVerdict::CandidateAcceptsHelmAborts,
    );
    Ok(())
}

/// A baseline that rejects its own defaults rejects every probe the same
/// way, so its rejection is no evidence: the flip is judged on the candidate
/// alone, and a candidate acceptance Helm or Kubernetes rejects is a false
/// acceptance of the candidate rather than a loosening.
#[test]
fn a_baseline_rejecting_its_own_defaults_is_no_evidence() -> eyre::Result<()> {
    let source = ScratchDir::new("schema_emission_profiles")?;
    std::fs::create_dir(source.path().join("templates"))?;
    std::fs::write(
        source.path().join("Chart.yaml"),
        indoc::indoc! {"
        apiVersion: v2
        name: oracle-uninformative
        version: 0.1.0
    "},
    )?;
    std::fs::write(source.path().join("values.yaml"), "name: valid\n")?;
    std::fs::write(
        source.path().join("templates/configmap.yaml"),
        indoc::indoc! {"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: {{ .Values.name }}
    "},
    )?;
    let chart = PinnedHelmChart::prepare(helm_invocation::HelmRunner::shared()?, source.path())?;
    let cache =
        test_util::workspace_testdata().join("provider-bundle/kubernetes-json-schema-cache");
    let kubernetes =
        OfflineKubernetesValidator::new(&cache, helm_adjudication::KUBERNETES_RELEASE)?;
    let blanket = ProfileSchemas::compile(&json!({"required": ["unset"]}), &json!({}), json!({}))?;
    sim_assert_eq!(
        have: adjudicate_round74_flip(&chart, &json!({"name": "["}), &blanket, &kubernetes)?,
        want: HelmFlipVerdict::UninformativeBaselineFalseAcceptance(Rejection::HelmAborts),
    );
    sim_assert_eq!(
        have: adjudicate_round74_flip(&chart, &json!({"name": true}), &blanket, &kubernetes)?,
        want: HelmFlipVerdict::UninformativeBaselineFalseAcceptance(Rejection::KubernetesRejects),
    );
    sim_assert_eq!(
        have: adjudicate_round74_flip(&chart, &json!({"name": "changed"}), &blanket, &kubernetes)?,
        want: HelmFlipVerdict::LooseningMatchedKubernetesValidation,
    );
    // A baseline error beyond its defaults' own is evidence again.
    let informative = ProfileSchemas::compile(
        &json!({"required": ["unset"], "properties": {"name": {"type": "string"}}}),
        &json!({}),
        json!({}),
    )?;
    sim_assert_eq!(
        have: adjudicate_round74_flip(&chart, &json!({"name": true}), &informative, &kubernetes)?,
        want: HelmFlipVerdict::CandidateAcceptsKubernetesRejects,
    );
    Ok(())
}

/// A baseline rejecting its defaults for one missing property is no
/// evidence about a probe missing another: the missing property is part of
/// the violated assertion.
#[test]
fn a_different_missing_property_is_evidence_against_a_baseline_rejecting_its_defaults()
-> eyre::Result<()> {
    let source = ScratchDir::new("schema_emission_profiles")?;
    std::fs::create_dir(source.path().join("templates"))?;
    std::fs::write(
        source.path().join("Chart.yaml"),
        indoc::indoc! {"
        apiVersion: v2
        name: oracle-missing-property
        version: 0.1.0
    "},
    )?;
    std::fs::write(source.path().join("values.yaml"), "b: present\n")?;
    std::fs::write(
        source.path().join("templates/configmap.yaml"),
        indoc::indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: missing-property
        data:
          b: {{ required "b" .Values.b | quote }}
    "#},
    )?;
    let chart = PinnedHelmChart::prepare(helm_invocation::HelmRunner::shared()?, source.path())?;
    let cache =
        test_util::workspace_testdata().join("provider-bundle/kubernetes-json-schema-cache");
    let kubernetes =
        OfflineKubernetesValidator::new(&cache, helm_adjudication::KUBERNETES_RELEASE)?;
    // The baseline rejects the defaults for missing `a`, and the probe for missing `b`.
    let requires_both = ProfileSchemas::compile(
        &json!({"required": ["a", "b"]}),
        &json!({}),
        json!({"b": "present"}),
    )?;
    sim_assert_eq!(
        have: adjudicate_round74_flip(&chart, &json!({"a": "set", "b": null}), &requires_both, &kubernetes)?,
        want: HelmFlipVerdict::CandidateAcceptsHelmAborts,
    );
    Ok(())
}

/// A candidate rejecting a probe the baseline rejects too is a flip when it
/// rejects for a reason the baseline does not: a new false rejection must
/// not hide behind an old one. The same assertion placed elsewhere in the
/// candidate schema is no new reason.
#[test]
fn a_new_rejection_behind_a_baseline_rejection_is_adjudicated() -> eyre::Result<()> {
    let source = ScratchDir::new("schema_emission_profiles")?;
    std::fs::create_dir(source.path().join("templates"))?;
    std::fs::write(
        source.path().join("Chart.yaml"),
        indoc::indoc! {"
        apiVersion: v2
        name: oracle-hidden-rejection
        version: 0.1.0
    "},
    )?;
    std::fs::write(
        source.path().join("values.yaml"),
        indoc::indoc! {"
        a: x
        b: y
    "},
    )?;
    std::fs::write(
        source.path().join("templates/configmap.yaml"),
        indoc::indoc! {"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: hidden-rejection
        data:
          a: {{ .Values.a | quote }}
          b: {{ .Values.b | quote }}
    "},
    )?;
    let chart = PinnedHelmChart::prepare(helm_invocation::HelmRunner::shared()?, source.path())?;
    let cache =
        test_util::workspace_testdata().join("provider-bundle/kubernetes-json-schema-cache");
    let kubernetes =
        OfflineKubernetesValidator::new(&cache, helm_adjudication::KUBERNETES_RELEASE)?;
    let string_a = json!({"properties": {"a": {"type": "string"}}});
    // Helm renders `{a: 1, b: 1}`; both schemas reject it, the candidate also for `b`.
    let hidden = ProfileSchemas::compile(
        &string_a,
        &json!({"properties": {"a": {"type": "string"}, "b": {"type": "string"}}}),
        json!({"a": "x", "b": "y"}),
    )?;
    let probe = ProbeInstance::SparseOverride(json!({"a": 1, "b": 1}));
    assert!(hidden.screens_a_flip(&probe));
    assert!(
        adjudicate_round74_flip(&chart, &json!({"a": 1, "b": 1}), &hidden, &kubernetes).is_err(),
        "the candidate's new rejection of a document Helm renders is unmatched"
    );
    let moved = ProfileSchemas::compile(
        &string_a,
        &json!({"allOf": [true, string_a]}),
        json!({"a": "x", "b": "y"}),
    )?;
    assert!(!moved.screens_a_flip(&probe));
    sim_assert_eq!(
        have: adjudicate_round74_flip(&chart, &json!({"a": 1, "b": 1}), &moved, &kubernetes)?,
        want: HelmFlipVerdict::Collapsed,
    );
    Ok(())
}

#[test]
fn scalar_overrides_of_subchart_tables_are_adjudicated_by_helm_exit() -> eyre::Result<()> {
    let source = ScratchDir::new("schema_emission_profiles")?;
    let child = source.path().join("charts/child");
    std::fs::create_dir_all(source.path().join("templates"))?;
    std::fs::create_dir_all(child.join("templates"))?;
    std::fs::write(
        source.path().join("Chart.yaml"),
        indoc::indoc! {"
        apiVersion: v2
        name: parent
        version: 0.1.0
        dependencies:
          - name: child
            version: 0.1.0
    "},
    )?;
    std::fs::write(source.path().join("values.yaml"), "{}\n")?;
    std::fs::write(
        child.join("Chart.yaml"),
        indoc::indoc! {"
        apiVersion: v2
        name: child
        version: 0.1.0
    "},
    )?;
    std::fs::write(
        child.join("values.yaml"),
        indoc::indoc! {"
        settings:
          mode: a
        strict:
          mode: a
    "},
    )?;
    std::fs::write(
        child.join("templates/configmap.yaml"),
        indoc::indoc! {"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: child
        data:
          settings: {{ .Values.settings | toJson | quote }}
          strict: {{ .Values.strict.mode | quote }}
    "},
    )?;
    let chart = PinnedHelmChart::prepare(helm_invocation::HelmRunner::shared()?, source.path())?;
    let cache =
        test_util::workspace_testdata().join("provider-bundle/kubernetes-json-schema-cache");
    let kubernetes =
        OfflineKubernetesValidator::new(&cache, helm_adjudication::KUBERNETES_RELEASE)?;

    // A scalar subchart scope aborts coalescence: "type mismatch on child".
    let child_scope = json!({"properties": {"child": {"type": "object"}}});
    let scope_tightening = ProfileSchemas::compile(&json!({}), &child_scope, json!({}))?;
    sim_assert_eq!(
        have: adjudicate_round74_flip(&chart, &json!({"child": false}), &scope_tightening, &kubernetes)?,
        want: HelmFlipVerdict::TighteningMatchedHelmAbort,
    );
    let scope_loosening = ProfileSchemas::compile(&child_scope, &json!({}), json!({}))?;
    sim_assert_eq!(
        have: adjudicate_round74_flip(&chart, &json!({"child": false}), &scope_loosening, &kubernetes)?,
        want: HelmFlipVerdict::CandidateAcceptsHelmAborts,
    );

    // A scalar over a table inside the subchart only warns: Helm keeps the scalar and renders.
    let settings_table =
        json!({"properties": {"child": {"properties": {"settings": {"type": "object"}}}}});
    let settings_loosening = ProfileSchemas::compile(&settings_table, &json!({}), json!({}))?;
    sim_assert_eq!(
        have: adjudicate_round74_flip(
            &chart,
            &json!({"child": {"settings": false}}),
            &settings_loosening,
            &kubernetes,
        )?,
        want: HelmFlipVerdict::LooseningMatchedKubernetesValidation,
    );

    // After the same warning, the template itself aborts on field access through the scalar.
    let strict_table =
        json!({"properties": {"child": {"properties": {"strict": {"type": "object"}}}}});
    let strict_tightening = ProfileSchemas::compile(&json!({}), &strict_table, json!({}))?;
    sim_assert_eq!(
        have: adjudicate_round74_flip(
            &chart,
            &json!({"child": {"strict": false}}),
            &strict_tightening,
            &kubernetes,
        )?,
        want: HelmFlipVerdict::TighteningMatchedHelmAbort,
    );
    Ok(())
}

#[test]
fn kubernetes_verdicts_are_relative_to_the_defaults_render() -> eyre::Result<()> {
    let source = ScratchDir::new("schema_emission_profiles")?;
    std::fs::create_dir(source.path().join("templates"))?;
    std::fs::write(
        source.path().join("Chart.yaml"),
        indoc::indoc! {"
        apiVersion: v2
        name: defaults-violate
        version: 0.1.0
    "},
    )?;
    std::fs::write(
        source.path().join("values.yaml"),
        indoc::indoc! {"
        count: 1
        label: base
        size: small
        extra: false
    "},
    )?;
    // The defaults already render an integer ConfigMap value at /data/count.
    std::fs::write(
        source.path().join("templates/configmap.yaml"),
        indoc::indoc! {"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: defaults-violate
        data:
          count: {{ .Values.count }}
          label: {{ .Values.label | quote }}
          size: {{ .Values.size }}
    "},
    )?;
    // Sorted first, so enabling it moves the violating ConfigMap to another document.
    std::fs::write(
        source.path().join("templates/a-extra.yaml"),
        indoc::indoc! {"
        {{- if .Values.extra }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: a-extra
        {{- end }}
    "},
    )?;
    let chart = PinnedHelmChart::prepare(helm_invocation::HelmRunner::shared()?, source.path())?;
    let cache =
        test_util::workspace_testdata().join("provider-bundle/kubernetes-json-schema-cache");
    let kubernetes =
        OfflineKubernetesValidator::new(&cache, helm_adjudication::KUBERNETES_RELEASE)?;
    let base_label = json!({"properties": {"label": {"const": "base"}}});
    let loosening = ProfileSchemas::compile(&base_label, &json!({}), json!({}))?;

    // The probe renders only the defaults' own violation, wherever it lands.
    for overlay in [json!({"label": "x"}), json!({"label": "x", "extra": true})] {
        sim_assert_eq!(
            have: adjudicate_round74_flip(&chart, &overlay, &loosening, &kubernetes)?,
            want: HelmFlipVerdict::LooseningMatchedDefaultsViolations,
        );
    }
    // A probe adding its own violation at /data/size stays unmatched.
    sim_assert_eq!(
        have: adjudicate_round74_flip(&chart, &json!({"label": "x", "size": 3}), &loosening, &kubernetes)?,
        want: HelmFlipVerdict::CandidateAcceptsKubernetesRejects,
    );
    // A tightening needs a violation the defaults do not already render.
    let tightening = ProfileSchemas::compile(&json!({}), &base_label, json!({}))?;
    assert!(
        adjudicate_round74_flip(&chart, &json!({"label": "x"}), &tightening, &kubernetes).is_err()
    );
    sim_assert_eq!(
        have: adjudicate_round74_flip(&chart, &json!({"label": "x", "size": 3}), &tightening, &kubernetes)?,
        want: HelmFlipVerdict::TighteningMatchedKubernetesRejection,
    );
    Ok(())
}

#[test]
fn existing_configmap_name_tightenings_match_kubernetes_rejections() -> eyre::Result<()> {
    let chart_path = test_util::workspace_testdata().join("charts/oauth2-proxy");
    let chart = PinnedHelmChart::prepare(helm_invocation::HelmRunner::shared()?, &chart_path)?;
    let candidate = read_chart_schema_fixture("oauth2-proxy")?;
    let profiles = ProfileSchemas::compile(&json!({}), &candidate, json!({}))?;
    let cache =
        test_util::workspace_testdata().join("provider-bundle/kubernetes-json-schema-cache");
    let kubernetes =
        OfflineKubernetesValidator::new(&cache, helm_adjudication::KUBERNETES_RELEASE)?;

    // Each source value becomes a non-string ConfigMap volume name after Helm's YAML conversion.
    for name in [json!(true), json!(1.5), json!("3")] {
        sim_assert_eq!(
            have: adjudicate_round74_flip(
                &chart,
                &json!({"config": {"existingConfig": name}}),
                &profiles,
                &kubernetes,
            )?,
            want: HelmFlipVerdict::TighteningMatchedKubernetesRejection,
        );
    }
    sim_assert_eq!(
        have: adjudicate_round74_flip(
            &chart,
            &json!({"config": {"existingConfig": "valid-config"}}),
            &profiles,
            &kubernetes,
        )?,
        want: HelmFlipVerdict::Collapsed,
    );
    Ok(())
}

#[test]
#[ignore = "maintenance: requires LEGACY_LEAN_SCHEMA_DIR"]
fn middle_lean_transition_has_only_preregistered_tightenings() -> eyre::Result<()> {
    let _guard = test_util::builder().with_tracing(false).build()?;
    let baseline_dir =
        std::path::PathBuf::from(std::env::var(LEGACY_LEAN_SCHEMA_DIR_VAR).wrap_err_with(
            || format!("{LEGACY_LEAN_SCHEMA_DIR_VAR} must contain legacy lean schemas"),
        )?);
    let mut probes_checked = 0;
    let mut tightenings = Vec::new();
    let mut inverse = Vec::new();
    let adjudicate_live = adjudicates_live();
    if adjudicate_live {
        let output = std::process::Command::new("helm")
            .envs(test_util::scratch::temp_env()?)
            .args(["version", "--template", "{{.Version}}"])
            .output()
            .wrap_err("read Helm version for transition adjudication")?;
        eyre::ensure!(output.status.success(), "helm version failed");
        let version = String::from_utf8(output.stdout).wrap_err("decode Helm version")?;
        eyre::ensure!(
            version.trim() == "v4.2.3",
            "transition adjudication requires Helm v4.2.3, found {}",
            version.trim()
        );
    }

    for chart in LEAN_FIXTURE_CHARTS {
        let baseline_path = baseline_dir.join(format!("{chart}.schema.json"));
        let mut baseline: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&baseline_path)
                .wrap_err_with(|| format!("read {}", baseline_path.display()))?,
        )
        .wrap_err_with(|| format!("parse {}", baseline_path.display()))?;
        // Earlier lean fixtures may carry patterns the strict regex check rejects.
        helm_schema_core::normalize_schema_pattern_dialects(&mut baseline);
        let current = generate_profile_schema(chart, helm_schema::generation::SchemaProfile::Lean)?;
        let defaults = read_coalesced_defaults(chart)?;
        let transition = ProfileSchemas::compile(&baseline, &current, defaults.clone())?;
        for (probe_name, probe) in
            structural_probe_battery(chart, &defaults, &[&baseline, &current])?
        {
            probes_checked += 1;
            let (legacy, middle) = transition.verdicts(&probe);
            match (legacy, middle) {
                (true, false) => {
                    if adjudicate_live {
                        adjudicate_transition_tightening(chart, &probe_name, &probe, &defaults)?;
                    }
                    tightenings.push(format!("{chart}: {probe_name}"));
                }
                (false, true) => inverse.push(format!("{chart}: {probe_name}")),
                (false, false) | (true, true) => {}
            }
        }
    }

    eyre::ensure!(
        inverse.is_empty(),
        "middle lean unexpectedly loosens legacy lean:\n{}",
        inverse.join("\n")
    );
    eyre::ensure!(
        !tightenings.is_empty(),
        "middle lean produced no preregistered transition tightenings"
    );
    eprintln!(
        "probes_checked={probes_checked} tightenings={} inverse=0",
        tightenings.len()
    );
    for tightening in tightenings {
        eprintln!("TIGHTEN {tightening}");
    }
    Ok(())
}

fn adjudicate_transition_tightening(
    chart: &str,
    probe_name: &str,
    probe: &ProbeInstance,
    defaults: &serde_json::Value,
) -> eyre::Result<()> {
    let values = match probe.helm_values_file(HelmChartDir::stage(chart)?.path(), defaults)? {
        ProbeValuesFile::Reachable(values) | ProbeValuesFile::ReachableAs { values, .. } => values,
        ProbeValuesFile::Unreachable(reason) => {
            eprintln!("UNREACHABLE {chart}: {probe_name}: {reason}");
            return Ok(());
        }
    };
    let chart_path = test_util::workspace_testdata().join("charts").join(chart);
    let tempdir = ScratchDir::new("schema_emission_profiles")
        .wrap_err("create live adjudication directory")?;
    let values_path = tempdir.path().join("values.json");
    std::fs::write(&values_path, serde_json::to_vec(&values)?)
        .wrap_err("write live adjudication values")?;
    let rendered = std::process::Command::new("helm")
        .envs(test_util::scratch::temp_env()?)
        .args(["template", "step2-lean-transition"])
        .arg(chart_path)
        .arg("--skip-schema-validation")
        .arg("-f")
        .arg(values_path)
        .output()
        .wrap_err_with(|| format!("render {chart}: {probe_name}"))?;
    if !rendered.status.success() {
        eprintln!("HELM_REJECT {chart}: {probe_name}");
        return Ok(());
    }

    let manifest_path = tempdir.path().join("rendered.yaml");
    std::fs::write(&manifest_path, rendered.stdout).wrap_err("write rendered manifest")?;
    let provider = std::process::Command::new("kubeconform")
        .args(["-strict", "-kubernetes-version", "1.29.0"])
        .arg(manifest_path)
        .output()
        .wrap_err_with(|| format!("validate {chart}: {probe_name}"))?;
    eyre::ensure!(
        !provider.status.success(),
        "{chart}: {probe_name} renders and passes the provider; the middle-lean tightening is a false rejection"
    );
    eprintln!("PROVIDER_REJECT {chart}: {probe_name}");
    Ok(())
}

/// The nacos `ingress.apiVersion` witness chart and everything the
/// adjudication reads for it.
struct NacosWitness {
    _scratch: ScratchDir,
    defaults: serde_json::Value,
    profiles: ProfileSchemas,
    annotation: DeclaredTypesAnnotation,
    chart: PinnedHelmChart,
    kubernetes: OfflineKubernetesValidator,
}

/// A scratch copy of nacos in which the key is typed only by its declared
/// default. Helm's define precedence selects nacos' own
/// `common.capabilities.ingress.apiVersion`, a literal, so no template reads
/// `ingress.apiVersion`; the vendored mysql copy of that define is the one
/// Helm discards. The copy deletes exactly that discarded define, which
/// leaves every Helm render unchanged and lets this tree resolve the winning
/// helper. With `isolate_ports`, the copy also declares `service.ports` as
/// `{http: {port: 8080}}` instead of the two ports with `protocol: TCP`.
/// This isolates the ingress policy probe from Service port inference.
/// Helm renders the probes with either version of the defaults.
fn nacos_witness(isolate_ports: bool) -> eyre::Result<NacosWitness> {
    let scratch = ScratchDir::new("schema_emission_profiles")?;
    let chart_dir = scratch.path().join("nacos");
    test_util::scratch::copy_tree(
        &test_util::workspace_testdata().join("charts/nacos"),
        &chart_dir,
    )?;
    let helpers = chart_dir.join("charts/mysql/charts/common/templates/_capabilities.tpl");
    let discarded = indoc::indoc! {r#"
        {{- define "common.capabilities.ingress.apiVersion" -}}
        {{- if .Values.ingress -}}
        {{- if .Values.ingress.apiVersion -}}
        {{- .Values.ingress.apiVersion -}}
        {{- else if semverCompare "<1.14-0" (include "common.capabilities.kubeVersion" .) -}}
        {{- print "extensions/v1beta1" -}}
        {{- else if semverCompare "<1.19-0" (include "common.capabilities.kubeVersion" .) -}}
        {{- print "networking.k8s.io/v1beta1" -}}
        {{- else -}}
        {{- print "networking.k8s.io/v1" -}}
        {{- end }}
        {{- else if semverCompare "<1.14-0" (include "common.capabilities.kubeVersion" .) -}}
        {{- print "extensions/v1beta1" -}}
        {{- else if semverCompare "<1.19-0" (include "common.capabilities.kubeVersion" .) -}}
        {{- print "networking.k8s.io/v1beta1" -}}
        {{- else -}}
        {{- print "networking.k8s.io/v1" -}}
        {{- end -}}
        {{- end -}}
    "#};
    let source = std::fs::read_to_string(&helpers)?;
    eyre::ensure!(
        source.matches(discarded).count() == 1,
        "the discarded define is not in {}",
        helpers.display()
    );
    std::fs::write(&helpers, source.replace(discarded, ""))?;
    if isolate_ports {
        let values = chart_dir.join("values.yaml");
        let mut lines: Vec<String> = std::fs::read_to_string(&values)?
            .lines()
            .map(str::to_string)
            .collect();
        // The `http` port's protocol, then the whole `server` port.
        let mut from = 0;
        for removed in [
            "      protocol: TCP  # Service port protocol for client-a port.",
            "    server:",
            "      port: 8848",
            "      protocol: TCP",
        ] {
            let index = lines
                .iter()
                .skip(from)
                .position(|line| line == removed)
                .ok_or_else(|| eyre::eyre!("nacos values.yaml has no line {removed:?}"))?;
            lines.remove(from + index);
            from += index;
        }
        std::fs::write(&values, lines.join("\n") + "\n")?;
    }

    let recipe = chart_recipe("helm-schema.cli.chart-corpus.nacos.schema.json")
        .ok_or_eyre("the registry has no nacos corpus recipe")?;
    let candidate = generate::session_schema(
        &helm_schema::AnalysisSession::new(generate::generate_options_at(&chart_dir, &recipe)),
        &recipe,
    )?;
    let defaults = test_util::helm_values::coalesce_chart_values(&chart_dir, json!({}))?;
    let profiles = ProfileSchemas::compile(
        &read_chart_schema_fixture("nacos")?,
        &candidate,
        defaults.clone(),
    )?;
    let annotation = DeclaredTypesAnnotation::new(chart_dir.clone(), recipe);
    let chart = PinnedHelmChart::prepare(helm_invocation::HelmRunner::shared()?, &chart_dir)?;
    let kubernetes = OfflineKubernetesValidator::with_crd_catalog(
        &test_util::workspace_testdata().join("provider-bundle/kubernetes-json-schema-cache"),
        &test_util::workspace_testdata().join("provider-bundle/crds-catalog-cache"),
        helm_adjudication::KUBERNETES_RELEASE,
    )?;
    Ok(NacosWitness {
        _scratch: scratch,
        defaults,
        profiles,
        annotation,
        chart,
        kubernetes,
    })
}

/// Adjudicates `ingress.apiVersion <- value` on `witness`, and attributes
/// the Helm-coalesced document directly.
fn nacos_cell(
    witness: &NacosWitness,
    value: &serde_json::Value,
) -> eyre::Result<(Result<HelmFlipVerdict, bool>, Result<(), String>)> {
    let overlay = json!({"ingress": {"apiVersion": value}});
    let verdict = adjudicate_flip(
        &witness.chart,
        &overlay,
        &witness.profiles,
        &witness.kubernetes,
        Some(&witness.annotation),
    )
    .map(|(verdict, _)| verdict)
    .map_err(|error| {
        error
            .to_string()
            .starts_with("tightening rejects a document")
    });
    let probe = witness.chart.adjudicate(&overlay)?;
    let attribution = attribute_to_declared_types(
        Some(&witness.annotation),
        probe.values.as_ref(),
        &witness.profiles,
    );
    Ok((verdict, attribution))
}

/// Nacos never consumes its declared ingress API version in template execution.
#[test]
fn nacos_ingress_api_version_is_ineligible_for_declared_type_attribution() -> eyre::Result<()> {
    let witness = nacos_witness(true)?;
    let regenerated = witness
        .annotation
        .prepared()
        .map_err(|error| eyre::eyre!(error))?;
    sim_assert_eq!(
        have: (
            witness.profiles.document_verdicts(&witness.defaults),
            regenerated.asserted.validator.is_valid(&witness.defaults),
            regenerated.annotated.is_valid(&witness.defaults),
        ),
        want: ((true, true), true, true)
    );
    let mut cells = Vec::new();
    for value in [
        json!(false),
        json!(true),
        json!(7),
        json!(1.5),
        json!([]),
        json!([{}]),
        json!({}),
        json!({"unknown": "member"}),
    ] {
        cells.push(nacos_cell(&witness, &value)?);
    }
    assert!(cells.iter().all(|(verdict, attribution)| {
        !matches!(
            verdict,
            Ok(HelmFlipVerdict::TighteningMatchedDeclaredTypesPolicy)
        ) && attribution.is_err()
    }));
    Ok(())
}

/// Attribution requires the entire Helm document to satisfy the independent
/// policy as well as the annotate regeneration.
#[test]
fn nacos_ingress_api_version_rejection_is_declined_while_an_unrelated_rejection_remains()
-> eyre::Result<()> {
    let witness = nacos_witness(false)?;
    let overlay = json!({"ingress": {"apiVersion": 7}, "service": {"type": "NodePort"}});
    let probe = witness.chart.adjudicate(&overlay)?;
    eyre::ensure!(probe.rendered.success(), "Helm must render the control");
    let values = probe
        .values
        .as_ref()
        .ok_or_eyre("coalesced control values")?;
    let regenerated = witness
        .annotation
        .prepared()
        .map_err(|error| eyre::eyre!(error))?;
    assert!(regenerated.annotated.is_valid(values.as_json()));

    let cluster_ip_only = json!({"properties": {"service": {"properties": {
        "type": {"const": "ClusterIP"}
    }}}});
    let constrained = ProfileSchemas::compile_with_candidate_constraint(
        &read_chart_schema_fixture("nacos")?,
        witness.profiles.candidate_schema(),
        witness.defaults.clone(),
        Some(&cluster_ip_only),
    )?;
    sim_assert_eq!(
        have: constrained.document_verdicts(&witness.defaults),
        want: (true, true)
    );
    assert!(!constrained.document_verdicts(values.as_json()).1);
    sim_assert_eq!(
        have: attribute_to_declared_types(Some(&witness.annotation), Some(values), &constrained),
        want: Err("the annotate regeneration rejects it".to_string())
    );
    let outcome = adjudicate_flip(
        &witness.chart,
        &overlay,
        &constrained,
        &witness.kubernetes,
        Some(&witness.annotation),
    );
    let error = outcome
        .err()
        .ok_or_eyre("expected an unattributed rejection")?;
    sim_assert_eq!(have: FailureKind::of(&error), want: FailureKind::UnattributedRejection);
    Ok(())
}

/// One attribution control: the baseline, the constraint the chart's
/// generation carries under both policies (`None`: the chart as generated),
/// the judged document, and the expected attribution.
type AttributionCell = (
    serde_json::Value,
    Option<serde_json::Value>,
    serde_json::Value,
    Result<(), &'static str>,
);

/// Checks exact opaque uses, unrelated constraints, and numeric pointer tokens.
///
/// The annotate regeneration must accept the entire document, including the
/// candidate's additional schema constraint. The baseline's reasons do not
/// affect attribution. Numeric tokens can name object members or array indices.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "the complete fixture scenario is clearest as one contiguous test"
)]
fn declared_types_attribution_requires_an_active_opaque_type_rejection() -> eyre::Result<()> {
    let source = ScratchDir::new("schema_emission_profiles")?;
    std::fs::create_dir(source.path().join("templates"))?;
    std::fs::write(
        source.path().join("Chart.yaml"),
        indoc::indoc! {"
            apiVersion: v2
            name: declared-types
            version: 0.1.0
        "},
    )?;
    std::fs::write(
        source.path().join("values.yaml"),
        indoc::indoc! {r#"
            settings:
              enabled: true
              payload: ""
              size: 3
              "1": ""
              list: [""]
        "#},
    )?;
    std::fs::write(
        source.path().join("templates/configmap.yaml"),
        indoc::indoc! {r#"
            {{ $_ := .Values }}
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: declared-types
            data:
              enabled: {{ .Values.settings.enabled | quote }}
              text: |
                {{ if .Values.settings.enabled }}
                payload={{ .Values.settings.payload }}
                number={{ index .Values.settings "1" }}
                list={{ .Values.settings.list }}
                {{ end }}
            ---
            apiVersion: example.com/v1
            kind: Widget
            metadata:
              name: declared-types
            spec:
              size: {{ .Values.settings.size }}
        "#},
    )?;
    let recipe = registry::ChartRecipe::corpus(
        "declared-types",
        helm_schema::generation::SchemaProfile::Full,
    );
    let assert_schema = generate::session_schema(
        &helm_schema::AnalysisSession::new(generate::generate_options_at(source.path(), &recipe)),
        &recipe,
    )?;
    let defaults = test_util::helm_values::coalesce_chart_values(source.path(), json!({}))?;
    let chart = PinnedHelmChart::prepare(helm_invocation::HelmRunner::shared()?, source.path())?;
    // Keep the oracle decidable without giving the generator a schema for the Widget sink.
    let catalog = ScratchDir::new("declared-types-oracle")?;
    let group = catalog
        .path()
        .join(helm_schema_k8s::cache::default_source_id())
        .join("example.com");
    std::fs::create_dir_all(&group)?;
    std::fs::write(
        catalog
            .path()
            .join(helm_schema_k8s::cache::LAYOUT_MARKER_FILENAME),
        format!("{}\n", helm_schema_k8s::cache::CACHE_LAYOUT_VERSION),
    )?;
    std::fs::write(
        group.join("widget_v1.json"),
        serde_json::to_vec(&json!({
            "type": "object", "properties": {"spec": {"type": "object", "properties": {"size": {}}}}
        }))?,
    )?;
    let kubernetes = OfflineKubernetesValidator::with_crd_catalog(
        &test_util::workspace_testdata().join("provider-bundle/kubernetes-json-schema-cache"),
        catalog.path(),
        helm_adjudication::KUBERNETES_RELEASE,
    )?;
    let draft7 = "http://json-schema.org/draft-07/schema#";
    let draft2020 = "https://json-schema.org/draft/2020-12/schema";
    // `schema` at `settings.<member>`, with its definitions at the root.
    let at_settings =
        |dialect: &str, member: &str, schema: serde_json::Value, defs: serde_json::Value| {
            json!({
                "$schema": dialect,
                "$defs": defs,
                "properties": {"settings": {"properties": {member: schema}}},
            })
        };
    let forbidden_name =
        |name: &str| json!({"propertyNames": {"if": {"const": name}, "then": false}});
    let only_member = |name: &str| json!({"properties": {name: {}}, "additionalProperties": false});
    let tuple = |items: usize| json!({"items": vec![json!({}); items], "additionalItems": false});
    let at_least_two = |kind: &str| json!({"contains": {"type": kind}, "minContains": 2});
    let not_integer = |name: &str| {
        (
            json!({"not": {"$ref": format!("#/$defs/{name}")}}),
            json!({name: {"type": "integer"}}),
        )
    };
    let settings = |member: &str, value: serde_json::Value| {
        let mut document = json!({
            "settings": {"enabled": true, "size": 3, "payload": 7, "1": "", "list": [""]},
        });
        document["settings"][member] = value;
        document
    };
    let payload = |value: serde_json::Value| settings("payload", value);

    // (baseline, constraint the chart's generation carries under both
    // policies, document, attribution). A `None` constraint uses the generated schema alone.
    // Every document renders in Helm.
    let (renamed_baseline, renamed_baseline_defs) = not_integer("a");
    let (renamed_chart, renamed_chart_defs) = not_integer("b");
    let cells: Vec<AttributionCell> = vec![
        // The opaque text use supplies the only type assertion.
        (json!({}), None, payload(json!(7)), Ok(())),
        // The declared default `"1"` is an object member although its
        // JSON-pointer token is numeric.
        (
            json!({}),
            None,
            {
                let mut document = settings("1", json!(7));
                document["settings"]["payload"] = json!("");
                document
            },
            Ok(()),
        ),
        // The Widget renders the string size, which both generated policies accept.
        // The candidate rejects only the opaque payload.
        (json!({}), None, settings("size", json!("x")), Ok(())),
        // The annotate regeneration rejects an unrelated value: the closed
        // root rejects `undeclared`.
        (
            json!({}),
            None,
            {
                let mut document = payload(json!(7));
                document["undeclared"] = json!(1);
                document
            },
            Err("the annotate regeneration rejects it"),
        ),
        // The baseline rejects too, for its own `size: boolean`; the
        // candidate's rejection is still the policy's alone.
        (
            json!({"properties": {"settings": {"properties": {"size": {"type": "boolean"}}}}}),
            None,
            payload(json!(7)),
            Ok(()),
        ),
        // The baseline rejects `size` while the candidate rejects only the payload member.
        (
            json!({"properties": {"settings": {"properties": {"size": {"type": "boolean"}}}}}),
            None,
            settings("size", json!("x")),
            Ok(()),
        ),
        // Both reject: the baseline's closed root admits only `undeclared`,
        // the annotate regeneration's rejects it.
        (
            json!({"properties": {"undeclared": {}}, "additionalProperties": false}),
            None,
            {
                let mut document = payload(json!(7));
                document["undeclared"] = json!(1);
                document
            },
            Err("the annotate regeneration rejects it"),
        ),
        // Sol's names: the baseline forbids `a`, the chart `b`.
        (
            at_settings(draft7, "members", forbidden_name("a"), json!({})),
            Some(at_settings(
                draft7,
                "members",
                forbidden_name("b"),
                json!({}),
            )),
            settings("members", json!({"a": 1, "b": 1})),
            Err("the annotate regeneration rejects it"),
        ),
        (
            at_settings(draft7, "members", forbidden_name("a"), json!({})),
            Some(at_settings(
                draft7,
                "members",
                forbidden_name("b"),
                json!({}),
            )),
            settings("members", json!({"b": 1})),
            Err("the annotate regeneration rejects it"),
        ),
        // The two closed objects: the baseline admits only `a`, the chart
        // only `b`.
        (
            at_settings(draft7, "members", only_member("a"), json!({})),
            Some(at_settings(draft7, "members", only_member("b"), json!({}))),
            settings("members", json!({"a": 1, "b": 1})),
            Err("the annotate regeneration rejects it"),
        ),
        (
            at_settings(draft7, "members", only_member("a"), json!({})),
            Some(at_settings(draft7, "members", only_member("b"), json!({}))),
            settings("members", json!({"a": 1})),
            Err("the annotate regeneration rejects it"),
        ),
        // Astra's items: the baseline admits two tuple items, the chart one.
        (
            at_settings(draft7, "extra", tuple(2), json!({})),
            Some(at_settings(draft7, "extra", tuple(1), json!({}))),
            settings("extra", json!([1, 2, 3])),
            Err("the annotate regeneration rejects it"),
        ),
        (
            at_settings(draft7, "extra", tuple(2), json!({})),
            Some(at_settings(draft7, "extra", tuple(1), json!({}))),
            settings("extra", json!([1, 2])),
            Err("the annotate regeneration rejects it"),
        ),
        // `minContains` (2020-12): two integers against two strings.
        (
            at_settings(draft2020, "extra", at_least_two("integer"), json!({})),
            Some(at_settings(
                draft2020,
                "extra",
                at_least_two("string"),
                json!({}),
            )),
            settings("extra", json!([1, "x"])),
            Err("the annotate regeneration rejects it"),
        ),
        (
            at_settings(draft2020, "extra", at_least_two("integer"), json!({})),
            Some(at_settings(
                draft2020,
                "extra",
                at_least_two("string"),
                json!({}),
            )),
            settings("extra", json!([1, 2])),
            Err("the annotate regeneration rejects it"),
        ),
        (
            at_settings(draft2020, "extra", at_least_two("integer"), json!({})),
            Some(at_settings(
                draft2020,
                "extra",
                at_least_two("string"),
                json!({}),
            )),
            settings("extra", json!(["x", "y"])),
            Ok(()),
        ),
        // One `not` through renamed definitions: nothing is compared, so the
        // rename changes nothing.
        (
            at_settings(
                draft7,
                "extra",
                renamed_baseline.clone(),
                renamed_baseline_defs.clone(),
            ),
            Some(at_settings(
                draft7,
                "extra",
                renamed_chart.clone(),
                renamed_chart_defs.clone(),
            )),
            settings("extra", json!("s")),
            Ok(()),
        ),
        (
            at_settings(draft7, "extra", renamed_baseline, renamed_baseline_defs),
            Some(at_settings(
                draft7,
                "extra",
                renamed_chart,
                renamed_chart_defs,
            )),
            settings("extra", json!(1)),
            Err("the annotate regeneration rejects it"),
        ),
    ];
    let annotation = DeclaredTypesAnnotation::new(source.path().to_path_buf(), recipe);
    let profiles = ProfileSchemas::compile(&json!({}), &assert_schema, defaults.clone())?;
    let mut dormant = payload(json!(7));
    dormant["settings"]["enabled"] = json!(false);
    sim_assert_eq!(
        have: declared_types_attribution(&annotation, &profiles, &dormant),
        want: Err("the candidate accepts it".to_owned())
    );
    let mut opaque_list = settings("list", json!([7]));
    opaque_list["settings"]["payload"] = json!("");
    sim_assert_eq!(
        have: declared_types_attribution(&annotation, &profiles, &opaque_list),
        want: Err("the candidate accepts it".to_owned())
    );
    let mut attributions = Vec::new();
    let mut adjudications = Vec::new();
    for (baseline, constraint, document, _) in &cells {
        let profiles = ProfileSchemas::compile_with_candidate_constraint(
            baseline,
            &assert_schema,
            defaults.clone(),
            constraint.as_ref(),
        )?;
        attributions.push(declared_types_attribution(&annotation, &profiles, document));
        adjudications.push(
            adjudicate_flip(&chart, document, &profiles, &kubernetes, Some(&annotation))
                .map(|(verdict, _)| verdict)
                .map_err(|error| {
                    error
                        .to_string()
                        .starts_with("tightening rejects a document")
                }),
        );
    }
    sim_assert_eq!(
        have: attributions,
        want: cells
            .iter()
            .map(|(_, _, _, attribution)| attribution.map_err(str::to_string))
            .collect::<Vec<_>>()
    );
    sim_assert_eq!(
        have: adjudications,
        want: cells
            .iter()
            .map(|(_, _, _, attribution)| match attribution {
                Ok(()) => Ok(HelmFlipVerdict::TighteningMatchedDeclaredTypesPolicy),
                Err(_) => Err(true),
            })
            .collect::<Vec<_>>()
    );
    Ok(())
}

#[test]
fn mixed_dialect_candidate_preserves_tuple_bounds_and_local_references() -> eyre::Result<()> {
    let tuple = json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "$ref": "#/definitions/list",
        "definitions": {"list": {
            "type": "array",
            "items": [{"type": "string"}, {"type": "string"}],
            "additionalItems": false
        }},
    });
    let contains = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$ref": "#/definitions/list",
        "definitions": {"list": {
            "contains": {"type": "string"},
            "minContains": 2
        }},
    });
    let profiles = ProfileSchemas::compile_with_candidate_constraint(
        &tuple,
        &tuple,
        json!([]),
        Some(&contains),
    )?;
    for (document, expected, keywords) in [
        (json!(["x"]), (true, false), vec!["contains"]),
        (json!(["x", "y"]), (true, true), vec![]),
        (
            json!(["x", "y", "z"]),
            (false, false),
            vec!["additionalItems"],
        ),
        (json!(["x", 1]), (false, false), vec!["type", "contains"]),
    ] {
        sim_assert_eq!(have: profiles.document_verdicts(&document), want: expected);
        let (_, errors) = profiles.errors(&document);
        sim_assert_eq!(
            have: errors.iter().map(|error| error.keyword.as_str()).collect::<Vec<_>>(),
            want: keywords
        );
    }
    Ok(())
}

/// Whether a rejection is a declaration's is read from the generation, not
/// from the Helm-coalesced defaults. The attribution regenerates the chart
/// under both policies and requires the candidate to be the assert
/// regeneration. A value `import-values` supplies (`settings.unread: 7`, the
/// parent declares `settings: {enabled: false}`) is no declaration, so a
/// candidate typing it `integer` is not the chart's generation. Helm 4.2.3
/// renders just the parent when `kidEnabled` is false, so the pruned child's
/// unread declaration supplies no consumption on which to assert its type.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "the complete fixture scenario is clearest as one contiguous test"
)]
fn declared_types_attribution_reads_declarations_from_the_generation() -> eyre::Result<()> {
    let write = |path: std::path::PathBuf, contents: &str| -> eyre::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, contents)?;
        Ok(())
    };
    let config_map = |name: &str, data: &str| {
        indoc::formatdoc! {"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: {name}
            data:
              {data}
        "}
    };
    let scratch = ScratchDir::new("schema_emission_profiles")?;
    let imported = scratch.path().join("imported");
    write(
        imported.join("Chart.yaml"),
        indoc::indoc! {"
            apiVersion: v2
            name: parent
            version: 0.1.0
            dependencies:
              - name: child
                version: 0.1.0
                import-values:
                  - child: exported
                    parent: settings
        "},
    )?;
    write(
        imported.join("values.yaml"),
        indoc::indoc! {"
            settings:
              enabled: false
        "},
    )?;
    write(
        imported.join("templates/cm.yaml"),
        &config_map("parent", "enabled: {{ .Values.settings.enabled | quote }}"),
    )?;
    write(
        imported.join("charts/child/Chart.yaml"),
        indoc::indoc! {"
            apiVersion: v2
            name: child
            version: 0.1.0
        "},
    )?;
    write(
        imported.join("charts/child/values.yaml"),
        indoc::indoc! {"
            exported:
              unread: 7
        "},
    )?;
    write(
        imported.join("charts/child/templates/cm.yaml"),
        &config_map("child", "k: v"),
    )?;
    let pruned = scratch.path().join("pruned");
    write(
        pruned.join("Chart.yaml"),
        indoc::indoc! {"
            apiVersion: v2
            name: parent
            version: 0.1.0
            dependencies:
              - name: child
                version: 0.1.0
                alias: kid
                condition: kidEnabled
        "},
    )?;
    write(pruned.join("values.yaml"), "kidEnabled: false\n")?;
    write(
        pruned.join("templates/cm.yaml"),
        &config_map("parent", "on: {{ .Values.kidEnabled | quote }}"),
    )?;
    write(
        pruned.join("charts/child/Chart.yaml"),
        indoc::indoc! {"
            apiVersion: v2
            name: child
            version: 0.1.0
        "},
    )?;
    write(
        pruned.join("charts/child/values.yaml"),
        indoc::indoc! {r#"
            enabled: false
            unread: ""
        "#},
    )?;
    write(
        pruned.join("charts/child/templates/cm.yaml"),
        &config_map("child", "enabled: {{ .Values.enabled | quote }}"),
    )?;
    let recipe = |chart: &'static str| {
        registry::ChartRecipe::corpus(chart, helm_schema::generation::SchemaProfile::Full)
    };

    // Helm coalesces `import-values` into the parent's settings and prunes
    // the disabled `kid` together with its declared defaults.
    let imported_defaults = test_util::helm_values::coalesce_chart_values(&imported, json!({}))?;
    let pruned_defaults = test_util::helm_values::coalesce_chart_values(&pruned, json!({}))?;
    sim_assert_eq!(
        have: (&imported_defaults["settings"], pruned_defaults.get("kid")),
        want: (&json!({"enabled": false, "unread": 7}), None)
    );

    // A candidate typing the imported value as its coalesced type.
    let integer_unread =
        json!({"properties": {"settings": {"properties": {"unread": {"type": "integer"}}}}});
    let imported_profiles =
        ProfileSchemas::compile(&json!({}), &integer_unread, imported_defaults)?;
    let imported_annotation = DeclaredTypesAnnotation::new(imported.clone(), recipe("imported"));
    // Helm renders both documents (rework4/helm-r14.log).
    let imported_document = json!({
        "child": {"exported": {"unread": 7}, "global": {}},
        "settings": {"enabled": false, "unread": "x"},
    });

    let pruned_candidate = generate::session_schema(
        &helm_schema::AnalysisSession::new(generate::generate_options_at(
            &pruned,
            &recipe("pruned"),
        )),
        &recipe("pruned"),
    )?;
    let pruned_profiles = ProfileSchemas::compile(&json!({}), &pruned_candidate, pruned_defaults)?;
    let pruned_annotation = DeclaredTypesAnnotation::new(pruned.clone(), recipe("pruned"));
    let pruned_document = json!({"kid": {"unread": 7}, "kidEnabled": false});

    sim_assert_eq!(
        have: vec![
            declared_types_attribution(&imported_annotation, &imported_profiles, &imported_document),
            declared_types_attribution(&pruned_annotation, &pruned_profiles, &pruned_document),
        ],
        want: vec![
            Err("the candidate is not the assert regeneration".to_string()),
            Err("the candidate accepts it".to_string()),
        ]
    );
    Ok(())
}
