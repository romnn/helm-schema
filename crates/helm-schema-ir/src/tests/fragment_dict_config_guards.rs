//! Guard survival for helper calls bound through `dict` contexts: call-site
//! guards must wrap spliced helper output, and helper-internal guards must
//! compose across nested control regions. Pins the B4 regression where both
//! were dropped (luup3 `common.*` dict-config pattern).

use crate::SymbolicIrContext;
use crate::analysis_db::IrAnalysisDb;
use crate::fragment_eval::dump_document;
use crate::tests::fragment_golden::{reads_path, render_bound_yaml, rendered_keys};
use crate::tests::guard_oracle::predicate_holds;
use color_eyre::eyre;
use helm_schema_ast::DefineIndex;
use helm_schema_test_support::registry::BUNDLE_K8S_VERSION;
use indoc::indoc;
use serde_json::{Value, json};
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
fn call_site_guards_wrap_spliced_dict_config_helper() -> eyre::Result<()> {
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
    let mut defines = DefineIndex::new();
    defines.add_file_source("templates/_helpers.tpl", helpers);
    let execution = crate::value::tests::execute_document(
        source,
        Some("templates/resource.yaml"),
        &IrAnalysisDb::new(&defines),
    );
    for (values, enabled, expected) in [
        (json!({}), false, serde_json::Value::Null),
        (
            json!({"ingress": {"enabled": false, "className": "nginx"}}),
            false,
            serde_json::Value::Null,
        ),
        (
            json!({"ingress": {"enabled": true, "className": ""}}),
            true,
            json!({"apiVersion": "networking.k8s.io/v1", "kind": "Ingress", "spec": null}),
        ),
        (
            json!({"ingress": {"enabled": true, "className": "nginx"}}),
            true,
            json!({"apiVersion": "networking.k8s.io/v1", "kind": "Ingress", "spec": {"ingressClassName": "nginx"}}),
        ),
        (
            json!({"ingress": {"enabled": true, "className": "internal"}}),
            true,
            json!({"apiVersion": "networking.k8s.io/v1", "kind": "Ingress", "spec": {"ingressClassName": "internal"}}),
        ),
    ] {
        sim_assert_eq!(have: render_bound_yaml(source, &defines, &format!("(mustFromJson `{values}`)"))?, want: expected, "values={values}");
        sim_assert_eq!(have: reads_path(&execution, "ingress.className", &values)?, want: enabled, "values={values}");
        let keys: &[&str] = if !enabled {
            &[]
        } else if expected.pointer("/spec/ingressClassName").is_some() {
            &["apiVersion", "kind", "spec", "spec.ingressClassName"]
        } else {
            &["apiVersion", "kind", "spec"]
        };
        sim_assert_eq!(have: rendered_keys(&execution, &values)?, want: keys, "values={values}");
    }
    Ok(())
}

/// Inside a helper body, a read under `with .config.x` keeps the enclosing
/// `if .config.enabled` condition (conditions compose across nested regions).
#[test]
fn helper_internal_nested_with_keeps_outer_if_condition() -> eyre::Result<()> {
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
    let mut defines = DefineIndex::new();
    defines.add_file_source("templates/_helpers.tpl", helpers);
    let execution = crate::value::tests::execute_document(
        source,
        Some("templates/resource.yaml"),
        &IrAnalysisDb::new(&defines),
    );
    let marked = helpers.replace(
        "{{- with .config.maxUnavailable }}",
        r#"{{- $_ := fail "read reached" }}{{- with .config.maxUnavailable }}"#,
    );
    let mut read_defines = DefineIndex::new();
    read_defines.add_file_source("templates/_helpers.tpl", &marked);
    let read_probe = crate::value::tests::execute_document(
        source,
        Some("templates/resource.yaml"),
        &IrAnalysisDb::new(&read_defines),
    );
    for (enabled, max_unavailable, expected) in [
        (false, 1, serde_json::Value::Null),
        (
            true,
            0,
            json!({"apiVersion": "policy/v1", "kind": "PodDisruptionBudget", "spec": {"minAvailable": 2}}),
        ),
        (
            true,
            1,
            json!({"apiVersion": "policy/v1", "kind": "PodDisruptionBudget", "spec": {"minAvailable": 2, "maxUnavailable": 1}}),
        ),
    ] {
        let values = json!({"podDisruptionBudget": {
            "enabled": enabled, "minAvailable": 2, "maxUnavailable": max_unavailable,
        }});
        let binding = format!(
            r#"(dict "podDisruptionBudget" (dict "enabled" {enabled} "minAvailable" 2 "maxUnavailable" {max_unavailable}))"#
        );
        sim_assert_eq!(have: render_bound_yaml(source, &defines, &binding)?, want: expected, "values={values}");
        sim_assert_eq!(have: predicate_holds(&read_probe.abort_predicate(), &values)?, want: enabled, "values={values}");
        let keys: &[&str] = if !enabled {
            &[]
        } else if max_unavailable == 0 {
            &["apiVersion", "kind", "spec", "spec.minAvailable"]
        } else {
            &[
                "apiVersion",
                "kind",
                "spec",
                "spec.minAvailable",
                "spec.maxUnavailable",
            ]
        };
        sim_assert_eq!(have: rendered_keys(&execution, &values)?, want: keys, "values={values}");
    }
    Ok(())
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
fn ranged_resource_with_bound_dynamic_entries_attach_below_literal_key() -> eyre::Result<()> {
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

    assert_backup_location_config(source, &DefineIndex::new(), json!({}))
}

#[test]
fn velero_backup_location_config_attaches_below_config_key() -> eyre::Result<()> {
    let source = test_util::read_testdata("charts/velero/templates/backupstoragelocation.yaml")?;
    let mut defines = DefineIndex::new();
    defines.add_file_source(
        "templates/_helpers.tpl",
        &test_util::read_testdata("charts/velero/templates/_helpers.tpl")?,
    );
    let source = indoc::formatdoc! {r#"
        {{{{- $_ := set . "Chart" (dict "Name" "velero" "Version" "1" "AppVersion" "1") -}}}}
        {{{{- $_ := set .Release "Namespace" "default" -}}}}
        {{{{- $_ := set .Release "Service" "Helm" -}}}}
        {source}
    "#};
    assert_backup_location_config(&source, &defines, json!({"backupsEnabled": true}))
}

fn assert_backup_location_config(
    source: &str,
    defines: &DefineIndex,
    mut values: Value,
) -> eyre::Result<()> {
    let validator = super::support::values_validator(
        source,
        defines,
        &helm_schema_test_support::generate::production_crd_k8s_chain(BUNDLE_K8S_VERSION),
        None,
    )?;

    for (config, region) in [
        (json!({"region": "eu"}), Some("eu")),
        (json!({"region": 7}), Some("7")),
        (json!("x"), None),
    ] {
        values["configuration"] = json!({
            "backupStorageLocation": [{"provider": "aws", "bucket": "bucket", "config": config}]
        });
        sim_assert_eq!(have: validator.is_valid(&values), want: region.is_some(), "{values}");
        if let Some(region) = region {
            let region_value =
                &values["configuration"]["backupStorageLocation"][0]["config"]["region"];
            let binding = format!(
                r#"(dict "backupsEnabled" true "configuration" (dict "backupStorageLocation" (list (dict "provider" "aws" "bucket" "bucket" "config" (dict "region" {region_value})))))"#
            );
            let document = render_bound_yaml(source, defines, &binding)?;
            sim_assert_eq!(have: document.get("kind"), want: Some(&json!("BackupStorageLocation")));
            sim_assert_eq!(have: document.pointer("/spec/config"), want: Some(&json!({"region": region})));
            sim_assert_eq!(have: document.get("config"), want: None::<&Value>);
        }
    }
    Ok(())
}
