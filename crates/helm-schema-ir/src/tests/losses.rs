use color_eyre::eyre::{self, OptionExt as _};
use helm_schema_ast::DefineIndex;
use helm_schema_core::ValuesPath;
use indoc::{formatdoc, indoc};
use test_util::prelude::sim_assert_eq;

use super::{
    BoundReason, FlatOp, LossReason, LossSite, collect, enabled, join_parts, parts, record,
};
use crate::SymbolicIrContext;

fn path(text: &str) -> ValuesPath {
    ValuesPath::parse(text)
}

fn sites_at(report: &super::LossReport, at: &str) -> Vec<String> {
    report
        .paths
        .get(at)
        .map(|losses| losses.iter().map(|loss| loss.site.clone()).collect())
        .unwrap_or_default()
}

#[test]
fn recording_outside_collection_does_nothing_and_collection_restores_its_caller() {
    assert!(!enabled());
    record(lost!(ComputedKey), [&path("ignored")]);
    let ((), outer) = collect(|| {
        assert!(enabled());
        let ((), inner) = collect(|| record(lost!(ComputedKey), [&path("inner")]));
        sim_assert_eq!(
            have: inner.paths.keys().cloned().collect::<Vec<_>>(),
            want: vec!["inner".to_owned()]
        );
        assert!(enabled());
        record(lost!(flat Printf), [&path("outer")]);
    });
    assert!(!enabled());
    sim_assert_eq!(
        have: outer.paths.keys().cloned().collect::<Vec<_>>(),
        want: vec!["outer".to_owned()]
    );
    sim_assert_eq!(have: outer.events, want: 1);
}

#[test]
fn each_path_lists_distinct_losses_in_first_occurrence_order() {
    let ((), report) = collect(|| {
        record(lost!(OpaqueTpl, Opaque), [&path("a"), &path("b")]);
        record(lost!(PlacementBudget, PlacementWork), [&path("a")]);
        record(lost!(OpaqueTpl, Opaque), [&path("a")]);
    });
    sim_assert_eq!(have: report.events, want: 3);
    let a = report
        .paths
        .get("a")
        .ok_or_eyre("path a has losses")
        .map(|losses| {
            losses
                .iter()
                .map(|loss| {
                    (
                        loss.site.as_str(),
                        loss.reason.as_str(),
                        loss.first,
                        loss.count,
                    )
                })
                .collect::<Vec<_>>()
        });
    sim_assert_eq!(
        have: a.ok(),
        want: Some(vec![
            ("OpaqueTpl", "Opaque", 0, 2),
            ("PlacementBudget", "Bound(PlacementWork)", 1, 1),
        ])
    );
    sim_assert_eq!(have: sites_at(&report, "b"), want: vec!["OpaqueTpl".to_owned()]);
    sim_assert_eq!(
        have: report
            .sites
            .iter()
            .map(|site| (site.site.as_str(), site.events))
            .collect::<Vec<_>>(),
        want: vec![("OpaqueTpl", 2), ("PlacementBudget", 1)]
    );
}

#[test]
fn a_loss_names_its_site_reason_and_line() {
    let budget = lost!(PlacementBudget, PlacementWork);
    sim_assert_eq!(have: budget.site, want: LossSite::PlacementBudget);
    sim_assert_eq!(
        have: budget.reason,
        want: LossReason::Bound(BoundReason::PlacementWork)
    );
    assert!(std::path::Path::new(budget.file).ends_with("tests/losses.rs"));
    let flat = lost!(flat Merge);
    sim_assert_eq!(have: flat.site, want: LossSite::FlatInfluence(FlatOp::Merge));
    sim_assert_eq!(have: flat.reason, want: LossReason::Unmodeled);
    sim_assert_eq!(have: flat.site.to_string(), want: "FlatInfluence(Merge)".to_owned());
    sim_assert_eq!(
        have: super::uncatalogued_call("snakecase").site.to_string(),
        want: "UncataloguedCall(snakecase)".to_owned()
    );
    assert!(std::ptr::eq(
        super::uncatalogued_call("snakecase"),
        super::uncatalogued_call("snakecase")
    ));
}

#[test]
fn carriers_hold_losses_only_while_collecting_and_keep_first_occurrences() {
    assert!(parts(lost!(ComposedText), None).is_empty());
    let ((), _) = collect(|| {
        let mut held = parts(lost!(ComposedText), None);
        join_parts(&mut held, parts(lost!(ComposedText), None));
        sim_assert_eq!(have: held.len(), want: 1);
        join_parts(&mut held, parts(lost!(UnknownField), None));
        sim_assert_eq!(
            have: held.iter().map(|part| part.lost.site).collect::<Vec<_>>(),
            want: vec![LossSite::ComposedText, LossSite::UnknownField]
        );
    });
}

const LOSSY_TEMPLATE: &str = indoc! {"
    apiVersion: v1
    kind: ConfigMap
    metadata:
      name: demo
    data:
      exact: {{ .Values.kept | quote }}
      snake: {{ .Values.name | snakecase }}
      later: {{ .Values.later | quote }}
      {{- $config := merge (dict) .Values.config }}
      nested: {{ $config.child.leaf | quote }}
"};

#[test]
fn a_placed_uncatalogued_call_reports_its_operand_path() {
    let defines = DefineIndex::new();
    let (_, report) =
        collect(|| SymbolicIrContext::new(&defines).generate_contract_ir(LOSSY_TEMPLATE));
    assert!(
        sites_at(&report, "name").contains(&"UncataloguedCall(snakecase)".to_owned()),
        "losses at name: {:?}",
        sites_at(&report, "name")
    );
    sim_assert_eq!(have: sites_at(&report, "kept"), want: Vec::<String>::new());
}

#[test]
fn an_unproved_token_names_the_later_input_that_lost_its_placement() {
    let defines = DefineIndex::new();
    let (_, report) =
        collect(|| SymbolicIrContext::new(&defines).generate_contract_ir(LOSSY_TEMPLATE));
    let lost = ["kept", "later"]
        .map(|path| sites_at(&report, path).contains(&"UnpreservedPrefix".to_owned()));
    sim_assert_eq!(have: lost, want: [false, true]);
}

#[test]
fn a_token_without_enough_work_names_every_path_behind_it() {
    let defines = DefineIndex::new();
    let template = formatdoc! {"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: demo
        data:
          before: {{{{ .Values.before | quote }}}}
          token: \"{holes}\"
          after: {{{{ .Values.after | quote }}}}
          last: {{{{ .Values.last | quote }}}}
        ",
        holes = "{{ len .Values.list }}".repeat(2100),
    };
    let (_, report) = collect(|| SymbolicIrContext::new(&defines).generate_contract_ir(&template));
    let named = ["before", "list", "after", "last"]
        .map(|path| sites_at(&report, path).contains(&"TokenBudget".to_owned()));
    sim_assert_eq!(have: named, want: [false, true, true, true]);
}

#[test]
fn collecting_losses_changes_no_contract_fact() {
    let defines = DefineIndex::new();
    let plain = SymbolicIrContext::new(&defines).generate_contract_ir(LOSSY_TEMPLATE);
    let (collected, report) =
        collect(|| SymbolicIrContext::new(&defines).generate_contract_ir(LOSSY_TEMPLATE));
    assert!(report.events > 0);
    // Separate runs allocate their own guard identities, so compare the facts they print.
    sim_assert_eq!(have: format!("{collected:#?}"), want: format!("{plain:#?}"));
}

#[test]
fn collection_report_is_deterministic() -> eyre::Result<()> {
    let defines = DefineIndex::new();
    let run =
        || collect(|| SymbolicIrContext::new(&defines).generate_contract_ir(LOSSY_TEMPLATE)).1;
    let first = serde_json::to_string(&run())?;
    let second = serde_json::to_string(&run())?;
    sim_assert_eq!(have: second, want: first);
    Ok(())
}

#[test]
fn a_type_demand_the_text_already_satisfies_reports_no_loss() {
    let defines = DefineIndex::new();
    let (_, report) = collect(|| {
        SymbolicIrContext::new(&defines).generate_contract_ir(indoc! {"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: {{ printf \"%v-x\" .Values.name | trunc 63 | trimSuffix \"-\" }}
        "})
    });
    sim_assert_eq!(
        have: sites_at(&report, "name")
            .into_iter()
            .filter(|site| site.contains("TextCapture"))
            .collect::<Vec<_>>(),
        want: Vec::<String>::new()
    );
}

#[test]
fn a_placed_length_reports_that_no_demand_pulls_back_through_it() {
    let defines = DefineIndex::new();
    let (_, report) = collect(|| {
        SymbolicIrContext::new(&defines).generate_contract_ir(indoc! {"
            apiVersion: apps/v1
            kind: Deployment
            metadata:
              name: demo
            spec:
              replicas: {{ len .Values.items }}
        "})
    });
    assert!(
        sites_at(&report, "items").contains(&"NoPullback(Length)".to_owned()),
        "losses at items: {:?}",
        sites_at(&report, "items")
    );
}

/// A `common.tplvalues.merge`-style helper: a `tpl` against the chart root, whose result is
/// decoded and merged.
const ROOT_TPL_HELPERS: &str = indoc! {r#"
    {{- define "render" -}}
    {{- $value := typeIs "string" .value | ternary .value (.value | toYaml) }}
    {{- if contains "{{" (toJson .value) }}{{ tpl $value .context }}{{ else }}{{ $value }}{{ end }}
    {{- end -}}
    {{- define "merge" -}}
    {{- $dst := dict -}}
    {{- range .values -}}
    {{- $dst = include "render" (dict "value" . "context" $.context) | fromYaml | merge $dst -}}
    {{- end -}}
    {{ $dst | toYaml }}
    {{- end -}}
"#};

const ROOT_TPL_TEMPLATE: &str = indoc! {r#"
    apiVersion: apps/v1
    kind: Deployment
    metadata:
      name: x
      labels: {{- include "merge" (dict "values" (list .Values.commonLabels) "context" $) | nindent 4 }}
    spec:
      replicas: {{ .Values.replicaCount }}
"#};

#[test]
fn a_read_after_a_tpl_against_the_chart_root_reports_at_the_path_it_names() {
    let mut defines = DefineIndex::new();
    defines.add_file_source("templates/_helpers.tpl", ROOT_TPL_HELPERS);
    let (_, report) =
        collect(|| SymbolicIrContext::new(&defines).generate_contract_ir(ROOT_TPL_TEMPLATE));
    let sites = sites_at(&report, "replicaCount");
    assert!(
        sites.contains(&"AssumedActionFree".to_owned()),
        "losses at replicaCount: {sites:?}"
    );
}

#[test]
fn naming_reads_after_a_tpl_against_the_chart_root_changes_no_contract_fact() {
    let mut defines = DefineIndex::new();
    defines.add_file_source("templates/_helpers.tpl", ROOT_TPL_HELPERS);
    let plain = SymbolicIrContext::new(&defines).generate_contract_ir(ROOT_TPL_TEMPLATE);
    let (collected, _) =
        collect(|| SymbolicIrContext::new(&defines).generate_contract_ir(ROOT_TPL_TEMPLATE));
    sim_assert_eq!(have: format!("{collected:#?}"), want: format!("{plain:#?}"));
}

#[test]
fn a_read_under_an_action_free_assumption_reports_the_assumption() {
    let defines = DefineIndex::new();
    let (_, report) = collect(|| {
        SymbolicIrContext::new(&defines).generate_contract_ir(indoc! {"
            {{- $name := tpl .Values.program $ }}
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: {{ $name }}
            data:
              size: {{ .Values.cache.size | quote }}
        "})
    });
    sim_assert_eq!(
        have: sites_at(&report, "cache.size"),
        want: vec!["AssumedActionFree".to_owned()]
    );
}

#[test]
fn region_loss_tracking_does_not_retain_dropped_regions() {
    use std::collections::BTreeSet;
    use std::rc::Rc;

    let ((), _) = collect(|| {
        let region = Rc::new(BTreeSet::from([path("a")]));
        let weak = Rc::downgrade(&region);
        let first = lost!(flat Merge);
        super::note_region(&region, first);
        super::note_region(&region, lost!(flat SetUnset));
        sim_assert_eq!(have: super::region_cause(&region).map(|l| l.site), want: Some(first.site));
        sim_assert_eq!(have: Rc::strong_count(&region), want: 1);
        drop(region);
        sim_assert_eq!(have: weak.strong_count(), want: 0);
        super::prune_regions();
    });
}
