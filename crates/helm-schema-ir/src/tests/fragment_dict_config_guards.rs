//! Guard survival for helper calls bound through `dict` contexts: call-site
//! guards must wrap spliced helper output, and helper-internal guards must
//! compose across nested control regions. Pins the B4 regression where both
//! were dropped (luup3 `common.*` dict-config pattern).

use crate::SymbolicIrContext;
use crate::analysis_db::IrAnalysisDb;
use crate::fragment_eval::dump_document;
use color_eyre::eyre;
use helm_schema_ast::DefineIndex;
use indoc::indoc;
use test_util::prelude::sim_assert_eq;

fn assert_fragment_dump(source: &str, helpers: &str, expected: &str) {
    let mut idx = DefineIndex::new();
    if !helpers.is_empty() {
        idx.add_file_source("_helpers.tpl", helpers);
    }
    let document =
        crate::tests::support::eval_complete_document(source, None, &IrAnalysisDb::new(&idx));
    sim_assert_eq!(have: dump_document(&document), want: expected);
}

/// A helper spliced under `with` + `if` call-site guards keeps those guards
/// on its rendered placements.
#[test]
fn call_site_guards_wrap_spliced_dict_config_helper() {
    let helpers = indoc! {r#"
        {{- define "repro.ingress" -}}
        apiVersion: networking.k8s.io/v1
        kind: Ingress
        spec:
          {{- with .config.className }}
          ingressClassName: {{ . }}
          {{- end }}
        {{- end }}
    "#};
    let source = indoc! {r#"
        {{- with .Values.ingress -}}
        {{- if .enabled -}}
        {{ include "repro.ingress" (dict "ctx" $ "config" .) }}
        {{- end }}
        {{- end }}
    "#};
    let expected = indoc! {r#"
        when (truthy(ingress) && truthy(ingress.enabled)):
          mapping:
            key "apiVersion":
              when always:
                scalar [text{"networking.k8s.io/v1"}]
            key "kind":
              when always:
                scalar [text{"Ingress"}]
            key "spec":
              when always:
                mapping:
                  key "ingressClassName":
                    when truthy(ingress.className):
                      scalar [splice ingress.className scalar]
        reads:
          ingress [truthy(ingress)]
          ingress.enabled [truthy(ingress), truthy(ingress.enabled)]
          ingress.className [truthy(ingress), truthy(ingress.className), truthy(ingress.enabled)]
    "#};
    assert_fragment_dump(source, helpers, expected);
}

/// Inside a helper body, a read under `with .config.x` keeps the enclosing
/// `if .config.enabled` condition (conditions compose across nested regions).
#[test]
fn helper_internal_nested_with_keeps_outer_if_condition() {
    let helpers = indoc! {r#"
        {{- define "repro.pdb" -}}
        {{- if .config.enabled }}
        apiVersion: policy/v1
        kind: PodDisruptionBudget
        spec:
          minAvailable: {{ .config.minAvailable }}
          {{- with .config.maxUnavailable }}
          maxUnavailable: {{ . }}
          {{- end }}
        {{- end }}
        {{- end }}
    "#};
    let source = indoc! {r#"
        {{- include "repro.pdb" (dict "ctx" $ "config" .Values.podDisruptionBudget) }}
    "#};
    let expected = indoc! {r#"
        when always:
          mapping:
            key "apiVersion":
              when truthy(podDisruptionBudget.enabled):
                scalar [text{"policy/v1"}]
            key "kind":
              when truthy(podDisruptionBudget.enabled):
                scalar [text{"PodDisruptionBudget"}]
            key "spec":
              when truthy(podDisruptionBudget.enabled):
                mapping:
                  key "minAvailable":
                    when always:
                      scalar [splice podDisruptionBudget.minAvailable scalar]
                  key "maxUnavailable":
                    when truthy(podDisruptionBudget.maxUnavailable):
                      scalar [splice podDisruptionBudget.maxUnavailable scalar]
        reads:
          podDisruptionBudget.enabled [truthy(podDisruptionBudget.enabled)]
          podDisruptionBudget.maxUnavailable [truthy(podDisruptionBudget.enabled), truthy(podDisruptionBudget.maxUnavailable)]
    "#};
    assert_fragment_dump(source, helpers, expected);
}

#[test]
fn literal_dotted_index_and_get_keys_stay_single_path_segments() -> eyre::Result<()> {
    use helm_schema_gen::{
        AuthoringPolicy, DeclaredTypes, RootPolicy, ValuesSchemaInput, generate_values_schema,
    };
    use serde_json::json;

    let source = indoc! {r#"
        data:
          direct: {{ index .Values "foo.bar" }}
          selected: {{ (get .Values "foo.bar").baz }}
    "#};

    // Sprig get returns an empty string for an absent key, but preserves an
    // explicit nil. Helm 4.2.3 rejects the string's field access and renders
    // nil as a null slot (transfer/semantics-table.md).
    let contract = SymbolicIrContext::new(&DefineIndex::new())
        .generate_contract_ir(source)
        .finalize();
    let schema = generate_values_schema(
        ValuesSchemaInput::new(contract.schema_signals(), &super::expr_eval::NoProvider)
            .with_authoring_policy(AuthoringPolicy {
                root: RootPolicy::Open,
                declared_types: DeclaredTypes::Assert,
            }),
    );
    let validator = jsonschema::validator_for(&schema)?;
    for (values, renders) in [
        (json!({"foo.bar": {"baz": "literal"}}), true),
        (
            json!({"foo.bar": {"baz": "literal"}, "foo": {"bar": {"baz": "nested"}}}),
            true,
        ),
        (json!({"foo.bar": {}}), true),
        (json!({"foo.bar": null}), true),
        (json!({"foo.bar": "bad"}), false),
        (json!({"foo": {"bar": {"baz": "nested"}}}), false),
        (json!({}), false),
    ] {
        sim_assert_eq!(have: validator.is_valid(&values), want: renders, "{values}");
    }
    let sources = contract
        .uses()
        .iter()
        .filter(|usage| !usage.path.0.is_empty())
        .map(|usage| (usage.path.0.join("."), usage.source_expr.encode()))
        .collect::<std::collections::BTreeSet<_>>();
    sim_assert_eq!(
        have: sources,
        want: std::collections::BTreeSet::from([
            ("data.direct".to_owned(), r"foo\.bar".to_owned()),
            ("data.selected".to_owned(), r"foo\.bar.baz".to_owned()),
        ]),
    );
    Ok(())
}

#[test]
fn with_bound_nindented_dynamic_entries_attach_below_literal_key() {
    let source = indoc! {r"
        spec:
        {{- with .Values.cfg }}
          config:
        {{- range $key, $value := . }}
        {{- $key | nindent 4 }}: {{ $value | quote }}
        {{- end }}
        {{- end }}
    "};

    let expected = indoc! {r#"
        when always:
          mapping:
            key "spec":
              when always:
                mapping:
                  key "config":
                    when (truthy(cfg) && range(cfg)):
                      splice cfg fragment
                    when truthy(cfg):
                      mapping:
                        key dynamic [splice cfg fragment range-key]:
                          when range(cfg):
                            splice cfg.* scalar
        reads:
          cfg [truthy(cfg)]
          cfg [truthy(cfg), range(cfg)]
    "#};
    assert_fragment_dump(source, "", expected);

    let ir = SymbolicIrContext::new(&DefineIndex::new()).generate_contract_ir(source);
    let finalized = ir.finalize();
    assert!(
        finalized.uses().iter().any(|use_| {
            use_.source_expr == helm_schema_core::ValuesPath::parse("cfg")
                && use_.kind == crate::ValueKind::Fragment
                && use_.path.0 == ["spec".to_string(), "config".to_string()]
        }),
        "the ranged map splice should project at spec.config: {finalized:#?}"
    );
}

#[test]
fn ranged_resource_with_bound_dynamic_entries_attach_below_literal_key() {
    let source = indoc! {r"
        apiVersion: velero.io/v1
        kind: BackupStorageLocation
        spec:
        {{- range .Values.configuration.backupStorageLocation }}
          provider: {{ .provider }}
          objectStorage:
            bucket: {{ .bucket }}
        {{- with .config }}
          config:
        {{- range $key, $value := . }}
        {{- $key | nindent 4 }}: {{ $value | quote }}
        {{- end }}
        {{- end }}
        {{- end }}
    "};

    let ir = SymbolicIrContext::new(&DefineIndex::new()).generate_contract_ir(source);
    let finalized = ir.finalize();
    assert!(
        finalized.uses().iter().any(|use_| {
            use_.source_expr
                == helm_schema_core::ValuesPath::parse(
                    "configuration.backupStorageLocation.*.config",
                )
                && use_.kind == crate::ValueKind::Fragment
                && use_.path.0 == ["spec".to_string(), "config".to_string()]
        }),
        "the ranged resource map splice should project at spec.config: {finalized:#?}"
    );
}

#[test]
fn velero_backup_location_config_attaches_below_config_key() -> eyre::Result<()> {
    let source = test_util::read_testdata("charts/velero/templates/backupstoragelocation.yaml")?;
    let context = SymbolicIrContext::new(&DefineIndex::new());
    let fragment = context.eval_document_fragment(&source);
    let ir = context.generate_contract_ir(&source);
    let finalized = ir.finalize();
    assert!(
        finalized.uses().iter().any(|use_| {
            use_.source_expr
                == helm_schema_core::ValuesPath::parse(
                    "configuration.backupStorageLocation.*.config",
                )
                && use_.kind == crate::ValueKind::Fragment
                && use_.path.0 == ["spec".to_string(), "config".to_string()]
        }),
        "Velero's config map splice should project at spec.config:\n{}",
        dump_document(&fragment)
    );
    Ok(())
}
