//! Every external comparison must enforce the lint screening boundary.

use color_eyre::eyre::{self, OptionExt as _};
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use test_util::prelude::sim_assert_eq;
use test_util::scratch::ScratchDir;

fn external_chart() -> eyre::Result<ScratchDir> {
    let chart = ScratchDir::new("external-lint-completeness")?;
    fs::write(
        chart.path().join("Chart.yaml"),
        indoc::indoc! {"
        apiVersion: v2
        name: external-control
        version: 1.0.0
    "},
    )?;
    fs::write(chart.path().join("values.yaml"), "enabled: false\n")?;
    fs::create_dir(chart.path().join("templates"))?;
    Ok(chart)
}

fn screen_external(
    chart: &ScratchDir,
    roster: Option<&super::lint_probes::ImportedRoster>,
) -> eyre::Result<super::ScreenedChart> {
    let path = chart
        .path()
        .to_str()
        .ok_or_eyre("chart path is not UTF-8")?;
    let (screened, _) = super::screen_chart(
        super::ComparedChart {
            label: "external".into(),
            chart_relative_path: path.into(),
            inputs: super::ChartInputs::Given {
                baseline: json!({}),
                baseline_bytes: b"{}".to_vec(),
                candidate: json!({}),
                candidate_bytes: b"{}".to_vec(),
                defaults: json!({"enabled":false}),
            },
            annotation: None,
            replay: helm_schema_test_support::acceptance::Replay::default(),
        },
        false,
        roster,
    )?;
    Ok(screened)
}

fn external_comparison(
    screened: super::ScreenedChart,
) -> eyre::Result<super::AcceptanceComparison> {
    super::fold_results(
        vec![(
            (0, 0),
            super::AcceptanceResult::Chart(Ok(Box::new(screened))),
        )],
        false,
    )
}

#[test]
fn external_pair_rejects_stale_chart_context_instead_of_certifying_zero_lint_documents()
-> eyre::Result<()> {
    let chart = external_chart()?;
    let schemas = super::LintSchemas::compile(&json!({}), &json!({}), None)?;
    let row = super::lint_probes::ContextRow {
        id: "external-stale-control".into(),
        chart: "external".into(),
        overlay: json!({}),
        transport: "values-file".into(),
        kubernetes_version: "1.29.0".into(),
        chart_sha256: "stale-chart-hash".into(),
        baseline_sha256: schemas.baseline_sha256.clone(),
        candidate_sha256: helm_schema_test_support::source_digest::sha256_hex(&schemas.candidate),
        canonical_overlay_sha256: helm_schema_test_support::source_digest::sha256_hex(b"{}"),
        values_file: "{}".into(),
        values_file_sha256: helm_schema_test_support::source_digest::sha256_hex(b"{}"),
        context_overlay: json!({}),
        context_overlay_sha256: helm_schema_test_support::source_digest::sha256_hex(b"{}"),
    };
    let roster = super::lint_probes::ImportedRoster {
        sha256: "roster-control".into(),
        rows: BTreeMap::from([("external".into(), vec![row])]),
        rebind: false,
    };
    let comparison = external_comparison(screen_external(&chart, Some(&roster))?)?;
    assert!(
        super::validate_external_comparison(&comparison).is_err(),
        "external entry certified a stale-context screening failure"
    );
    Ok(())
}

#[test]
fn external_pair_rejects_exhausted_lint_budget_instead_of_certifying_zero_lint_documents()
-> eyre::Result<()> {
    let chart = external_chart()?;
    let schemas = super::LintSchemas::compile(&json!({}), &json!({}), None)?;
    let mut screened = screen_external(&chart, None)?;
    let capped = super::lint_probes::screen(&super::lint_probes::ScreenRequest {
        chart: chart.path(),
        schemas: &schemas,
        kubernetes_version: "1.29.0",
        imported: &[],
        roster_sha256: None,
        available_probes: 0,
    })?;
    assert_ne!(capped.coverage.failures, [] as [String; 0]);
    screened.coverage.lint = Some(capped.coverage);
    let comparison = external_comparison(screened)?;
    assert!(
        super::validate_external_comparison(&comparison).is_err(),
        "external entry certified an omitted lint lane after budget exhaustion"
    );
    Ok(())
}

#[test]
fn external_pair_requires_an_actual_lint_lane_and_complete_live_outcomes() -> eyre::Result<()> {
    let chart = external_chart()?;
    let complete = external_comparison(screen_external(&chart, None)?)?;
    super::validate_external_comparison(&complete)?;
    let mut missing = external_comparison(screen_external(&chart, None)?)?;
    missing
        .coverage
        .first_mut()
        .ok_or_eyre("external chart coverage absent")?
        .lint = None;
    assert!(super::validate_external_comparison(&missing).is_err());
    let mut pending = external_comparison(screen_external(&chart, None)?)?;
    let schemas = super::LintSchemas::compile(&json!({}), &json!({"required":["missing"]}), None)?;
    let flipped = super::lint_probes::screen(&super::lint_probes::ScreenRequest {
        chart: chart.path(),
        schemas: &schemas,
        kubernetes_version: "1.29.0",
        imported: &[],
        roster_sha256: None,
        available_probes: usize::MAX,
    })?;
    assert!(!flipped.flips.is_empty());
    pending
        .coverage
        .first_mut()
        .ok_or_eyre("external chart coverage absent")?
        .lint = Some(flipped.coverage);
    assert!(super::validate_external_comparison(&pending).is_err());
    for counts in pending
        .coverage
        .first_mut()
        .and_then(|coverage| coverage.lint.as_mut())
        .ok_or_eyre("external lint coverage absent")?
        .documents
        .values_mut()
    {
        counts.adjudicated = counts.flips;
    }
    super::validate_external_comparison(&pending)?;
    Ok(())
}

#[test]
fn registered_corpus_chart_attaches_recipe_and_rejects_lookalike_paths() -> eyre::Result<()> {
    let corpus_dir = test_util::workspace_testdata().join("charts/okteto");
    let (compared, registered) = super::external_compared_chart(
        &corpus_dir,
        json!({}),
        b"{}".to_vec(),
        json!({}),
        b"{}".to_vec(),
        json!({}),
    )?;
    sim_assert_eq!(have: registered, want: Some(super::registry::ChartId::Okteto));
    sim_assert_eq!(have: compared.label.as_str(), want: "okteto");
    let annotation = compared
        .annotation
        .as_ref()
        .ok_or_eyre("registered corpus chart must carry its declared-types annotation")?;
    sim_assert_eq!(have: annotation.recipe.chart, want: "okteto");

    let scratch = ScratchDir::new("external-lookalike")?;
    let lookalike = scratch.path().join("okteto");
    fs::create_dir_all(&lookalike)?;
    let (external, registered) = super::external_compared_chart(
        &lookalike,
        json!({}),
        b"{}".to_vec(),
        json!({}),
        b"{}".to_vec(),
        json!({}),
    )?;
    sim_assert_eq!(have: registered, want: None);
    sim_assert_eq!(have: external.label.as_str(), want: "external");
    assert!(external.annotation.is_none());
    Ok(())
}

#[test]
fn external_registered_chart_applies_inherited_failures_without_excusing_false_acceptances()
-> eyre::Result<()> {
    let chart = external_chart()?;
    let mut comparison = external_comparison(screen_external(&chart, None)?)?;
    comparison.helm_adjudication.enabled = true;
    comparison
        .helm_adjudication
        .charts_adjudicated
        .insert("okteto".into());
    // A baseline-relative ROSTER_BASELINE false acceptance must never be excused
    // in an external pair comparison, even for a registered corpus chart.
    let known_fa = super::KNOWN_FALSE_ACCEPTANCES
        .iter()
        .find(|group| group.chart == "okteto")
        .ok_or_eyre("expected okteto row in KNOWN_FALSE_ACCEPTANCES")?;
    let probe = known_fa
        .probes
        .first()
        .ok_or_eyre("expected at least one okteto probe")?;
    comparison.helm_adjudication.screened_flips = 1;
    comparison.helm_adjudication.flips_adjudicated = 1;
    comparison.flips.push(format!(
        "okteto: {} <- {}: candidate accepts=true",
        probe.path, probe.value
    ));
    comparison
        .helm_adjudication
        .false_acceptances
        .push(super::ObservedFalseAcceptance {
            case: format!("okteto: {} <- {}", probe.path, probe.value),
            rejection: known_fa.rejection,
            baseline: known_fa.baseline,
            evidence: None,
        });
    assert!(
        super::validate_external_comparison_for(
            &comparison,
            Some(super::registry::ChartId::Okteto)
        )
        .is_err(),
        "external comparison excused a false acceptance via ROSTER_BASELINE rosters"
    );

    // Unlisted adjudication failures fail on registered and unregistered charts alike.
    let mut failure_comparison = external_comparison(screen_external(&chart, None)?)?;
    failure_comparison.helm_adjudication.enabled = true;
    failure_comparison.helm_adjudication.screened_flips = 1;
    failure_comparison
        .helm_adjudication
        .adjudication_failures
        .push(super::known_inherited_failures::ObservedFailure {
            case: "loki: unlisted probe".into(),
            kubernetes_version: "1.29.0".into(),
            reason: "unlisted error".into(),
            input: None,
            evidence: None,
        });
    assert!(
        super::validate_external_comparison_for(
            &failure_comparison,
            Some(super::registry::ChartId::Loki)
        )
        .is_err(),
        "registered external chart excused an unlisted adjudication failure"
    );
    assert!(
        super::validate_external_comparison_for(&failure_comparison, None).is_err(),
        "unregistered external chart excused an adjudication failure"
    );
    Ok(())
}

fn write_external_lint_stage(
    evidence: &std::path::Path,
    stage: &str,
    exit: i32,
    body: &str,
) -> eyre::Result<()> {
    let output = if exit == 0 {
        indoc::indoc! {"
            ==> Linting /temporary/chart
            1 chart(s) linted, 0 chart(s) failed
        "}
        .to_owned()
    } else {
        indoc::formatdoc! {"
            ==> Linting /temporary/chart
            {body}
        "}
    };
    fs::write(evidence.join(format!("lint-{stage}.yaml")), output)?;
    fs::write(
        evidence.join(format!("lint-{stage}.stderr")),
        if exit == 0 {
            ""
        } else {
            "Error: 1 chart(s) linted, 1 chart(s) failed\n"
        },
    )?;
    fs::write(
        evidence.join(format!("lint-{stage}.status")),
        format!("exit status: {exit}\n"),
    )?;
    Ok(())
}

fn write_external_lint_fixture(
    evidence: &std::path::Path,
    values: &[u8],
    rejection: &str,
) -> eyre::Result<std::path::PathBuf> {
    fs::write(evidence.join("values.json"), values)?;
    let verdicts_path = evidence.join("schema-verdicts.json");
    fs::write(
        &verdicts_path,
        serde_json::to_vec(&json!({
            "baseline_accepts": false,
            "candidate_accepts": false,
            "candidate_rejects_for_a_new_reason": false,
        }))?,
    )?;
    write_external_lint_stage(evidence, "baseline", 1, rejection)?;
    write_external_lint_stage(evidence, "candidate", 1, rejection)?;
    write_external_lint_stage(evidence, "schema-free", 0, "")?;
    Ok(verdicts_path)
}

fn external_loki_inherited_fixture(
    evidence: &std::path::Path,
    recorded_digest: &'static str,
) -> eyre::Result<(
    super::known_inherited_failures::KnownInheritedFailure,
    super::HelmAdjudicationCoverage,
    std::path::PathBuf,
)> {
    use super::known_false_acceptances::{ContextSelector, ContextTransport};
    use super::known_inherited_failures::{
        FailureClass, FailureInput, FailureSelector, KnownInheritedFailure, ObservedFailure,
    };

    let values = br#"{"grafana-agent-operator":{"affinity":{}}}"#;
    let input = FailureInput::new(values, &[json!({})])?;
    let verdicts_path = write_external_lint_fixture(evidence, values, LOKI_SCHEMA_REJECTION)?;
    let selector = ContextSelector {
        document: test_util::helm_values::AcceptanceDocument::LintRaw,
        overlay: r#"{"grafana-agent-operator":{"affinity":{}}}"#,
        transport: ContextTransport::ValuesFile,
        kubernetes_version: "1.29.0",
    };
    let reason = "unusable defaults/context render control; template abort cannot establish an attributable rejection";
    let row = KnownInheritedFailure {
        chart: "loki",
        selector: FailureSelector::Context(selector),
        failure: FailureClass::Adjudication { reason },
        input: input.clone(),
        lint_diagnostics_sha256: Some(recorded_digest.into()),
        owner: "chart: loki defaults abort",
        observed_on: "lint10c/d3cf7a2f",
    };
    let coverage = super::HelmAdjudicationCoverage {
        enabled: true,
        charts_adjudicated: ["loki".into()].into(),
        adjudication_failures: vec![ObservedFailure {
            case: selector.case("loki")?,
            kubernetes_version: "1.29.0".into(),
            reason: reason.into(),
            input: Some(input),
            evidence: Some(evidence.to_owned()),
        }],
        ..Default::default()
    };
    Ok((row, coverage, verdicts_path))
}

const LOKI_SCHEMA_REJECTION: &str = indoc::indoc! {"
    [ERROR] values.yaml: - at '': 'allOf' failed
      - at '': 'not' failed
    [ERROR] templates/: values don't meet the specifications of the schema(s) in the following chart(s):
    loki:
    - at '': 'allOf' failed
      - at '': 'not' failed
"};

#[test]
fn external_inherited_failure_requires_unchanged_pure_schema_lint_rejection() -> eyre::Result<()> {
    use super::known_inherited_failures::{
        ExternalLintDiagnostics, InheritedFailureScope, lint_diagnostics_sha256,
        validate_inherited_failures_with_external_diagnostics,
        validate_inherited_failures_with_scope,
    };

    let evidence = ScratchDir::new("external-inherited-lint")?;
    let recorded_digest = "0000000000000000000000000000000000000000000000000000000000000000";
    let (row, coverage, verdicts_path) =
        external_loki_inherited_fixture(evidence.path(), recorded_digest)?;
    let observed_digest = lint_diagnostics_sha256(evidence.path())?;
    let external_entry = ExternalLintDiagnostics {
        chart: "loki",
        values_file_sha256: row.input.values_file_sha256.as_ref(),
        recorded_lint_diagnostics_sha256: recorded_digest,
        observed_lint_diagnostics_sha256: observed_digest.as_str(),
        owner: "chart: loki defaults abort",
        observed_on: "review-fix-1/e5498ce3",
    };
    // Without a matching recorded external digest, BOTH Complete and ObservedOnly must reject.
    for scope in [
        InheritedFailureScope::Complete,
        InheritedFailureScope::ObservedOnly,
    ] {
        assert!(
            validate_inherited_failures_with_scope(&coverage, std::slice::from_ref(&row), scope)
                .is_err()
        );
    }
    let check = |scope| {
        validate_inherited_failures_with_external_diagnostics(
            &coverage,
            std::slice::from_ref(&row),
            scope,
            std::slice::from_ref(&external_entry),
        )
    };
    // Complete (round74) still demands the exact ROSTER_BASELINE digest.
    assert!(check(InheritedFailureScope::Complete).is_err());
    // ObservedOnly (external pair) accepts when baseline and candidate emit the
    // exact recorded pure schema-validation rejection and schema-free lint passes.
    check(InheritedFailureScope::ObservedOnly)?;

    let metaschema = indoc::indoc! {r#"
        [ERROR] values.yaml: "file:///values.schema.json#" is not valid against metaschema
        - at '/properties/loki/pattern': '[' is not valid regex
    "#};
    let different_schema = LOKI_SCHEMA_REJECTION.replace("'not' failed", "'anyOf' failed");
    // Reject replacement metaschema errors, different pure schema rejections even when both sides
    // agree, and any baseline-vs-candidate diagnostic change.
    for (baseline, candidate) in [
        (metaschema, metaschema),
        (different_schema.as_str(), different_schema.as_str()),
        (LOKI_SCHEMA_REJECTION, different_schema.as_str()),
    ] {
        write_external_lint_stage(evidence.path(), "baseline", 1, baseline)?;
        write_external_lint_stage(evidence.path(), "candidate", 1, candidate)?;
        assert!(check(InheritedFailureScope::ObservedOnly).is_err());
    }

    // A new rejection reason reported by Rust screening must fail.
    write_external_lint_stage(evidence.path(), "candidate", 1, LOKI_SCHEMA_REJECTION)?;
    fs::write(
        &verdicts_path,
        serde_json::to_vec(&json!({
            "baseline_accepts": false,
            "candidate_accepts": false,
            "candidate_rejects_for_a_new_reason": true,
        }))?,
    )?;
    assert!(check(InheritedFailureScope::ObservedOnly).is_err());
    Ok(())
}

/// Law (`review-fix-1` #4a): `ObservedOnly` must compare against the row's recorded diagnostics so
/// a different false rejection on the same case (even when baseline and candidate agree on it)
/// never matches the inherited row.
#[test]
fn observed_only_rejects_different_false_rejection_on_same_case() -> eyre::Result<()> {
    use super::known_false_acceptances::{ContextSelector, ContextTransport};
    use super::known_inherited_failures::{
        FailureClass, FailureInput, FailureSelector, InheritedFailureScope, KnownInheritedFailure,
        ObservedFailure, lint_diagnostics_sha256, validate_inherited_failures_with_scope,
    };

    let recorded_dir = ScratchDir::new("external-inherited-recorded")?;
    let values = br#"{"eck-kibana":{"annotations":{},"enabled":true}}"#;
    let input = FailureInput::new(values, &[json!({})])?;
    let verdicts = serde_json::to_vec(&json!({
        "baseline_accepts": false,
        "candidate_accepts": false,
        "candidate_rejects_for_a_new_reason": false,
    }))?;
    let recorded_rejection = indoc::indoc! {"
        [ERROR] values.yaml: - at '/eck-kibana/annotations': got object, want null
        [ERROR] templates/: values don't meet the specifications of the schema(s) in the following chart(s):
        eck-stack:
        - at '/eck-kibana/annotations': got object, want null
    "};
    fs::write(recorded_dir.path().join("values.json"), values)?;
    fs::write(recorded_dir.path().join("schema-verdicts.json"), &verdicts)?;
    write_external_lint_stage(recorded_dir.path(), "baseline", 1, recorded_rejection)?;
    write_external_lint_stage(recorded_dir.path(), "candidate", 1, recorded_rejection)?;
    write_external_lint_stage(recorded_dir.path(), "schema-free", 0, "")?;
    let recorded_digest = lint_diagnostics_sha256(recorded_dir.path())?;

    let different_dir = ScratchDir::new("external-inherited-different")?;
    let different_rejection = indoc::indoc! {"
        [ERROR] values.yaml: - at '/eck-kibana/foo': got string, want integer
        [ERROR] templates/: values don't meet the specifications of the schema(s) in the following chart(s):
        eck-stack:
        - at '/eck-kibana/foo': got string, want integer
    "};
    fs::write(different_dir.path().join("values.json"), values)?;
    fs::write(different_dir.path().join("schema-verdicts.json"), &verdicts)?;
    write_external_lint_stage(different_dir.path(), "baseline", 1, different_rejection)?;
    write_external_lint_stage(different_dir.path(), "candidate", 1, different_rejection)?;
    write_external_lint_stage(different_dir.path(), "schema-free", 0, "")?;

    let selector = ContextSelector {
        document: test_util::helm_values::AcceptanceDocument::LintRaw,
        overlay: r#"{"eck-kibana":{"annotations":{},"enabled":true}}"#,
        transport: ContextTransport::ValuesFile,
        kubernetes_version: "1.29.0",
    };
    let reason = "tightening rejects a lint document without a new Kubernetes violation in every applicable context; inherited errors cannot establish attribution";
    let row = KnownInheritedFailure {
        chart: "eck-stack",
        selector: FailureSelector::Context(selector),
        failure: FailureClass::Adjudication { reason },
        input: input.clone(),
        lint_diagnostics_sha256: Some(recorded_digest.into()),
        owner: "generator: quarantined defaults false rejection",
        observed_on: "lint10c/d3cf7a2f",
    };
    let coverage = super::HelmAdjudicationCoverage {
        enabled: true,
        charts_adjudicated: ["eck-stack".into()].into(),
        adjudication_failures: vec![ObservedFailure {
            case: selector.case("eck-stack")?,
            kubernetes_version: "1.29.0".into(),
            reason: reason.into(),
            input: Some(input),
            evidence: Some(different_dir.path().to_owned()),
        }],
        ..Default::default()
    };
    assert!(
        validate_inherited_failures_with_scope(
            &coverage,
            std::slice::from_ref(&row),
            InheritedFailureScope::ObservedOnly
        )
        .is_err(),
        "ObservedOnly must reject a different false rejection path on the same case"
    );
    Ok(())
}

/// Law (`review-fix-1` #4b): `AdjudicationPolicy::external` must not excuse unrostered or over-cap
/// `TighteningMatchedDeclaredTypesPolicy` flips without the same roster/cap discipline round74
/// applies.
#[test]
fn external_policy_requires_roster_and_cap_for_declared_types_tightenings() -> eyre::Result<()> {
    let chart = external_chart()?;
    let mut comparison = external_comparison(screen_external(&chart, None)?)?;
    comparison.helm_adjudication.enabled = true;
    comparison
        .helm_adjudication
        .charts_adjudicated
        .insert("okteto".into());
    comparison.helm_adjudication.screened_flips = 1;
    let case = "okteto: registry.port <- coercible string".to_owned();
    comparison
        .flips
        .push(format!("{case}: candidate accepts=false"));
    comparison.helm_adjudication.record_verdict(
        super::HelmFlipVerdict::TighteningMatchedDeclaredTypesPolicy,
        case,
        None,
    );
    assert!(
        super::validate_external_comparison_for(
            &comparison,
            Some(super::registry::ChartId::Okteto)
        )
        .is_err(),
        "external comparison must not excuse an unrostered declared-types tightening"
    );
    assert!(
        super::validate_external_comparison_for(&comparison, None).is_err(),
        "unregistered external comparison must not excuse a declared-types tightening"
    );
    assert!(
        super::validate_helm_adjudication_coverage_with_policy(
            &comparison.helm_adjudication,
            &super::AdjudicationPolicy::round74(),
        )
        .is_err(),
        "round74 policy must also reject an unrostered declared-types tightening"
    );

    let rostered_row = super::KnownDeclaredTypesTightening {
        chart: "okteto",
        probe: "registry.port <- coercible string",
        owner: "policy: declared-types assert",
        observed_on: "review-fix-1/e5498ce3",
    };
    let rostered_policy = |cap, check_stale| super::AdjudicationPolicy {
        declared_types: super::DeclaredTypesPolicy::Rostered {
            roster: std::slice::from_ref(&rostered_row),
            cap,
            check_stale,
        },
        ..super::AdjudicationPolicy::external(true)
    };
    super::validate_helm_adjudication_coverage_with_policy(
        &comparison.helm_adjudication,
        &rostered_policy(1, true),
    )?;
    assert!(
        super::validate_helm_adjudication_coverage_with_policy(
            &comparison.helm_adjudication,
            &rostered_policy(0, false),
        )
        .is_err(),
        "declared-types tightenings exceeding cap must fail"
    );
    let cleared = super::HelmAdjudicationCoverage {
        enabled: true,
        charts_adjudicated: ["okteto".into()].into(),
        ..Default::default()
    };
    assert!(
        super::validate_helm_adjudication_coverage_with_policy(
            &cleared,
            &rostered_policy(1, true),
        )
        .is_err(),
        "stale declared-types entry must fail when check_stale is enabled"
    );
    Ok(())
}
