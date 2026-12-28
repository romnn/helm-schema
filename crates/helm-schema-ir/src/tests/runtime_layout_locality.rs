//! Helm-backed laws for local YAML layout degradation and host-aware serialization.

use color_eyre::eyre;
use helm_schema_ast::DefineIndex;
use helm_schema_core::{Guard, ValuesPath};
use indoc::indoc;
use test_util::prelude::sim_assert_eq;

use crate::{ContractUse, SymbolicIrContext, ValueKind};

fn deployment_rows<'a>(
    uses: &'a [ContractUse],
    source_path: &str,
    yaml_path: &[&str],
) -> Vec<&'a ContractUse> {
    let source = ValuesPath::parse(source_path);
    uses.iter()
        .filter(|row| {
            row.source_expr == source
                && row.kind == ValueKind::YamlSerialized
                && row
                    .path
                    .0
                    .iter()
                    .map(String::as_str)
                    .eq(yaml_path.iter().copied())
                && row.resource.as_ref().is_some_and(|resource| {
                    resource.api_version == "apps/v1" && resource.kind == "Deployment"
                })
        })
        .collect()
}

#[test]
fn sequence_to_yaml_host_keeps_following_sibling_placed() -> eyre::Result<()> {
    let source = indoc! {r"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: demo
        spec:
          template:
            spec:
              serviceAccountName: default
              {{- if or .Values.config .Values.volumes }}
              volumes:
                {{- if .Values.config }}
                - name: config
                  configMap:
                    name: cfg
                {{- end }}
                {{- with .Values.volumes }}
                {{- toYaml . | nindent 8 }}
                {{- end }}
              {{- end }}
              {{- if .Values.c1 }}
              hostNetwork: true
              {{- end }}
              {{- if .Values.c2 }}
              hostPID: true
              {{- end }}
              {{- if .Values.c3 }}
              hostIPC: true
              {{- end }}
              {{- if .Values.c4 }}
              restartPolicy: Always
              {{- end }}
              {{- if .Values.c5 }}
              terminationGracePeriodSeconds: 30
              {{- end }}
              {{- if .Values.c6 }}
              dnsPolicy: ClusterFirst
              {{- end }}
              {{- with .Values.tolerations }}
              tolerations:
                {{- toYaml . | nindent 8 }}
              {{- end }}
    "};
    let defines = DefineIndex::new();
    let ir = SymbolicIrContext::new(&defines)
        .generate_contract_ir(source)
        .finalize();
    let rows = deployment_rows(
        ir.uses(),
        "tolerations",
        &["spec", "template", "spec", "tolerations"],
    );
    assert_placement_independent_of(
        &rows,
        &["c1", "c2", "c3", "c4", "c5", "c6"],
        &[
            (
                serde_json::json!({"tolerations": [{"key": "k"}]}),
                true,
                "absent volumes",
            ),
            (
                serde_json::json!({"config": false, "volumes": [{"name": "v"}], "tolerations": [{"key": "k"}]}),
                true,
                "volumes only (contained)",
            ),
            (
                serde_json::json!({"config": true, "volumes": [{"name": "v"}], "c1": true, "c6": true, "tolerations": [{"key": "k"}]}),
                true,
                "config + array volumes (contained) with sibling branches",
            ),
            (
                serde_json::json!({"config": false, "volumes": "a\u{2028}spec:", "tolerations": [{"key": "k"}]}),
                false,
                "uncontained volumes can break out of its block in Helm",
            ),
            (
                serde_json::json!({"tolerations": []}),
                false,
                "falsy tolerations skipped by with",
            ),
        ],
    )
}

fn assert_placement_independent_of(
    rows: &[&ContractUse],
    independent_paths: &[&str],
    cases: &[(serde_json::Value, bool, &str)],
) -> eyre::Result<()> {
    sim_assert_eq!(have: rows.len(), want: 1);
    let paths: std::collections::BTreeSet<String> = rows[0]
        .condition
        .disjuncts()
        .iter()
        .flatten()
        .flat_map(|predicate| predicate.value_paths().into_iter().map(|p| p.encode()))
        .collect();
    for branch in independent_paths {
        assert!(
            !paths.contains(*branch),
            "placement guard must not depend on independent branch {branch}: {paths:?}"
        );
    }
    for (doc, want, label) in cases {
        sim_assert_eq!(
            have: any_row_holds(rows, doc)?,
            want: *want,
            "placement guard ({label}): {doc}"
        );
    }
    Ok(())
}

#[test]
fn sequence_to_yaml_before_conditional_item_keeps_earlier_sibling_placed() {
    let source = indoc! {r"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: demo
        spec:
          template:
            spec:
              containers:
                - name: app
                  securityContext:
                    {{- toYaml .Values.securityContext | nindent 12 }}
                  env:
                    {{- with .Values.podEnv }}
                    {{- toYaml . | nindent 12 }}
                    {{- end }}
                    {{- if .Values.db }}
                    - name: DB
                      value: '1'
                    {{- end }}
                  {{- if .Values.c1 }}
                  tty: true
                  {{- end }}
                  {{- if .Values.c2 }}
                  stdin: true
                  {{- end }}
                  {{- if .Values.c3 }}
                  stdinOnce: true
                  {{- end }}
                  {{- if .Values.c4 }}
                  workingDir: /app
                  {{- end }}
                  {{- if .Values.c5 }}
                  terminationMessagePath: /dev/termination-log
                  {{- end }}
                  {{- if .Values.c6 }}
                  imagePullPolicy: IfNotPresent
                  {{- end }}
              {{- with .Values.tolerations }}
              tolerations:
                {{- toYaml . | nindent 8 }}
              {{- end }}
    "};
    let defines = DefineIndex::new();
    let ir = SymbolicIrContext::new(&defines)
        .generate_contract_ir(source)
        .finalize();
    let sec = deployment_rows(
        ir.uses(),
        "securityContext",
        &[
            "spec",
            "template",
            "spec",
            "containers[*]",
            "securityContext",
        ],
    );
    let tol = deployment_rows(
        ir.uses(),
        "tolerations",
        &["spec", "template", "spec", "tolerations"],
    );
    sim_assert_eq!(have: sec.len(), want: 1);
    sim_assert_eq!(have: tol.len(), want: 1);
}

const CONTAINED_OVERFLOW_TEMPLATE: &str = indoc! {r"
    apiVersion: apps/v1
    kind: Deployment
    metadata:
      name: demo
    spec:
      template:
        spec:
          serviceAccountName: default
          containers:
            - name: app
              securityContext:
                {{- toYaml .Values.securityContext | nindent 12 }}
              extra:
                base: 0
              {{- if .Values.a1 }}
                k1: 1
              {{- else }}
              m1:
                s: 1
              {{- end }}
              extra2:
                base: 0
              {{- if .Values.a2 }}
                k2: 1
              {{- else }}
              m2:
                s: 1
              {{- end }}
              extra3:
                base: 0
              {{- if .Values.a3 }}
                k3: 1
              {{- else }}
              m3:
                s: 1
              {{- end }}
              extra4:
                base: 0
              {{- if .Values.a4 }}
                k4: 1
              {{- else }}
              m4:
                s: 1
              {{- end }}
              extra5:
                base: 0
              {{- if .Values.a5 }}
                k5: 1
              {{- else }}
              m5:
                s: 1
              {{- end }}
              extra6:
                base: 0
              {{- if .Values.a6 }}
                k6: 1
              {{- else }}
              m6:
                s: 1
              {{- end }}
              extra7:
                base: 0
              {{- if .Values.a7 }}
                k7: 1
              {{- else }}
              m7:
                s: 1
              {{- end }}
          {{- with .Values.tolerations }}
          tolerations:
            {{- toYaml . | nindent 8 }}
          {{- end }}
"};

#[test]
fn contained_overflow_degrades_locally_and_keeps_siblings_placed() -> eyre::Result<()> {
    // Seven non-merging valid-YAML branches inside `containers[0]` (each mixes a mapping key
    // at col 12 inside `envFrom`/`extra` vs a sibling mapping key at col 10, so `local_choices`
    // cannot merge them) exceed the 32-context cap (2^7 = 128). Every branch is strictly
    // contained inside `containers[0]` (column >= 10), so the established `spec.template.spec`
    // sibling `tolerations:` (column 6) remains placed whenever `tolerations` is truthy and the
    // earlier `toYaml .Values.securityContext` stays contained, independent of `a1..a7`.
    let defines = DefineIndex::new();
    let (ir, losses) = crate::losses::collect(|| {
        SymbolicIrContext::new(&defines).generate_contract_ir(CONTAINED_OVERFLOW_TEMPLATE)
    });
    let ir = ir.finalize();
    let tol = deployment_rows(
        ir.uses(),
        "tolerations",
        &["spec", "template", "spec", "tolerations"],
    );
    assert_placement_independent_of(
        &tol,
        &["a1", "a2", "a3", "a4", "a5", "a6", "a7"],
        &[
            (
                serde_json::json!({"tolerations": [{"key": "k"}]}),
                true,
                "absent securityContext",
            ),
            (
                serde_json::json!({"securityContext": {"runAsNonRoot": true}, "a1": true, "a7": true, "tolerations": [{"key": "k"}]}),
                true,
                "contained securityContext with overflowed branches active",
            ),
            (
                serde_json::json!({"securityContext": "a\u{2028}spec:", "tolerations": [{"key": "k"}]}),
                false,
                "uncontained securityContext can break out of col 12 in Helm",
            ),
            (
                serde_json::json!({"tolerations": []}),
                false,
                "falsy tolerations skipped by with",
            ),
        ],
    )?;
    assert_local_overflow_losses(&losses);
    Ok(())
}

fn assert_local_overflow_losses(losses: &crate::losses::LossReport) {
    assert!(
        !losses.paths.values().flatten().any(|entry| {
            matches!(
                entry.site.as_str(),
                "LayoutOverflow" | "LayoutBudget" | "LayoutUnreadable"
            )
        }),
        "superposed neutral branches must not overflow layout contexts: {losses:?}"
    );
}

#[test]
fn false_rejection_control_branch_changing_sibling_indentation_does_not_place_sibling() {
    // Helm 4.2.3 renders `tolerations:` under `spec.template.spec.extra.nested.tolerations`
    // when `.Values.wrap` is true, NOT `spec.template.spec.tolerations`. Even under layout
    // overflow, local degradation must NOT claim `spec.template.spec.tolerations` for `wrap=true`.
    let source = indoc! {r"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: demo
        spec:
          template:
            spec:
              {{- if .Values.a1 }}
              {{- if not .Values.b1 }}
              x1:
              {{- end }}
                y1: 1
              {{- end }}
              {{- if .Values.a2 }}
              {{- if not .Values.b2 }}
              x2:
              {{- end }}
                y2: 2
              {{- end }}
              {{- if .Values.a3 }}
              {{- if not .Values.b3 }}
              x3:
              {{- end }}
                y3: 3
              {{- end }}
              {{- if .Values.a4 }}
              {{- if not .Values.b4 }}
              x4:
              {{- end }}
                y4: 4
              {{- end }}
              {{- if .Values.a5 }}
              {{- if not .Values.b5 }}
              x5:
              {{- end }}
                y5: 5
              {{- end }}
              {{- if .Values.a6 }}
              {{- if not .Values.b6 }}
              x6:
              {{- end }}
                y6: 6
              {{- end }}
              {{- if .Values.wrap }}
              extra:
                nested:
              {{- end }}
                  {{- with .Values.tolerations }}
                  tolerations:
                    {{- toYaml . | nindent 12 }}
                  {{- end }}
    "};
    let defines = DefineIndex::new();
    let ir = SymbolicIrContext::new(&defines)
        .generate_contract_ir(source)
        .finalize();
    let tol = deployment_rows(
        ir.uses(),
        "tolerations",
        &["spec", "template", "spec", "tolerations"],
    );
    // Any placement at spec.template.spec.tolerations MUST exclude wrap=true (or be absent).
    let wrap = ValuesPath::parse("wrap");
    for row in &tol {
        assert!(
            row.condition.disjuncts().iter().all(|conjunction| {
                conjunction.iter().any(|guard| {
                    matches!(
                        guard.kind(),
                        helm_schema_core::PredicateKind::Not(inner)
                            if matches!(
                                inner.kind(),
                                helm_schema_core::PredicateKind::Guard(Guard::Truthy { path })
                                    if *path == wrap
                            )
                    )
                })
            }),
            "must never place sibling at spec.template.spec.tolerations when wrap=true: {row:#?}"
        );
    }
}

#[test]
fn false_rejection_control_block_scalar_branch_does_not_place_swallowed_sibling() {
    // Helm 4.2.3 swallows `tolerations:` as plain text inside `note: |` when `.Values.openBlock`
    // is true, so Kubernetes accepts any value for `.Values.tolerations` there.
    let source = indoc! {r"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: demo
        spec:
          template:
            spec:
              serviceAccountName: default
              {{- if .Values.a1 }}
              {{- if not .Values.b1 }}
              x1:
              {{- end }}
                y1: 1
              {{- end }}
              {{- if .Values.a2 }}
              {{- if not .Values.b2 }}
              x2:
              {{- end }}
                y2: 2
              {{- end }}
              {{- if .Values.a3 }}
              {{- if not .Values.b3 }}
              x3:
              {{- end }}
                y3: 3
              {{- end }}
              {{- if .Values.a4 }}
              {{- if not .Values.b4 }}
              x4:
              {{- end }}
                y4: 4
              {{- end }}
              {{- if .Values.a5 }}
              {{- if not .Values.b5 }}
              x5:
              {{- end }}
                y5: 5
              {{- end }}
              {{- if .Values.a6 }}
              {{- if not .Values.b6 }}
              x6:
              {{- end }}
                y6: 6
              {{- end }}
              {{- if .Values.openBlock }}
              note: |
              {{- else }}
              note: ok
              {{- end }}
                {{- with .Values.tolerations }}
                tolerations:
                  {{- toYaml . | nindent 10 }}
                {{- end }}
    "};
    let defines = DefineIndex::new();
    let ir = SymbolicIrContext::new(&defines)
        .generate_contract_ir(source)
        .finalize();
    let tol = deployment_rows(
        ir.uses(),
        "tolerations",
        &["spec", "template", "spec", "tolerations"],
    );
    sim_assert_eq!(have: tol.len(), want: 0);
}

#[test]
fn false_rejection_control_unquoted_raw_hole_in_overflow_blocks_local_skip() {
    // An unquoted raw `{{ .Values.raw }}` inside an overflowing branch can inject newlines and
    // re-parent `tolerations:` (e.g., `raw: "ok\nwrapper:\n  sub:"`), so local degradation must
    // not silently drop the branch and claim unconditional placement on `tolerations`.
    let source = indoc! {r"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: demo
        spec:
          template:
            spec:
              serviceAccountName: default
              {{- if .Values.a1 }}
              {{- if not .Values.b1 }}
              x1:
              {{- end }}
                y1: 1
              {{- end }}
              {{- if .Values.a2 }}
              {{- if not .Values.b2 }}
              x2:
              {{- end }}
                y2: 2
              {{- end }}
              {{- if .Values.a3 }}
              {{- if not .Values.b3 }}
              x3:
              {{- end }}
                y3: 3
              {{- end }}
              {{- if .Values.a4 }}
              {{- if not .Values.b4 }}
              x4:
              {{- end }}
                y4: 4
              {{- end }}
              {{- if .Values.a5 }}
              {{- if not .Values.b5 }}
              x5:
              {{- end }}
                y5: 5
              {{- end }}
              {{- if .Values.a6 }}
              {{- if not .Values.b6 }}
              x6:
              {{- end }}
                y6: 6
              {{- end }}
              {{- if .Values.rawOn }}
              {{- if not .Values.rawWrap }}
              annotations:
              {{- end }}
                rawKey: {{ .Values.raw }}
              {{- end }}
              {{- with .Values.tolerations }}
              tolerations:
                {{- toYaml . | nindent 8 }}
              {{- end }}
    "};
    let defines = DefineIndex::new();
    let ir = SymbolicIrContext::new(&defines)
        .generate_contract_ir(source)
        .finalize();
    let tol = deployment_rows(
        ir.uses(),
        "tolerations",
        &["spec", "template", "spec", "tolerations"],
    );
    // Must not claim unconditional `Truthy(tolerations)` without guarding `rawOn`/`raw`.
    assert!(
        !tol.iter().any(|row| {
            row.single_guard_conjunction()
                == vec![Guard::Truthy {
                    path: ValuesPath::parse("tolerations"),
                }]
        }),
        "must not claim unconditional placement across an unquoted raw hole: {tol:#?}"
    );
}

fn run_chart_template(chart: &str, template_file: &str) -> eyre::Result<crate::FinalizedContract> {
    let chart_dir = test_util::workspace_testdata().join("charts").join(chart);
    let templates = chart_dir.join("templates");
    let mut defines = DefineIndex::new();
    for entry in std::fs::read_dir(&templates)? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "tpl") {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("_helpers.tpl");
            defines.add_file_source(
                &format!("{chart}/templates/{name}"),
                &std::fs::read_to_string(&path)?,
            );
        }
    }
    let mut static_root_strings = std::collections::BTreeMap::new();
    let chart_yaml_path = if chart_dir.join("Chart.yaml").exists() {
        chart_dir.join("Chart.yaml")
    } else {
        chart_dir.join("Chart.template.yaml")
    };
    let chart_yaml = std::fs::read_to_string(&chart_yaml_path)?;
    static_root_strings.insert(
        vec!["Chart".to_owned(), "Name".to_owned()],
        chart.to_owned(),
    );
    static_root_strings.insert(
        vec!["Template".to_owned(), "BasePath".to_owned()],
        format!("{chart}/templates"),
    );
    for (field, key) in [
        ("name:", "Name"),
        ("version:", "Version"),
        ("appVersion:", "AppVersion"),
    ] {
        if let Some(line) = chart_yaml.lines().find(|line| line.starts_with(field)) {
            let raw = line
                .trim_start_matches(field)
                .trim()
                .trim_matches(['"', '\'']);
            let value = if raw.contains("{{") { "1.0.0" } else { raw };
            static_root_strings.insert(vec!["Chart".to_owned(), key.to_owned()], value.to_owned());
        }
    }
    let source = std::fs::read_to_string(templates.join(template_file))?;
    let source_path = format!("{chart}/templates/{template_file}");
    let charts = [crate::SymbolicChart {
        namespace: chart.to_owned(),
        values_path: ValuesPath::parse(""),
        enabled: helm_schema_core::Predicate::True,
        static_root_strings,
    }];
    let mut templates_vec = vec![(source_path, source)];
    if templates.join("configmap.yaml").exists() {
        templates_vec.push((
            format!("{chart}/templates/configmap.yaml"),
            std::fs::read_to_string(templates.join("configmap.yaml"))?,
        ));
    }
    let sources = templates_vec
        .iter()
        .map(|(path, src)| crate::SymbolicTemplate {
            source: src,
            source_path: path,
        })
        .collect::<Vec<_>>();
    let mut contracts =
        SymbolicIrContext::new(&defines).generate_contract_irs_for_render_graph(&sources, &charts);
    Ok(contracts.files.remove(0).finalize())
}

#[test]
fn cert_manager_deployment_template_places_tolerations() -> eyre::Result<()> {
    let ir = run_chart_template("cert-manager", "deployment.yaml")?;
    let tol = deployment_rows(
        ir.uses(),
        "tolerations",
        &["spec", "template", "spec", "tolerations"],
    );
    assert!(
        !tol.is_empty(),
        "cert-manager Deployment tolerations must be placed"
    );
    Ok(())
}

#[test]
fn metrics_server_witness_places_node_selector() -> eyre::Result<()> {
    let ir = run_chart_template("metrics-server", "deployment.yaml")?;
    let rows = deployment_rows(
        ir.uses(),
        "nodeSelector",
        &["spec", "template", "spec", "nodeSelector"],
    );
    assert!(
        !rows.is_empty(),
        "metrics-server Deployment nodeSelector must be placed"
    );
    Ok(())
}

#[test]
fn uptime_kuma_witness_places_security_context() -> eyre::Result<()> {
    let ir = run_chart_template("uptime-kuma", "deployment.yaml")?;
    let rows = deployment_rows(
        ir.uses(),
        "securityContext",
        &[
            "spec",
            "template",
            "spec",
            "containers[*]",
            "securityContext",
        ],
    );
    assert!(
        !rows.is_empty(),
        "uptime-kuma Deployment securityContext must be placed"
    );
    Ok(())
}

#[test]
fn milvus_witness_places_tolerations_and_node_selector() -> eyre::Result<()> {
    let ir = run_chart_template("milvus", "standalone-deployment.yaml")?;
    let tol = deployment_rows(
        ir.uses(),
        "standalone.tolerations",
        &["spec", "template", "spec", "tolerations"],
    );
    let ns = deployment_rows(
        ir.uses(),
        "standalone.nodeSelector",
        &["spec", "template", "spec", "nodeSelector"],
    );
    assert!(
        !tol.is_empty(),
        "milvus standalone Deployment tolerations must be placed"
    );
    assert!(
        !ns.is_empty(),
        "milvus standalone Deployment nodeSelector must be placed"
    );
    Ok(())
}

fn dnf_holds(dnf: &helm_schema_core::GuardDnf, document: &serde_json::Value) -> eyre::Result<bool> {
    for conjunction in dnf.disjuncts() {
        let mut all = true;
        for predicate in conjunction {
            if !crate::tests::guard_oracle::predicate_holds(predicate, document)? {
                all = false;
                break;
            }
        }
        if all {
            return Ok(true);
        }
    }
    Ok(false)
}

fn any_row_holds(rows: &[&ContractUse], document: &serde_json::Value) -> eyre::Result<bool> {
    for row in rows {
        if dnf_holds(&row.condition, document)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn any_terminal_holds(
    signals: &helm_schema_core::ContractSchemaSignals,
    document: &serde_json::Value,
) -> eyre::Result<bool> {
    for clause in signals.terminal_clauses() {
        let mut all = true;
        for guard in clause {
            if !crate::tests::guard_oracle::predicate_holds(&guard.predicate(), document)? {
                all = false;
                break;
            }
        }
        if all {
            return Ok(true);
        }
    }
    Ok(false)
}

fn scalar_deployment_rows<'a>(
    uses: &'a [ContractUse],
    source_path: &str,
    yaml_path: &[&str],
) -> Vec<&'a ContractUse> {
    let source = ValuesPath::parse(source_path);
    uses.iter()
        .filter(|row| {
            row.source_expr == source
                && row
                    .path
                    .0
                    .iter()
                    .map(String::as_str)
                    .eq(yaml_path.iter().copied())
                && row.resource.as_ref().is_some_and(|resource| {
                    resource.api_version == "apps/v1" && resource.kind == "Deployment"
                })
        })
        .collect()
}

fn two_depth_conditional_to_yaml_ir() -> crate::FinalizedContract {
    let mut defines = DefineIndex::new();
    defines.add_file_source(
        "templates/_helpers.tpl",
        indoc! {r#"
            {{- define "demo.ud.labels" -}}
            {{- if .Values.labels }}
            {{- toYaml .Values.labels }}
            {{- end -}}
            {{- end -}}
            {{- define "demo.ud.annotations" -}}
            {{- if .Values.annotations }}
            {{- toYaml .Values.annotations }}
            {{- end -}}
            {{- end -}}
        "#},
    );
    let source = indoc! {r#"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: demo
          labels:
            component: "datacoord"
        {{ include "demo.ud.labels" . | indent 4 }}
          annotations:
        {{ include "demo.ud.annotations" . | indent 4 }}

        spec:
          replicas: {{ .Values.replicas }}
          template:
            metadata:
              labels:
                component: "datacoord"
        {{ include "demo.ud.labels" . | indent 8 }}
              annotations:
                checksum/config: "abc"
        {{ include "demo.ud.annotations" . | indent 8 }}
            spec:
              containers:
                - name: app
                  image: {{ .Values.image }}
    "#};
    SymbolicIrContext::new(&defines)
        .generate_contract_ir(source)
        .finalize()
}

#[test]
fn conditional_to_yaml_indent_all_four_empty_populated_combinations_place_replicas()
-> eyre::Result<()> {
    let ir = two_depth_conditional_to_yaml_ir();
    let replicas_rows = scalar_deployment_rows(ir.uses(), "replicas", &["spec", "replicas"]);
    let image_rows = scalar_deployment_rows(
        ir.uses(),
        "image",
        &["spec", "template", "spec", "containers[*]", "image"],
    );
    assert!(!replicas_rows.is_empty(), "spec.replicas must be placed");
    assert!(!image_rows.is_empty(), "container image must be placed");

    // Helm 4.2.3 renders valid Deployment manifests for all four empty/populated combinations
    // and for falsy/null/empty labels and annotations.
    let cases = [
        (
            "empty_empty",
            serde_json::json!({"labels": {}, "annotations": {}, "replicas": 1, "image": "busybox"}),
        ),
        (
            "pop_empty",
            serde_json::json!({"labels": {"a": "1"}, "annotations": {}, "replicas": 1, "image": "busybox"}),
        ),
        (
            "empty_pop",
            serde_json::json!({"labels": {}, "annotations": {"b": "2"}, "replicas": 1, "image": "busybox"}),
        ),
        (
            "pop_pop",
            serde_json::json!({"labels": {"a": "1"}, "annotations": {"b": "2"}, "replicas": 1, "image": "busybox"}),
        ),
        (
            "missing_both",
            serde_json::json!({"replicas": 1, "image": "busybox"}),
        ),
        (
            "null_both",
            serde_json::json!({"labels": null, "annotations": null, "replicas": 1, "image": "busybox"}),
        ),
        (
            "falsy_variants",
            serde_json::json!({"labels": "", "annotations": false, "replicas": 1, "image": "busybox"}),
        ),
        (
            "zero_empty_list",
            serde_json::json!({"labels": 0, "annotations": [], "replicas": 1, "image": "busybox"}),
        ),
    ];
    for (name, doc) in cases {
        let mut replicas_placed = false;
        for row in &replicas_rows {
            if dnf_holds(&row.condition, &doc)? {
                replicas_placed = true;
                break;
            }
        }
        assert!(replicas_placed, "{name}: spec.replicas must be placed");

        let mut image_placed = false;
        for row in &image_rows {
            if dnf_holds(&row.condition, &doc)? {
                image_placed = true;
                break;
            }
        }
        assert!(image_placed, "{name}: pod container image must be placed");
        sim_assert_eq!(
            have: any_terminal_holds(ir.schema_signals(), &doc)?,
            want: false
        );
    }
    Ok(())
}

#[test]
fn conditional_to_yaml_indent_malformed_and_marker_controls() -> eyre::Result<()> {
    let ir = two_depth_conditional_to_yaml_ir();
    let signals = ir.schema_signals();

    // Helm 4.2.3 aborts with YAML parse error when labels is a truthy scalar or list
    // under a mapping with sibling `component: "datacoord"`.
    let labels_scalar =
        serde_json::json!({"labels": "bad", "annotations": {}, "replicas": 1, "image": "busybox"});
    let labels_list =
        serde_json::json!({"labels": [1, 2], "annotations": {}, "replicas": 1, "image": "busybox"});
    sim_assert_eq!(have: any_terminal_holds(signals, &labels_scalar)?, want: true);
    sim_assert_eq!(have: any_terminal_holds(signals, &labels_list)?, want: true);

    // Helm 4.2.3 renders rc=0 when labels value or annotations is `"<no value>"`
    // (StripNoValue removes the marker): never falsely reject.
    let labels_marker = serde_json::json!({"labels": {"k": "<no value>"}, "annotations": {}, "replicas": 1, "image": "busybox"});
    let ann_marker = serde_json::json!({"labels": {}, "annotations": "<no value>", "replicas": 1, "image": "busybox"});
    sim_assert_eq!(have: any_terminal_holds(signals, &labels_marker)?, want: false);
    sim_assert_eq!(have: any_terminal_holds(signals, &ann_marker)?, want: false);
    Ok(())
}

#[test]
fn conditional_to_yaml_indent_duplicate_key_overwrite_control() -> eyre::Result<()> {
    let mut defines = DefineIndex::new();
    defines.add_file_source(
        "templates/_helpers.tpl",
        indoc! {r#"
            {{- define "demo.ud.labels" -}}
            {{- if .Values.labels }}
            {{- toYaml .Values.labels }}
            {{- end -}}
            {{- end -}}
        "#},
    );
    let source = indoc! {r#"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: demo
          labels:
            component: {{ .Values.component }}
        {{ include "demo.ud.labels" . | indent 4 }}
        spec:
          replicas: {{ .Values.replicas }}
    "#};
    let ir = SymbolicIrContext::new(&defines)
        .generate_contract_ir(source)
        .finalize();
    let comp_rows =
        scalar_deployment_rows(ir.uses(), "component", &["metadata", "labels", "component"]);
    let replicas_rows = scalar_deployment_rows(ir.uses(), "replicas", &["spec", "replicas"]);

    let empty_labels = serde_json::json!({"component": "base", "labels": {}, "replicas": 1});
    let disjoint_labels =
        serde_json::json!({"component": "base", "labels": {"env": "prod"}, "replicas": 1});
    let override_labels = serde_json::json!({
        "component": "base",
        "labels": {"component": "override"},
        "replicas": 1
    });

    // When `labels` is empty, `.Values.component` survives. When `labels` supplies
    // `component`, it overwrites the earlier key in Helm 4.2.3 and must not stay placed.
    assert!(any_row_holds(&comp_rows, &empty_labels)?);
    assert!(!any_row_holds(&comp_rows, &override_labels)?);
    // `spec.replicas` remains placed in all three cases (including disjoint populated `labels`).
    for doc in [&empty_labels, &disjoint_labels, &override_labels] {
        assert!(any_row_holds(&replicas_rows, doc)?);
    }

    // Literal conditional duplicate-key override: `.Values.component` survives iff `!override`.
    let literal_override_src = indoc! {r#"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: demo
          labels:
            component: {{ .Values.component }}
        {{- if .Values.override }}
            component: "override"
        {{- end }}
        spec:
          replicas: {{ .Values.replicas }}
    "#};
    let literal_ir = SymbolicIrContext::new(&defines)
        .generate_contract_ir(literal_override_src)
        .finalize();
    let lit_comp = scalar_deployment_rows(
        literal_ir.uses(),
        "component",
        &["metadata", "labels", "component"],
    );
    let lit_rep = scalar_deployment_rows(literal_ir.uses(), "replicas", &["spec", "replicas"]);
    let no_ov = serde_json::json!({"component": "base", "override": false, "replicas": 1});
    let yes_ov = serde_json::json!({"component": "base", "override": true, "replicas": 1});
    assert!(any_row_holds(&lit_comp, &no_ov)?);
    assert!(!any_row_holds(&lit_comp, &yes_ov)?);
    assert!(any_row_holds(&lit_rep, &no_ov)?);
    assert!(any_row_holds(&lit_rep, &yes_ov)?);
    Ok(())
}

#[test]
fn conditional_to_yaml_indent_structural_interference_controls() -> eyre::Result<()> {
    let mut defines = DefineIndex::new();
    defines.add_file_source(
        "templates/_helpers.tpl",
        indoc! {r#"
            {{- define "demo.ud.ann" -}}
            {{- if .Values.annotations }}
            {{- toYaml .Values.annotations }}
            {{- end -}}
            {{- end -}}
        "#},
    );

    // 1. Open-slot hijack: an arm opening `nested:` changes the destination of `extra`.
    let hijack_src = indoc! {"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: demo
          annotations:
        {{- if .Values.hijack }}
          nested:
        {{- end }}
            extra: {{ .Values.extra }}
        spec:
          replicas: {{ .Values.replicas }}
    "};
    let hijack_ir = SymbolicIrContext::new(&defines)
        .generate_contract_ir(hijack_src)
        .finalize();
    let ann_extra = scalar_deployment_rows(
        hijack_ir.uses(),
        "extra",
        &["metadata", "annotations", "extra"],
    );
    let nested_extra =
        scalar_deployment_rows(hijack_ir.uses(), "extra", &["metadata", "nested", "extra"]);
    let hijack_true = serde_json::json!({"hijack": true, "extra": "v", "replicas": 1});
    let hijack_false = serde_json::json!({"hijack": false, "extra": "v", "replicas": 1});
    assert!(any_row_holds(&ann_extra, &hijack_false)?);
    assert!(!any_row_holds(&ann_extra, &hijack_true)?);
    assert!(any_row_holds(&nested_extra, &hijack_true)?);

    // 2. Sequence after mapping under open slot: empty arm parses as sequence (Helm rc=0),
    // populated arm aborts (Helm rc=1).
    let seq_src = indoc! {r#"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: demo
        spec:
          extra:
        {{ include "demo.ud.ann" . | indent 4 }}
            - {{ .Values.item }}
    "#};
    let seq_ir = SymbolicIrContext::new(&defines)
        .generate_contract_ir(seq_src)
        .finalize();
    let empty_ann = serde_json::json!({"annotations": {}, "item": "x"});
    let pop_ann = serde_json::json!({"annotations": {"a": "1"}, "item": "x"});
    let item_rows = scalar_deployment_rows(seq_ir.uses(), "item", &["spec", "extra[*]"]);
    assert!(any_row_holds(&item_rows, &empty_ann)?);
    assert!(!any_row_holds(&item_rows, &pop_ann)?);
    Ok(())
}

#[test]
fn milvus_datacoord_deployment_places_replicas_for_all_four_label_annotation_states()
-> eyre::Result<()> {
    let ir = run_chart_template("milvus", "datacoord-deployment.yaml")?;
    let rows = scalar_deployment_rows(ir.uses(), "dataCoordinator.replicas", &["spec", "replicas"]);
    assert!(
        !rows.is_empty(),
        "milvus datacoord Deployment dataCoordinator.replicas must be placed"
    );
    let base = |labels: serde_json::Value, annotations: serde_json::Value| {
        serde_json::json!({
            "cluster": {"enabled": true},
            "dataCoordinator": {"enabled": true, "replicas": false},
            "labels": labels,
            "annotations": annotations,
            "nameOverride": "",
            "fullnameOverride": ""
        })
    };
    let cases = [
        (
            "empty_empty",
            base(serde_json::json!({}), serde_json::json!({})),
        ),
        (
            "pop_empty",
            base(serde_json::json!({"a": "b"}), serde_json::json!({})),
        ),
        (
            "empty_pop",
            base(serde_json::json!({}), serde_json::json!({"x": "y"})),
        ),
        (
            "pop_pop",
            base(serde_json::json!({"a": "b"}), serde_json::json!({"x": "y"})),
        ),
    ];
    for (name, doc) in cases {
        let mut placed = false;
        for row in &rows {
            if dnf_holds(&row.condition, &doc)? {
                placed = true;
                break;
            }
        }
        assert!(
            placed,
            "{name}: dataCoordinator.replicas placement guard must hold on milvus datacoord-deployment.yaml"
        );
    }
    Ok(())
}

#[test]
fn printf_one_arg_percent_free_string_domain_preserves_downstream_placement() -> eyre::Result<()> {
    let defines = DefineIndex::new();
    let charts = [crate::SymbolicChart {
        namespace: "demo".to_owned(),
        values_path: ValuesPath::parse(""),
        enabled: helm_schema_core::Predicate::True,
        static_root_strings: std::collections::BTreeMap::new(),
    }];

    // Positive: 1-arg `printf .Release.Name` and `printf .Release.Namespace` piped through
    // `trunc 63 | trimSuffix "-"` keep their `%`-free DNS-label domains and do not poison
    // downstream placements (Helm 4.2.3 receipt `printf-one-arg.json`).
    let ok_src = indoc! {r#"
        apiVersion: v1
        kind: Service
        metadata:
          name: {{ printf .Release.Name | trunc 63 | trimSuffix "-" }}
          namespace: {{ printf .Release.Namespace | trunc 63 | trimSuffix "-" }}
        spec:
          ports:
            - port: {{ .Values.port }}
    "#};
    let ok_sources = [crate::SymbolicTemplate {
        source: ok_src,
        source_path: "demo/templates/service.yaml",
    }];
    let mut ok_contracts = SymbolicIrContext::new(&defines)
        .generate_contract_irs_for_render_graph(&ok_sources, &charts);
    let ok_ir = ok_contracts.files.remove(0).finalize();
    let port_rows: Vec<_> = ok_ir
        .uses()
        .iter()
        .filter(|row| {
            row.source_expr == ValuesPath::parse("port")
                && row
                    .path
                    .0
                    .iter()
                    .map(String::as_str)
                    .eq(["spec", "ports[*]", "port"])
                && row
                    .resource
                    .as_ref()
                    .is_some_and(|r| r.api_version == "v1" && r.kind == "Service")
        })
        .collect();
    assert!(!port_rows.is_empty(), "spec.ports[*].port must be placed");
    assert!(any_row_holds(&port_rows, &serde_json::json!({"port": 80}))?);

    // Negative controls (Helm 4.2.3 receipt `printf-one-arg.json`):
    // - extra operand (`printf .Release.Name "extra"` -> `"rel%!(EXTRA string=extra)"`) must NOT
    //   be treated as identity.
    // - unknown user input (`printf .Values.fmt`) can contain `%` or non-strings -> must widen,
    //   never emit a false terminal on `"hello"` or `"100%s"`.
    let extra_src = indoc! {r#"
        apiVersion: v1
        kind: Service
        metadata:
          name: {{ printf .Release.Name "extra" }}
        spec:
          ports:
            - port: {{ .Values.port }}
    "#};
    let extra_sources = [crate::SymbolicTemplate {
        source: extra_src,
        source_path: "demo/templates/service.yaml",
    }];
    let mut extra_contracts = SymbolicIrContext::new(&defines)
        .generate_contract_irs_for_render_graph(&extra_sources, &charts);
    let extra_ir = extra_contracts.files.remove(0).finalize();
    let extra_ports: Vec<_> = extra_ir
        .uses()
        .iter()
        .filter(|row| {
            row.source_expr == ValuesPath::parse("port")
                && row
                    .path
                    .0
                    .iter()
                    .map(String::as_str)
                    .eq(["spec", "ports[*]", "port"])
        })
        .collect();
    assert!(
        extra_ports.is_empty(),
        "2-arg printf with non-constant format must not be treated as identity"
    );

    let neg_src = indoc! {"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: demo
        data:
          user: {{ printf .Values.fmt | quote }}
    "};
    let neg_sources = [crate::SymbolicTemplate {
        source: neg_src,
        source_path: "demo/templates/cm.yaml",
    }];
    let mut neg_contracts = SymbolicIrContext::new(&defines)
        .generate_contract_irs_for_render_graph(&neg_sources, &charts);
    let neg_ir = neg_contracts.files.remove(0).finalize();
    sim_assert_eq!(
        have: any_terminal_holds(neg_ir.schema_signals(), &serde_json::json!({"fmt": "hello"}))?,
        want: false
    );
    sim_assert_eq!(
        have: any_terminal_holds(neg_ir.schema_signals(), &serde_json::json!({"fmt": "100%s"}))?,
        want: false
    );
    Ok(())
}

#[test]
fn metabase_service_places_external_port_without_name_overrides() -> eyre::Result<()> {
    let ir = run_chart_template("metabase", "service.yaml")?;
    let port_rows: Vec<_> = ir
        .uses()
        .iter()
        .filter(|row| {
            row.source_expr == ValuesPath::parse("service.externalPort")
                && row
                    .path
                    .0
                    .iter()
                    .map(String::as_str)
                    .eq(["spec", "ports[*]", "port"])
                && row
                    .resource
                    .as_ref()
                    .is_some_and(|r| r.api_version == "v1" && r.kind == "Service")
        })
        .collect();
    assert!(
        !port_rows.is_empty(),
        "metabase Service service.externalPort must be placed"
    );
    let doc = serde_json::json!({
        "nameOverride": "",
        "fullnameOverride": "",
        "fullnamespaceOverride": "",
        "service": {
            "type": "ClusterIP",
            "externalPort": false,
            "internalPort": 3000,
            "name": "metabase",
            "labels": {},
            "annotations": {}
        },
        "monitoring": {"enabled": false}
    });
    assert!(
        any_row_holds(&port_rows, &doc)?,
        "metabase Service must place service.externalPort when fullnameOverride and fullnamespaceOverride are empty"
    );
    Ok(())
}

#[test]
fn astra1_optional_sequence_item_decodes_nil_when_absent() -> eyre::Result<()> {
    // Helm 4.2.3 receipt `astra1-optional-seq-value.json`:
    // flag=false -> `[null]` (immutable absent), flag=true -> `["prod"]` (immutable placed).
    let defines = DefineIndex::new();
    let source = indoc! {r#"
        {{- define "opts" -}}
        - {{ if .Values.flag }}prod{{ end }}
        {{- end -}}
        {{- $a := include "opts" . | fromYamlArray -}}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: probe
        {{ if index $a 0 }}immutable: {{ .Values.x }}
        {{ end }}data:
          seen: ok
    "#};
    let ir = SymbolicIrContext::new(&defines)
        .generate_contract_ir(source)
        .finalize();
    let imm_rows: Vec<_> = ir
        .uses()
        .iter()
        .filter(|row| {
            row.source_expr == ValuesPath::parse("x")
                && row.path.0.iter().map(String::as_str).eq(["immutable"])
        })
        .collect();
    assert!(
        !any_row_holds(&imm_rows, &serde_json::json!({"flag": false, "x": 7}))?,
        "flag=false decodes [null] in Helm 4.2.3 and must not place immutable"
    );
    assert!(
        any_row_holds(&imm_rows, &serde_json::json!({"flag": true, "x": 7}))?,
        "flag=true decodes [\"prod\"] in Helm 4.2.3 and must place immutable"
    );
    Ok(())
}

#[test]
fn astra2_comment_swallowing_newline_preserves_continuation_differences() -> eyre::Result<()> {
    let defines = DefineIndex::new();
    // Helm 4.2.3 receipt `astra2a-comment-swallow-map.json`:
    // flag=false -> `[null]` (immutable absent), flag=true -> `[{}]` (immutable placed).
    let map_source = indoc! {r#"
        {{- define "opts" -}}
        - # note{{ if .Values.flag }} extra
        {{ end }}  {}
        {{- end -}}
        {{- $a := include "opts" . | fromYamlArray -}}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: probe
        {{ if kindIs "map" (index $a 0) }}immutable: {{ .Values.x }}
        {{ end }}data:
          seen: ok
    "#};
    let map_ir = SymbolicIrContext::new(&defines)
        .generate_contract_ir(map_source)
        .finalize();
    let map_rows: Vec<_> = map_ir
        .uses()
        .iter()
        .filter(|row| {
            row.source_expr == ValuesPath::parse("x")
                && row.path.0.iter().map(String::as_str).eq(["immutable"])
        })
        .collect();
    assert!(
        !any_row_holds(&map_rows, &serde_json::json!({"flag": false, "x": 7}))?,
        "flag=false swallows `{{}}` into comment -> [null], must not place immutable"
    );

    // Helm 4.2.3 receipt `astra2b-comment-swallow-scalar.json`:
    // flag=false -> `[false]` (immutable absent), flag=true -> `["prod false"]` (immutable placed).
    let scalar_source = indoc! {r#"
        {{- define "opts" -}}
        - # note{{ if .Values.flag }} extra
        {{ end }}  prod
          false
        {{- end -}}
        {{- $a := include "opts" . | fromYamlArray -}}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: probe
        {{ if index $a 0 }}immutable: {{ .Values.x }}
        {{ end }}data:
          seen: ok
    "#};
    let scalar_ir = SymbolicIrContext::new(&defines)
        .generate_contract_ir(scalar_source)
        .finalize();
    let scalar_rows: Vec<_> = scalar_ir
        .uses()
        .iter()
        .filter(|row| {
            row.source_expr == ValuesPath::parse("x")
                && row.path.0.iter().map(String::as_str).eq(["immutable"])
        })
        .collect();
    assert!(
        !any_row_holds(&scalar_rows, &serde_json::json!({"flag": false, "x": 7}))?,
        "flag=false swallows `prod` into comment -> [false], must not place immutable"
    );
    Ok(())
}

#[test]
fn astra3_512_byte_validation_window_does_not_falsely_reject_valid_arm() -> eyre::Result<()> {
    // Helm 4.2.3 receipt `astra3-512b-validation-phase.json`:
    // flag=false places `\x01` at byte 511 -> go-yaml returns an Error map (`immutable` absent);
    // flag=true inserts `#`, pushing `\x01` to byte 512 -> `{"fixed":"ok","next":"ok"}`
    // (`immutable: 7` placed under `if $a.next`).
    let defines = DefineIndex::new();
    let pad = "a".repeat(486);
    let source = indoc::formatdoc! {"
        {{{{- define \"opts\" -}}}}
        fixed: ok
        {{{{ if .Values.flag }}}}#{{{{ end }}}}
        next: ok
        ...
        #{pad}\x01
        {{{{- end -}}}}
        {{{{- $a := include \"opts\" . | fromYaml -}}}}
        apiVersion: v1
        kind: ConfigMap
        metadata: {{name: probe}}
        {{{{ if $a.next }}}}immutable: {{{{ .Values.x }}}}
        {{{{ end }}}}data:
          seen: {{{{ $a | toJson | quote }}}}
    "};
    let ir = SymbolicIrContext::new(&defines)
        .generate_contract_ir(&source)
        .finalize();
    let imm_rows: Vec<_> = ir
        .uses()
        .iter()
        .filter(|row| {
            row.source_expr == ValuesPath::parse("x")
                && row.path.0.iter().map(String::as_str).eq(["immutable"])
        })
        .collect();
    assert!(
        !any_row_holds(&imm_rows, &serde_json::json!({"flag": false, "x": 7}))?,
        "flag=false decodes to Error map in Helm 4.2.3 and must not place immutable"
    );
    Ok(())
}

#[test]
fn astra4_nbsp_arm_is_not_treated_as_empty_yaml_whitespace() -> eyre::Result<()> {
    // Helm 4.2.3 receipt `astra4-nbsp-whitespace.json`:
    // flag=false decodes `mode: "\u{00a0}"` (truthy non-empty string -> `not $a.mode` false,
    // immutable absent); flag=true decodes `mode: false` (`not $a.mode` true -> immutable placed).
    let defines = DefineIndex::new();
    let source = indoc! {r#"
        {{- define "opts" -}}
        mode: {{ if .Values.flag }}false{{ else }} {{ end }}
        other: ok
        {{- end -}}
        {{- $a := include "opts" . | fromYaml -}}
        apiVersion: v1
        kind: ConfigMap
        metadata: {name: probe}
        {{ if not $a.mode }}immutable: {{ .Values.x }}
        {{ end }}data:
          seen: {{ $a | toJson | quote }}
    "#};
    let ir = SymbolicIrContext::new(&defines)
        .generate_contract_ir(source)
        .finalize();
    let imm_rows: Vec<_> = ir
        .uses()
        .iter()
        .filter(|row| {
            row.source_expr == ValuesPath::parse("x")
                && row.path.0.iter().map(String::as_str).eq(["immutable"])
        })
        .collect();
    assert!(
        !any_row_holds(&imm_rows, &serde_json::json!({"flag": false, "x": 7}))?,
        "flag=false decodes mode=NBSP (truthy string in go-yaml) and must not place immutable"
    );
    assert!(
        any_row_holds(&imm_rows, &serde_json::json!({"flag": true, "x": 7}))?,
        "flag=true decodes mode=false (`not $a.mode` true) and must place immutable"
    );
    Ok(())
}

#[test]
fn sol3_printf_with_format_verb_is_not_treated_as_identity() -> eyre::Result<()> {
    // Helm 4.2.3 receipt `sol3-printf-discriminating.json`:
    // - `printf .Values.fmt` with `fmt="100%s"` yields `"100%!s(MISSING)" != "100%s"`
    //   (`immutable` absent). An incorrect identity transfer would turn `eq $s "100%s"` into
    //   `Equals(fmt, "100%s")` and falsely place `immutable` for `fmt="100%s"`.
    // - `printf (ternary "alpha" "beta" .Values.flag)` is a non-constant `%`-free Select, so
    //   `eq $s "alpha"` preserves identity and places `immutable` iff `flag` is truthy.
    let defines = DefineIndex::new();
    let charts = [crate::SymbolicChart {
        namespace: "demo".to_owned(),
        values_path: ValuesPath::parse(""),
        enabled: helm_schema_core::Predicate::True,
        static_root_strings: std::collections::BTreeMap::new(),
    }];

    let var_source = indoc! {r#"
        {{- $s := printf .Values.fmt -}}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: probe
        {{ if eq $s "100%s" }}immutable: {{ .Values.x }}
        {{ end }}data:
          seen: {{ $s | quote }}
    "#};
    let var_sources = [crate::SymbolicTemplate {
        source: var_source,
        source_path: "demo/templates/cm.yaml",
    }];
    let mut var_contracts = SymbolicIrContext::new(&defines)
        .generate_contract_irs_for_render_graph(&var_sources, &charts);
    let var_ir = var_contracts.files.remove(0).finalize();
    let var_imm_rows: Vec<_> = var_ir
        .uses()
        .iter()
        .filter(|row| {
            row.source_expr == ValuesPath::parse("x")
                && row.path.0.iter().map(String::as_str).eq(["immutable"])
        })
        .collect();
    assert!(
        !any_row_holds(&var_imm_rows, &serde_json::json!({"fmt": "100%s", "x": 7}))?,
        "non-constant printf .Values.fmt must not be treated as identity for \"100%s\""
    );

    let sel_source = indoc! {r#"
        {{- $s := printf (ternary "alpha" "beta" .Values.flag) -}}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: probe
        {{ if eq $s "alpha" }}immutable: {{ .Values.x }}
        {{ end }}data:
          seen: {{ $s | quote }}
    "#};
    let sel_sources = [crate::SymbolicTemplate {
        source: sel_source,
        source_path: "demo/templates/cm.yaml",
    }];
    let mut sel_contracts = SymbolicIrContext::new(&defines)
        .generate_contract_irs_for_render_graph(&sel_sources, &charts);
    let sel_ir = sel_contracts.files.remove(0).finalize();
    let sel_imm_rows: Vec<_> = sel_ir
        .uses()
        .iter()
        .filter(|row| {
            row.source_expr == ValuesPath::parse("x")
                && row.path.0.iter().map(String::as_str).eq(["immutable"])
        })
        .collect();
    assert!(
        any_row_holds(&sel_imm_rows, &serde_json::json!({"flag": true, "x": 7}))?,
        "non-constant %-free Select passed to 1-arg printf must preserve identity"
    );
    assert!(
        !any_row_holds(&sel_imm_rows, &serde_json::json!({"flag": false, "x": 7}))?,
        "false arm of %-free Select yields \"beta\" != \"alpha\""
    );
    Ok(())
}

#[test]
fn wide_encoded_text_keeps_the_following_selected_yaml_field() -> eyre::Result<()> {
    use serde_json::json;
    use std::fmt::Write as _;

    // Seven independent choices make 128 spellings and 255 scalar dispatch states.
    let mut helper = r#"{{ define "label" }}"#.to_owned();
    for index in 0..7 {
        write!(
            helper,
            "{{{{ if .Values.flag{index} }}}}x{{{{ else }}}}y{{{{ end }}}}"
        )?;
    }
    helper.push_str("{{ end }}");
    let mut defines = DefineIndex::new();
    defines.add_file_source("templates/_helpers.tpl", &helper);
    let source = indoc! {r#"
        {{- $pool := .Values.first -}}
        {{- if .Values.switch -}}{{- $pool = .Values.second -}}{{- end -}}
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: demo
          annotations:
            label: {{ include "label" . | sha256sum }}
        spec:
          template:
            spec:
              nodeSelector:
                {{- toYaml $pool | nindent 8 }}
    "#};
    let ir = SymbolicIrContext::new(&defines)
        .generate_contract_ir(source)
        .finalize();
    let path = ["spec", "template", "spec", "nodeSelector"];
    let first = deployment_rows(ir.uses(), "first", &path);
    let second = deployment_rows(ir.uses(), "second", &path);
    for switch in [true, false] {
        let mut values = json!({"switch":switch, "first":["a"], "second":["b"]});
        for flag in [true, false] {
            for index in 0..7 {
                values[format!("flag{index}")] = json!(flag);
            }
            sim_assert_eq!(have: any_row_holds(&first, &values)?, want: !switch);
            sim_assert_eq!(have: any_row_holds(&second, &values)?, want: switch);
        }
    }
    Ok(())
}

#[test]
fn one_printed_map_keeps_the_following_field_under_its_guard() -> eyre::Result<()> {
    use serde_json::json;

    let mut defines = DefineIndex::new();
    defines.add_file_source(
        "templates/_helpers.tpl",
        indoc! {r#"
            {{- define "options" -}}
            {{- $options := dict -}}
            {{- if .Values.enabled -}}
              {{- if eq .Values.mode "one" -}}
                {{- $_ := set $options "runAsNonRoot" true -}}
              {{- end -}}
              {{- if eq .Values.mode "two" -}}
                {{- if .Values.extra -}}
                  {{- $_ := set $options "supplementalGroups" (list 42) -}}
                {{- else -}}
                  {{- $_ := set $options "runAsNonRoot" true -}}
                {{- end -}}
              {{- end -}}
            {{- end -}}
            {{- if .Values.custom -}}
              {{- toYaml .Values.custom -}}
            {{- else -}}
              {{- toYaml $options -}}
            {{- end -}}
            {{- end -}}
        "#},
    );
    let source = indoc! {r#"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: demo
        spec:
          template:
            spec:
              securityContext:
                {{- include "options" . | nindent 8 }}
              tolerations:
                {{- toYaml .Values.items | nindent 8 }}
    "#};
    let ir = SymbolicIrContext::new(&defines)
        .generate_contract_ir(source)
        .finalize();
    let rows = deployment_rows(
        ir.uses(),
        "items",
        &["spec", "template", "spec", "tolerations"],
    );
    for (enabled, mode, custom, expected) in [
        (true, "one", json!({}), true),
        (true, "two", json!({}), true),
        (false, "one", json!({}), true),
        (true, "one", json!({"runAsNonRoot":false}), true),
        (true, "one", json!({"key":"v\u{2028}spec:"}), false),
    ] {
        let doc = json!({"enabled":enabled,"mode":mode,"extra":true,"custom":custom,"items":[{"key":"v"}]});
        sim_assert_eq!(have: any_row_holds(&rows, &doc)?, want: expected, "following field under {doc}");
    }
    Ok(())
}

#[test]
fn partial_helper_text_after_collecting_lists_keeps_the_next_field() -> eyre::Result<()> {
    let mut defines = DefineIndex::new();
    defines.add_file_source(
        "templates/_helpers.tpl",
        indoc! {r#"
            {{- define "optional" -}}
            {{- $all := list -}}
            {{- range (list .Values.a .Values.b .Values.c .Values.d .Values.e) -}}
              {{- range .items -}}
                {{- if kindIs "map" . -}}
                  {{- $all = append $all .name -}}
                {{- else -}}
                  {{- $all = append $all . -}}
                {{- end -}}
              {{- end -}}
            {{- end -}}
            {{- if not (empty $all) -}}
            imagePullSecrets:{{ range $all }}
              - name: {{ . }}{{ end }}
            {{- end -}}
            {{- end -}}
        "#},
    );
    let source = indoc! {r#"
        apiVersion: apps/v1
        kind: Deployment
        metadata: {name: demo}
        spec:
          template:
            spec:
              {{- include "optional" . | nindent 6 }}
              nodeSelector: {{- toYaml .Values.pool | nindent 8 }}
    "#};
    let ir = SymbolicIrContext::new(&defines)
        .generate_contract_ir(source)
        .finalize();
    let rows = deployment_rows(
        ir.uses(),
        "pool",
        &["spec", "template", "spec", "nodeSelector"],
    );
    let mut empty = serde_json::json!({"pool": ["small"]});
    for group in ["a", "b", "c", "d", "e"] {
        empty[group] = serde_json::json!({"items": []});
    }
    sim_assert_eq!(have: any_row_holds(&rows, &empty)?, want: true);
    let mut quoted = empty;
    quoted["a"]["items"] = serde_json::json!(["\"value"]);
    quoted["pool"] = serde_json::json!("end\"");
    sim_assert_eq!(have: any_row_holds(&rows, &quoted)?, want: false);
    Ok(())
}
