macro_rules! values_path {
    ($path:expr $(,)?) => {
        format!(
            ".Values{}",
            if $path.is_empty() {
                String::new()
            } else {
                format!(".{}", $path)
            }
        )
    };
}

fn conditional_path(value: &str) -> helm_schema_core::ValuesPath {
    helm_schema_core::ValuesPath::parse(value)
}

mod binding_leaf_selection;
mod bound_value_analysis;
#[path = "value_path_context/condition_predicate.rs"]
mod condition_predicate;
mod contract;
mod contract_signals;
mod evaluated_value_ownership;
mod expr_eval;
mod expr_eval_helper_hooks;
mod extractor_view_ports;
mod fragment_dict_config_guards;
mod fragment_eval_header;
mod fragment_expr_eval;
mod fragment_golden;
mod fragment_scope_eval;
mod function_semantics;
pub(crate) mod guard_oracle;
mod ip_item_pattern;
mod range_modes;
mod resource_identity;
mod runtime_heap_transfers;
mod runtime_invocation;
mod runtime_layout_locality;
mod runtime_template_trim;
mod runtime_yaml_placement;
mod scalar_kinds;
mod selection_reachability;
mod state;
pub(crate) mod support;
mod symbolic_local_state;
mod url_parse_pattern;
mod value_algebra_controls;
mod value_runtime;

use crate::{Guard, SymbolicIrContext, ValueKind, YamlPath};
use color_eyre::eyre::{self, OptionExt as _};
use helm_schema_core::{DYNAMIC_MAPPING_VALUE_SEGMENT, Predicate};
use indoc::{formatdoc, indoc};

use helm_schema_ast::DefineIndex;
use test_util::prelude::sim_assert_eq;

/// Simple template IR generation test.
#[test]
fn simple_template_ir() {
    let src = indoc! {r"
        {{- if .Values.enabled }}
        foo: {{ .Values.name }}
        {{- end }}
    "};
    let idx = DefineIndex::new();
    let ir = SymbolicIrContext::new(&idx)
        .generate_contract_ir(src)
        .finalize();

    let db = crate::analysis_db::IrAnalysisDb::new(&idx);
    support::with_execution(src, None, &db, |execution| {
        assert!(execution.reads().iter().any(|read| {
            read.values_path == conditional_path("enabled") && read.condition.is_unconditional()
        }));
    });
    assert!(
        ir.uses()
            .iter()
            .any(|u| u.source_expr == conditional_path("name")
                && u.path == YamlPath(vec!["foo".to_string()])
                && u.kind == ValueKind::Scalar
                && u.single_guard_conjunction()
                    == vec![Guard::Truthy {
                        path: helm_schema_core::ValuesPath::parse("enabled")
                    }])
    );
}

#[test]
fn direct_tpl_files_get_executes_json_template_source() {
    let src = indoc! {r#"
        apiVersion: v1
        kind: Secret
        data:
          clients.json: {{ tpl (.Files.Get "config/client-auth.json") . | b64enc }}
    "#};
    let file = indoc! {r"
        {{- range $user := .Values.users }}
        {{ $user.username }}: {{ $user.password }}
        {{- end }}
    "};
    let mut index = DefineIndex::new();
    index.add_files_get_source("config/client-auth.json", file);
    let ir = SymbolicIrContext::new(&index)
        .generate_contract_ir(src)
        .finalize();

    for path in ["users.*.username", "users.*.password"] {
        assert!(
            ir.uses()
                .iter()
                .any(|use_| use_.source_expr == conditional_path(path)),
            "the tpl-executed file should contribute {path}: {ir:#?}"
        );
    }
}

#[test]
fn ranged_tpl_executes_matching_values_default_programs() {
    let helpers = indoc! {r#"
        {{- define "bundle-config" -}}
        {{- range .Values.dagProcessor.dagBundleConfigList -}}
        {{- .name -}}
        {{- end -}}
        {{- end -}}
    "#};
    let source = indoc! {r"
        {{- $root := . -}}
        {{- range $section, $settings := .Values.config -}}
        {{- range $key, $value := $settings -}}
        {{- tpl ($value | toString) $root -}}
        {{- end -}}
        {{- end -}}
    "};
    let mut index = DefineIndex::new();
    index.add_file_source("<inline:0>", helpers);
    let context = SymbolicIrContext::with_chart_default_strings(
        &index,
        std::collections::BTreeMap::from([(
            "config.dag_processor.dag_bundle_config_list".to_string(),
            r#"{{ include "bundle-config" . }}"#.to_string(),
        )]),
    );
    let signals = context
        .generate_contract_ir(source)
        .finalize()
        .into_schema_signals();

    assert!(
        signals
            .evidence_for(&helm_schema_core::ValuesPath::parse(
                "dagProcessor.dagBundleConfigList",
            ))
            .is_some_and(|evidence| evidence
                .conditional_overlays
                .iter()
                .any(|overlay| overlay.evidence.facts.is_ranged_source)
                && evidence.requirement_implications.iter().any(|implication| {
                    implication.requirements.iter().any(|requirement| {
                        matches!(
                            requirement,
                            helm_schema_core::FailValueRequirement::Iterable { .. }
                        )
                    })
                })),
        "the exact default program selected through config.*.* must contribute its range input: \
         {signals:#?}"
    );
}

#[test]
fn ranged_tpl_executes_a_selected_nested_default_program() {
    let source = indoc! {r#"
        {{- range $key, $value := index .Values "grafana.ini" }}
        {{- if kindIs "map" $value }}
        {{- range $elem, $elemVal := $value }}
        {{- if kindIs "invalid" $elemVal }}
        {{ $elem }} =
        {{- else if kindIs "slice" $elemVal }}
        {{ $elem }} = {{ toJson $elemVal }}
        {{- else if kindIs "string" $elemVal }}
        {{ $elem }} = {{ tpl $elemVal $ }}
        {{- else }}
        {{ $elem }} = {{ $elemVal }}
        {{- end -}}
        {{- end -}}
        {{- end -}}
        {{- end -}}
    "#};
    let program = indoc! {r"
        {{ if (and .Values.ingress.enabled .Values.ingress.hosts) }}
          {{ tpl (.Values.ingress.hosts | first) . }}
        {{ else if (and .Values.route.main.enabled .Values.route.main.hostnames) }}
          {{ tpl (.Values.route.main.hostnames | first) . }}
        {{ else }}
          fallback
        {{ end }}
    "};
    let defines = DefineIndex::new();
    let context = SymbolicIrContext::with_chart_default_strings(
        &defines,
        std::collections::BTreeMap::from([(
            r"grafana\.ini.server.domain".to_string(),
            program.to_string(),
        )]),
    );
    let signals = context
        .generate_contract_ir(source)
        .finalize()
        .into_schema_signals();
    let selected_program = helm_schema_core::ConditionalGuard::Eq {
        path: conditional_path(r"grafana\.ini.server.domain"),
        value: helm_schema_core::GuardValue::string(program),
    };
    let ingress_branch = helm_schema_core::ConditionalGuard::AllOf(
        vec![
            helm_schema_core::ConditionalGuard::Truthy {
                path: conditional_path("ingress.enabled"),
            },
            helm_schema_core::ConditionalGuard::Truthy {
                path: conditional_path("ingress.hosts"),
            },
        ]
        .into(),
    );

    sim_assert_eq!(
        have: signals.terminal_clauses(),
        want: &vec![
            vec![
                selected_program.clone(),
                helm_schema_core::ConditionalGuard::Absent {
                    path: conditional_path("ingress"),
                },
            ],
            vec![
                selected_program.clone(),
                helm_schema_core::ConditionalGuard::Absent {
                    path: conditional_path("route"),
                },
                helm_schema_core::ConditionalGuard::Not(std::sync::Arc::new(ingress_branch.clone())),
            ],
            vec![
                selected_program,
                helm_schema_core::ConditionalGuard::Absent {
                    path: conditional_path("route.main"),
                },
                helm_schema_core::ConditionalGuard::Not(std::sync::Arc::new(ingress_branch)),
            ],
        ],
    );
}

/// Helm registers a template file under its exact execution name, so an
/// include of that name executes the file's body.
#[test]
fn exact_template_name_include_executes_the_registered_file() {
    let src = indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        data:
          initialize: |-
            {{ include "demo/templates/_create.txt" . | nindent 4 }}
    "#};
    let partial = indoc! {r"
        {{- range $bucket := .Values.buckets }}
        create {{ $bucket.name }}
        {{- end }}
    "};
    let mut index = DefineIndex::new();
    index.add_file_source("demo/templates/_create.txt", partial);
    let ir = SymbolicIrContext::new(&index)
        .generate_contract_ir(src)
        .finalize();

    assert!(
        ir.uses()
            .iter()
            .any(|use_| use_.source_expr == conditional_path("buckets.*.name")),
        "the named template body should contribute its member access: {ir:#?}"
    );
}

/// Two charts may ship the same template basename. Helm keeps them apart by
/// execution name, so an include of one name must never execute the other
/// chart's body — the shared basename establishes no identity.
#[test]
fn a_shared_template_basename_does_not_establish_identity() {
    let src = indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        data:
          own: |-
            {{ include "demo/charts/kid/templates/frag.yaml" . | nindent 4 }}
    "#};
    let mut index = DefineIndex::new();
    index.add_file_source(
        "demo/templates/frag.yaml",
        "parent: {{ .Values.parentToken }}\n",
    );
    index.add_file_source(
        "demo/charts/kid/templates/frag.yaml",
        "child: {{ .Values.childToken }}\n",
    );
    let ir = SymbolicIrContext::new(&index)
        .generate_contract_ir(src)
        .finalize();

    let sources: Vec<String> = ir
        .uses()
        .iter()
        .map(|use_| use_.source_expr.encode())
        .collect();
    assert!(
        sources.contains(&"childToken".to_string()),
        "the named subchart body must execute: {ir:#?}"
    );
    assert!(
        !sources.contains(&"parentToken".to_string()),
        "the sibling body sharing the basename must not execute: {ir:#?}"
    );
}

/// `.Template.BasePath` is the executing chart's own `templates` directory,
/// so `include (print $.Template.BasePath "/frag.yaml")` folds to that
/// chart's template — the parent's same-named file stays untouched.
#[test]
fn base_path_include_resolves_the_executing_charts_own_template() {
    let src = indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        data:
          own: |-
            {{ include (print $.Template.BasePath "/frag.yaml") . | nindent 4 }}
    "#};
    let mut index = DefineIndex::new();
    index.add_file_source(
        "demo/templates/frag.yaml",
        "parent: {{ .Values.parentToken }}\n",
    );
    index.add_file_source(
        "demo/charts/kid/templates/frag.yaml",
        "child: {{ .Values.childToken }}\n",
    );

    for (base_path, executed, skipped) in [
        ("demo/templates", "parentToken", "childToken"),
        ("demo/charts/kid/templates", "childToken", "parentToken"),
    ] {
        let context = SymbolicIrContext::with_policy(
            &index,
            crate::SymbolicPolicy {
                static_root_strings: std::collections::BTreeMap::from([(
                    vec!["Template".to_string(), "BasePath".to_string()],
                    base_path.to_string(),
                )]),
                ..crate::SymbolicPolicy::default()
            },
        );
        let ir = context.generate_contract_ir(src).finalize();
        let sources: Vec<String> = ir
            .uses()
            .iter()
            .map(|use_| use_.source_expr.encode())
            .collect();
        assert!(
            sources.contains(&executed.to_string()),
            "{base_path} must execute its own template: {ir:#?}"
        );
        assert!(
            !sources.contains(&skipped.to_string()),
            "{base_path} must not execute the other chart's template: {ir:#?}"
        );
    }
}

/// A template in a subdirectory still reports the chart's own `templates`
/// directory, so its self-include reaches a sibling at the top of
/// `templates/`, not a file beside it.
#[test]
fn base_path_is_chart_scoped_not_subdirectory_scoped() {
    let src = indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        data:
          own: |-
            {{ include (print $.Template.BasePath "/frag.yaml") . | nindent 4 }}
    "#};
    let mut index = DefineIndex::new();
    index.add_file_source("demo/templates/frag.yaml", "top: {{ .Values.topToken }}\n");
    index.add_file_source(
        "demo/templates/sub/frag.yaml",
        "beside: {{ .Values.besideToken }}\n",
    );
    let context = SymbolicIrContext::with_policy(
        &index,
        crate::SymbolicPolicy {
            static_root_strings: std::collections::BTreeMap::from([(
                vec!["Template".to_string(), "BasePath".to_string()],
                "demo/templates".to_string(),
            )]),
            ..crate::SymbolicPolicy::default()
        },
    );
    let ir = context.generate_contract_ir(src).finalize();

    let sources: Vec<String> = ir
        .uses()
        .iter()
        .map(|use_| use_.source_expr.encode())
        .collect();
    assert!(
        sources.contains(&"topToken".to_string()),
        "the chart-level sibling must execute: {ir:#?}"
    );
    assert!(
        !sources.contains(&"besideToken".to_string()),
        "the subdirectory file must not be reached: {ir:#?}"
    );
}

#[test]
fn dynamic_mapping_value_projects_structural_member_path() {
    let src = indoc! {r"
        apiVersion: v1
        kind: ConfigMap
        data:
          {{- range $key, $value := .Values.entries }}
          {{ $key }}: {{ $value }}
          {{- end }}
    "};
    let idx = DefineIndex::new();
    let ir = SymbolicIrContext::new(&idx)
        .generate_contract_ir(src)
        .finalize();

    assert!(ir.uses().iter().any(|use_| {
        use_.source_expr == conditional_path("entries.*")
            && use_.path
                == YamlPath(vec![
                    "data".to_string(),
                    DYNAMIC_MAPPING_VALUE_SEGMENT.to_string(),
                ])
            && use_.kind == ValueKind::Scalar
    }));
}

#[test]
fn document_output_projection_preserves_resource_claim() {
    let src = indoc! {r"
        apiVersion: v1
        kind: Service
        metadata:
          name: {{ .Values.serviceName }}
    "};
    let idx = DefineIndex::new();
    let ir = SymbolicIrContext::new(&idx)
        .generate_contract_ir(src)
        .finalize();

    let name_use = ir
        .uses()
        .iter()
        .find(|use_| use_.source_expr == conditional_path("serviceName"))
        .expect("serviceName use");

    sim_assert_eq!(
        have: name_use.path,
        want: YamlPath(vec!["metadata".to_string(), "name".to_string()])
    );
    let resource = name_use.resource.as_ref().expect("resource claim");
    sim_assert_eq!(have: resource.api_version, want: "v1");
    sim_assert_eq!(have: resource.kind, want: "Service");
}

#[test]
fn scalar_helper_document_projection_preserves_resource_claim() {
    let helpers = indoc! {r#"
        {{- define "common.serviceName" -}}
        {{ .Values.serviceName }}
        {{- end -}}
    "#};
    let src = indoc! {r#"
        apiVersion: v1
        kind: Service
        metadata:
          name: {{ include "common.serviceName" . }}
    "#};
    let mut idx = DefineIndex::new();
    idx.add_file_source("<inline:0>", helpers);
    let ir = SymbolicIrContext::new(&idx)
        .generate_contract_ir(src)
        .finalize();

    let name_use = ir
        .uses()
        .iter()
        .find(|use_| use_.source_expr == conditional_path("serviceName"))
        .expect("serviceName use");

    sim_assert_eq!(
        have: name_use.path,
        want: YamlPath(vec!["metadata".to_string(), "name".to_string()])
    );
    let resource = name_use.resource.as_ref().expect("resource claim");
    sim_assert_eq!(have: resource.api_version, want: "v1");
    sim_assert_eq!(have: resource.kind, want: "Service");
}

#[test]
fn document_guard_survives_helper_sibling_claim_scoping() {
    let helpers = indoc! {r#"
        {{- define "guarded.port" -}}
        {{- if .enabled -}}
        {{- .port -}}
        {{- end -}}
        {{- end -}}
    "#};
    let src = indoc! {r#"
        {{- if .Values.enabled }}
        apiVersion: v1
        kind: Service
        spec:
          value: {{ include "guarded.port" (dict "enabled" .Values.enabled "port" .Values.port) }}
        {{- end }}
    "#};
    let mut index = DefineIndex::new();
    index.add_file_source("<inline:0>", helpers);
    let ir = SymbolicIrContext::new(&index)
        .generate_contract_ir(src)
        .finalize();

    let port = ir
        .uses()
        .iter()
        .find(|use_| use_.source_expr == conditional_path("port") && !use_.path.0.is_empty())
        .unwrap_or_else(|| panic!("expected rendered port use: {ir:#?}"));
    assert!(
        port.single_guard_conjunction().contains(&Guard::Truthy {
            path: helm_schema_core::ValuesPath::parse("enabled"),
        }),
        "the document guard executes outside the helper's sibling claims: {port:#?}"
    );
}

#[test]
fn document_branch_guard_survives_local_helper_reassignment() {
    let helpers = indoc! {r#"
        {{- define "selected.value" -}}
        {{- .Values.payload -}}
        {{- end -}}
    "#};
    let src = indoc! {r#"
        {{- $selected := "" -}}
        {{- if eq .Values.mode "active" -}}
        {{- $selected = include "selected.value" . -}}
        {{- end -}}
        {{- if $selected }}
        apiVersion: v1
        kind: ConfigMap
        data:
          value: {{ $selected }}
        {{- end }}
    "#};
    let mut index = DefineIndex::new();
    index.add_file_source("<inline:0>", helpers);
    let ir = SymbolicIrContext::new(&index)
        .generate_contract_ir(src)
        .finalize();

    let payload = ir
        .uses()
        .iter()
        .find(|use_| {
            use_.source_expr == conditional_path("payload")
                && use_.path == YamlPath(vec!["data".to_string(), "value".to_string()])
        })
        .unwrap_or_else(|| panic!("expected rendered payload use: {ir:#?}"));
    assert!(
        payload.single_guard_conjunction().contains(&Guard::Eq {
            path: helm_schema_core::ValuesPath::parse("mode"),
            value: helm_schema_core::GuardValue::string("active"),
        }),
        "the assignment branch must remain on the local's rendered value: {payload:#?}"
    );
}

/// Each candidate renders exactly when it is the first truthy one and a string: `b64enc` aborts on
/// every non-string (transfer/probes/t2-coalesce.txt). The rendered rows are compared by their
/// decisions, not their normal form. Only the primary has a substitute when it is empty, so only it
/// keeps the `default` null-tolerance marker: a null primary renders the fallback
/// (`coalesce-primary-null`), while nothing replaces a null last candidate (`coalesce-both-absent`
/// aborts in `b64enc`).
#[test]
fn document_local_coalesce_preserves_ordered_candidate_selection() -> eyre::Result<()> {
    use crate::tests::guard_oracle::{
        assert_equivalent, assert_helm_verdicts, dnf_predicate, representatives,
    };
    let src = indoc! {r"
        {{- $selected := coalesce .Values.primary .Values.fallback -}}
        apiVersion: v1
        kind: Secret
        data:
          value: {{ $selected | b64enc | quote }}
    "};
    let ir = SymbolicIrContext::new(&DefineIndex::new())
        .generate_contract_ir(src)
        .finalize();
    let candidates = [
        // `b64enc` survives only strings; that check is not part of a row's condition, so a
        // non-string primary selects its row and the render aborts there (ADR 0072 §2).
        (
            "primary",
            Predicate::truthy_path("primary"),
            [true, true, true, false, false, false],
            true,
        ),
        // A falsy fallback selects nil, which `b64enc` survives only as a string: the
        // fallback row is claimed wherever the primary is falsy.
        (
            "fallback",
            Predicate::truthy_path("primary").negated(),
            [false, false, false, true, true, true],
            false,
        ),
    ];
    let documents = [
        serde_json::json!({"primary": "p", "fallback": "f"}),
        serde_json::json!({"primary": 5, "fallback": "f"}),
        serde_json::json!({"primary": {"a": 1}, "fallback": "f"}),
        serde_json::json!({"primary": null, "fallback": "f"}),
        serde_json::json!({"primary": "", "fallback": "f"}),
        serde_json::json!({"primary": false, "fallback": "f"}),
    ];
    for (name, want, verdicts, substituted) in candidates {
        let rows = ir
            .uses()
            .iter()
            .filter(|use_| use_.source_expr == conditional_path(name))
            .collect::<Vec<_>>();
        // The rendered rows together cover exactly the candidate's selection.
        let rendered = rows
            .iter()
            .filter(|use_| !use_.path.0.is_empty())
            .map(|use_| dnf_predicate(&use_.condition))
            .collect::<Vec<_>>();
        eyre::ensure!(!rendered.is_empty(), "expected a rendered {name} use");
        assert_equivalent(&Predicate::Or(rendered), &want, &representatives(&[]))?;
        assert_helm_verdicts(
            &want,
            &documents.iter().cloned().zip(verdicts).collect::<Vec<_>>(),
        )?;
        let marker = Guard::Default {
            path: helm_schema_core::ValuesPath::parse(name),
        };
        let carries_marker = rows.iter().any(|use_| {
            use_.condition
                .guard_conjunctions()
                .iter()
                .any(|conjunction| conjunction.contains(&marker))
        });
        eyre::ensure!(
            carries_marker == substituted,
            "{name} must carry the default null-tolerance marker exactly when a later candidate \
             substitutes for it: {rows:#?}"
        );
    }
    let db = crate::analysis_db::IrAnalysisDb::new(&DefineIndex::new());
    support::with_execution(src, None, &db, |execution| {
        support::assert_string_consumption(execution, "primary", Predicate::truthy_path("primary"));
        support::assert_string_consumption(
            execution,
            "fallback",
            Predicate::all(vec![
                Predicate::truthy_path("fallback"),
                Predicate::truthy_path("primary").negated(),
            ]),
        );
    });
    Ok(())
}

#[test]
fn helper_type_dispatch_keeps_or_candidate_selection_on_each_row() {
    let helpers = indoc! {r#"
        {{- define "selected.value" -}}
        {{- $selected := or .Values.primary .Values.fallback -}}
        {{- if $selected -}}
        {{- $type := typeOf $selected -}}
        {{- if eq $type "string" -}}
        {{ tpl $selected . }}
        {{- else -}}
        {{ toYaml $selected }}
        {{- end -}}
        {{- end -}}
        {{- end -}}
    "#};
    let src = indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        data:
          value: {{ include "selected.value" . | quote }}
    "#};
    let mut index = DefineIndex::new();
    index.add_file_source("<inline:0>", helpers);
    let ir = SymbolicIrContext::new(&index)
        .generate_contract_ir(src)
        .finalize();

    let primary = ir
        .uses()
        .iter()
        .filter(|use_| use_.source_expr == conditional_path("primary") && !use_.path.0.is_empty())
        .collect::<Vec<_>>();
    assert!(!primary.is_empty(), "expected primary rows: {ir:#?}");
    assert!(
        primary.iter().all(|use_| {
            use_.condition
                .disjuncts()
                .iter()
                .all(|branch| branch.contains(&Predicate::truthy_path("primary")))
        }),
        "every rendered primary row must retain its selection predicate: {primary:#?}"
    );

    let fallback = ir
        .uses()
        .iter()
        .filter(|use_| use_.source_expr == conditional_path("fallback") && !use_.path.0.is_empty())
        .collect::<Vec<_>>();
    assert!(!fallback.is_empty(), "expected fallback rows: {ir:#?}");
    assert!(
        fallback.iter().all(|use_| {
            use_.condition
                .disjuncts()
                .iter()
                .all(|branch| branch.contains(&Predicate::truthy_path("primary").negated()))
        }),
        "every rendered fallback row must retain the earlier empty predicate: {fallback:#?}"
    );
}

#[test]
fn opaque_include_guard_abstains_from_provider_schema_evidence() -> eyre::Result<()> {
    // A stock random branch makes helper output presence undecidable from the values alone.
    let helpers = indoc! {r#"
        {{- define "resource.enabled" -}}
        {{- if .Values.enabled -}}
        {{ if eq (randAlphaNum 1) "a" }}{{ .Values.marker }}{{ end }}
        {{- end -}}
        {{- end -}}
    "#};
    let src = indoc! {r#"
        {{- if include "resource.enabled" . }}
        apiVersion: v1
        kind: ConfigMap
        data:
          value: {{ .Values.payload }}
        {{- end }}
    "#};
    let mut index = DefineIndex::new();
    index.add_file_source("<inline:0>", helpers);
    let finalized = SymbolicIrContext::new(&index)
        .generate_contract_ir(src)
        .finalize();

    let payload = finalized
        .uses()
        .iter()
        .find(|use_| {
            use_.source_expr == conditional_path("payload")
                && use_.path == YamlPath(vec!["data".to_string(), "value".to_string()])
        })
        .ok_or_eyre("expected rendered payload use")?;
    assert!(
        payload
            .condition
            .disjuncts()
            .iter()
            .all(|conjunction| conjunction.iter().any(Predicate::contains_approximation)),
        "the unlowerable include result must remain approximate in memory: {payload:#?}"
    );
    assert!(
        finalized
            .schema_signals()
            .schema_evidence_by_value_path()
            .get(&helm_schema_core::ValuesPath::parse("payload"))
            .is_none_or(|evidence| evidence.provider_schema_uses.is_empty()),
        "an approximate resource guard must not leak provider constraints: {finalized:#?}"
    );
    Ok(())
}

#[test]
fn scalar_helper_document_projection_preserves_scope_guard() {
    let helpers = indoc! {r#"
        {{- define "common.serviceName" -}}
        {{ .Values.serviceName }}
        {{- end -}}
    "#};
    let src = indoc! {r#"
        apiVersion: v1
        kind: Service
        metadata:
          {{- if .Values.enabled }}
          name: {{ include "common.serviceName" . }}
          {{- end }}
    "#};
    let mut idx = DefineIndex::new();
    idx.add_file_source("<inline:0>", helpers);
    let ir = SymbolicIrContext::new(&idx)
        .generate_contract_ir(src)
        .finalize();

    let name_use = ir
        .uses()
        .iter()
        .find(|use_| use_.source_expr == conditional_path("serviceName"))
        .expect("serviceName use");

    sim_assert_eq!(
        have: name_use.single_guard_conjunction(),
        want: vec![Guard::Truthy {
            path: helm_schema_core::ValuesPath::parse("enabled")
        }]
    );
}

#[test]
fn labels_helper_does_not_apply_custom_label_guard_to_name_helper_dependency() -> eyre::Result<()> {
    let src = indoc! {r#"
        {{- if .Values.networkPolicy.enabled }}
        apiVersion: networking.k8s.io/v1
        kind: NetworkPolicy
        metadata:
          name: {{ template "common.names.fullname" . }}
          labels: {{- include "common.labels.standard" ( dict "customLabels" .Values.commonLabels "context" $ ) | nindent 4 }}
        spec:
          podSelector:
            matchLabels: {{- include "common.labels.matchLabels" ( dict "customLabels" .Values.commonLabels "context" $ ) | nindent 6 }}
        {{- end }}
    "#};
    let mut idx = DefineIndex::new();
    let sources = test_util::DefineSourceSpec {
        helper_templates: &[],
        helper_template_dirs: &[("charts/common/templates", "tpl")],
        file_sources: &[],
    }
    .load()?;
    for source in sources {
        idx.add_file_source(&source.path, &source.source);
    }
    let ir = SymbolicIrContext::new(&idx)
        .generate_contract_ir(src)
        .finalize();

    let name_override_uses = ir
        .uses()
        .iter()
        .filter(|use_| use_.source_expr == conditional_path("nameOverride"))
        .collect::<Vec<_>>();

    let pathless_name_override_uses = name_override_uses
        .iter()
        .filter(|use_| use_.path.0.is_empty())
        .collect::<Vec<_>>();
    assert!(
        pathless_name_override_uses.iter().all(|use_| !use_
            .condition
            .guard_conjunctions()
            .iter()
            .flatten()
            .any(
                |guard| matches!(guard, Guard::Truthy { path } if path.encode() == "commonLabels")
            )),
        "commonLabels is the custom-label source, not a guard for the pathless common.names.name dependency: {pathless_name_override_uses:#?}"
    );
    let selected_default_branch = [
        Guard::Truthy {
            path: helm_schema_core::ValuesPath::parse("nameOverride"),
        },
        Guard::Truthy {
            path: helm_schema_core::ValuesPath::parse("networkPolicy.enabled"),
        },
        Guard::Default {
            path: helm_schema_core::ValuesPath::parse("nameOverride"),
        },
    ];
    assert!(
        name_override_uses.iter().any(|use_| {
            use_.path == YamlPath(Vec::new())
                && use_
                    .condition
                    .guard_conjunctions()
                    .iter()
                    .any(|guards| guards == &selected_default_branch)
        }),
        "expected pathless nameOverride dependency to keep its selected default branch under the document execution guard: {name_override_uses:#?}"
    );
    let db = crate::analysis_db::IrAnalysisDb::new(&idx);
    support::with_execution(src, None, &db, |execution| {
        support::assert_string_consumption(
            execution,
            "nameOverride",
            Predicate::all(vec![
                Predicate::truthy_path("nameOverride"),
                Predicate::truthy_path("networkPolicy.enabled"),
            ]),
        );
    });
    let app_name_path = YamlPath(vec![
        "metadata".to_string(),
        "labels".to_string(),
        "app.kubernetes.io/name".to_string(),
    ]);
    assert!(
        name_override_uses
            .iter()
            .filter(|use_| use_.path == app_name_path)
            .all(
                |use_| !use_.condition.guard_conjunctions().iter().flatten().any(
                    |guard| matches!(guard, Guard::Not { path } if path.encode() == "nameOverride")
                )
            ),
        "a customLabels branch should not keep nameOverride=false after common.names.name is projected: {name_override_uses:#?}"
    );
    Ok(())
}

/// `trunc`/`trimSuffix`/`trimPrefix`/multi-char `replace` act as the exact identity on their
/// unedited string subdomain (`transfer/helm-receipts/textcap-text-transform/`), so the scalar
/// row survives guarded to that subdomain while modified values (e.g. a 70-char override with `-`
/// at byte 63) widen cleanly. Transforms with no identity subdomain or an inner prefix capture
/// stay `ValueKind::Serialized`.
#[test]
fn text_edit_placement_preserves_identity_subdomain_and_widens_opaque_edits() {
    for transform in [
        r#"trunc 63 | trimSuffix "-""#,
        r#"trimPrefix "release-""#,
        r#"replace "__" "-""#,
    ] {
        let src = formatdoc! {r"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: {{{{ .Values.fullnameOverride | {transform} }}}}
        "};
        let ir = SymbolicIrContext::new(&DefineIndex::new())
            .generate_contract_ir(&src)
            .finalize();
        let placed = ir
            .uses()
            .iter()
            .filter(|use_| {
                use_.source_expr == conditional_path("fullnameOverride")
                    && use_.path == YamlPath(vec!["metadata".to_owned(), "name".to_owned()])
            })
            .map(|use_| (use_.kind, use_.stringified, use_.text_preimage.is_some()))
            .collect::<Vec<_>>();
        sim_assert_eq!(
            have: placed,
            want: vec![(ValueKind::Scalar, true, false)],
            "{transform}: {:#?}",
            ir.uses()
        );
    }

    for (label, expr) in [
        ("trunc 0", r".Values.fullnameOverride | trunc 0"),
        (
            "replace empty non-empty",
            r#".Values.fullnameOverride | replace "" "-""#,
        ),
        (
            "regexReplaceAll",
            r#"regexReplaceAll "[^a-z]" .Values.fullnameOverride "-""#,
        ),
        (
            "inner prefix capture before trimSuffix",
            r#"printf "rel-%s" .Values.fullnameOverride | trimSuffix "-""#,
        ),
    ] {
        let src = formatdoc! {r"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: {{{{ {expr} }}}}
        "};
        let ir = SymbolicIrContext::new(&DefineIndex::new())
            .generate_contract_ir(&src)
            .finalize();
        let placed = ir
            .uses()
            .iter()
            .filter(|use_| {
                use_.source_expr == conditional_path("fullnameOverride")
                    && use_.path == YamlPath(vec!["metadata".to_owned(), "name".to_owned()])
            })
            .map(|use_| (use_.kind, use_.stringified, use_.text_preimage.is_some()))
            .collect::<Vec<_>>();
        sim_assert_eq!(
            have: placed,
            want: vec![(ValueKind::Serialized, true, false)],
            "{label}: {:#?}",
            ir.uses()
        );
    }
}

#[test]
fn transitive_scalar_helper_default_projects_default_guard() {
    let helpers = indoc! {r#"
        {{- define "liba.fullname" -}}
        {{- include "libb.name" . -}}
        {{- end -}}

        {{- define "libb.name" -}}
        {{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" -}}
        {{- end -}}
    "#};
    let src = indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: {{ include "liba.fullname" . }}
    "#};
    let mut idx = DefineIndex::new();
    idx.add_file_source("<inline:0>", helpers);
    let ir = SymbolicIrContext::new(&idx)
        .generate_contract_ir(src)
        .finalize();

    assert!(
        ir.uses().iter().any(|use_| {
            use_.source_expr == conditional_path("nameOverride")
                && use_.path == YamlPath(vec!["metadata".to_string(), "name".to_string()])
                && use_.single_guard_conjunction().contains(&Guard::Default {
                    path: helm_schema_core::ValuesPath::parse("nameOverride"),
                })
        }),
        "expected transitive helper default to survive into rendered contract use, got {:?}",
        ir.uses()
    );
    let db = crate::analysis_db::IrAnalysisDb::new(&idx);
    support::with_execution(src, None, &db, |execution| {
        support::assert_string_consumption(
            execution,
            "nameOverride",
            Predicate::truthy_path("nameOverride"),
        );
    });
}

#[test]
#[ignore = "R3b regression vs main, package B (iterable domains and loop outcomes): nonempty choice list range preserves computed mutation; tracked in plan/value-algebra-r3b.md follow-ups"]
fn nonempty_choice_list_range_preserves_computed_mutation() {
    let helpers = indoc! {r#"
        {{- define "mutate.patch" -}}
        {{- $patch := .Values.patch -}}
        {{- $keys := list "path" -}}
        {{- if .Values.copy -}}
        {{- $keys = append $keys "from" -}}
        {{- end -}}
        {{- range $key := $keys -}}
        {{- $_ := set $patch (printf "%sKey" $key) "derived" -}}
        {{- end -}}
        {{- $patch.pathKey -}}
        {{- end -}}
    "#};
    let mut index = DefineIndex::new();
    index.add_file_source("<inline:0>", helpers);

    let ir = SymbolicIrContext::new(&index)
        .generate_contract_ir(r#"{{ include "mutate.patch" . }}"#)
        .finalize();

    assert!(
        ir.uses()
            .iter()
            .all(|use_| use_.source_expr != conditional_path("patch.pathKey")),
        "the guaranteed path iteration sets pathKey before its later read: {ir:#?}"
    );
}

/// A file-backed include piped into a hashing transform renders the file as
/// TEXT for the hash: every path the file splices influences the annotation
/// but never lands there raw, so the caller-side row must carry the
/// Serialized kind (a Scalar row would stamp the annotation slot's provider
/// string schema onto trivy-operator's whole `ConfigMap` surface).
#[test]
fn checksum_include_rows_stay_serialized_at_the_annotation_slot() {
    let mut idx = DefineIndex::new();
    idx.add_file_source(
        "repro/templates/configmaps/config.yaml",
        indoc! {r#"
            kind: ConfigMap
            apiVersion: v1
            metadata:
              name: config
              labels: {{- include "repro.labels" . | nindent 4 }}
            data:
              NAMES: {{ .Values.scanSecrets | toJson | quote }}
        "#},
    );
    idx.add_file_source(
        "<inline:0>",
        indoc! {r#"
            {{- define "repro.labels" -}}
            app: repro
            {{- end -}}"#},
    );
    let src = indoc! {r#"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: test
        spec:
          template:
            metadata:
              annotations:
                checksum/config: {{ include "repro/templates/configmaps/config.yaml" . | sha256sum }}
    "#};
    let ir = SymbolicIrContext::new(&idx)
        .generate_contract_ir(src)
        .finalize();

    let annotation_kinds: Vec<ValueKind> = ir
        .uses()
        .iter()
        .filter(|contract_use| {
            contract_use.source_expr == conditional_path("scanSecrets")
                && contract_use
                    .path
                    .0
                    .last()
                    .is_some_and(|segment| segment == "checksum/config")
        })
        .map(|contract_use| contract_use.kind)
        .collect();
    assert!(
        annotation_kinds
            .iter()
            .all(|kind| *kind == ValueKind::Serialized),
        "hashed file renders constrain nothing at the annotation slot: {annotation_kinds:?}"
    );
    assert!(
        !annotation_kinds.is_empty(),
        "the checksum include must still attribute its file's paths"
    );
}

pub(crate) mod fragment_inspection;

/// An earlier unquoted `--flag=` argument keeps the slots after it placed: Helm reads it as one
/// plain string (transfer/helm-receipts/dash-plain-start/receipts.txt).
#[test]
fn dash_led_flag_arguments_keep_later_scalars_placed() {
    let src = indoc! {r"
        {{- if .Values.enabled }}
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: web
        spec:
          template:
            spec:
              containers:
                - name: web
                  args:
                  - --metrics-bind-address=:{{ .Values.metricsPort }}
                  {{- range $key, $value := .Values.extraArgs }}
                  - --{{ $key }}={{ $value }}
                  {{- end }}
                  readinessProbe:
                    successThreshold: {{ .Values.probe.successThreshold }}
        {{- end }}
    "};
    let idx = DefineIndex::new();
    let ir = SymbolicIrContext::new(&idx)
        .generate_contract_ir(src)
        .finalize();

    let placed = ir
        .uses()
        .iter()
        .filter(|use_| {
            use_.source_expr == conditional_path("probe.successThreshold")
                && use_.kind == ValueKind::Scalar
        })
        .map(|use_| {
            (
                use_.path.clone(),
                use_.plain_scalar_placement,
                use_.resource.as_ref().map(|resource| resource.kind.clone()),
            )
        })
        .collect::<Vec<_>>();
    sim_assert_eq!(
        have: placed,
        want: vec![(
            YamlPath(
                ["spec", "template", "spec", "containers[*]", "readinessProbe", "successThreshold"]
                    .map(str::to_owned)
                    .to_vec()
            ),
            helm_schema_core::PlainScalarPlacement::BlockValue,
            Some("Deployment".to_owned()),
        )]
    );
}
