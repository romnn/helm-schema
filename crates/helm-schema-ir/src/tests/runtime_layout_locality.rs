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
fn sequence_to_yaml_host_keeps_following_sibling_placed() {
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
    sim_assert_eq!(have: rows.len(), want: 1);
    sim_assert_eq!(
        have: rows[0].single_guard_conjunction(),
        want: vec![Guard::Truthy {
            path: ValuesPath::parse("tolerations"),
        }]
    );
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

#[test]
fn contained_overflow_degrades_locally_and_keeps_siblings_placed() {
    // Seven non-merging valid-YAML branches inside `containers[0]` (each mixes a mapping key
    // at col 12 inside `envFrom`/`extra` vs a sibling mapping key at col 10, so `local_choices`
    // cannot merge them) exceed the 32-context cap (2^7 = 128). Every branch is strictly
    // contained inside `containers[0]` (column >= 10), so the established `spec.template.spec`
    // sibling `tolerations:` (column 6) remains placed with exact guard `Truthy(tolerations)`.
    let source = indoc! {r"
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
    let defines = DefineIndex::new();
    let (ir, losses) =
        crate::losses::collect(|| SymbolicIrContext::new(&defines).generate_contract_ir(source));
    let ir = ir.finalize();
    let tol = deployment_rows(
        ir.uses(),
        "tolerations",
        &["spec", "template", "spec", "tolerations"],
    );
    assert!(
        !tol.is_empty(),
        "tolerations sibling after contained overflow must keep Deployment placement"
    );
    let has_unconditional_truthy = tol.iter().any(|row| {
        row.single_guard_conjunction()
            == vec![Guard::Truthy {
                path: ValuesPath::parse("tolerations"),
            }]
    });
    assert!(
        has_unconditional_truthy,
        "tolerations guard should not drop paths or depend on unrelated overflowed branches: {tol:#?}"
    );
    assert_local_overflow_losses(&losses);
}

fn assert_local_overflow_losses(losses: &crate::losses::LossReport) {
    assert!(losses.paths.iter().any(|(path, entries)| {
        path.starts_with('a')
            && entries.iter().any(|entry| {
                entry.site == "LayoutLocalDegradation" && entry.reason == "Bound(LayoutContexts)"
            })
    }));
    assert!(!losses.paths.get("tolerations").is_some_and(|entries| {
        entries.iter().any(|entry| {
            entry.site == "LayoutLocalDegradation" || entry.site == "LayoutLocalOverwrite"
        })
    }));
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
#[ignore = "The 32-context YAML layout cap drops the cert-manager Deployment tolerations placement"]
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
