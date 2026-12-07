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

#[test]
fn external_inherited_failure_requires_unchanged_pure_schema_lint_rejection() -> eyre::Result<()> {
    use super::known_false_acceptances::{ContextSelector, ContextTransport};
    use super::known_inherited_failures::{
        FailureClass, FailureInput, FailureSelector, InheritedFailureScope, KnownInheritedFailure,
        ObservedFailure, validate_inherited_failures_with_scope,
    };

    let evidence = ScratchDir::new("external-inherited-lint")?;
    let values = br#"{"grafana-agent-operator":{"affinity":{}}}"#;
    let input = FailureInput::new(values, &[json!({})])?;
    fs::write(evidence.path().join("values.json"), values)?;
    let verdicts_path = evidence.path().join("schema-verdicts.json");
    fs::write(
        &verdicts_path,
        serde_json::to_vec(&json!({
            "baseline_accepts": false,
            "candidate_accepts": false,
            "candidate_rejects_for_a_new_reason": false,
        }))?,
    )?;
    let schema_rejection = indoc::indoc! {"
        [ERROR] values.yaml: - at '': 'allOf' failed
          - at '': 'not' failed
        [ERROR] templates/: values don't meet the specifications of the schema(s) in the following chart(s):
        loki:
        - at '': 'allOf' failed
          - at '': 'not' failed
    "};
    write_external_lint_stage(evidence.path(), "baseline", 1, schema_rejection)?;
    write_external_lint_stage(evidence.path(), "candidate", 1, schema_rejection)?;
    write_external_lint_stage(evidence.path(), "schema-free", 0, "")?;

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
        lint_diagnostics_sha256: Some(
            "0000000000000000000000000000000000000000000000000000000000000000".into(),
        ),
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
            evidence: Some(evidence.path().to_owned()),
        }],
        ..Default::default()
    };
    let check = |scope| {
        validate_inherited_failures_with_scope(&coverage, std::slice::from_ref(&row), scope)
    };

    // Complete (round74) still demands the exact recorded digest.
    assert!(check(InheritedFailureScope::Complete).is_err());
    // ObservedOnly (external pair) accepts when baseline and candidate emit the
    // exact same pure schema-validation rejection and schema-free lint passes.
    check(InheritedFailureScope::ObservedOnly)?;

    // Any replacement metaschema error must fail even if both sides emit it.
    let metaschema = indoc::indoc! {r#"
        [ERROR] values.yaml: "file:///values.schema.json#" is not valid against metaschema
        - at '/properties/loki/pattern': '[' is not valid regex
    "#};
    write_external_lint_stage(evidence.path(), "baseline", 1, metaschema)?;
    write_external_lint_stage(evidence.path(), "candidate", 1, metaschema)?;
    assert!(check(InheritedFailureScope::ObservedOnly).is_err());

    // Any diagnostic change between baseline and candidate must fail.
    write_external_lint_stage(evidence.path(), "baseline", 1, schema_rejection)?;
    let changed_candidate = schema_rejection.replace("'not' failed", "'anyOf' failed");
    write_external_lint_stage(evidence.path(), "candidate", 1, &changed_candidate)?;
    assert!(check(InheritedFailureScope::ObservedOnly).is_err());

    // A new rejection reason reported by Rust screening must fail.
    write_external_lint_stage(evidence.path(), "candidate", 1, schema_rejection)?;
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
