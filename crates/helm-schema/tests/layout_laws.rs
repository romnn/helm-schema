//! Layout laws of the fa-cause B1 bucket: placements that survive independent regions, range
//! continuations, optional payloads and inline choices, and payload containment.
//!
//! Every expectation is Helm 4.2.3's verdict with the strict Kubernetes v1.29 bundle: a
//! document is accepted exactly when Helm renders it and every rendered resource validates.
//! Receipts: `transfer/helm-receipts/layout/` (`cell_matrix` over the same charts, written by
//! `gen.py`).

use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use color_eyre::eyre::{self, WrapErr as _};
use helm_schema::AnalysisSession;
use helm_schema::generation::{AuthoringPolicy, DeclaredTypes, GenerateOptions, SchemaProfile};
use helm_schema::provider::ProviderOptions;
use helm_schema_test_support::helm::adjudication::{KUBERNETES_RELEASE, PinnedHelmChart};
use helm_schema_test_support::helm::invocation::HelmRunner;
use indoc::{formatdoc, indoc};
use serde_json::{Value, json};
use test_util::prelude::sim_assert_eq;
use vfs::{MemoryFS, VfsPath};

use judged_chart::Kubernetes;

#[path = "common/judged_chart.rs"]
mod judged_chart;

const HEAD: &str = indoc! {r#"
    apiVersion: apps/v1
    kind: Deployment
    metadata:
      name: x
    spec:
      replicas: {{ .Values.replicas }}
      selector:
        matchLabels:
          app: x
      template:
        metadata:
          labels:
            app: x
        spec:
          containers:
          - args:
            - "--fixed"
"#};

const TAIL: &str = concat!(
    "        image: nginx\n",
    "        name: manager\n",
    "        resources:\n",
    "          {{- toYaml .Values.resources | nindent 10 }}\n",
);

fn regions(count: usize, item: impl Fn(usize) -> String) -> String {
    (1..=count)
        .map(|index| {
            formatdoc! {"
                        {{{{- if .Values.f{index} }}}}
                {item}
                        {{{{- end }}}}
                ",
                item = item(index),
            }
        })
        .collect()
}

fn flag_regions() -> String {
    regions(6, |index| {
        format!("        - \"--f{index}={{{{ .Values.f{index} }}}}\"")
    })
}

const LAW_CHART: &str = indoc! {"
    apiVersion: v2
    name: layout-law
    version: 1.0.0
    appVersion: 0.27.6
"};

fn schema_with_crd(
    template: &str,
    crd: Option<&str>,
    defaults: &Value,
    declared_types: DeclaredTypes,
) -> eyre::Result<Value> {
    let chart_dir = VfsPath::new(MemoryFS::new());
    test_util::write(&chart_dir.join("Chart.yaml")?, LAW_CHART)?;
    test_util::write(&chart_dir.join("values.yaml")?, defaults.to_string())?;
    test_util::write(&chart_dir.join("templates/dep.yaml")?, template)?;
    if let Some(crd) = crd {
        test_util::write(&chart_dir.join("crds/widget.yaml")?, crd)?;
    }
    let bundle = test_util::workspace_testdata().join("provider-bundle");
    let session = AnalysisSession::new(GenerateOptions {
        chart_source: chart_dir.into(),
        include_tests: false,
        include_subchart_values: false,
        values_files: Vec::new(),
        infer_required: false,
        emission: SchemaProfile::Full.into(),
        authoring: AuthoringPolicy {
            declared_types,
            ..Default::default()
        },
        provider: ProviderOptions {
            k8s_versions: vec!["v1.29.0-standalone-strict".to_string()],
            k8s_schema_cache_dir: Some(bundle.join("kubernetes-json-schema-cache")),
            crd_catalog_cache_dir: Some(bundle.join("crds-catalog-cache")),
            allow_net: false,
            ..Default::default()
        },
    });
    Ok(session.into_generated_schema()?.schema)
}

/// Helm's coalescing of an override over the chart defaults (no null deletion is needed here).
fn coalesced(defaults: &Value, values: &Value) -> Value {
    match (defaults, values) {
        (Value::Object(base), Value::Object(over)) => {
            let mut merged = base.clone();
            for (key, value) in over {
                let next = merged
                    .get(key)
                    .map_or_else(|| value.clone(), |base| coalesced(base, value));
                merged.insert(key.clone(), next);
            }
            Value::Object(merged)
        }
        (_, value) => value.clone(),
    }
}

type Verdicts = Vec<(String, bool)>;

/// The schema's verdicts on each override coalesced over `defaults`, beside Helm's.
fn verdicts_for(
    template: &str,
    crd: Option<&str>,
    defaults: &Value,
    declared_types: DeclaredTypes,
    cases: &[(&str, Value, bool)],
) -> eyre::Result<(Verdicts, Verdicts)> {
    let schema = schema_with_crd(template, crd, defaults, declared_types)?;
    let validator = jsonschema::validator_for(&schema).wrap_err("compile generated schema")?;
    let have = cases
        .iter()
        .map(|(name, values, _)| {
            (
                (*name).to_owned(),
                validator.is_valid(&coalesced(defaults, values)),
            )
        })
        .collect();
    let want = cases
        .iter()
        .map(|(name, _, helm)| ((*name).to_owned(), *helm))
        .collect();
    Ok((have, want))
}

/// The schema's verdicts on each override coalesced over `defaults`, beside Helm's.
fn verdicts(
    template: &str,
    defaults: &Value,
    cases: &[(&str, Value, bool)],
) -> eyre::Result<(Verdicts, Verdicts)> {
    verdicts_for(template, None, defaults, DeclaredTypes::Annotate, cases)
}

fn flags(defaults: Value) -> Value {
    let mut defaults = defaults;
    if let Value::Object(fields) = &mut defaults {
        for index in 1..=6 {
            fields.insert(format!("f{index}"), json!(""));
        }
    }
    defaults
}

#[test]
fn law1_range_ending_in_a_quote_keeps_later_and_earlier_fields_placed() -> eyre::Result<()> {
    let template = formatdoc! {r#"
        {HEAD}        {{{{- range .Values.extra }}}}
                - "--extra={{{{ . }}}}"
                {{{{- end }}}}
        {regions}{TAIL}"#,
        regions = flag_regions(),
    };
    let defaults = flags(json!({"replicas": 1, "resources": {}, "extra": []}));
    let cases = [
        ("defaults", json!({}), true),
        ("res0", json!({"resources": 0}), false),
        ("repx", json!({"replicas": "x"}), false),
        (
            "res0-mix",
            json!({"resources": 0, "extra": ["a", "b"], "f1": "v", "f3": "w"}),
            false,
        ),
        (
            "mix-ok",
            json!({"extra": ["a", "b"], "f1": "v", "f3": "w"}),
            true,
        ),
    ];
    let (have, want) = verdicts(&template, &defaults, &cases)?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

/// The work one token may take does not depend on the tokens before it. Under a total for the whole
/// document, the check of `replicas` ended without a trace after 137 such lines.
#[test]
fn a_field_keeps_its_place_however_many_tokens_come_before_it() -> eyre::Result<()> {
    let mut images = String::new();
    let mut defaults = json!({"replicas": 1, "name": "n", "tag": "t", "suffix": "s"});
    for index in 0..160 {
        writeln!(
            images,
            r#"    k{index}: {{{{ printf "%s/%s:%s-%s" .Values.r{index} .Values.name .Values.tag .Values.suffix | quote }}}}"#
        )?;
        if let Value::Object(fields) = &mut defaults {
            fields.insert(format!("r{index}"), json!("r"));
        }
    }
    let template = HEAD.replacen(
        "  name: x\n",
        &format!("  name: x\n  annotations:\n{images}"),
        1,
    );
    let template = format!("{template}        image: nginx\n        name: manager\n");
    let cases = [
        ("defaults", json!({}), true),
        ("replicas-text", json!({"replicas": "x"}), false),
        ("replicas-number", json!({"replicas": 2}), true),
        (
            "replicas-text-with-another-registry",
            json!({"replicas": "x", "r159": "other"}),
            false,
        ),
    ];
    let (have, want) = verdicts(&template, &defaults, &cases)?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

#[test]
fn law2_optional_payload_keeps_later_and_earlier_fields_placed() -> eyre::Result<()> {
    let template = formatdoc! {r"
        {HEAD}        {{{{- if .Values.extraArgs }}}}
                {{{{- toYaml .Values.extraArgs | nindent 8 }}}}
                {{{{- end }}}}
        {regions}{TAIL}",
        regions = flag_regions(),
    };
    let defaults = flags(json!({"replicas": 1, "resources": {}, "extraArgs": []}));
    let cases = [
        ("defaults", json!({}), true),
        (
            "res0-args",
            json!({"resources": 0, "extraArgs": ["--x"]}),
            false,
        ),
        ("res0", json!({"resources": 0}), false),
        ("args-ok", json!({"extraArgs": ["--x"], "f2": "y"}), true),
        (
            "map-closes-seq-ok",
            json!({"extraArgs": {"tty": true}}),
            true,
        ),
        (
            "map-before-item-aborts",
            json!({"extraArgs": {"tty": true}, "f1": "v"}),
            false,
        ),
    ];
    let (have, want) = verdicts(&template, &defaults, &cases)?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

#[test]
fn law3_inline_choices_keep_later_and_earlier_fields_placed() -> eyre::Result<()> {
    let mut choices = String::new();
    for index in 1..=6 {
        writeln!(
            choices,
            "        - \"--m{index}={{{{ if .Values.f{index} }}}}a{{{{ else }}}}b{{{{ end }}}}\""
        )?;
    }
    let template = format!("{HEAD}{choices}{TAIL}");
    let defaults = flags(json!({"replicas": 1, "resources": {}}));
    let cases = [
        ("defaults", json!({}), true),
        ("res0", json!({"resources": 0}), false),
        ("res0-f1", json!({"resources": 0, "f1": "v"}), false),
        ("repx", json!({"replicas": "x"}), false),
    ];
    let (have, want) = verdicts(&template, &defaults, &cases)?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

#[test]
fn law4_kind_dispatched_env_block_keeps_later_fields_placed() -> eyre::Result<()> {
    let env_regions = regions(6, |index| {
        format!("        - name: F{index}\n          value: \"{{{{ .Values.f{index} }}}}\"")
    });
    let template = formatdoc! {r#"
        {HEAD}        env:
                {{{{- if kindIs "slice" .Values.env }}}}
                {{{{- toYaml .Values.env | nindent 8 }}}}
                {{{{- else }}}}
                {{{{- range $key, $val := .Values.env }}}}
                - name: {{{{ $key }}}}
                  value: {{{{ $val | quote }}}}
                {{{{- end }}}}
                {{{{- end }}}}
        {env_regions}{TAIL}"#,
    };
    let defaults = flags(json!({"replicas": 1, "resources": {}, "env": {}}));
    let cases = [
        ("defaults", json!({}), true),
        (
            "res0-map",
            json!({"resources": 0, "env": {"A": "b"}}),
            false,
        ),
        (
            "res0-list",
            json!({"resources": 0, "env": [{"name": "A", "value": "b"}]}),
            false,
        ),
        ("res0", json!({"resources": 0}), false),
        ("env-ok", json!({"env": {"A": "b"}, "f1": "x"}), true),
    ];
    let (have, want) = verdicts(&template, &defaults, &cases)?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

#[test]
fn law5_merged_labels_with_a_literal_sibling_keep_later_fields_placed() -> eyre::Result<()> {
    let template = indoc! {r#"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: x
          labels: {{- toYaml (merge (dict "a" "b") .Values.commonLabels) | nindent 4 }}
            app.kubernetes.io/component: x
        spec:
          replicas: {{ .Values.replicas }}
          selector:
            matchLabels:
              app: x
          template:
            metadata:
              labels:
                app: x
            spec:
              containers:
              - name: manager
                image: nginx
    "#};
    let defaults = json!({"replicas": 1, "commonLabels": {}});
    let cases = [
        ("defaults", json!({}), true),
        (
            "repx",
            json!({"replicas": "x", "commonLabels": {"k": "v"}}),
            false,
        ),
        (
            "sibling",
            json!({"commonLabels": {"app.kubernetes.io/component": "y"}}),
            true,
        ),
    ];
    let (have, want) = verdicts(template, &defaults, &cases)?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

/// Bitnami's `common.labels.standard` merges `.Values.commonLabels` and a `$default` dict carrying
/// `default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-"` through
/// `common.tplvalues.render | fromYaml | merge`. Later fields stay typed even when `nameOverride`
/// is truthy (regression guard for `empty_snapshot()` on refined scalar identities), while hazard
/// payloads and raw-string YAML inputs stay accepted.
#[test]
fn law5_bitnami_merged_labels_with_name_override_keep_later_fields_placed() -> eyre::Result<()> {
    let template = indoc! {r#"
        {{- define "t.name" -}}
        {{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" -}}
        {{- end -}}
        {{- define "t.render" -}}
        {{- $value := typeIs "string" .value | ternary .value (.value | toYaml) }}
        {{- if contains "{{" (toJson .value) }}
          {{- tpl $value .context }}
        {{- else }}
          {{- $value }}
        {{- end }}
        {{- end -}}
        {{- define "t.merge" -}}
        {{- $dst := dict -}}
        {{- range .values -}}
        {{- $dst = include "t.render" (dict "value" . "context" $.context) | fromYaml | merge $dst -}}
        {{- end -}}
        {{ $dst | toYaml }}
        {{- end -}}
        {{- $default := dict "app.kubernetes.io/name" (include "t.name" .) "app.kubernetes.io/instance" .Release.Name "app.kubernetes.io/managed-by" .Release.Service -}}
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: x
          labels: {{- include "t.merge" (dict "values" (list .Values.commonLabels $default) "context" $) | nindent 4 }}
            app.kubernetes.io/component: x
        spec:
          replicas: {{ .Values.replicas }}
          selector:
            matchLabels:
              app: x
          template:
            metadata:
              labels:
                app: x
            spec:
              containers:
              - name: manager
                image: nginx
    "#};
    let defaults = json!({"replicas": 1, "nameOverride": "", "commonLabels": {}});
    let cases = [
        ("defaults", json!({}), true),
        ("repx", json!({"replicas": "x"}), false),
        (
            "repx-name-override",
            json!({"replicas": "x", "nameOverride": "3"}),
            false,
        ),
        ("ok-name-override", json!({"nameOverride": "3"}), true),
        (
            "repx-common-labels",
            json!({"replicas": "x", "commonLabels": {"k": "v"}}),
            false,
        ),
        (
            "ok-raw-string-labels",
            json!({"commonLabels": "k: v"}),
            true,
        ),
    ];
    let (have, want) = verdicts(template, &defaults, &cases)?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

const ESCAPE: &str = indoc! {r"
    apiVersion: apps/v1
    kind: Deployment
    metadata:
      name: x
    spec:
      replicas: {{ .Values.replicas }}
      selector:
        matchLabels:
          app: x
      template:
        metadata:
          labels:
            app: x
          annotations:
            {{- toYaml .Values.ann | nindent 8 }}
        spec:
          containers:
          - name: manager
            image: nginx
"};

/// A later payload's U+2028 escapes its block and its `replicas: 1` wins over the earlier,
/// invalid one (go-yaml keeps the last duplicate), so Helm and Kubernetes accept the document.
#[test]
#[ignore = "red on line 539e8364 (inherited false rejection): the placement guard covers only the tokens before a node; owner layout S5, the chunk-wide guard"]
fn law6_later_escape_that_repairs_an_earlier_field_is_accepted() -> eyre::Result<()> {
    let defaults = json!({"replicas": 1, "ann": {}});
    let cases = [
        ("defaults", json!({}), true),
        (
            "escape",
            json!({"replicas": "x", "ann": {"k": "a\nb\u{2028}replicas: 1\u{2028}template:\u{2028}  metadata: {}"}}),
            true,
        ),
        ("repx", json!({"replicas": "x", "ann": {"a": "b"}}), false),
    ];
    let (have, want) = verdicts(ESCAPE, &defaults, &cases)?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

/// A later plain scalar's line break does not repair the earlier field: the continuation line
/// is part of the scalar, so Kubernetes still sees `replicas: x`.
#[test]
fn law6_later_plain_scalar_line_break_does_not_repair_an_earlier_field() -> eyre::Result<()> {
    let template = indoc! {r"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: x
        spec:
          replicas: {{ .Values.replicas }}
          selector:
            matchLabels:
              app: x
          template:
            metadata:
              labels:
                app: x
            spec:
              containers:
              - name: manager
                image: nginx
              serviceAccountName: {{ .Values.sa }}
    "};
    let defaults = json!({"replicas": 1, "sa": "default"});
    let cases = [
        ("defaults", json!({}), true),
        (
            "escape",
            json!({"replicas": "x", "sa": "y\n  replicas: 1"}),
            false,
        ),
        ("repx", json!({"replicas": "x"}), false),
    ];
    let (have, want) = verdicts(template, &defaults, &cases)?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

/// The defaults merge an empty layer into a one-member map beside a literal sibling, which Helm
/// renders; an abort needs the merged payload's exact members.
#[test]
fn law7_merged_payload_with_an_empty_layer_is_no_abort() -> eyre::Result<()> {
    let template = indoc! {r#"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: x
        spec:
          replicas: {{ .Values.replicas }}
          selector:
            matchLabels:
              app: x
          template:
            metadata:
              labels:
                app: x
              annotations:
                {{- toYaml (mergeOverwrite (deepCopy .Values.ann) .Values.b) | nindent 8 }}
                fixed: "1"
            spec:
              containers:
              - name: manager
                image: nginx
    "#};
    let defaults = json!({"replicas": 1, "ann": {"a": "b"}, "b": {}});
    let cases = [
        ("defaults", json!({}), true),
        ("repx", json!({"replicas": "x"}), false),
    ];
    let (have, want) = verdicts(template, &defaults, &cases)?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

/// Astra's six-choice reduction: all 64 flag combinations with an invalid and a valid
/// `resources`.
#[test]
fn six_independent_items_keep_a_later_payload_typed_for_every_combination() -> eyre::Result<()> {
    let mut items = String::new();
    for flag in "abcdef".chars() {
        writeln!(items, "        {{{{- if .Values.{flag} }}}}")?;
        writeln!(items, "        - \"--{flag}={{{{ .Values.a }}}}\"")?;
        writeln!(items, "        {{{{- end }}}}")?;
    }
    let template = formatdoc! {r"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: x
        spec:
          replicas: {{{{ .Values.replicas }}}}
          selector:
            matchLabels:
              app: x
          template:
            metadata:
              labels:
                app: x
            spec:
              containers:
              - name: x
                image: x
                args:
        {items}        resources:
                  {{{{- toYaml .Values.resources | nindent 10 }}}}
    "};
    let defaults = json!({"a": false, "b": false, "c": false, "d": false, "e": false, "f": false, "replicas": 1, "resources": {}});
    let mut cases = Vec::new();
    let mut names = Vec::new();
    for bits in 0..64_u32 {
        let mut values = serde_json::Map::new();
        for (index, flag) in "abcdef".chars().enumerate() {
            let on = bits & (1 << index) != 0;
            values.insert(
                flag.to_string(),
                if on { json!("on") } else { json!(false) },
            );
        }
        for (resources, valid) in [(json!(0), false), (json!({}), true)] {
            let mut values = values.clone();
            values.insert("resources".to_owned(), resources);
            names.push(format!("{bits:06b}-{valid}"));
            cases.push((Value::Object(values), valid));
        }
    }
    let cases = names
        .iter()
        .zip(cases)
        .map(|(name, (values, valid))| (name.as_str(), values, valid))
        .collect::<Vec<_>>();
    let (have, want) = verdicts(&template, &defaults, &cases)?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

/// A value that breaks the list it is printed into is refused although a loop below prints texts
/// that cannot be read: whether those are laid out differs per member and has no form for the whole
/// document, and the list does not depend on it. Helm 4.3.3 receipts over both choices, without and
/// with a member: a word, a number and a flag behind the fixed entry abort, a list renders.
#[test]
fn a_broken_list_is_refused_above_a_loop_of_unread_texts() -> eyre::Result<()> {
    let template = indoc! {r#"
        apiVersion: example.com/v1
        kind: Widget
        metadata:
          name: demo
        spec:
          k0: {{ if .Values.c0 }}[{{ else }}{{ "{" }}{{ end }}a{{ if .Values.c0 }}]{{ else }}: b}{{ end }}
          env:
          - name: MODE
            value: fixed
          {{- with .Values.shared }}
        {{ (tpl (toYaml .) $) | indent 2 }}
          {{- end }}
          {{- with .Values.env }}
          {{- toYaml . | nindent 2 }}
          {{- end }}
          {{- range .Values.items }}
          {{ .name }}:
          {{- if .text }}
            {{ .text }}
          {{- else }}
        {{ .raw | indent 4 }}
          {{- end }}
          {{- end }}
    "#};
    let mut cases = Vec::new();
    for key in ["shared", "env"] {
        for (name, printed, renders) in [
            ("no entry", json!([]), true),
            ("an entry", json!([{"name": "A", "value": "b"}]), true),
            ("a word", json!("word"), false),
            ("a number as text", json!("3"), false),
            ("a number", json!(1.5), false),
            ("a flag", json!(true), false),
        ] {
            for choice in [false, true] {
                for items in [json!([]), json!([{"name": "x", "text": "t"}])] {
                    let mut values = json!({"c0": choice, "items": items});
                    values[key] = printed.clone();
                    cases.push((name, values, renders));
                }
            }
        }
    }
    let defaults = json!({"c0": false, "shared": [], "env": [], "items": []});
    let (have, want) = verdicts(template, &defaults, &cases)?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

/// Payload contents that keep `toYaml` from writing the value as itself: an empty serialization
/// (reader-forbidden characters, NEL or an over-long key), a synthesized or stripped marker, a
/// merge key, and LS/PS escapes. Helm renders each, and Kubernetes accepts what it decodes.
#[test]
fn hazard_payloads_never_falsely_reject_the_typed_destination() -> eyre::Result<()> {
    let template = format!("{HEAD}{TAIL}");
    let defaults = json!({"replicas": 1, "resources": {}});
    let long = |count| {
        let mut resources = serde_json::Map::new();
        resources.insert("unexpected".to_owned(), json!(0));
        resources.insert("&".repeat(count), json!("x"));
        json!({ "resources": resources })
    };
    let cases = [
        ("defaults", json!({}), true),
        ("res0", json!({"resources": 0}), false),
        ("unexpected", json!({"resources": {"unexpected": 0}}), false),
        ("long-key-170", long(170), false),
        ("long-key", long(171), true),
        (
            "del",
            json!({"resources": {"unexpected": 0, "s": "\u{7f}"}}),
            true,
        ),
        (
            "nel-key",
            json!({"resources": {"unexpected": 0, "a\u{85}b": "x"}}),
            true,
        ),
        (
            "nel-marker",
            json!({"resources": "<no\u{85}value>{}"}),
            true,
        ),
        (
            "merge-key",
            json!({"resources": {"<<": {"limits": {"cpu": "1"}}}}),
            true,
        ),
        ("marker-str", json!({"resources": "<no value>{}"}), true),
        (
            "marker-dup",
            json!({"resources": {"limits": {"cpu": "x"}, "limits<no value>": {"cpu": "1"}}}),
            true,
        ),
        (
            "ls",
            json!({"resources": {"limits": {"cpu": "1\u{2028}requests:\u{2028}  cpu: x"}}}),
            true,
        ),
        (
            "ps",
            json!({"resources": {"limits": {"cpu": "1\u{2029}requests:\u{2029}  cpu: x"}}}),
            true,
        ),
    ];
    let (have, want) = verdicts(&template, &defaults, &cases)?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

/// Picking keys from a merged `toYaml | fromYaml` map preserves containment through decoded map
/// members, so later Service fields remain typed for contained inputs.
#[test]
fn law5_picked_merged_roundtrip_labels_keep_later_fields_placed() -> eyre::Result<()> {
    let template = indoc! {r#"
        apiVersion: v1
        kind: Service
        metadata:
          name: test
          labels:
            {{- pick (merge (dict) .Values.a .Values.b | toYaml | fromYaml) "k1" | toYaml | nindent 4 }}
        spec:
          ports:
            - port: {{ .Values.port }}
    "#};
    let defaults = json!({"a": {}, "b": {}, "port": 80});
    let cases = [
        ("defaults", json!({}), true),
        ("bad-port", json!({"port": "bad"}), false),
        (
            "bad-port-with-maps",
            json!({"a": {"k1": "v1"}, "b": {"k2": "v2"}, "port": "bad"}),
            false,
        ),
        (
            "ok-port-with-maps",
            json!({"a": {"k1": "v1"}, "b": {"k2": "v2"}, "port": 8080}),
            true,
        ),
    ];
    let (have, want) = verdicts(template, &defaults, &cases)?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

/// A multi-line `fromYaml` capture containing `.Release.Name` and a defaulted chart name proves
/// decoded scalar containment, keeping later Service fields typed.
#[test]
fn law5_from_yaml_capture_with_release_name_keeps_later_fields_placed() -> eyre::Result<()> {
    let template = indoc! {r#"
        {{- define "sel" -}}
        app.kubernetes.io/name: {{ default .Chart.Name .Values.nameOverride }}
        app.kubernetes.io/instance: {{ .Release.Name }}
        {{- end -}}
        apiVersion: v1
        kind: Service
        metadata:
          name: test
          labels:
            {{- include "sel" . | fromYaml | toYaml | nindent 4 }}
        spec:
          ports:
            - port: {{ .Values.port }}
    "#};
    let defaults = json!({"nameOverride": "", "port": 80});
    let cases = [
        ("defaults", json!({}), true),
        ("bad-port", json!({"port": "bad"}), false),
        (
            "bad-port-override",
            json!({"nameOverride": "custom", "port": "bad"}),
            false,
        ),
        (
            "ok-override",
            json!({"nameOverride": "custom", "port": 8080}),
            true,
        ),
    ];
    let (have, want) = verdicts(template, &defaults, &cases)?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

/// A `with` block guarding a conditional `toYaml` helper keeps later sibling fields constrained
/// across the inexact `with` choice via boundary under-approximation and DNF consensus.
#[test]
fn law5_conditional_with_annotations_keeps_later_fields_placed() -> eyre::Result<()> {
    let template = indoc! {r#"
        {{- define "ann" -}}
        {{- $a := merge (dict) (.component | default dict) (.context.Values.commonAnnotations | default dict) -}}
        {{- if gt (len (keys $a)) 0 -}}
        {{- toYaml $a -}}
        {{- end -}}
        {{- end -}}
        apiVersion: v1
        kind: Service
        metadata:
          name: test
          {{- with include "ann" (dict "context" . "component" .Values.annotations) }}
          annotations:
            {{- . | nindent 4 }}
          {{- end }}
        spec:
          selector:
            app.kubernetes.io/name: {{ default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" }}
    "#};
    let defaults = json!({"annotations": {}, "commonAnnotations": {}, "nameOverride": ""});
    let cases = [
        ("defaults", json!({}), true),
        ("numeric-name", json!({"nameOverride": "3"}), false),
        ("ok-name", json!({"nameOverride": "app"}), true),
    ];
    let (have, want) = verdicts(template, &defaults, &cases)?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

/// Review finding 1 (`1A_dict_forbidden_slot`): `Bool(false)` at a forbidden slot under
/// `additionalProperties: false` must still project through `serialized_yaml_provider_preimage`,
/// so an uncontained value (`\u{7f}`) that makes `toYaml` return `""` is accepted.
#[test]
fn s3_review_finding1_forbidden_slot_toyaml_accepts_uncontained() -> eyre::Result<()> {
    let template = indoc! {r#"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: x
        spec:
          replicas: 1
          selector:
            matchLabels:
              app: x
          template:
            metadata:
              labels:
                app: x
            spec:
              containers:
                - name: c
                  image: nginx
                  resources:
                    {{- toYaml (dict "bogus" .Values.bogus) | nindent 12 }}
    "#};
    // Exact review reproducer (`1A_dict_forbidden_slot`, `bogus: null`): uncontained DEL accepted.
    let (have, want) = verdicts_for(
        template,
        None,
        &json!({"bogus": null}),
        DeclaredTypes::Assert,
        &[("uncontained-del", json!({"bogus": "\u{7f}"}), true)],
    )?;
    sim_assert_eq!(have: have, want: want, "1A null default");
    // Non-null default: uncontained DEL accepted, contained non-default rejected.
    let (have, want) = verdicts_for(
        template,
        None,
        &json!({"bogus": "ok"}),
        DeclaredTypes::Assert,
        &[
            ("uncontained-del", json!({"bogus": "\u{7f}"}), true),
            ("contained-bad-key", json!({"bogus": "bad"}), false),
        ],
    )?;
    sim_assert_eq!(have: have, want: want, "1A string default");
    Ok(())
}

const DEPLOY_RESOURCES_HEAD: &str = indoc! {"
    apiVersion: apps/v1
    kind: Deployment
    metadata:
      name: x
    spec:
      replicas: 1
      selector:
        matchLabels:
          app: x
      template:
        metadata:
          labels:
            app: x
        spec:
          containers:
            - name: c
              image: nginx
              resources:
"};

/// Second independent review finding 1: six Helm-verified closed-slot `resources:` cases where
/// an uncontained `\u{7f}` makes `toYaml` return `""` (valid in Helm 4.2.3 + kubeconform
/// `-strict`), covering plain `dict`, `dict` with bad sibling, `merge`-first deletion, `pick`,
/// `tpl` over `dict | toYaml`, and `deepCopy` + `set`.
#[test]
fn s3_review2_finding1_six_toyaml_container_cases() -> eyre::Result<()> {
    let cases = [
        (
            "t-plain-dict",
            r#"{{- dict "unexpected" 0 "v" .Values.inject | toYaml | nindent 12 }}"#,
            json!({"inject": "ok"}),
            json!({"inject": "\u{7f}"}),
        ),
        (
            "z-dict-bad-sibling",
            r#"{{- dict "limits" (dict "cpu" .Values.cpu) "v" .Values.inject | toYaml | nindent 12 }}"#,
            json!({"cpu": "100m", "inject": "ok"}),
            json!({"cpu": true, "inject": "\u{7f}"}),
        ),
        (
            "z-merge-first-del",
            r#"{{- merge (dict "unexpected" 0) .Values.m | toYaml | nindent 12 }}"#,
            json!({"m": {}}),
            json!({"m": {"unexpected": 1, "k": "\u{7f}"}}),
        ),
        (
            "z-pick-del",
            r#"{{- pick .Values.res "unexpected" "k" | toYaml | nindent 12 }}"#,
            json!({"res": {"unexpected": 0, "k": "ok"}}),
            json!({"res": {"unexpected": 0, "k": "\u{7f}"}}),
        ),
        (
            "f-tpl-dict-del",
            r#"{{- tpl (dict "unexpected" 0 "k" .Values.s | toYaml) . | nindent 12 }}"#,
            json!({"s": "ok"}),
            json!({"s": "\u{7f}"}),
        ),
        (
            "w-set-member-del",
            r#"{{- $d := deepCopy .Values.m -}}{{- $_ := set $d "k" .Values.inject -}}{{- $d | toYaml | nindent 12 }}"#,
            json!({"m": {}, "inject": "ok"}),
            json!({"m": {"unexpected": 0}, "inject": "\u{7f}"}),
        ),
    ];
    for (label, body, defaults, override_values) in cases {
        let template = format!("{DEPLOY_RESOURCES_HEAD}            {body}\n");
        let (have, want) = verdicts_for(
            &template,
            None,
            &defaults,
            DeclaredTypes::Annotate,
            &[(label, override_values, true)],
        )?;
        sim_assert_eq!(have: have, want: want, "{label}");
    }
    Ok(())
}

/// Review finding 2 (`1B`, `1B2`, `1C`, `1D`, `3A2`, `3A3`, `3C`, `4D`): decomposed members of
/// `toYaml`/`toJson` maps (`dict`, `include`, `pick`, `merge`, non-finite float sibling, `<<`
/// merge key, `fromYaml` sibling) require whole-map containment so one uncontained sibling never
/// falsely rejects the erased map.
#[test]
fn s3_review_finding2_decomposed_map_members_require_whole_map_containment() -> eyre::Result<()> {
    let defaults = json!({"limits": {}, "requests": {}});
    let sibling_cases = [
        ("defaults", json!({}), true),
        (
            "uncontained-sibling",
            json!({"limits": 0, "requests": {"s": "\u{7f}"}}),
            true,
        ),
        ("contained-bad-limits", json!({"limits": 0}), false),
    ];

    // 1B2: direct dict.
    let direct_dict = format!(
        "{DEPLOY_RESOURCES_HEAD}            {{{{- toYaml (dict \"limits\" .Values.limits \"requests\" .Values.requests) | nindent 12 }}}}\n"
    );
    let (have, want) = verdicts_for(
        &direct_dict,
        None,
        &defaults,
        DeclaredTypes::Assert,
        &sibling_cases,
    )?;
    sim_assert_eq!(have: have, want: want, "1B2 direct dict");

    // 1B: include-wrapped dict.
    let include_dict = format!(
        "{{{{- define \"res\" -}}}}\n{{{{- toYaml (dict \"limits\" .Values.limits \"requests\" .Values.requests) -}}}}\n{{{{- end -}}}}\n{DEPLOY_RESOURCES_HEAD}            {{{{- include \"res\" . | nindent 12 }}}}\n"
    );
    let (have, want) = verdicts_for(
        &include_dict,
        None,
        &defaults,
        DeclaredTypes::Assert,
        &sibling_cases,
    )?;
    sim_assert_eq!(have: have, want: want, "1B include dict");

    // 1D: pick .Values "limits" "requests".
    let pick_vals = format!(
        "{DEPLOY_RESOURCES_HEAD}            {{{{- toYaml (pick .Values \"limits\" \"requests\") | nindent 12 }}}}\n"
    );
    let (have, want) = verdicts_for(
        &pick_vals,
        None,
        &defaults,
        DeclaredTypes::Assert,
        &sibling_cases,
    )?;
    sim_assert_eq!(have: have, want: want, "1D pick");

    // Merge with uncontained sibling in either layer.
    let merge_tpl = format!(
        "{DEPLOY_RESOURCES_HEAD}            {{{{- toYaml (merge (dict \"limits\" .Values.limits) .Values.rest) | nindent 12 }}}}\n"
    );
    let merge_defaults = json!({"limits": {}, "rest": {}});
    let merge_cases = [
        ("defaults", json!({}), true),
        (
            "uncontained-rest",
            json!({"limits": 0, "rest": {"s": "\u{7f}"}}),
            true,
        ),
        (
            "uncontained-limits",
            json!({"limits": {"s": "\u{7f}"}, "rest": {"requests": 0}}),
            true,
        ),
        ("contained-bad-limits", json!({"limits": 0}), false),
    ];
    let (have, want) = verdicts_for(
        &merge_tpl,
        None,
        &merge_defaults,
        DeclaredTypes::Assert,
        &merge_cases,
    )?;
    sim_assert_eq!(have: have, want: want, "merge sibling");
    Ok(())
}

/// Review finding 2 (`1C`, `3A2`, `3A3`, `3C`, `4D`): non-finite float siblings (`mulf`, `divf`),
/// constructed `<<` merge keys, and `fromYaml`-derived siblings in `dict` also require whole-map
/// containment.
#[test]
fn s3_review_finding2_float_merge_key_and_fromyaml_siblings_require_containment() -> eyre::Result<()>
{
    // Non-finite float sibling: mulf (toYaml) and divf (toYaml + toJson).
    let mulf_tpl = format!(
        "{DEPLOY_RESOURCES_HEAD}            {{{{- toYaml (dict \"limits\" .Values.limits \"f\" (mulf 1e308 .Values.d)) | nindent 12 }}}}\n"
    );
    let (have, want) = verdicts_for(
        &mulf_tpl,
        None,
        &json!({"d": 1, "limits": {}}),
        DeclaredTypes::Assert,
        &[("mulf-inf", json!({"d": 10, "limits": 0}), true)],
    )?;
    sim_assert_eq!(have: have, want: want, "mulf +Inf toYaml");

    for (label, fn_name) in [("4D divf toYaml", "toYaml"), ("3C divf toJson", "toJson")] {
        let divf_tpl = format!(
            "{DEPLOY_RESOURCES_HEAD}            {{{{- {fn_name} (dict \"limits\" .Values.limits \"f\" (divf 1 .Values.d)) | nindent 12 }}}}\n"
        );
        let (have, want) = verdicts_for(
            &divf_tpl,
            None,
            &json!({"d": 1, "limits": {}}),
            DeclaredTypes::Assert,
            &[("divf-zero", json!({"d": 0, "limits": 0}), true)],
        )?;
        sim_assert_eq!(have: have, want: want, "{label}");
    }

    // 1C: constructed dict with `<<` merge key overwriting earlier sibling.
    let merge_key_tpl = indoc! {r#"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: x
        spec:
          replicas: {{ .Values.replicas }}
          {{- toYaml (dict "<<" .Values.base) | nindent 2 }}
          selector:
            matchLabels:
              app: x
          template:
            metadata:
              labels:
                app: x
            spec:
              containers:
                - name: c
                  image: nginx
    "#};
    let (have, want) = verdicts_for(
        merge_key_tpl,
        None,
        &json!({"replicas": 1, "base": {}}),
        DeclaredTypes::Assert,
        &[(
            "merge-key-repairs-replicas",
            json!({"replicas": "bad", "base": {"replicas": 1}}),
            true,
        )],
    )?;
    sim_assert_eq!(have: have, want: want, "1C dict merge key");

    // 3A2 & 3A3: fromYaml-derived sibling inside dict.
    let replace_tpl = format!(
        "{{{{- define \"sel\" }}}}\na:\n  {{{{ .Values.x | replace \"Q\" \"&\" | replace \"C\" \": \" }}}}\n{{{{- end }}}}\n{DEPLOY_RESOURCES_HEAD}            {{{{- $v := index (include \"sel\" . | fromYaml) \"a\" }}}}\n            {{{{- dict \"limits\" .Values.limits \"extra\" $v | toYaml | nindent 12 }}}}\n"
    );
    let long_q = format!("k{}C1", "Q".repeat(171));
    let (have, want) = verdicts_for(
        &replace_tpl,
        None,
        &json!({"x": "ok", "limits": {}}),
        DeclaredTypes::Assert,
        &[("3A2-replace", json!({"x": long_q, "limits": 0}), true)],
    )?;
    sim_assert_eq!(have: have, want: want, "3A2 replace fromYaml");

    let explicit_key_tpl = format!(
        "{{{{- define \"sel\" }}}}\na:\n  ? {{{{ .Values.x }}}}\n  : 1\n{{{{- end }}}}\n{DEPLOY_RESOURCES_HEAD}            {{{{- $v := index (include \"sel\" . | fromYaml) \"a\" }}}}\n            {{{{- dict \"limits\" .Values.limits \"extra\" $v | toYaml | nindent 12 }}}}\n"
    );
    let (have, want) = verdicts_for(
        &explicit_key_tpl,
        None,
        &json!({"x": "ok", "limits": {}}),
        DeclaredTypes::Assert,
        &[(
            "3A3-1025-key",
            json!({"x": "a".repeat(1025), "limits": 0}),
            true,
        )],
    )?;
    sim_assert_eq!(have: have, want: want, "3A3 1025-key fromYaml");

    Ok(())
}

/// Review finding 4 (`2A`, `2A2`, `2B`, `2B2`): strings that make `go-yaml v2` emit an explicit
/// block-scalar indentation indicator (`|2-`, `|2+`, `|2` — starting with `\n`, or starting with
/// `' '` and containing `\n`) are not contained: `nindent` shifts their decoded value and lets
/// them swallow same-column siblings.
#[test]
fn s3_review_finding4_explicit_block_scalar_indent_is_not_contained() -> eyre::Result<()> {
    let widget_min_len = indoc! {"
        apiVersion: apiextensions.k8s.io/v1
        kind: CustomResourceDefinition
        metadata:
          name: widgets.example.com
        spec:
          group: example.com
          names:
            kind: Widget
            plural: widgets
            singular: widget
          scope: Namespaced
          versions:
            - name: v1
              served: true
              storage: true
              schema:
                openAPIV3Schema:
                  type: object
                  properties:
                    spec:
                      type: object
                      additionalProperties: false
                      properties:
                        padded:
                          type: string
                          minLength: 8
    "};
    let padded_tpl = indoc! {"
        apiVersion: example.com/v1
        kind: Widget
        metadata:
          name: w
        spec:
          padded:
            {{- toYaml .Values.padded | nindent 4 }}
    "};
    let (have, want) = verdicts_for(
        padded_tpl,
        Some(widget_min_len),
        &json!({"padded": "12345678"}),
        DeclaredTypes::Assert,
        &[
            ("defaults", json!({}), true),
            ("space-multiline", json!({"padded": " a\nb"}), true),
            ("leading-newline", json!({"padded": "\na\nb"}), true),
            ("contained-short", json!({"padded": "short"}), false),
        ],
    )?;
    sim_assert_eq!(have: have, want: want, "2A minLength indent shift");

    let widget_enum = indoc! {r#"
        apiVersion: apiextensions.k8s.io/v1
        kind: CustomResourceDefinition
        metadata:
          name: widgets.example.com
        spec:
          group: example.com
          names:
            kind: Widget
            plural: widgets
            singular: widget
          scope: Namespaced
          versions:
            - name: v1
              served: true
              storage: true
              schema:
                openAPIV3Schema:
                  type: object
                  properties:
                    spec:
                      type: object
                      additionalProperties: false
                      properties:
                        padded:
                          type: string
                          enum:
                            - "   a\n  b"
    "#};
    let (have, want) = verdicts_for(
        padded_tpl,
        Some(widget_enum),
        &json!({"padded": "   a\n  b"}),
        DeclaredTypes::Assert,
        &[("enum-shifted", json!({"padded": " a\nb"}), true)],
    )?;
    sim_assert_eq!(have: have, want: want, "2A2 enum indent shift");
    Ok(())
}

/// Review finding 4 (`2B`, `2B2`): explicit block-scalar indentation indicators at a block-mapping
/// splice swallow same-column siblings and must not be treated as contained.
#[test]
fn s3_review_finding4_explicit_block_scalar_indent_at_splice_is_not_contained() -> eyre::Result<()>
{
    let widget_splice = indoc! {"
        apiVersion: apiextensions.k8s.io/v1
        kind: CustomResourceDefinition
        metadata:
          name: widgets.example.com
        spec:
          group: example.com
          names:
            kind: Widget
            plural: widgets
            singular: widget
          scope: Namespaced
          versions:
            - name: v1
              served: true
              storage: true
              schema:
                openAPIV3Schema:
                  type: object
                  properties:
                    spec:
                      type: object
                      properties:
                        payload:
                          x-kubernetes-preserve-unknown-fields: true
                          oneOf:
                            - type: string
                            - type: object
                              additionalProperties: false
                              properties:
                                a:
                                  type: integer
                                k:
                                  type: integer
    "};
    let splice_cases = [
        ("defaults-empty-map", json!({}), false),
        (
            "valid-contained-map",
            json!({"extra": {"a": 1}, "k": 1}),
            true,
        ),
        (
            "bad-k-under-contained-map",
            json!({"extra": {"a": 1}, "k": "not-an-int"}),
            false,
        ),
        (
            "2B-space-nl",
            json!({"extra": " a\nb", "k": "not-an-int"}),
            true,
        ),
        ("2B2-nl", json!({"extra": "\n", "k": "not-an-int"}), true),
        (
            "leading-nl-text",
            json!({"extra": "\na", "k": "not-an-int"}),
            true,
        ),
    ];
    for (label, expr) in [
        ("direct toYaml", "toYaml .Values.extra"),
        ("first-list toYaml", "toYaml (first (list .Values.extra))"),
    ] {
        let splice_tpl = formatdoc! {"
            apiVersion: example.com/v1
            kind: Widget
            metadata:
              name: w
            spec:
              payload:
                {{{{- {expr} | nindent 4 }}}}
                k: {{{{ .Values.k }}}}
        "};
        let (have, want) = verdicts_for(
            &splice_tpl,
            Some(widget_splice),
            &json!({"extra": {}, "k": 1}),
            DeclaredTypes::Assert,
            &splice_cases,
        )?;
        sim_assert_eq!(have: have, want: want, "2B splice ({label})");
    }
    Ok(())
}

/// Review finding 6 (`3B` and `ConfigMap` `tpl`): bare `\r` in a constant string is ignored by
/// Sprig `nindent` while `go-yaml v2` treats it as a line break, so it must not be treated as
/// preserved inside its block.
#[test]
fn s3_review_finding6_bare_cr_constant_string_is_not_preserved() -> eyre::Result<()> {
    let configmap_tpl = indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
            name: x
            annotations:
                {{- tpl "a: \"1\"\rdata:\r  dump: |2-\r    x" . | nindent 8 }}
            labels:
                app: {{ .Values.bad }}
    "#};
    let (have, want) = verdicts_for(
        configmap_tpl,
        None,
        &json!({"bad": "ok"}),
        DeclaredTypes::Annotate,
        &[("bare-cr-swallows-label", json!({"bad": 123}), true)],
    )?;
    sim_assert_eq!(have: have, want: want, "ConfigMap bare CR (annotate)");
    let (have, want) = verdicts_for(
        configmap_tpl,
        None,
        &json!({"bad": null}),
        DeclaredTypes::Assert,
        &[(
            "bare-cr-swallows-label-null-default",
            json!({"bad": 123}),
            true,
        )],
    )?;
    sim_assert_eq!(have: have, want: want, "ConfigMap bare CR (null default)");

    let deploy_tpl = indoc! {r#"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: x
          labels:
            {{- print "a: \"1\"\rspec:\r  replicas: 1\r  selector:\r    matchLabels:\r      app: x\r  template:\r    metadata:\r      labels:\r        app: x\r    spec:\r      containers:\r        - name: c\r          image: nginx\r---\rapiVersion: example.com/v1\rkind: Custom\rmetadata:\r  name: c2" | nindent 4 }}
        spec:
          replicas: {{ .Values.replicas }}
          selector:
            matchLabels:
              app: x
          template:
            metadata:
              labels:
                app: x
            spec:
              containers:
                - name: c
                  image: nginx
    "#};
    let (have, want) = verdicts_for(
        deploy_tpl,
        None,
        &json!({"replicas": 1}),
        DeclaredTypes::Assert,
        &[("3B-bare-cr-doc-split", json!({"replicas": "bad"}), true)],
    )?;
    sim_assert_eq!(have: have, want: want, "3B Deployment bare CR");
    Ok(())
}

/// Review finding 7 (`4B_splice_after_empty_containers_pod`): a block-mapping splice at the
/// same column as a preceding key whose scalar template hole can render empty (`containers:
/// {{ .Values.c }}`) must allow an indentless sequence payload (`extra: [{name, image}]`).
#[test]
fn s3_review_finding7_splice_after_scalar_hole_accepts_indentless_sequence() -> eyre::Result<()> {
    let defaults = json!({"c": [], "extra": {}});
    let cases = [(
        "4B-empty-c-seq-extra",
        json!({"c": "", "extra": [{"name": "c", "image": "nginx"}]}),
        true,
    )];
    for (label, expr) in [
        ("direct toYaml", "toYaml .Values.extra"),
        ("deepCopy toYaml", "toYaml (deepCopy .Values.extra)"),
        ("first-list toYaml", "toYaml (first (list .Values.extra))"),
    ] {
        let template = formatdoc! {"
            apiVersion: v1
            kind: Pod
            metadata:
              name: p
            spec:
              containers: {{{{ .Values.c }}}}
              {{{{- {expr} | nindent 2 }}}}
        "};
        let (have, want) = verdicts_for(&template, None, &defaults, DeclaredTypes::Assert, &cases)?;
        sim_assert_eq!(have: have, want: want, "4B ({label})");
    }
    Ok(())
}

const WIDGET_QUOTE_NIL_CRD: &str = indoc! {"
    apiVersion: apiextensions.k8s.io/v1
    kind: CustomResourceDefinition
    metadata:
      name: widgets.example.com
    spec:
      group: example.com
      names:
        kind: Widget
        plural: widgets
        singular: widget
      scope: Namespaced
      versions:
        - name: v1
          served: true
          storage: true
          schema:
            openAPIV3Schema:
              type: object
              properties:
                spec:
                  type: object
                  properties:
                    payload:
                      x-kubernetes-preserve-unknown-fields: true
                      oneOf:
                        - type: string
                        - type: object
                          additionalProperties: false
                          properties:
                            k:
                              type: integer
"};

/// Round-2 follow-up review defect 1: `quote nil` and `quote` of an absent key render `""`
/// (zero bytes), so captures/printf starting with `{{ quote .Values.q }}` followed by `" a\nb"`
/// or `"\n"` can emit `|2-`/`|2+` under `toYaml | nindent` and swallow following siblings.
#[test]
fn s3_review2_quote_nil_capture_and_printf_are_not_contained() -> eyre::Result<()> {
    let cases = [
        (
            "include-space-nl",
            indoc! {r#"
                {{- define "s" }}{{ quote .Values.q }} a
                b{{- end }}
                apiVersion: example.com/v1
                kind: Widget
                metadata:
                  name: w
                spec:
                  payload:
                    {{- toYaml (include "s" .) | nindent 4 }}
                    k: {{ .Values.k }}
            "#},
        ),
        (
            "include-nl",
            indoc! {r#"
                {{- define "s" }}{{ quote .Values.q }}
                {{ end }}
                apiVersion: example.com/v1
                kind: Widget
                metadata:
                  name: w
                spec:
                  payload:
                    {{- toYaml (include "s" .) | nindent 4 }}
                    k: {{ .Values.k }}
            "#},
        ),
        (
            "printf-space-nl",
            indoc! {r#"
                apiVersion: example.com/v1
                kind: Widget
                metadata:
                  name: w
                spec:
                  payload:
                    {{- toYaml (printf "%s a\nb" (quote .Values.q)) | nindent 4 }}
                    k: {{ .Values.k }}
            "#},
        ),
    ];
    for (label, template) in cases {
        for (mode_label, declared_types) in [
            ("annotate", DeclaredTypes::Annotate),
            ("assert", DeclaredTypes::Assert),
        ] {
            for (case_label, defaults, override_val) in [
                (
                    "q=null",
                    json!({"q": null, "k": 1}),
                    json!({"q": null, "k": "not-an-int"}),
                ),
                ("q absent", json!({"k": 1}), json!({"k": "not-an-int"})),
            ] {
                let (have, want) = verdicts_for(
                    template,
                    Some(WIDGET_QUOTE_NIL_CRD),
                    &defaults,
                    declared_types,
                    &[("bad-k", override_val, true)],
                )?;
                sim_assert_eq!(have: have, want: want, "{label} ({mode_label}, {case_label})");
            }
        }
    }
    Ok(())
}

const REVIEW3_QUOTE_UNBALANCE_CASES: &[(&str, &str, &str, &str)] = &[
    (
        "path-dir",
        indoc! {r#"
            {{- define "p" }}' /x'{{ .Values.x }}{{- end -}}
            {{- define "y" -}}
            k: {{ dir (include "p" .) }}

              b' # '
            {{- end -}}"#},
        "c",
        "k",
    ),
    (
        "path-base",
        indoc! {r#"
            {{- define "p" }}{{ .Values.x }}'/ ' {{- end -}}
            {{- define "y" -}}
            k:{{ base (include "p" .) }}

              b' # '
            {{- end -}}"#},
        "c",
        "k",
    ),
    (
        "trim-all",
        indoc! {r#"
            {{- define "p" }}{{ .Values.x }}: ' '{{- end -}}
            {{- define "y" -}}
            {{ trimAll "'" (include "p" .) }}

              b' # '
            {{- end -}}"#},
        "k",
        "k",
    ),
    (
        "trim-prefix",
        indoc! {r#"
            {{- define "p" }}a' ' {{ .Values.x }}{{- end -}}
            {{- define "y" -}}
            k: {{ trimPrefix "a'" (include "p" .) }}

              b' # '
            {{- end -}}"#},
        "c",
        "k",
    ),
    (
        "trim-suffix",
        indoc! {r#"
            {{- define "p" }}{{ .Values.x }}: ' '{{- end -}}
            {{- define "y" -}}
            {{ trimSuffix "'" (include "p" .) }}

              b' # '
            {{- end -}}"#},
        "k",
        "k",
    ),
    (
        "truncate",
        indoc! {r#"
            {{- define "p" }}' {{ .Values.x }}'{{- end -}}
            {{- define "y" -}}
            k: {{ trunc 2 (include "p" .) }}

              b' # '
            {{- end -}}"#},
        "c",
        "k",
    ),
    (
        "replace",
        indoc! {r#"
            {{- define "p" }}' '{{ .Values.x }}{{- end -}}
            {{- define "y" -}}
            k: {{ replace "'c" "c" (include "p" .) }}

              b' # '
            {{- end -}}"#},
        "c",
        "k",
    ),
    (
        "constant-unbalanced-quote",
        indoc! {r#"
            {{- define "y" -}}
            k: {{ "'" }} {{ .Values.x }}

              b' # '
            {{- end -}}"#},
        "c",
        "k",
    ),
    (
        "plain-key-quote-split",
        indoc! {r#"
            {{- define "p" }} 'b: ' {{ .Values.x }}{{- end -}}
            {{- define "y" -}}
            a{{ include "p" . }}

              b' # '
            {{- end -}}"#},
        "c",
        "a 'b",
    ),
];

/// Round-3 review defect 1: under `ScalarTextCheck::DecodedScalar { allow_bang: false }`,
/// YAML quotes inside a `fromYaml` source can open a multiline quoted scalar (via `dir`, `base`,
/// `trimAll`, sibling substring/replacement transforms `trimPrefix`/`trimSuffix`/`trunc`/`replace`,
/// constant quote leaves, or a quote inside a plain mapping key), causing `fromYaml` to decode a
/// leading-space/leading-newline multiline string and `toYaml | nindent` to emit `|2-` swallowing
/// the following sibling (`num: not-an-int`).
#[test]
fn s3_review3_decoded_scalar_quote_unbalancing_transforms_are_not_contained() -> eyre::Result<()> {
    let crd = WIDGET_QUOTE_NIL_CRD.replace(
        concat!('\n', "                        k:", '\n'),
        concat!('\n', "                        num:", '\n'),
    );
    sim_assert_eq!(have: crd.contains("\n                        num:\n"), want: true);
    for &(label, header, x_val, key) in REVIEW3_QUOTE_UNBALANCE_CASES {
        let template = formatdoc! {r#"
            {header}
            {{{{- $m := merge (dict) (fromYaml (include "y" .)) -}}}}
            {{{{- $v := get $m "{key}" -}}}}
            apiVersion: example.com/v1
            kind: Widget
            metadata:
              name: w
            spec:
              payload:
                {{{{- toYaml (toString $v) | nindent 4 }}}}
                num: {{{{ .Values.num }}}}
        "#};
        let defaults = json!({"x": x_val, "num": 1});
        let override_val = json!({"x": x_val, "num": "not-an-int"});
        for (mode_label, declared_types) in [
            ("annotate", DeclaredTypes::Annotate),
            ("assert", DeclaredTypes::Assert),
        ] {
            let (have, want) = verdicts_for(
                &template,
                Some(&crd),
                &defaults,
                declared_types,
                &[("swallowed-num", override_val.clone(), true)],
            )?;
            sim_assert_eq!(have: have, want: want, "{label} ({mode_label})");
        }
    }
    Ok(())
}

/// Design-check soundness law 1 (`chart1-nindent-scalar`): a mid-line `nindent` after a scalar
/// hole fills the same scalar slot when the first hole renders empty or null-deleted
/// (`containerPort: \n            80` decodes as `80` in Helm 4.2.3 + kubeconform strict).
#[test]
fn s1_soundness_chart1_nindent_scalar_accepts_empty_and_null_port() -> eyre::Result<()> {
    let template = indoc! {r"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: x
        spec:
          replicas: 1
          selector:
            matchLabels:
              app: x
          template:
            metadata:
              labels:
                app: x
            spec:
              containers:
              - name: app
                image: nginx
                ports:
                - containerPort: {{ .Values.port }}{{ .Values.extra | nindent 12 }}
    "};
    let defaults = json!({"port": 80, "extra": ""});
    let schema = schema_with_crd(template, None, &defaults, DeclaredTypes::Assert)?;
    let validator = jsonschema::validator_for(&schema).wrap_err("compile generated schema")?;
    let cases = [
        ("defaults", json!({"port": 80, "extra": ""}), true),
        ("override-empty", json!({"port": "", "extra": "80"}), true),
        ("override-null", json!({"port": null, "extra": "80"}), true),
        // Helm null-deletion removes `port` from the coalesced document.
        ("override-null-deleted", json!({"extra": "80"}), true),
    ];
    let have: Verdicts = cases
        .iter()
        .map(|(name, values, _)| ((*name).to_owned(), validator.is_valid(values)))
        .collect();
    let want: Verdicts = cases
        .iter()
        .map(|(name, _, helm)| ((*name).to_owned(), *helm))
        .collect();
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

/// Design-check soundness law 2 (`chart2-line-start-opaque`): a conditional indented opaque
/// scalar after an open `containerPort: {{ .Values.port }}` fills the empty `containerPort`
/// slot (`port: "", extra: "80"` renders valid `containerPort: 80` in Helm 4.2.3 + kubeconform).
#[test]
fn s1_soundness_chart2_line_start_opaque_accepts_empty_port_with_extra() -> eyre::Result<()> {
    let template = indoc! {r"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: x
        spec:
          replicas: 1
          selector:
            matchLabels:
              app: x
          template:
            metadata:
              labels:
                app: x
            spec:
              containers:
              - name: app
                image: nginx
                ports:
                - containerPort: {{ .Values.port }}
        {{ if .Values.extra -}}
        {{ .Values.extra | indent 12 }}
        {{- end }}
    "};
    let defaults = json!({"port": 80, "extra": ""});
    let cases = [
        ("defaults", json!({}), true),
        ("bad-port-no-extra", json!({"port": "bad"}), false),
        ("override-empty", json!({"port": "", "extra": "80"}), true),
    ];
    let (have, want) = verdicts_for(template, None, &defaults, DeclaredTypes::Assert, &cases)?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

/// Design-check soundness law 3 (`chart2b-tpl-overwrite` and `chart2c-block-unknown-payload`):
/// neither an opaque `tpl | indent` block nor a conditionally assembled variable payload may be
/// dropped as zero-width without guarding earlier open slots or sibling keys.
#[test]
fn s1_soundness_chart2b_tpl_overwrite_and_chart2c_block_unknown_payload() -> eyre::Result<()> {
    let tpl_overwrite = indoc! {r"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: x
        spec:
          replicas: {{ .Values.replicas }}
        {{ if .Values.extra -}}
        {{ tpl .Values.extra . | indent 2 }}
        {{- end }}
          selector:
            matchLabels:
              app: x
          template:
            metadata:
              labels:
                app: x
            spec:
              containers:
              - name: app
                image: nginx
    "};
    let (have, want) = verdicts_for(
        tpl_overwrite,
        None,
        &json!({"replicas": 1, "extra": ""}),
        DeclaredTypes::Assert,
        &[
            ("defaults", json!({}), true),
            ("bad-replicas-no-extra", json!({"replicas": "bad"}), false),
            (
                "tpl-overwrites-replicas",
                json!({"replicas": "not-an-int", "extra": "replicas: 1"}),
                true,
            ),
        ],
    )?;
    sim_assert_eq!(have: have, want: want, "chart2b-tpl-overwrite");

    let block_unknown = indoc! {r#"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: x
        spec:
          replicas: 1
          selector:
            matchLabels:
              app: x
          template:
            metadata:
              labels:
                app: x
            spec:
              containers:
              - name: app
                image: nginx
                ports:
                - containerPort: {{ .Values.port }}
        {{ if .Values.extra -}}
        {{ $v := "" }}{{ if .Values.useYaml }}{{ $v = toYaml .Values.extra | nindent 12 }}{{ else }}{{ $v = .Values.extra | nindent 12 }}{{ end }}{{ $v }}
        {{- end }}
    "#};
    let (have, want) = verdicts_for(
        block_unknown,
        None,
        &json!({"port": 80, "extra": "", "useYaml": false}),
        DeclaredTypes::Assert,
        &[
            ("defaults", json!({}), true),
            ("bad-port-no-extra", json!({"port": "bad"}), false),
            (
                "override-block-unknown",
                json!({"port": "", "extra": "80", "useYaml": false}),
                true,
            ),
        ],
    )?;
    sim_assert_eq!(have: have, want: want, "chart2c-block-unknown-payload");
    Ok(())
}

/// Design-check soundness law 4 (`chart3-classify-prefix`): a plain flow scalar containing a
/// quote character (`name: a"b{{ if .Values.flag }}, tty: true{{ else }}x{{ end }}`) is NOT
/// double-quoted, so the inline `if` arm injects a sibling `, tty: true` in the flow mapping
/// that overwrites an earlier `tty: 123` (valid in Helm 4.2.3 + kubeconform strict).
#[test]
fn s1_soundness_chart3_classify_prefix_accepts_flow_overwrite() -> eyre::Result<()> {
    let template = indoc! {r#"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: x
        spec:
          replicas: 1
          selector:
            matchLabels:
              app: x
          template:
            metadata:
              labels:
                app: x
            spec:
              containers:
              - {
                  tty: {{ toYaml .Values.tty }},
                  image: nginx,
                  name: a"b{{ if .Values.flag }}, tty: true{{ else }}x{{ end }}
                }
    "#};
    let defaults = json!({"tty": false, "flag": false});
    let cases = [
        ("defaults", json!({}), true),
        (
            "bad-tty-flag-false",
            json!({"tty": 123, "flag": false}),
            false,
        ),
        (
            "flow-overwrite-flag-true",
            json!({"tty": 123, "flag": true}),
            true,
        ),
    ];
    let (have, want) = verdicts_for(template, None, &defaults, DeclaredTypes::Assert, &cases)?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

/// Design-check soundness law 5: a double-quoted mapping key containing an inline `if` selects
/// distinct destination schemas per arm (`paused` boolean vs `replicas` integer), and an inline
/// `if` after a multiline double-quoted scalar's closing quote never misclassifies its context.
#[test]
fn s1_soundness_quoted_mapping_key_and_multiline_closing_quote() -> eyre::Result<()> {
    let quoted_key = indoc! {r#"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: x
        spec:
          "{{ if .Values.pause }}paused{{ else }}replicas{{ end }}": {{ .Values.val }}
          selector:
            matchLabels:
              app: x
          template:
            metadata:
              labels:
                app: x
            spec:
              containers:
              - name: app
                image: nginx
    "#};
    let (have, want) = verdicts_for(
        quoted_key,
        None,
        &json!({"pause": false, "val": 1}),
        DeclaredTypes::Annotate,
        &[
            ("replicas-int-ok", json!({"pause": false, "val": 2}), true),
            (
                "replicas-bool-bad",
                json!({"pause": false, "val": true}),
                false,
            ),
            ("paused-bool-ok", json!({"pause": true, "val": true}), true),
            ("paused-int-bad", json!({"pause": true, "val": 2}), false),
        ],
    )?;
    sim_assert_eq!(have: have, want: want, "quoted-mapping-key");

    let multiline_quote = indoc! {r#"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: x
          annotations:
            note: "hello
              world"{{ if .Values.flag }} # note{{ else }}   {{ end }}
        spec:
          replicas: {{ .Values.replicas }}
          selector:
            matchLabels:
              app: x
          template:
            metadata:
              labels:
                app: x
            spec:
              containers:
              - name: app
                image: nginx
    "#};
    let (have, want) = verdicts_for(
        multiline_quote,
        None,
        &json!({"flag": false, "replicas": 1}),
        DeclaredTypes::Assert,
        &[
            ("flag-false-ok", json!({"flag": false, "replicas": 2}), true),
            ("flag-true-ok", json!({"flag": true, "replicas": 2}), true),
            (
                "flag-false-bad",
                json!({"flag": false, "replicas": "bad"}),
                false,
            ),
            (
                "flag-true-bad",
                json!({"flag": true, "replicas": "bad"}),
                false,
            ),
        ],
    )?;
    sim_assert_eq!(have: have, want: want, "multiline-closing-quote");
    Ok(())
}

#[test]
fn a_quoted_key_keeps_its_prefix_across_nested_choices() -> eyre::Result<()> {
    let source = indoc! {r#"
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          containers: [{name: demo, image: demo}]
          {{- if .Values.extra }}
          {{- toYaml .Values.extra | nindent 2 }}
          {{- end }}
          "host{{ if .Values.network }}Network{{ else if .Values.pid }}PID{{ else }}IPC{{ end }}": true
    "#};
    let mut cases = Vec::new();
    for selected in ["IPC", "PID", "Network"] {
        for supplied in ["IPC", "PID", "Network"] {
            let values = json!({
                "network": selected == "Network",
                "pid": selected == "PID",
                "extra": { (format!("host{supplied}")): "bad" }
            });
            cases.push((
                format!("{selected} over {supplied}"),
                values,
                selected == supplied,
            ));
        }
    }
    check_chart(
        "quoted computed key",
        &[("pod.yaml", source)],
        &json!({"network": false, "pid": false, "extra": {}}),
        &cases,
    )
}

/// The previous token determines whether a more indented line can continue it.
#[test]
fn a_spliced_line_continues_only_an_open_scalar() -> eyre::Result<()> {
    let source = indoc! {r#"
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
          annotations:
            fixed: ok
            {{- if .Values.more }}
            {{- include "tplrender" (dict "value" .Values.more "context" $) | nindent 4 }}
            {{- end }}
        spec:
          containers: [{name: app, image: demo}]
    "#};
    for (preceding, continues) in [("ok", true), (r#""ok""#, false)] {
        let pod = source.replace("fixed: ok", &format!("fixed: {preceding}"));
        check_chart(
            preceding,
            &[("_helpers.tpl", TPLRENDER_HELPER), ("pod.yaml", &pod)],
            &json!({"more": {}}),
            &[
                ("more indented text", json!({"more": " more"}), continues),
                ("another entry", json!({"more": "another: value"}), true),
                ("bare word", json!({"more": "word"}), false),
            ],
        )?;
    }
    Ok(())
}

#[test]
fn a_quote_can_close_in_a_mapping_or_sequence_splice() -> eyre::Result<()> {
    let source = indoc! {r#"
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
          annotations:
            fixed: {{ .Values.first }}
            {{- if .Values.more }}
            {{- include "tplrender" (dict "value" .Values.more "context" $) | nindent 4 }}
            {{- end }}
        spec:
          containers:
            - name: app
              image: demo
              args:
                - {{ .Values.arg }}
                {{- if .Values.args }}
                {{- include "tplrender" (dict "value" .Values.args "context" $) | nindent 8 }}
                {{- end }}
          securityContext: {{- include "tplrender" (dict "value" .Values.security "context" $) | nindent 4 }}
    "#};
    check_chart(
        "cross a splice boundary",
        &[("_helpers.tpl", TPLRENDER_HELPER), ("pod.yaml", source)],
        &json!({"first": "ok", "more": {}, "arg": "ok", "args": [], "security": {}}),
        &[
            (
                "mapping",
                json!({"first": "'hello", "more": "world'"}),
                true,
            ),
            (
                "double quotes",
                json!({"first": r#""hello"#, "more": r#"world""#}),
                true,
            ),
            ("sequence", json!({"arg": "'hello", "args": "world'"}), true),
            ("mapping word", json!({"more": "word"}), false),
            ("mapping number", json!({"more": "3"}), false),
            ("sequence word", json!({"args": "word"}), false),
            ("end of file", json!({"security": "word"}), false),
            ("map at end of file", json!({"security": "{}"}), true),
        ],
    )
}

#[test]
fn guarded_text_keeps_a_shared_quoted_transition() -> eyre::Result<()> {
    for test in [
        ".Values.pick",
        "eq (sha256sum .Values.word) (sha256sum \"a\")",
        "or .Values.pick (eq (sha256sum .Values.word) (sha256sum \"a\"))",
    ] {
        let line = format!(
            "      workingDir: \"/{{{{ if {test} }}}}east{{{{ else }}}}west{{{{ end }}}}\"\n"
        );
        let mut cases = Vec::new();
        for (name, values) in [
            ("west", json!({})),
            ("east", json!({"word":"a"})),
            ("picked", json!({"pick":true})),
        ] {
            cases.extend(wrong_types(name, &values));
            cases.push((name.to_owned(), values, true));
        }
        check_law(
            test,
            &pod_with(&line, ""),
            &json!({"word":"b","pick":false}),
            &cases,
        )?;
    }
    Ok(())
}

/// A `range` whose body emits no text (only updates local variables, as in `MailHog`'s argument
/// builder) must emit no placeholder and keep both earlier and later fields typed.
#[test]
fn law1_empty_repeat_body_keeps_later_fields_placed() -> eyre::Result<()> {
    let template = formatdoc! {r#"
        {{{{- $acc := list }}}}
        {{{{- range $k, $v := .Values.opts }}}}
        {{{{- $acc = append $acc (printf "%s=%s" $k $v) }}}}
        {{{{- end }}}}
        {HEAD}{regions}{TAIL}"#,
        regions = flag_regions(),
    };
    let defaults = flags(json!({"replicas": 1, "resources": {}, "opts": {}}));
    let cases = [
        ("defaults", json!({}), true),
        ("res0", json!({"resources": 0}), false),
        ("repx", json!({"replicas": "x"}), false),
        (
            "res0-with-opts",
            json!({"resources": 0, "opts": {"a": "1", "b": "2"}}),
            false,
        ),
        ("ok-with-opts", json!({"opts": {"a": "1", "b": "2"}}), true),
    ];
    let (have, want) = verdicts(&template, &defaults, &cases)?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

/// An inexact `tpl`/`toYaml` indentless block at a mapping's column (Logstash/OpenSearch
/// `extraInitContainers` and `extraContainers`) keeps earlier mapping siblings typed when the
/// block is dormant and never falsely rejects raw string `tpl` inputs.
#[test]
fn law2_inexact_indentless_tpl_or_toyaml_keeps_earlier_siblings_placed() -> eyre::Result<()> {
    let template = indoc! {r#"
        apiVersion: apps/v1
        kind: StatefulSet
        metadata:
          name: x
        spec:
          serviceName: x
          selector:
            matchLabels:
              app: x
          replicas: {{ .Values.replicas }}
          template:
            metadata:
              labels:
                app: x
            spec:
              securityContext:
        {{ toYaml .Values.podSecurityContext | indent 8 }}
              {{- if .Values.extraInitContainers }}
              initContainers:
              {{- if eq "string" (printf "%T" .Values.extraInitContainers) }}
        {{ tpl .Values.extraInitContainers . | indent 6 }}
              {{- else }}
        {{ toYaml .Values.extraInitContainers | indent 6 }}
              {{- end }}
              {{- end }}
              containers:
              - name: app
                image: nginx
                livenessProbe:
        {{ toYaml .Values.livenessProbe | indent 10 }}
              {{- if .Values.extraContainers }}
              {{- if eq "string" (printf "%T" .Values.extraContainers) }}
        {{ tpl .Values.extraContainers . | indent 6 }}
              {{- else }}
        {{ toYaml .Values.extraContainers | indent 6 }}
              {{- end }}
              {{- end }}
    "#};
    let defaults = json!({
        "replicas": 1,
        "podSecurityContext": {"runAsUser": 1000},
        "livenessProbe": {"initialDelaySeconds": 5},
        "extraInitContainers": [],
        "extraContainers": []
    });
    let cases = [
        ("defaults", json!({}), true),
        (
            "bad-psc",
            json!({"podSecurityContext": {"runAsUser": "bad"}}),
            false,
        ),
        (
            "bad-probe",
            json!({"livenessProbe": {"initialDelaySeconds": "bad"}}),
            false,
        ),
        (
            "raw-tpl-init",
            json!({"extraInitContainers": "- name: i\n  image: busybox"}),
            true,
        ),
        (
            "raw-tpl-sidecar",
            json!({"extraContainers": "- name: s\n  image: busybox"}),
            true,
        ),
    ];
    let (have, want) = verdicts(template, &defaults, &cases)?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

/// An inline `Select` on `kind:` stays exact (each kind validates its own schema) and a
/// standalone mapping-key `Select` stays uncollapsed rather than collapsing into a scalar.
#[test]
fn law3_inline_kind_and_mapping_key_select_stay_exact() -> eyre::Result<()> {
    let template = indoc! {r"
        apiVersion: apps/v1
        kind: {{ if .Values.stateful }}StatefulSet{{ else }}Deployment{{ end }}
        metadata:
          name: x
        spec:
          {{- if .Values.stateful }}
          serviceName: x
          {{- end }}
          replicas: {{ .Values.replicas }}
          selector:
            matchLabels:
              app: x
          template:
            metadata:
              labels:
                app: x
            spec:
              containers:
              - name: manager
                image: nginx
                resources:
                  {{ if .Values.useLimits }}limits{{ else }}requests{{ end }}:
                    cpu: {{ .Values.cpu | quote }}
    "};
    let defaults = json!({"stateful": false, "useLimits": false, "replicas": 1, "cpu": "100m"});
    let cases = [
        ("defaults", json!({}), true),
        ("dep-bad-rep", json!({"replicas": "x"}), false),
        ("sts-ok", json!({"stateful": true}), true),
        (
            "sts-bad-rep",
            json!({"stateful": true, "replicas": "x"}),
            false,
        ),
        ("limits-ok", json!({"useLimits": true}), true),
    ];
    let (have, want) = verdicts(template, &defaults, &cases)?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

/// Preceding optional blocks merge cleanly before a guarded open-slot parent key (`affinity:`)
/// whose deeper child blocks (`podAntiAffinity` / `nodeAffinity`) are guarded by the same
/// disjuncts (`OpenSearch` `StatefulSet` pattern).
#[test]
fn law4_guarded_open_slot_parent_keeps_preceding_blocks_merged() -> eyre::Result<()> {
    let mut opt_blocks = String::new();
    for index in 1..=6 {
        writeln!(opt_blocks, "      {{{{- if .Values.f{index} }}}}")?;
        writeln!(opt_blocks, "      schedulerName: s{index}")?;
        writeln!(opt_blocks, "      {{{{- end }}}}")?;
    }
    let template = formatdoc! {r#"
        apiVersion: apps/v1
        kind: StatefulSet
        metadata:
          name: x
        spec:
          serviceName: x
          replicas: {{{{ .Values.replicas }}}}
          selector:
            matchLabels:
              app: x
          template:
            metadata:
              labels:
                app: x
            spec:
        {opt_blocks}      {{{{- if or (eq .Values.mode "a") (eq .Values.mode "b") }}}}
              affinity:
              {{{{- end }}}}
              {{{{- if eq .Values.mode "a" }}}}
                podAntiAffinity:
                  requiredDuringSchedulingIgnoredDuringExecution: []
              {{{{- else if eq .Values.mode "b" }}}}
                nodeAffinity:
                  preferredDuringSchedulingIgnoredDuringExecution: []
              {{{{- end }}}}
              terminationGracePeriodSeconds: {{{{ .Values.grace }}}}
              containers:
              - name: app
                image: nginx
                resources:
                  {{{{- toYaml .Values.resources | nindent 10 }}}}
    "#};
    let defaults = flags(json!({
        "replicas": 1,
        "mode": "none",
        "grace": 30,
        "resources": {}
    }));
    let cases = [
        ("defaults", json!({}), true),
        ("bad-res", json!({"resources": 0}), false),
        ("bad-grace", json!({"grace": "bad"}), false),
        (
            "mode-a-bad-res",
            json!({"mode": "a", "resources": 0}),
            false,
        ),
        ("mode-b-ok", json!({"mode": "b", "f1": "on"}), true),
    ];
    let (have, want) = verdicts(&template, &defaults, &cases)?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

const TPLRENDER_HELPER: &str = indoc! {r#"
    {{- define "tplrender" -}}
    {{- $value := typeIs "string" .value | ternary .value (.value | toYaml) }}
    {{- if contains "{{" (toJson .value) }}
      {{- tpl $value .context }}
    {{- else }}
      {{- $value }}
    {{- end }}
    {{- end -}}
"#};

/// Partial serializers (`typeIs "string" .value | ternary .value (.value | toYaml)` as in
/// Bitnami's `common.tplvalues.render` and `pgadmin.tplToMap`) keep many optional blocks in one
/// layout without overflowing 32 pins, enforce K8s demands when absent/map/list, and never
/// falsely reject a string arm (including plain-scalar continuation after an earlier key).
#[test]
fn s1_partial_serializer_tplvalues_render_keeps_one_layout_and_accepts_strings() -> eyre::Result<()>
{
    let deployment = formatdoc! {r#"
        {TPLRENDER_HELPER}apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: x
          {{{{- if .Values.ann1 }}}}
          annotations:
            {{{{- include "tplrender" (dict "value" .Values.ann1 "context" $) | nindent 4 }}}}
          {{{{- end }}}}
        spec:
          replicas: {{{{ .Values.replicas }}}}
          selector:
            matchLabels:
              app: x
          template:
            metadata:
              labels:
                app: x
              {{{{- if .Values.podAnn }}}}
              annotations:
                {{{{- include "tplrender" (dict "value" .Values.podAnn "context" $) | nindent 8 }}}}
              {{{{- end }}}}
            spec:
              {{{{- if .Values.nodeSelector }}}}
              nodeSelector:
                {{{{- include "tplrender" (dict "value" .Values.nodeSelector "context" $) | nindent 8 }}}}
              {{{{- end }}}}
              {{{{- if .Values.affinity }}}}
              affinity:
                {{{{- include "tplrender" (dict "value" .Values.affinity "context" $) | nindent 8 }}}}
              {{{{- end }}}}
              {{{{- if .Values.tolerations }}}}
              tolerations:
                {{{{- include "tplrender" (dict "value" .Values.tolerations "context" $) | nindent 8 }}}}
              {{{{- end }}}}
              {{{{- if .Values.podSecurityContext }}}}
              securityContext:
                {{{{- include "tplrender" (dict "value" .Values.podSecurityContext "context" $) | nindent 8 }}}}
              {{{{- end }}}}
              containers:
              - name: app
                image: nginx
                {{{{- if .Values.resources }}}}
                resources:
                  {{{{- include "tplrender" (dict "value" .Values.resources "context" $) | nindent 10 }}}}
                {{{{- end }}}}
    "#};
    let defaults = json!({
        "replicas": 1,
        "ann1": {},
        "podAnn": {},
        "nodeSelector": {},
        "affinity": {},
        "tolerations": [],
        "podSecurityContext": {},
        "resources": {}
    });
    let (have, want) = verdicts(
        &deployment,
        &defaults,
        &[
            ("defaults", json!({}), true),
            ("bad-replicas", json!({"replicas": "x"}), false),
            ("bad-resources", json!({"resources": 123}), false),
            ("string-ann-ok", json!({"ann1": "foo: bar"}), true),
        ],
    )?;
    sim_assert_eq!(have: have, want: want, "partial-serializer deployment");

    let continuation_cm = formatdoc! {r#"
        {TPLRENDER_HELPER}apiVersion: v1
        kind: ConfigMap
        metadata:
          name: x
        data:
          k: {{{{ .Values.v }}}}
          {{{{- if .Values.extra }}}}
          {{{{- include "tplrender" (dict "value" .Values.extra "context" $) | nindent 2 }}}}
          {{{{- end }}}}
    "#};
    let (have, want) = verdicts_for(
        &continuation_cm,
        None,
        &json!({"v": "ok", "extra": {}}),
        DeclaredTypes::Annotate,
        &[
            ("int-no-extra", json!({"v": 123, "extra": {}}), false),
            (
                "int-continued-by-string-extra",
                json!({"v": 123, "extra": "  bar"}),
                true,
            ),
        ],
    )?;
    sim_assert_eq!(have: have, want: want, "partial-serializer continuation");
    Ok(())
}

/// Block-scalar interior `if`/`range`/partial-serializer regions stay neutral (Fable §4.3 item 1)
/// even when the partial serializer's input is a string (`cfg: "maxmemory 100mb"`).
#[test]
fn s1_block_scalar_interior_repeat_and_if_stay_neutral() -> eyre::Result<()> {
    let block_cm = formatdoc! {r#"
        {TPLRENDER_HELPER}apiVersion: v1
        kind: ConfigMap
        metadata:
          name: x
        immutable: {{{{ .Values.immutable }}}}
        data:
          redis.conf: |-
            # header
            {{{{- if .Values.cfg }}}}
            {{{{- include "tplrender" (dict "value" .Values.cfg "context" $) | nindent 4 }}}}
            {{{{- end }}}}
            {{{{- if .Values.cmds }}}}
            {{{{- range .Values.cmds }}}}
            rename-command {{{{ . }}}} ""
            {{{{- end }}}}
            {{{{- end }}}}
            # footer
    "#};
    let (have, want) = verdicts(
        &block_cm,
        &json!({"immutable": false, "cfg": "maxmemory 100mb", "cmds": []}),
        &[
            ("defaults", json!({}), true),
            (
                "bad-immutable-with-string-cfg",
                json!({"immutable": "bad", "cmds": ["FLUSHALL"]}),
                false,
            ),
            (
                "ok-immutable-with-cmds",
                json!({"immutable": true, "cmds": ["FLUSHALL"]}),
                true,
            ),
        ],
    )?;
    sim_assert_eq!(have: have, want: want, "block-scalar interior regions");
    Ok(())
}

/// Indentless sequence slots (`volumeMounts:` / `nameservers:` at the key's column with no
/// later items) model both sequence items and sibling mapping splices, so invalid object keys
/// (`{"unknown": true}`) are rejected while valid sibling mapping keys remain accepted.
#[test]
fn s1_pilot_indentless_splice_without_later_items() -> eyre::Result<()> {
    let indentless = indoc! {r"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: x
        spec:
          selector:
            matchLabels:
              app: x
          template:
            metadata:
              labels:
                app: x
            spec:
              containers:
              - name: app
                image: nginx
                volumeMounts:
                - name: cfg
                  mountPath: /etc/cfg
                {{- with .Values.volumeMounts }}
                  {{- toYaml . | nindent 8 }}
                {{- end }}
    "};
    let (have, want) = verdicts(
        indentless,
        &json!({"volumeMounts": []}),
        &[
            ("defaults", json!({}), true),
            (
                "valid-mount",
                json!({"volumeMounts": [{"name": "extra", "mountPath": "/tmp"}]}),
                true,
            ),
            (
                "valid-sibling-key",
                json!({"volumeMounts": {"tty": true}}),
                true,
            ),
            (
                "invalid-sibling-key",
                json!({"volumeMounts": {"unknown": true}}),
                false,
            ),
        ],
    )?;
    sim_assert_eq!(have: have, want: want, "indentless-volumeMounts-splice");
    Ok(())
}

/// 1. A mapping splice following a conditional `range` (`externalIPs` + `extraServiceSpec`) keeps
///    its mapping constraint when the preceding `range` is inactive instead of leaking the
///    repeat's approximation into `term_placement_guard`.
/// 2. A `range` starting at the first content line of a `BlockScalar` stays neutral.
#[test]
fn s1_pilot_range_sibling_and_block_first_line() -> eyre::Result<()> {
    let after_range = indoc! {r"
        apiVersion: v1
        kind: Service
        metadata:
          name: x
        spec:
          selector:
            app: x
          {{- if .Values.externalIPs }}
          externalIPs:
            {{- with .Values.externalIPs }}
              {{- range . }}
                - {{ . | quote }}
              {{- end }}
            {{- end }}
          {{- end }}
        {{- if .Values.extraServiceSpec }}
        {{ toYaml .Values.extraServiceSpec | indent 2 }}
        {{- end }}
    "};
    let (have, want) = verdicts(
        after_range,
        &json!({"externalIPs": [], "extraServiceSpec": {}}),
        &[
            ("defaults", json!({}), true),
            ("bad-extra-scalar", json!({"extraServiceSpec": 3}), false),
            (
                "bad-extra-key",
                json!({"extraServiceSpec": {"unknown": true}}),
                false,
            ),
            (
                "valid-extra-key",
                json!({"extraServiceSpec": {"publishNotReadyAddresses": true}}),
                true,
            ),
        ],
    )?;
    sim_assert_eq!(have: have, want: want, "splice-after-conditional-range");

    let first_line_block = indoc! {r"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: x
        immutable: {{ .Values.immutable }}
        data:
          adlists.list: |
          {{- range .Values.adlists }}
            {{ . }}
          {{- end }}
    "};
    let (have, want) = verdicts(
        first_line_block,
        &json!({"immutable": false, "adlists": []}),
        &[
            ("defaults", json!({}), true),
            ("bad-immutable", json!({"immutable": "bad"}), false),
            (
                "ok-with-adlists",
                json!({"immutable": true, "adlists": ["a", "b"]}),
                true,
            ),
        ],
    )?;
    sim_assert_eq!(have: have, want: want, "block-scalar-first-line-range");
    Ok(())
}

/// Ranged `toYaml` placeholders (`trim` and `nindent` under a `range`) must strip unbound
/// `EachMember` wildcards from document prefix boundaries and advance past leading `nindent`
/// whitespace so later siblings (`hostNetwork`) remain constrained when the range is empty.
#[test]
fn s1_pilot_ranged_toyaml_keeps_later_siblings_constrained() -> eyre::Result<()> {
    let ranged_toyaml = indoc! {r#"
        apiVersion: apps/v1
        kind: DaemonSet
        metadata:
          name: x
        spec:
          selector:
            matchLabels:
              app: x
          template:
            metadata:
              labels:
                app: x
            spec:
              containers:
              - name: app
                image: nginx
              {{- range .Values.sidecars }}
                {{- $merged := merge (dict "image" "nginx") . }}
              - {{- toYaml $merged | nindent 8 }}
              {{- end }}
              {{- if .Values.pullSecrets }}
              imagePullSecrets:
                {{- range .Values.pullSecrets }}
                  {{- if eq (typeOf .) "map[string]interface {}" }}
                - {{ toYaml . | trim }}
                  {{- else }}
                - name: {{ . }}
                  {{- end }}
                {{- end }}
              {{- end }}
              hostNetwork: {{ .Values.hostNetwork }}
    "#};
    let (have, want) = verdicts(
        ranged_toyaml,
        &json!({"sidecars": [], "pullSecrets": [], "hostNetwork": false}),
        &[
            ("defaults", json!({}), true),
            (
                "bad-host-network",
                json!({"hostNetwork": "not-a-bool"}),
                false,
            ),
            ("ok-pull-secrets", json!({"pullSecrets": ["regcred"]}), true),
        ],
    )?;
    sim_assert_eq!(have: have, want: want, "ranged-toyaml-nindent-and-trim");
    Ok(())
}

/// A capability branch inside Doc #1's list must not pollute Doc #2's resource identity
/// (`capability_guards`) or strip Doc #2's Kubernetes schema.
#[test]
fn s1_pilot_capability_item_does_not_pollute_sibling_doc() -> eyre::Result<()> {
    let cap_sibling = indoc! {r#"
        apiVersion: admissionregistration.k8s.io/v1
        kind: MutatingWebhookConfiguration
        metadata:
          name: doc1
        webhooks:
          - name: a.example.com
            admissionReviewVersions: ["v1"]
            sideEffects: None
            timeoutSeconds: {{ .Values.t1 }}
            clientConfig:
              service:
                name: svc
                namespace: default
        {{- if or (.Capabilities.APIVersions.Has "example.com/v1") .Values.extra }}
          - name: b.example.com
            admissionReviewVersions: ["v1"]
            sideEffects: None
            clientConfig:
              service:
                name: svc
                namespace: default
        {{- end }}
        ---
        apiVersion: admissionregistration.k8s.io/v1
        kind: ValidatingWebhookConfiguration
        metadata:
          name: doc2
        webhooks:
          - name: c.example.com
            admissionReviewVersions: ["v1"]
            sideEffects: None
            timeoutSeconds: {{ .Values.t2 }}
            clientConfig:
              service:
                name: svc
                namespace: default
    "#};
    let (have, want) = verdicts(
        cap_sibling,
        &json!({"t1": 10, "t2": 10, "extra": false}),
        &[
            ("defaults", json!({}), true),
            ("bad-t1", json!({"t1": false}), false),
            ("bad-t2", json!({"t2": false}), false),
            ("ok-extra", json!({"extra": true, "t2": 15}), true),
        ],
    )?;
    sim_assert_eq!(have: have, want: want, "capability-item-does-not-pollute-sibling-doc");
    Ok(())
}

/// A conditional block scalar with a trailing blank line and an inline `range` inside quotes
/// stay superposed without overflowing layout pinning.
#[test]
fn s1_pilot_block_scalar_trailing_blank_and_inline_repeat() -> eyre::Result<()> {
    let block_and_inline = indoc! {r#"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: x
        spec:
          replicas: {{ .Values.replicas }}
          selector:
            matchLabels:
              app: x
          template:
            metadata:
              labels:
                app: x
            spec:
              containers:
              - name: app
                {{- if .Values.plugins }}
                command:
                - sh
                - -c
                - |
                  echo hi
                {{- end }}

                image: nginx
                env:
                - name: ROLES
                  value: "{{- range .Values.roles }}{{ . }},{{- end }}"
    "#};
    let (have, want) = verdicts(
        block_and_inline,
        &json!({"replicas": 1, "plugins": false, "roles": ["master", "data"]}),
        &[
            ("defaults", json!({}), true),
            ("bad-replicas", json!({"replicas": "x"}), false),
            ("plugins-ok", json!({"plugins": true, "replicas": 2}), true),
            (
                "plugins-bad-replicas",
                json!({"plugins": true, "replicas": "x"}),
                false,
            ),
        ],
    )?;
    sim_assert_eq!(have: have, want: want, "block-scalar-trailing-blank-and-inline-repeat");
    Ok(())
}

/// Partial `range` guard whose `when_true` is `False` and `when_false` is `!Range(sidecars)`
/// must preserve `possible_layout_guard` on the superposed `SelectedSpan` so later siblings
/// (`hostNetwork`) stay typed whenever `sidecars` is empty.
#[test]
fn partial_range_with_opaque_serializer_keeps_later_siblings_typed_when_empty() -> eyre::Result<()>
{
    let template = indoc! {r"
        apiVersion: apps/v1
        kind: DaemonSet
        metadata:
          name: app
        spec:
          selector:
            matchLabels:
              app: app
          template:
            metadata:
              labels:
                app: app
            spec:
              containers:
                - name: main
                  image: nginx
                {{- range .Values.sidecars }}
                  {{- $extra := fromYaml $.Values.extraYaml }}
                - {{- toYaml (merge $extra .) | nindent 10 }}
                {{- end }}
              hostNetwork: {{ .Values.hostNetwork }}
    "};
    let (have, want) = verdicts(
        template,
        &json!({"sidecars": [], "extraYaml": "", "hostNetwork": false}),
        &[
            ("defaults", json!({}), true),
            (
                "bad-hostNetwork-empty-sidecars",
                json!({"hostNetwork": "not-a-bool"}),
                false,
            ),
            (
                "non-empty-sidecars-ok",
                json!({"sidecars": [{"name": "side", "image": "busybox"}], "hostNetwork": true}),
                true,
            ),
        ],
    )?;
    sim_assert_eq!(
        have: have,
        want: want,
        "partial range arm keeps later siblings typed when range is provably empty"
    );
    Ok(())
}

/// Astra S1 v2 Finding 1: a serializer-vs-text `Select` inside a block scalar must NOT drop the
/// non-serializer arm's `unknown_guard`; when `structured: false`, `raw: "nodeSelector:"` closes
/// the block scalar and places `stdin` under `spec.nodeSelector` (string), not `containers[0].stdin`
/// (boolean). Both Helm 4.2.3 and strict kubeconform pass on `structured: false, x: "oops"`.
#[test]
fn astra_f1_serializer_choice_in_block_scalar_keeps_branch_guard() -> eyre::Result<()> {
    let template = indoc! {r"
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          containers:
          - name: main
            image: busybox
            args:
            - |-
              run
        {{ if .Values.structured }}{{ toYaml .Values.more | indent 6 }}{{ else }}{{ .Values.raw | indent 2 }}{{ end }}
              # end
            stdin: {{ .Values.x }}
    "};
    let (have, want) = verdicts(
        template,
        &json!({
            "structured": false,
            "more": "word",
            "raw": "nodeSelector:",
            "x": "oops",
        }),
        &[
            ("structured-false-reparented-string", json!({}), true),
            (
                "structured-true-ok-bool",
                json!({"structured": true, "x": true}),
                true,
            ),
            (
                "structured-true-bad-stdin",
                json!({"structured": true, "x": "oops"}),
                false,
            ),
        ],
    )?;
    sim_assert_eq!(
        have: have,
        want: want,
        "serializer-vs-text select inside block scalar retains unknown_guard"
    );
    Ok(())
}

#[test]
fn comments_keep_sequence_slots_adjacent_but_mapping_keys_separate_them() -> eyre::Result<()> {
    let template = indoc! {r"
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          containers:
            - name: main
              image: busybox
              command:
                - echo
                # more words
        {{ toYaml .Values.tail | indent 8 }}
              resources:
        {{ toYaml .Values.resources | indent 8 }}
              args:
        {{ toYaml .Values.head | indent 8 }}
                # final word
                - end
    "};
    check_chart(
        "sequence neighbors",
        &[("pod.yaml", template)],
        &json!({"tail": ["one"], "resources": {"limits": {"cpu": "1"}}, "head": ["two"]}),
        &[
            ("two lists and a map", json!({}), true),
            ("bad tail", json!({"tail": {"other": "one"}}), false),
            ("bad middle", json!({"resources": ["other"]}), false),
            ("bad head", json!({"head": {"other": "two"}}), false),
        ],
    )
}

/// Astra S1 v2 Finding 2: a comment attached to a mapping pair (`containers: # optional main`)
/// must not be mistaken for the pair's semantic value, so an indentless sequence splice keeps
/// both its sequence-continuation and empty-key interpretations valid.
#[test]
fn astra_f2_comment_on_pair_does_not_hide_indentless_sequence() -> eyre::Result<()> {
    let template = indoc! {r"
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          containers: # optional main
        {{ if .Values.main }}  - name: main
            image: busybox
        {{ end }}{{ toYaml .Values.extra | indent 2 }}
    "};
    let (have, want) = verdicts(
        template,
        &json!({
            "main": false,
            "extra": [{"name": "helper", "image": "busybox"}],
        }),
        &[
            ("main-false-extra-seq", json!({}), true),
            ("main-true-extra-seq", json!({"main": true}), true),
            (
                "main-false-bad-string",
                json!({"extra": "not-a-seq"}),
                false,
            ),
        ],
    )?;
    sim_assert_eq!(
        have: have,
        want: want,
        "pair_value skips comments so indentless sequence splice accepts valid arrays"
    );
    Ok(())
}

/// Astra S1 v2 Finding 3: exact serializer replay (`constant_arm_failure`) must keep the
/// selected arm's surrounding literal whitespace (`\n  `) instead of dropping it into `data: key: word`.
#[test]
fn astra_f3_exact_serializer_replay_preserves_arm_whitespace() -> eyre::Result<()> {
    let template = indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata: {name: demo}
        data: {{ if .Values.builtin }}
          {{ toYaml (dict "key" "word") }}{{ else }}{{ .Values.raw }}{{ end }}
    "#};
    let (have, want) = verdicts(
        template,
        &json!({"builtin": true, "raw": "{}"}),
        &[
            ("builtin-true-valid-mapping", json!({}), true),
            ("builtin-false-raw-map", json!({"builtin": false}), true),
        ],
    )?;
    sim_assert_eq!(
        have: have,
        want: want,
        "exact serializer replay preserves arm leading newline and indentation"
    );
    Ok(())
}

/// Astra S1 v2 Finding 4: `neutral()` must reject an unfinished double-quoted scalar at EOF so
/// an inactive branch does not trigger an irreversible quote failure on `use: false, x: 'a"b'`.
#[test]
fn astra_f4_eof_double_quoted_scalar_inactive_branch_not_falsely_rejected() -> eyre::Result<()> {
    let template = indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata: {name: demo}
        data:
          msg:
        {{ if .Values.use }}    "{{ .Values.x }}
        {{ end }}    tail"
    "#}
    .trim_end_matches('\n');
    let (have, want) = verdicts(
        template,
        &json!({"use": false, "x": "a\"b"}),
        &[
            ("use-false-plain-tail", json!({}), true),
            (
                "use-true-safe-quote",
                json!({"use": true, "x": "hello"}),
                true,
            ),
            (
                "use-true-broken-quote",
                json!({"use": true, "x": "a\"b"}),
                false,
            ),
        ],
    )?;
    sim_assert_eq!(
        have: have,
        want: want,
        "unfinished EOF double-quoted scalar pins instead of falsely rejecting inactive arm"
    );
    Ok(())
}

/// Astra S1 v2 Finding 5b: the rule for block scalars must not accept deleting a block
/// scalar's sole first content line when doing so exposes an indented `# end` comment that
/// lowers inferred indentation and turns `# end` into the block scalar's decoded content.
#[test]
fn astra_f5_block_scalar_first_line_inside_if_does_not_swallow_comment() -> eyre::Result<()> {
    let template = indoc! {r#"
        {{- define "doc" }}
        key: |
        {{ if .Values.first }}    first
        {{ end }}  # end
        next: ok
        {{- end }}
        {{- $doc := fromYaml (include "doc" .) }}
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
        spec:
          containers:
            - name: main
              image: busybox
          hostNetwork: {{ if eq $doc.key "first\n" }}{{ .Values.x }}{{ else }}true{{ end }}
    "#};
    let (have, want) = verdicts(
        template,
        &json!({"first": false, "x": "oops"}),
        &[
            ("first-false-absorbs-comment", json!({}), true),
            ("first-true-pod-ok", json!({"first": true, "x": true}), true),
            (
                "first-true-pod-bad-hostNetwork",
                json!({"first": true, "x": "oops"}),
                false,
            ),
        ],
    )?;
    sim_assert_eq!(
        have: have,
        want: want,
        "deleting sole first content line of block scalar pins instead of falsely rejecting"
    );
    Ok(())
}

/// Astra S1 v2 Finding 6: `neutral_manifest` must follow Helm's actual `SplitManifests` greedy
/// separator semantics so `---apiVersion:` followed by an optional `---` pins when removal merges
/// the next document into the preceding `ConfigMap`.
#[test]
fn astra_f6_inline_separator_prefix_pins_instead_of_dropping_merge() -> eyre::Result<()> {
    let template = indoc! {r"
        apiVersion: v1
        kind: ConfigMap
        metadata: {name: a}
        ---apiVersion: v1
        kind: ConfigMap
        metadata: {name: b}
        {{ if .Values.sep }}---
        {{ end }}immutable: {{ .Values.x }}
    "};
    let (have, want) = verdicts(
        template,
        &json!({"sep": true, "x": "not-a-bool"}),
        &[
            ("sep-true-untyped-doc", json!({}), true),
            (
                "sep-false-merged-ok",
                json!({"sep": false, "x": true}),
                true,
            ),
            (
                "sep-false-merged-bad-immutable",
                json!({"sep": false, "x": "not-a-bool"}),
                false,
            ),
        ],
    )?;
    sim_assert_eq!(
        have: have,
        want: want,
        "manifest neutrality follows Helm SplitManifests on ---prefix lines"
    );
    Ok(())
}

/// A partial-serializer slot nested inside a literal pair (`labels: {{- include ... | nindent 4 }}`)
/// keeps earlier sibling constraints enforced for action-free, CR-free strings, while staying sound
/// when a raw string carries `\r` (not indented by `nindent`) or when the non-serializer arm is not
/// itself indented.
#[test]
fn nested_partial_serializer_slot_guards_cr_and_unindented_non_serializer_arms() -> eyre::Result<()>
{
    let indented = formatdoc! {r#"
        {TPLRENDER_HELPER}apiVersion: v1
        kind: ServiceAccount
        metadata:
          name: {{{{ .Values.name }}}}
          {{{{- if .Values.labels }}}}
          labels: {{{{- include "tplrender" (dict "value" .Values.labels "context" $) | nindent 4 }}}}
          {{{{- end }}}}
    "#};
    let (have, want) = verdicts(
        &indented,
        &json!({"name": "my-sa", "labels": {}}),
        &[
            ("defaults", json!({}), true),
            (
                "bad-name-with-safe-string-labels",
                json!({"name": 1.5, "labels": "foo: bar"}),
                false,
            ),
            (
                "cr-overwrites-earlier-name-in-nonstrict-yaml",
                json!({"name": 1.5, "labels": "foo: bar\r  name: repaired"}),
                true,
            ),
            (
                "tpl-action-can-mutate-earlier-name",
                json!({"name": 1.5, "labels": r#"{{ $_ := set .Values "name" "ok" }}foo: bar"#}),
                true,
            ),
        ],
    )?;
    sim_assert_eq!(have: have, want: want, "nested indented partial-serializer slot");

    let unindented_arm = indoc! {r#"
        apiVersion: v1
        kind: ServiceAccount
        metadata:
          name: {{ .Values.name }}
          {{- if .Values.labels }}
          labels: {{- if kindIs "string" .Values.labels }}{{ .Values.labels }}{{- else }}{{ toYaml .Values.labels | nindent 4 }}{{- end }}
          {{- end }}
    "#};
    let (have, want) = verdicts(
        unindented_arm,
        &json!({"name": "my-sa", "labels": {}}),
        &[
            ("defaults", json!({}), true),
            (
                "unindented-string-arm-can-overwrite-earlier-name",
                json!({"name": 1.5, "labels": "\n  name: repaired"}),
                true,
            ),
        ],
    )?;
    sim_assert_eq!(
        have: have,
        want: want,
        "unindented non-serializer arm must not claim prefix containment"
    );
    Ok(())
}

fn verdicts_for_chart_files(
    files: &[(&str, &str)],
    include_subchart_values: bool,
    declared_types: DeclaredTypes,
    defaults: &Value,
    cases: &[(&str, Value, bool)],
) -> eyre::Result<(Verdicts, Verdicts)> {
    let chart_dir = VfsPath::new(MemoryFS::new());
    for (path, content) in files {
        test_util::write(&chart_dir.join(path)?, content)?;
    }
    let bundle = test_util::workspace_testdata().join("provider-bundle");
    let session = AnalysisSession::new(GenerateOptions {
        chart_source: chart_dir.into(),
        include_tests: false,
        include_subchart_values,
        values_files: Vec::new(),
        infer_required: false,
        emission: SchemaProfile::Full.into(),
        authoring: AuthoringPolicy {
            declared_types,
            ..Default::default()
        },
        provider: ProviderOptions {
            k8s_versions: vec!["v1.29.0-standalone-strict".to_string()],
            k8s_schema_cache_dir: Some(bundle.join("kubernetes-json-schema-cache")),
            crd_catalog_cache_dir: Some(bundle.join("crds-catalog-cache")),
            allow_net: false,
            ..Default::default()
        },
    });
    let schema = session.into_generated_schema()?.schema;
    let validator = jsonschema::validator_for(&schema).wrap_err("compile generated schema")?;
    let have = cases
        .iter()
        .map(|(name, over, _)| {
            (
                (*name).to_owned(),
                validator.is_valid(&coalesced(defaults, over)),
            )
        })
        .collect();
    let want = cases
        .iter()
        .map(|(name, _, helm)| ((*name).to_owned(), *helm))
        .collect();
    Ok((have, want))
}

/// Bitnami `networkpolicy.yaml` pattern: an `egress:` block under `if allowExternalEgress` /
/// `else` references `containerPorts.mysql`, adding `allowExternalEgress ∨ preserved(mysql)` to
/// the superposed prefix guard of `ingress:`. When `allowExternalEgress` is true, omitting or
/// nulling `containerPorts.mysql` still renders `port: null` in `ingress:`, which Kubernetes reads
/// as every port (`NetworkPolicyPort.Port` is a pointer), and a boolean there must be rejected.
#[test]
fn s1_bitnami_networkpolicy_disjunctive_prefix_guard_checks_port() -> eyre::Result<()> {
    let template = indoc! {r#"
        {{- if .Values.networkPolicy.enabled }}
        apiVersion: networking.k8s.io/v1
        kind: NetworkPolicy
        metadata:
          name: demo
        spec:
          podSelector:
            matchLabels:
              app: demo
          policyTypes:
            - Ingress
            - Egress
          {{- if .Values.networkPolicy.allowExternalEgress }}
          egress:
            - {}
          {{- else }}
          egress:
            - ports:
                - port: {{ .Values.containerPorts.mysql }}
          {{- end }}
          ingress:
            - ports:
                - port: {{ .Values.containerPorts.mysql }}
              {{- if not .Values.networkPolicy.allowExternal }}
              from:
                - podSelector:
                    matchLabels:
                      {{ .Values.labelKey }}-client: "true"
              {{- end }}
        {{- end }}
    "#};
    let np_on = json!({"enabled": true, "allowExternalEgress": true, "allowExternal": true});
    let np_off = json!({"enabled": false, "allowExternalEgress": true, "allowExternal": true});
    let defaults =
        json!({"networkPolicy": np_on, "labelKey": "demo", "containerPorts": {"mysql": 3306}});
    let schema = schema_with_crd(template, None, &defaults, DeclaredTypes::Annotate)?;
    let validator = jsonschema::validator_for(&schema).wrap_err("compile generated schema")?;
    let cases = [
        ("defaults-ok", defaults.clone(), true),
        (
            "null-mysql-port-is-every-port",
            json!({"networkPolicy": np_on, "labelKey": "demo", "containerPorts": {"mysql": null}}),
            true,
        ),
        (
            "absent-mysql-port-is-every-port",
            json!({"networkPolicy": np_on, "labelKey": "demo", "containerPorts": {}}),
            true,
        ),
        (
            "boolean-mysql-port-rejected",
            json!({"networkPolicy": np_on, "labelKey": "demo", "containerPorts": {"mysql": true}}),
            false,
        ),
        (
            "disabled-np-allows-boolean-port",
            json!({"networkPolicy": np_off, "labelKey": "demo", "containerPorts": {"mysql": true}}),
            true,
        ),
    ];
    let have: Verdicts = cases
        .iter()
        .map(|(name, doc, _)| ((*name).to_owned(), validator.is_valid(doc)))
        .collect();
    let want: Verdicts = cases
        .iter()
        .map(|(name, _, helm)| ((*name).to_owned(), *helm))
        .collect();
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

/// Multiple `tplvalues.render` literal-pair slots (`commonLabels`, `commonAnnotations`,
/// `clusterRbac.rules`) in a chart with a subchart whose templates carry an active `tpl`
/// validity atom must keep subchart validity reguarded under the template-action disjunction,
/// rather than falling back to unconditional subchart validity when `Or([g1, g2, g3])` is
/// combined.
#[test]
fn s1_multiple_tpl_literal_pair_slots_keep_subchart_validity_reguarded() -> eyre::Result<()> {
    let clusterrole = formatdoc! {r#"
        {TPLRENDER_HELPER}{{{{- if .Values.clusterRbac.create }}}}
        apiVersion: rbac.authorization.k8s.io/v1
        kind: ClusterRole
        metadata:
          name: demo
          labels: {{{{- include "tplrender" (dict "value" .Values.commonLabels "context" $) | nindent 4 }}}}
          {{{{- if .Values.commonAnnotations }}}}
          annotations: {{{{- include "tplrender" (dict "value" .Values.commonAnnotations "context" $) | nindent 4 }}}}
          {{{{- end }}}}
        {{{{- if .Values.clusterRbac.rules }}}}
        rules: {{{{- include "tplrender" (dict "value" .Values.clusterRbac.rules "context" $) | nindent 2 }}}}
        {{{{- end }}}}
        {{{{- end }}}}
    "#};
    let files = [
        (
            "Chart.yaml",
            indoc! {"
                apiVersion: v2
                name: parent
                version: 1.0.0
                dependencies:
                  - name: sub
                    version: 1.0.0
            "},
        ),
        (
            "values.yaml",
            indoc! {r#"
                commonLabels: {}
                commonAnnotations: {}
                clusterRbac:
                  create: true
                  rules: []
                sub:
                  enabled: true
                  extraDeploy:
                    - "{{ .Release.Name }}"
            "#},
        ),
        ("templates/clusterrole.yaml", clusterrole.as_str()),
        (
            "charts/sub/Chart.yaml",
            indoc! {"
                apiVersion: v2
                name: sub
                version: 1.0.0
            "},
        ),
        (
            "charts/sub/values.yaml",
            indoc! {r#"
                enabled: true
                extraDeploy:
                  - "{{ .Release.Name }}"
            "#},
        ),
        (
            "charts/sub/templates/extra.yaml",
            indoc! {r"
                {{- if .Values.enabled }}
                {{- range .Values.extraDeploy }}
                ---
                {{ tpl . $ }}
                {{- end }}
                {{- end }}
            "},
        ),
    ];
    let defaults = json!({
        "commonLabels": {},
        "commonAnnotations": {},
        "clusterRbac": {"create": true, "rules": []},
        "sub": {"enabled": true, "extraDeploy": ["{{ .Release.Name }}"]}
    });
    let (have, want) = verdicts_for_chart_files(
        &files,
        true,
        DeclaredTypes::Assert,
        &defaults,
        &[
            ("defaults-ok", json!({}), true),
            (
                "valid-policy-rule",
                json!({"clusterRbac": {"create": true, "rules": [{"apiGroups": [""], "resources": ["pods"], "verbs": ["get"]}]}}),
                true,
            ),
            (
                "invalid-policy-rule-rejected-despite-subchart-extraDeploy",
                json!({"clusterRbac": {"create": true, "rules": [{"apiGroups": 123, "resources": ["pods"], "verbs": ["get"]}]}}),
                false,
            ),
        ],
    )?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

/// Nested line-anchored block `Select` (`if/else if` with child `if`), multiline `indent 2`
/// helpers ending in `\n  `, and opaque `nindent` after a completed mapping pair must not
/// corrupt YAML layout or drop downstream placements.
#[test]
fn s1_line_anchored_select_multiline_indent_and_opaque_nindent_keep_placements() -> eyre::Result<()>
{
    let template = indoc! {r#"
        {{- define "svc.ports" -}}
        - name: dns
          port: {{ .Values.port }}
        {{- if .Values.extraPort }}
        - name: extra
          port: {{ .Values.extraPort }}
        {{- end }}
        {{- end -}}
        {{- define "pull.secrets" -}}
        {{- range .Values.imagePullSecrets }}
        - name: {{ . }}
        {{- end }}
        {{- end -}}
        apiVersion: v1
        kind: Service
        metadata:
          name: demo
        spec:
          ports:
        {{ include "svc.ports" . | indent 4 }}
        ---
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: demo
        spec:
          replicas: {{ .Values.replicas }}
          selector:
            matchLabels:
              app: demo
          template:
            metadata:
              labels:
                app: demo
            spec:
              serviceAccountName: demo
              {{- if .Values.imagePullSecrets }}
              imagePullSecrets: {{- include "pull.secrets" . | nindent 8 }}
              {{- end }}
              {{- if .Values.affinity }}
              affinity: {{- toYaml .Values.affinity | nindent 8 }}
              {{- else }}
              affinity:
                {{- if .Values.podAntiAffinity }}
                podAntiAffinity:
                  preferredDuringSchedulingIgnoredDuringExecution: []
                {{- end }}
              {{- end }}
              containers:
                - name: app
                  image: busybox
                  ports:
                    - containerPort: {{ .Values.containerPort }}
    "#};
    let defaults = json!({
        "port": 53,
        "extraPort": 0,
        "replicas": 1,
        "imagePullSecrets": [],
        "affinity": {},
        "podAntiAffinity": false,
        "containerPort": 8080
    });
    let (have, want) = verdicts(
        template,
        &defaults,
        &[
            ("defaults-ok", json!({}), true),
            ("bad-service-port", json!({"port": "bad"}), false),
            ("bad-replicas", json!({"replicas": "bad"}), false),
            ("bad-container-port", json!({"containerPort": "bad"}), false),
        ],
    )?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

/// Unbound `EachMember` wildcards in `range` + `toYaml`, whole-document selection guards in
/// `close_quoted_boundary`, `Repeat` `!peers` under-approximation, inline `Quote`/`Capture`,
/// and `fromYaml` ambient isolation across earlier files must all preserve downstream placements
/// without leaking unrelated guards.
#[test]
fn s1_reopening_causes_range_repeat_inline_capture_and_fromyaml_keep_placements() -> eyre::Result<()>
{
    let defaults = json!({
        "enabled": true,
        "secret": "tok",
        "fullnameOverride": "",
        "tag": "1.0",
        "fromYamlFlag": true,
        "replicas": 1,
        "extraEnv": [],
        "envVars": [],
        "containerPort": 8080
    });
    let values_yaml = defaults.to_string();
    let files = [
        (
            "Chart.yaml",
            indoc! {"
                apiVersion: v2
                name: layout-reopen-law
                version: 1.0.0
            "},
        ),
        ("values.yaml", values_yaml.as_str()),
        (
            "templates/01-secret.yaml",
            indoc! {r#"
                {{- if .Values.secret }}
                apiVersion: v1
                kind: Secret
                metadata:
                  name: demo-secret
                stringData:
                  token: "{{ .Values.secret }}"
                {{- end }}
            "#},
        ),
        (
            "templates/02-deployment.yaml",
            indoc! {r#"
                {{- define "inline.tag" -}}{{ .Values.tag }}{{- end -}}
                {{- define "decoded.cfg" -}}{{- if .Values.fromYamlFlag }}flag: true{{- else }}flag: false{{- end }}{{- end -}}
                {{- $cfg := fromYaml (include "decoded.cfg" .) -}}
                {{- if .Values.enabled }}
                apiVersion: apps/v1
                kind: Deployment
                metadata:
                  name: {{ default "demo" .Values.fullnameOverride }}
                spec:
                  replicas: {{ .Values.replicas }}
                  selector:
                    matchLabels:
                      app: demo
                  template:
                    metadata:
                      labels:
                        app: demo
                    spec:
                      containers:
                        - name: app
                          image: "busybox:{{ include "inline.tag" . }}"
                          env:
                            {{- range .Values.extraEnv }}
                            - name: {{ .name }}
                              value: {{ .value | quote }}
                            {{- end }}
                            {{- if .Values.envVars }}
                            {{- toYaml .Values.envVars | nindent 12 }}
                            {{- end }}
                          ports:
                            - containerPort: {{ if $cfg.flag }}{{ .Values.containerPort }}{{ else }}8080{{ end }}
                {{- end }}
            "#},
        ),
    ];
    let (have, want) = verdicts_for_chart_files(
        &files,
        false,
        DeclaredTypes::Annotate,
        &defaults,
        &[
            ("defaults-ok", json!({}), true),
            ("bad-replicas", json!({"replicas": "nope"}), false),
            (
                "bad-env-vars-when-extraEnv-empty",
                json!({"envVars": [{"name": 123}]}),
                false,
            ),
            (
                "bad-container-port-through-fromYaml",
                json!({"containerPort": "nope"}),
                false,
            ),
            (
                "disabled-allows-bad-fields",
                json!({"enabled": false, "replicas": "nope", "containerPort": "nope"}),
                true,
            ),
        ],
    )?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

/// Soundness review F1 (`verify-f1`): a truthy non-iterable value (string, numeric string, bool)
/// under an inactive `if .Values.f14 { range .Values.v25 }` must be accepted; only an active
/// `range` on a non-iterable or an actual YAML lexical failure in `- {{ .Values.v7 }}` rejects.
#[test]
fn s1_f1_inactive_if_range_accepts_truthy_non_iterable() -> eyre::Result<()> {
    let template = indoc! {"
        apiVersion: v1
        kind: Pod
        metadata:
          name: x
        spec:
          containers:
            - {{ .Values.v7 }}
            {{ if .Values.f14 }}
            {{ if .Values.f17 }}- {{ .Values.v15 }}{{ else }}- {{ .Values.v16 }}{{ end }}
            {{ if .Values.f18 }}
            - a{{ if .Values.f22 }}:{{ .Values.v19 }}{{ end }}
            {{ end }}
            {{- range .Values.v25 }}
            {{ end -}}
            {{ end }}
            {{- if .Values.f27 }}
            {{ range .Values.v36 }}
            - {{ . }}
            {{ end }}
            {{- end }}
    "};
    let defaults = json!({});
    let base = json!({
        "f14": false,
        "f17": false,
        "f18": {},
        "f22": false,
        "f27": true,
        "v7": null,
        "v15": null,
        "v16": null,
        "v19": null,
        "v25": "x",
        "v36": []
    });
    let with_override = |key: &str, val: Value| {
        let mut doc = base.clone();
        if let Some(map) = doc.as_object_mut() {
            map.insert(key.to_owned(), val);
        }
        doc
    };
    let cases = [
        ("f14-false-v25-str", base.clone(), true),
        ("f14-false-v25-empty", with_override("v25", json!([])), true),
        (
            "f14-false-v25-numstr",
            with_override("v25", json!("1")),
            true,
        ),
        (
            "f14-false-v25-bool",
            with_override("v25", json!(true)),
            true,
        ),
        (
            "f14-true-v25-str-aborts",
            with_override("f14", json!(true)),
            false,
        ),
        (
            "f14-false-v7-bad-yaml",
            with_override("v7", json!("%!")),
            false,
        ),
    ];
    let (have, want) = verdicts_for(template, None, &defaults, DeclaredTypes::Annotate, &cases)?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

/// Sibling of soundness review F1 with `with .Values.f14` in place of `if .Values.f14`.
#[test]
fn s1_f1_inactive_with_range_accepts_truthy_non_iterable() -> eyre::Result<()> {
    let template = indoc! {"
        apiVersion: v1
        kind: Pod
        metadata:
          name: x
        spec:
          containers:
            - {{ .Values.v7 }}
            {{ with .Values.f14 }}
            {{ if $.Values.f17 }}- {{ $.Values.v15 }}{{ else }}- {{ $.Values.v16 }}{{ end }}
            {{ if $.Values.f18 }}
            - a{{ if $.Values.f22 }}:{{ $.Values.v19 }}{{ end }}
            {{ end }}
            {{- range $.Values.v25 }}
            {{ end -}}
            {{ end }}
            {{- if .Values.f27 }}
            {{ range .Values.v36 }}
            - {{ . }}
            {{ end }}
            {{- end }}
    "};
    let defaults = json!({});
    let base = json!({
        "f14": false,
        "f17": false,
        "f18": {},
        "f22": false,
        "f27": true,
        "v7": null,
        "v15": null,
        "v16": null,
        "v19": null,
        "v25": "x",
        "v36": []
    });
    let with_override = |key: &str, val: Value| {
        let mut doc = base.clone();
        if let Some(map) = doc.as_object_mut() {
            map.insert(key.to_owned(), val);
        }
        doc
    };
    let cases = [
        ("with-false-v25-str", base.clone(), true),
        ("with-null-v25-str", with_override("f14", Value::Null), true),
        (
            "with-false-v25-empty",
            with_override("v25", json!([])),
            true,
        ),
        (
            "with-false-v25-numstr",
            with_override("v25", json!("1")),
            true,
        ),
        (
            "with-true-v25-str-aborts",
            with_override("f14", json!(true)),
            false,
        ),
        (
            "with-false-v7-bad-yaml",
            with_override("v7", json!("%!")),
            false,
        ),
    ];
    let (have, want) = verdicts_for(template, None, &defaults, DeclaredTypes::Annotate, &cases)?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

/// Second shape of soundness review F1 (`charts/t0`): an `include | trim | nindent` helper with
/// `if` / `else if` and an unreached `range .Values.v10` must accept a truthy non-iterable `v10`.
#[test]
fn s1_f1_inactive_helper_else_if_range_accepts_truthy_non_iterable() -> eyre::Result<()> {
    let defaults = json!({
        "f1": false,
        "v2": true,
        "v3": "true",
        "f4": false,
        "f5": true,
        "f6": true,
        "f7": true,
        "v8": null,
        "f9": false,
        "v10": "a b ",
        "v11": true
    });
    let defaults_text = defaults.to_string();
    let files = [
        (
            "Chart.yaml",
            indoc! {"
                apiVersion: v2
                name: layout-law
                version: 1.0.0
            "},
        ),
        ("values.yaml", defaults_text.as_str()),
        (
            "templates/_h.tpl",
            indoc! {r#"
                {{- define "h0" -}}
                {{ if .Values.f4 }}tty: true{{ else }}tty: {{ .Values.v3 }}{{ end }}
                {{- if .Values.f5 }}
                env:
                {{- if .Values.f6 }}
                - name: C
                  {{- if .Values.f7 }}
                  value: {{ .Values.v8 }}
                  {{- end }}
                {{- else if eq (toString .Values.f9) "true" }}
                {{- range .Values.v10 }}
                {{- end }}
                {{- end }}
                {{- else }}
                stdin: {{ .Values.v11 }}
                {{- end }}
                {{- end -}}
            "#},
        ),
        (
            "templates/d.yaml",
            indoc! {r#"
                apiVersion: v1
                kind: Pod
                metadata:
                  name: x
                spec:
                  containers:
                  - name: a
                    image: nginx
                    {{- if not .Values.f1 }}
                    stdin: {{ .Values.v2 }}
                    {{- include "h0" . | trim | nindent 4 }}
                    {{- end }}
            "#},
        ),
    ];
    let (have, want) = verdicts_for_chart_files(
        &files,
        false,
        DeclaredTypes::Annotate,
        &defaults,
        &[
            ("t0-doc-d-f6-true", json!({}), true),
            (
                "t0-f6-false-f9-false",
                json!({"f6": false, "f9": false}),
                true,
            ),
            (
                "t0-f6-false-f9-true-aborts",
                json!({"f6": false, "f9": true}),
                false,
            ),
        ],
    )?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

/// `r` inputs of [`list_printed_at_the_column_of_its_key_continues_the_key`], beside their
/// position in its verdict strings.
fn hosted_sequence_inputs() -> [(&'static str, Value); 11] {
    [
        // A null override deletes the declared key.
        ("absent", json!({})),
        ("empty string", json!({"r": ""})),
        ("empty list", json!({"r": []})),
        ("empty map", json!({"r": {}})),
        ("list", json!({"r": [{"name": "d"}]})),
        ("list with an empty item", json!({"r": [{}]})),
        ("two items", json!({"r": [{"name": "d"}, {"name": "e"}]})),
        ("map", json!({"r": {"name": "d"}})),
        ("string", json!({"r": "x"})),
        ("nested list", json!({"r": [["a"]]})),
        ("list of strings", json!({"r": ["x"]})),
    ]
}

/// A block sequence may start at the column of its key or continue a literal sequence there, so
/// a printed list is that key's value, also at the document root. A mapping at that column
/// starts sibling keys instead, and anything else aborts the document.
///
/// Verdicts per input: `A` accepted, `R` rejected, `-` a known false acceptance outside this law
/// (a map printed at the root is not typed by its resource; a second line that leaves the
/// nested block).
#[test]
fn list_printed_at_the_column_of_its_key_continues_the_key() -> eyre::Result<()> {
    const ACCOUNT: &str = indoc! {"
        apiVersion: v1
        kind: ServiceAccount
        metadata:
          name: x
    "};
    const POD: &str = indoc! {"
        apiVersion: v1
        kind: Pod
        metadata:
          name: x
        spec:
          containers: [{name: a, image: b}]
    "};
    let bare = "{{ toYaml .Values.r }}";
    let indent0 = "{{ toYaml .Values.r | indent 0 }}";
    let nindent0 = "{{- toYaml .Values.r | nindent 0 }}";
    let nindent2 = "{{- toYaml .Values.r | nindent 2 }}";
    let mut laws = Vec::new();
    for printed in [bare, indent0, nindent0] {
        for (literal, name) in [("", "key"), ("- name: a\n", "literal list")] {
            laws.push((
                format!("root {name}, {printed}"),
                format!("{ACCOUNT}imagePullSecrets:\n{literal}{printed}\n"),
                "RRRRAAA-RRR",
            ));
        }
    }
    for (printed, want) in [
        (bare, "RRRRAA-RRRR"),
        (indent0, "RRRRAA-RRRR"),
        // The list leaves `spec` for the root, where no key hosts it.
        (nindent0, "RRRRRRR-RRR"),
        (nindent2, "RRRRAAARRRR"),
    ] {
        for (literal, name) in [("", "key"), ("  - name: a\n", "literal list")] {
            laws.push((
                format!("nested {name}, {printed}"),
                format!("{POD}  imagePullSecrets:\n{literal}  {printed}\n"),
                want,
            ));
        }
    }
    laws.extend([
        (
            "guarded root key".to_owned(),
            format!(
                "{ACCOUNT}{{{{- if .Values.r }}}}\nimagePullSecrets:\n{bare}\n{{{{- end }}}}\n"
            ),
            "AAAAAAA-RRR",
        ),
        (
            "root key before another key".to_owned(),
            format!("{ACCOUNT}imagePullSecrets:\n{bare}\nautomountServiceAccountToken: true\n"),
            "RRRRAAA-RRR",
        ),
        (
            "root literal list after a comment".to_owned(),
            format!("{ACCOUNT}imagePullSecrets:\n# note\n- name: a\n{bare}\n"),
            "RRRRAAA-RRR",
        ),
        (
            "control: indented under its key".to_owned(),
            format!("{ACCOUNT}imagePullSecrets:\n{{{{ toYaml .Values.r | indent 2 }}}}\n"),
            "ARARAAARRRR",
        ),
        (
            "control: the key has a value".to_owned(),
            format!("{ACCOUNT}imagePullSecrets: [{{name: a}}]\n{bare}\n"),
            "RRRRRRR-RRR",
        ),
        (
            "control: the whole document".to_owned(),
            format!("{bare}\n"),
            "ARR-RRR-RRR",
        ),
        (
            "control: under an annotation".to_owned(),
            format!(
                "{ACCOUNT}  annotations:\n    a:\n    {{{{- toYaml .Values.r | nindent 4 }}}}\n"
            ),
            "RRRRRRRARRR",
        ),
    ]);
    let inputs = hosted_sequence_inputs();
    let mut have = Vec::new();
    let mut want = Vec::new();
    for (name, template, helm) in laws {
        let schema = schema_with_crd(&template, None, &json!({"r": []}), DeclaredTypes::Annotate)?;
        let validator = jsonschema::validator_for(&schema).wrap_err("compile generated schema")?;
        for ((input, values), helm) in inputs.iter().zip(helm.chars()) {
            if helm != '-' {
                have.push((name.clone(), *input, validator.is_valid(values)));
                want.push((name.clone(), *input, helm == 'A'));
            }
        }
    }
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

/// A key hosts a list printed at its column only where its own value prints nothing. Beside such
/// a splice, the document keeps its resource, so its other fields stay typed.
#[test]
fn only_an_empty_key_hosts_a_list_and_the_document_stays_typed() -> eyre::Result<()> {
    let list = json!([{"name": "d"}]);
    let account = indoc! {"
        apiVersion: v1
        kind: ServiceAccount
        metadata:
          name: x
        automountServiceAccountToken: {{ .Values.auto }}
        imagePullSecrets: {{ .Values.pull }}
        {{ toYaml .Values.r }}
    "};
    let defaults = json!({"auto": true, "pull": "", "r": {}});
    let cases = [
        ("empty key", json!({"r": list.clone()}), true),
        ("absent key", json!({"pull": null, "r": list.clone()}), true),
        (
            "string in the key",
            json!({"pull": "Name", "r": list.clone()}),
            false,
        ),
        (
            "number in the key",
            json!({"pull": 1, "r": list.clone()}),
            false,
        ),
        (
            "boolean in the key",
            json!({"pull": true, "r": list}),
            false,
        ),
        (
            "typed sibling, map",
            json!({"auto": "x", "r": {"secrets": []}}),
            false,
        ),
        (
            "typed sibling, list",
            json!({"auto": "x", "r": [{"name": "d"}]}),
            false,
        ),
        ("sibling keys", json!({"r": {"secrets": []}}), true),
    ];
    let (have, want) = verdicts(account, &defaults, &cases)?;
    sim_assert_eq!(have: have, want: want);

    // A printed map fills its key.
    let config = indoc! {"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: x
        data:
          {{- toYaml .Values.data | nindent 2 }}
        {{ toYaml .Values.r }}
    "};
    let defaults = json!({"data": {"k": "v"}, "r": {}});
    let cases = [
        ("list after a map", json!({"r": [{"name": "d"}]}), false),
        (
            "list after an empty map",
            json!({"data": {}, "r": ["x"]}),
            false,
        ),
        ("sibling keys", json!({"r": {"binaryData": {}}}), true),
    ];
    let (have, want) = verdicts(config, &defaults, &cases)?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

/// A list spliced after a disabled dependency's values is refused when it is no list. The items
/// before it keep their slots whether or not the dependency's defaults are in the document.
/// Every verdict is Helm 4.2.3's.
#[test]
fn a_disabled_dependency_leaves_later_claims_in_force() -> eyre::Result<()> {
    let files = [
        (
            "Chart.yaml",
            indoc! {"
                apiVersion: v2
                name: parent
                version: 1.0.0
                dependencies:
                  - name: store
                    version: 1.0.0
                    condition: store.embedded
            "},
        ),
        (
            "values.yaml",
            indoc! {"
                envs: []
                store:
                  embedded: false
                  auth:
                    user: admin
            "},
        ),
        (
            "charts/store/Chart.yaml",
            indoc! {"
                apiVersion: v2
                name: store
                version: 1.0.0
            "},
        ),
        (
            "charts/store/values.yaml",
            indoc! {r#"
                service:
                  ports:
                    api: "9000"
            "#},
        ),
        (
            "templates/pod.yaml",
            indoc! {"
                apiVersion: v1
                kind: Pod
                metadata:
                  name: x
                spec:
                  containers:
                    - name: a
                      image: b
                      env:
                        - name: MODE
                          value: beat
                        {{- if .Values.store.embedded }}
                        - name: ENDPOINT
                          value: http://store:{{ .Values.store.service.ports.api }}
                        - name: USER
                          value: {{ .Values.store.auth.user }}
                        {{- end }}
                        {{- with .Values.envs }}
                        {{- toYaml . | nindent 8 }}
                        {{- end }}
            "},
        ),
    ];
    let defaults = json!({
        "envs": [],
        "store": {"embedded": false, "auth": {"user": "admin"}},
    });
    let enabled = json!({
        "embedded": true,
        "global": {},
        "service": {"ports": {"api": "9000"}},
    });
    let list = json!([{"name": "A", "value": "b"}]);
    let (have, want) = verdicts_for_chart_files(
        &files,
        true,
        DeclaredTypes::Annotate,
        &defaults,
        &[
            ("defaults", json!({}), true),
            ("disabled-text", json!({"envs": "plain"}), false),
            ("disabled-map", json!({"envs": {"NAME": "x"}}), false),
            ("disabled-list", json!({"envs": list}), true),
            (
                "enabled-text",
                json!({"store": enabled, "envs": "plain"}),
                false,
            ),
            (
                "enabled-list",
                json!({"store": enabled, "envs": list}),
                true,
            ),
        ],
    )?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

/// A failure inside a range has no document-level condition. It does not hide the failure of a
/// list spliced before it. Every verdict is Helm 4.2.3's.
#[test]
fn a_ranged_scalar_does_not_hide_an_earlier_lists_failure() -> eyre::Result<()> {
    let template = indoc! {r#"
        apiVersion: v1
        kind: Pod
        metadata:
          name: x
        spec:
          tolerations:
            - key: a
            {{- if .Values.extra }}
            {{- toYaml .Values.extra | nindent 4 }}
            {{- end }}
          containers:
            - name: a
              image: b
              env:
                - name: SECRETS
                  value: "{{ range $i, $v := .Values.secrets }}{{- if $i }},{{ end }}{{ $v.name }}{{ end }}"
    "#};
    let (have, want) = verdicts(
        template,
        &json!({"extra": [], "secrets": []}),
        &[
            ("defaults", json!({}), true),
            ("text", json!({"extra": "plain"}), false),
            ("map", json!({"extra": {"k": "v"}}), false),
            ("list", json!({"extra": [{"key": "b"}]}), true),
            (
                "text-and-secret",
                json!({"extra": "plain", "secrets": [{"name": "s"}]}),
                false,
            ),
        ],
    )?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

/// A mapping key computed by an action keeps the whole document typed, whatever text the action
/// chooses from. Only where the text can be the merge key `<<` is the document unknown: Helm then
/// merges the mapping below the key into the one around it. Every verdict is Helm 4.2.3's.
#[test]
fn a_computed_key_over_a_map_keeps_the_document_typed() -> eyre::Result<()> {
    let template = |key: &str| {
        formatdoc! {r"
            apiVersion: v1
            kind: Pod
            metadata:
              name: x
            spec:
              hostPID: {{{{ .Values.before }}}}
              containers:
                - name: c
                  image: nginx
              volumes:
                - name: v
                  projected:
                    sources:
                      - {key}:
                          name: x
              hostNetwork: {{{{ .Values.after }}}}
        "}
    };
    for (key, default, other) in [
        (
            r#"{{ .Values.k | ternary "secret" "configMap" }}"#,
            json!(false),
            json!(true),
        ),
        (
            r#"{{ if .Values.k }}{{ "secret" }}{{ else }}{{ "configMap" }}{{ end }}"#,
            json!(false),
            json!(true),
        ),
        (
            r#"{{ .Values.k | default "configMap" }}"#,
            json!(""),
            json!("secret"),
        ),
    ] {
        let (have, want) = verdicts(
            &template(key),
            &json!({"k": default, "before": false, "after": false}),
            &[
                ("defaults", json!({}), true),
                ("other", json!({ "k": other }), true),
                ("before", json!({"before": "x"}), false),
                ("after", json!({"after": "x"}), false),
                ("other-before", json!({"k": other, "before": "x"}), false),
                ("other-after", json!({"k": other, "after": "x"}), false),
            ],
        )?;
        sim_assert_eq!(have: have, want: want, "{key}");
    }
    Ok(())
}

/// A pod whose five typed fields stand before, beside and after the lines the caller adds.
fn pod_with(containers: &str, after: &str) -> String {
    format!(
        concat!(
            "apiVersion: v1\n",
            "kind: Pod\n",
            "metadata:\n",
            "  name: x\n",
            "spec:\n",
            "  hostPID: {{{{ .Values.first }}}}\n",
            "  containers:\n",
            "    - name: c\n",
            "      image: nginx\n",
            "      tty: {{{{ .Values.second }}}}\n",
            "{containers}",
            "  hostNetwork: {{{{ .Values.third }}}}\n",
            "{after}",
        ),
        containers = containers,
        after = after,
    )
}

/// Every typed field of [`pod_with`] refused with a text, on top of `values`.
fn wrong_types(prefix: &str, values: &Value) -> Vec<(String, Value, bool)> {
    ["first", "second", "third"]
        .into_iter()
        .map(|field| {
            (
                format!("{prefix}{field}"),
                coalesced(values, &json!({ field: "text" })),
                false,
            )
        })
        .collect()
}

/// Asks Helm and the schema about every case. Both have to give the expected verdict.
fn check_law(
    label: &str,
    template: &str,
    defaults: &Value,
    cases: &[(String, Value, bool)],
) -> eyre::Result<()> {
    let defaults = coalesced(
        &json!({"first": false, "second": false, "third": false}),
        defaults,
    );
    check_chart(label, &[("dep.yaml", template)], &defaults, cases)
}

fn check_chart(
    label: &str,
    templates: &[(&str, &str)],
    defaults: &Value,
    cases: &[(impl AsRef<str>, Value, bool)],
) -> eyre::Result<()> {
    let directory = test_util::scratch::ScratchDir::new("layout-law")?;
    let root = directory.path();
    fs::create_dir(root.join("templates"))?;
    fs::write(root.join("Chart.yaml"), LAW_CHART)?;
    fs::write(root.join("values.yaml"), defaults.to_string())?;
    for (name, source) in templates {
        fs::write(root.join("templates").join(name), source)?;
    }
    let authoring = AuthoringPolicy {
        declared_types: DeclaredTypes::Annotate,
        ..Default::default()
    };
    let kubernetes = Kubernetes::shared(KUBERNETES_RELEASE)?;
    let schema = kubernetes.generated_schema(root, authoring, false)?;
    let runner = HelmRunner::shared()?;
    let chart = PinnedHelmChart::prepare(runner, root)?;
    let mut have = Vec::new();
    let mut want = Vec::new();
    for (name, values, expected) in cases {
        let name = name.as_ref();
        let lint_open = label == "from-yaml-col0-toyaml-error-map"
            && ((name == "mid empty map yields error map"
                && *values == json!({"mid": {"k": null}, "flag": true}))
                || (name == "mid null yields error map"
                    && *values == json!({"mid": null, "flag": true})));
        let judged_chart::Verdicts { helm, schema } = kubernetes
            .judge_overlay(runner, &chart, values, &schema, lint_open)
            .wrap_err_with(|| format!("{label}: {name}"))?;
        have.push((name, helm, schema));
        want.push((name, *expected, *expected));
    }
    sim_assert_eq!(have: have, want: want, "{label}: (case, Helm, schema)");
    Ok(())
}

fn check_fixture_verdicts(name: &str, cases: &[(&str, Value, bool, bool)]) -> eyre::Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/helm_laws")
        .join(name);
    let kubernetes = Kubernetes::shared(KUBERNETES_RELEASE)?;
    let authoring = AuthoringPolicy {
        declared_types: DeclaredTypes::Annotate,
        ..Default::default()
    };
    let schema = kubernetes.generated_schema(&root, authoring, false)?;
    let runner = HelmRunner::shared()?;
    let chart = PinnedHelmChart::prepare(runner, &root)?;
    for (label, values, helm, schema_accepts) in cases {
        let verdict = kubernetes.judge_overlay(runner, &chart, values, &schema, false)?;
        sim_assert_eq!(
            have: (verdict.helm, verdict.schema), want: (*helm, *schema_accepts),
            "{name}: {label} (Helm, schema)"
        );
    }
    Ok(())
}

#[test]
fn conditional_writes_preserve_only_the_members_that_survive_them() -> eyre::Result<()> {
    let bad = json!({"p": "word"});
    check_fixture_verdicts(
        "conditional-writes",
        &[
            ("defaults", json!({}), true, true),
            (
                "alias before a skipped write",
                json!({"alias":bad}),
                false,
                false,
            ),
            (
                "alias sees repair",
                json!({"alias":bad,"g":true}),
                true,
                true,
            ),
            (
                "detached before repair",
                json!({"detached":{"x":bad}}),
                false,
                false,
            ),
            (
                "only one map recurses",
                json!({"shared":bad,"first":{"p":81},"second":"scalar"}),
                true,
                true,
            ),
            (
                "both orders repair",
                json!({"shared":bad,"first":{"p":81},"second":{"p":82}}),
                true,
                true,
            ),
            ("neither write", json!({"twice":bad}), false, false),
            (
                "first write only",
                json!({"twice":bad,"g":true}),
                true,
                true,
            ),
            (
                "second write only",
                json!({"twice":bad,"h":true}),
                true,
                true,
            ),
            (
                "changed condition causes repair",
                json!({"read":bad,"g":true,"key":"go"}),
                true,
                true,
            ),
            (
                "condition cleared after repair",
                json!({"changed":{"go":true,"p":"word"}}),
                true,
                true,
            ),
            (
                "first iteration repairs",
                json!({"carried":bad,"flags":[true,false]}),
                true,
                true,
            ),
            ("copy predates repair", json!({"copied":bad}), false, false),
            (
                "deleted before check",
                json!({"presence":{"p":1}}),
                true,
                true,
            ),
            (
                "other key deleted",
                json!({"presence":{"p":1},"key":"q"}),
                false,
                true,
            ),
        ],
    )
}

#[test]
fn a_skipped_checksum_call_leaves_the_live_call_its_input() -> eyre::Result<()> {
    check_fixture_verdicts(
        "guarded-checksum",
        &[
            ("defaults", json!({}), true, true),
            ("live read", json!({"config":{"entry":false}}), false, false),
            (
                "checksum read",
                json!({"live":false,"config":{"entry":false}}),
                false,
                false,
            ),
            (
                "both skipped",
                json!({"enabled":false,"config":{"entry":false}}),
                true,
                true,
            ),
            (
                "write after the live read",
                json!({"third":true}),
                true,
                true,
            ),
        ],
    )
}

#[test]
fn a_computed_write_through_an_alias_can_repair_a_later_read() -> eyre::Result<()> {
    check_fixture_verdicts(
        "guarded-repair",
        &[
            ("defaults", json!({}), true, true),
            ("untouched", json!({"config":{"entry":false}}), false, false),
            (
                "replaced through the alias",
                json!({"repair":true,"config":{"entry":false}}),
                true,
                true,
            ),
        ],
    )
}

#[test]
fn changing_the_selector_can_make_both_calls_run() -> eyre::Result<()> {
    check_fixture_verdicts(
        "changed-selector",
        &[
            (
                "direct call",
                json!({"config":{"entry":false}}),
                false,
                false,
            ),
            (
                "both read the replacement",
                json!({"live":false,"config":{"entry":false}}),
                true,
                true,
            ),
            (
                "first call fails",
                json!({"live":false,"fallback":{"entry":false}}),
                false,
                false,
            ),
            (
                "unused replacement",
                json!({"fallback":{"entry":false}}),
                true,
                true,
            ),
        ],
    )
}

#[test]
fn the_last_overwrite_decides_a_scalar_after_a_join() -> eyre::Result<()> {
    check_fixture_verdicts(
        "final-overlay",
        &[
            ("plain", json!({}), true, true),
            (
                "the last write was skipped",
                json!({"last": {"team": true}}),
                true,
                true,
            ),
            (
                "after a merge",
                json!({"apply": true, "last": {"team": true}}),
                false,
                false,
            ),
            (
                "after a dynamic write",
                json!({"set": true, "apply": true, "last": {"team": true}}),
                false,
                false,
            ),
            (
                "the last write repairs the first",
                json!({"first": {"team": true}, "apply": true, "last": {"team": "ops"}}),
                true,
                true,
            ),
        ],
    )
}

#[test]
fn only_retained_annotations_witness_a_bad_merge() -> eyre::Result<()> {
    check_fixture_verdicts(
        "omitted-after-merge",
        &[
            ("empty", json!({}), true, true),
            (
                "the only key is omitted",
                json!({"patch": {"note": {"text": "ok"}}}),
                true,
                true,
            ),
            (
                "an omitted flag beside a string",
                json!({"patch": {"note": false, "owner": "ops"}}),
                true,
                true,
            ),
            (
                "a retained flag beside a map",
                json!({"patch": {"note": {}, "owner": false}}),
                false,
                false,
            ),
            (
                "retained flag overwrites a string",
                json!({"base": {"owner": "ops"}, "patch": {"owner": false}}),
                false,
                false,
            ),
            (
                "the write was skipped",
                json!({"clear": true, "patch": {"owner": false}}),
                true,
                true,
            ),
        ],
    )
}

#[test]
fn an_optional_first_merge_preserves_annotation_checks() -> eyre::Result<()> {
    check_fixture_verdicts(
        "repeated-source",
        &[
            ("once", json!({"extra":{"key":true}}), false, false),
            (
                "twice",
                json!({"first":true,"extra":{"key":true}}),
                false,
                false,
            ),
            (
                "text",
                json!({"first":true,"extra":{"key":"yes"}}),
                true,
                true,
            ),
            (
                "existing annotation wins",
                json!({"first":true,"primary":{"key":"yes"},"extra":{"key":true}}),
                true,
                true,
            ),
        ],
    )
}

#[test]
fn integer_casts_distinguish_zero_from_one() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- if and .Values.enabled (lt (int .Values.count) 1) }}
        {{- fail "count must be positive" }}
        {{- end }}
        apiVersion: v1
        kind: ConfigMap
        metadata: {name: sample}
    "#};
    check_chart(
        "positive-count",
        &[("check.yaml", source)],
        &json!({"enabled": true, "count": 2}),
        &[
            ("empty list", json!({"count": []}), false),
            ("nonempty list", json!({"count": [{}]}), false),
            ("empty map", json!({"count": {}}), false),
            ("nonempty map", json!({"count": {"key": 1}}), false),
            ("false", json!({"count": false}), false),
            ("true", json!({"count": true}), true),
            ("digits", json!({"count": "3"}), true),
            ("inactive", json!({"enabled": false, "count": []}), true),
        ],
    )
}

#[test]
fn only_true_exceeds_zero_among_booleans_and_collections() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- if gt (int64 .Values.count) 0 }}
        {{- fail "count must be nonpositive" }}
        {{- end }}
        apiVersion: v1
        kind: ConfigMap
        metadata: {name: sample}
    "#};
    check_chart(
        "nonpositive-count",
        &[("check.yaml", source)],
        &json!({"count": 0}),
        &[
            ("list", json!({"count": [1]}), true),
            ("map", json!({"count": {"key": 1}}), true),
            ("false", json!({"count": false}), true),
            ("true", json!({"count": true}), false),
        ],
    )
}

#[test]
fn integer_casts_return_zero_for_constructed_collections() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- if and (eq (int (dict "key" "value")) 0) (eq (int64 (list 1)) 0) .Values.stop }}
        {{- fail "both casts returned zero" }}
        {{- end }}
        apiVersion: v1
        kind: ConfigMap
        metadata: {name: sample}
    "#};
    check_chart(
        "cast-constructed-collections",
        &[("check.yaml", source)],
        &json!({"stop": false}),
        &[
            ("continue", json!({}), true),
            ("stop", json!({"stop": true}), false),
        ],
    )
}

#[test]
fn open_input_remainder_never_recovers_child_identity() -> eyre::Result<()> {
    check_fixture_verdicts(
        "joined-type",
        &[
            ("computed write", json!({"key":"x", "x":9}), true, true),
            ("computed write creates x", json!({"key":"x"}), true, true),
            (
                "conditional write",
                json!({"key":"y", "choose":true, "x":9}),
                true,
                true,
            ),
            (
                "both write",
                json!({"key":"x", "choose":true, "x":[9]}),
                true,
                true,
            ),
            (
                "untouched text",
                json!({"key":"y", "x":"original"}),
                true,
                true,
            ),
            // The schema still leaves the untouched operand open after a computed write.
            ("untouched number", json!({"key":"y", "x":9}), false, true),
            ("untouched missing value", json!({"key":"y"}), false, true),
        ],
    )
}

#[test]
fn nested_dependency_global_defaults_keep_null_fallback_contracts() -> eyre::Result<()> {
    let list = |name| json!({"imagePullSecrets":[{"name":name}]});
    let deleted = json!({"imagePullSecrets":null});
    let mut cases = vec![
        ("defaults", json!({}), true, true),
        (
            "root string",
            json!({"global":list(json!("root"))}),
            true,
            true,
        ),
        (
            "root number",
            json!({"global":list(json!(42))}),
            false,
            false,
        ),
    ];
    for (name, valid) in [(json!("secret"), true), (json!(42), false)] {
        let chosen = list(name);
        cases.extend([
            (
                "root shadows middle",
                json!({"clickhouse":{"global":chosen}}),
                true,
                true,
            ),
            (
                "root shadows leaf",
                json!({"clickhouse":{"zookeeper":{"global":chosen}}}),
                true,
                true,
            ),
            (
                "root deletion selects middle",
                json!({"global":deleted, "clickhouse":{"global":chosen}}),
                valid,
                valid,
            ),
            (
                "root and middle deletion select leaf",
                json!({"global":deleted, "clickhouse":{
                    "global":deleted, "zookeeper":{"global":chosen}
                }}),
                valid,
                valid,
            ),
        ]);
    }
    check_fixture_verdicts("nested-global", &cases)
}

#[test]
fn signoz_smtp_existing_secret_name_is_rendered_as_secret_ref_name() -> eyre::Result<()> {
    let smtp = |enabled, existing_secret: Value| json!({"signoz":{"smtpVars":{"enabled":enabled, "existingSecret":existing_secret}}});
    let mut cases = vec![
        (
            "SMTP disabled",
            smtp(false, json!({"fromKey":"field", "name":["bad"]})),
            true,
            true,
        ),
        (
            "SMTP enabled without a key",
            smtp(true, json!({"name":["bad"]})),
            true,
            true,
        ),
        (
            "active key without a name",
            smtp(true, json!({"fromKey":"field"})),
            false,
            false,
        ),
        (
            "unquoted numeric name",
            smtp(true, json!({"fromKey":"field", "name":"123"})),
            false,
            false,
        ),
        (
            "quoted numeric name",
            smtp(true, json!({"fromKey":"field", "name":"'123'"})),
            true,
            true,
        ),
    ];
    for key in [
        "fromKey",
        "hostKey",
        "portKey",
        "usernameKey",
        "passwordKey",
    ] {
        cases.push((
            key,
            smtp(true, json!({(key):"field", "name":"smtp"})),
            true,
            true,
        ));
        cases.push((
            key,
            smtp(true, json!({(key):"field", "name":["bad"]})),
            false,
            false,
        ));
    }
    check_fixture_verdicts("smtp-minimal", &cases)
}

#[test]
fn an_unlowerable_serialized_read_keeps_an_independent_wildcard_sink() -> eyre::Result<()> {
    check_fixture_verdicts(
        "wildcard-sink",
        &[
            (
                "bad member without a listener",
                json!({"config":{"one":"not an integer"}}),
                false,
                false,
            ),
            (
                "integer replica count",
                json!({"config":{"one":1}}),
                true,
                true,
            ),
            (
                "integer with a listener",
                json!({"listeners":["listener"], "config":{"one":1}}),
                true,
                true,
            ),
            (
                "YAML numeric text",
                json!({"listeners":["listener"], "config":{"one":"1"}}),
                true,
                true,
            ),
            // Open: beside the serialized read of an active listener the bad member is accepted.
            (
                "bad member with a listener",
                json!({"listeners":["listener"], "config":{"one":"not an integer"}}),
                false,
                true,
            ),
            (
                "bad second member with a listener",
                json!({"listeners":["listener"], "config":{"one":1, "two":"not an integer"}}),
                false,
                true,
            ),
        ],
    )
}

/// A guarded serializer's bytes are judged in the manifest that receives them.
#[test]
fn guarded_serializers_complete_their_own_manifest() -> eyre::Result<()> {
    let head = indoc! {"
        apiVersion: v1
        kind: ConfigMap
        metadata: {name: probe}
    "};
    let arm = r#"{{ if .Values.flag }}{{ default "d" .Values.other | toYaml }}{{ end }}"#;
    let root = format!("{head}{arm}\n");
    let first = format!("{arm}\n{head}");
    let second = format!("{}---\n{root}", head.replace("name: probe", "name: before"));
    let with = root
        .replace("if .Values.flag", "with .Values.flag")
        .replace(" .Values.other", " $.Values.other");
    let helper = formatdoc! {r#"
        {{{{ define "piece" }}}}{arm}{{{{ end }}}}
        {head}{{{{ include "piece" . }}}}
    "#};
    let number = root.replace("default \"d\"", "default 7");
    let mapping = root.replace("default \"d\"", r#"default (dict "data" (dict "c" "d"))"#);
    for (label, source, fallback_renders) in [
        ("root", root, false),
        ("first line", first, false),
        ("second document", second, false),
        ("with", with, false),
        ("helper", helper, false),
        ("number fallback", number, false),
        ("mapping fallback", mapping, true),
    ] {
        check_chart(
            label,
            &[("probe.yaml", &source)],
            &json!({}),
            &[
                ("missing", json!({"flag":true}), fallback_renders),
                ("null", json!({"flag":true, "other":null}), fallback_renders),
                (
                    "empty map",
                    json!({"flag":true, "other":{}}),
                    fallback_renders,
                ),
                (
                    "nonempty map",
                    json!({"flag":true, "other":{"data":{"c":"d"}}}),
                    true,
                ),
                ("list at root", json!({"flag":true, "other":[1]}), false),
                ("disabled", json!({"flag":false, "other":[1]}), true),
            ],
        )?;
    }
    let under_key = formatdoc! {"
        {head}data:
          result: {arm}
    "};
    let list_arm = arm.replace("{{ end }}", "{{ else }}safe{{ end }}");
    let list = formatdoc! {"
        apiVersion: v1
        kind: Pod
        metadata: {{name: probe}}
        spec:
          containers:
          - name: probe
            image: nginx
            args:
            - fixed
            - {list_arm}
    "};
    for (label, source) in [("under a key", under_key), ("list item", list)] {
        check_chart(
            label,
            &[("probe.yaml", &source)],
            &json!({}),
            &[
                ("fallback", json!({"flag":true}), true),
                ("string", json!({"flag":true, "other":"word"}), true),
                (
                    "list where a string belongs",
                    json!({"flag":true, "other":[1]}),
                    false,
                ),
                ("disabled", json!({"flag":false, "other":[1]}), true),
            ],
        )?;
    }
    Ok(())
}

/// Runs what a joined list prints as a program, in front of a manifest that reads a member of `x`.
const RUN_JOINED_ITEMS: &str = indoc! {r#"
    {{- $_ := tpl (join "," $items) $ }}
    apiVersion: v1
    kind: ConfigMap
    metadata:
      name: demo
    data:
      enabled: {{ .Values.x.enabled | quote }}
"#};

/// `join` writes the separator between any two items it prints, so a program can only stand in one
/// item, or across the separator.
#[test]
fn two_joined_items_never_touch() -> eyre::Result<()> {
    for (name, items) in [
        (
            "one loop",
            indoc! {r#"
                {{- $items := list }}
                {{- range .Values.users }}
                {{- $items = append $items (printf "u_%s" .) }}
                {{- end }}
            "#},
        ),
        (
            "two loops",
            indoc! {r#"
                {{- $items := list }}
                {{- range .Values.users }}
                {{- $items = append $items (printf "u_%s" .) }}
                {{- end }}
                {{- range .Values.more }}
                {{- $items = append $items (printf "u_%s" .) }}
                {{- end }}
            "#},
        ),
        (
            "an optional name and a loop",
            indoc! {r#"
                {{- $items := list }}
                {{- if .Values.on }}
                {{- $items = append $items "first" }}
                {{- end }}
                {{- range .Values.users }}
                {{- $items = append $items (printf "u_%s" .) }}
                {{- end }}
            "#},
        ),
        (
            "two loops of bare words",
            indoc! {r"
                {{- $items := list }}
                {{- range .Values.users }}
                {{- $items = append $items . }}
                {{- end }}
                {{- range .Values.more }}
                {{- $items = append $items . }}
                {{- end }}
            "},
        ),
    ] {
        check_chart(
            name,
            &[("a.yaml", &[items, RUN_JOINED_ITEMS].concat())],
            &json!({"users": ["a"], "more": ["b"], "on": true, "x": {"enabled": false}}),
            &[
                ("defaults", json!({}), true),
                ("no map", json!({"x": false}), false),
                (
                    "no map, no items",
                    json!({"x": false, "users": [], "more": []}),
                    false,
                ),
                (
                    "an item with an action",
                    json!({"x": false, "users": ["{{ $_ := set .Values \"x\" (dict \"enabled\" true) }}"]}),
                    true,
                ),
                (
                    "two items with half an action each",
                    json!({"x": false, "users": ["{"], "more": ["{ $_ := set .Values \"x\" (dict \"enabled\" true) }}"]}),
                    false,
                ),
                (
                    "half an action behind the separator",
                    json!({"x": false, "users": ["a"], "more": ["{ $_ := set .Values \"x\" (dict \"enabled\" true) }}"]}),
                    false,
                ),
            ],
        )?;
    }
    Ok(())
}

/// `nindent` indents every line of a helper's text alike, so a map that the helper prints under a
/// condition stays in its block, whether it is all of the block or its last members.
#[test]
fn a_map_a_helper_prints_under_a_condition_keeps_the_fields_beside_it() -> eyre::Result<()> {
    for own in ["", concat!('\n', "    own: b")] {
        let template = formatdoc! {r#"
            {{{{- define "optional" -}}}}
            {{{{- if .Values.on -}}}}
            {{{{- toYaml (dict "part" .Values.part) -}}}}
            {{{{- end -}}}}
            {{{{- end -}}}}
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: demo
              labels:{own}
                {{{{- include "optional" . | nindent 4 }}}}
            immutable: {{{{ .Values.flag }}}}
        "#};
        let defaults = json!({"on": true, "part": "x", "flag": false});
        check_chart(
            "optional map",
            &[("config.yaml", &template)],
            &defaults,
            &[
                ("defaults", json!({}), true),
                ("a text as flag", json!({"flag": "later"}), false),
                ("switched off", json!({"on": false}), true),
                (
                    "switched off, a text as flag",
                    json!({"on": false, "flag": "later"}),
                    false,
                ),
                ("two lines", json!({"part": "a\nb"}), true),
                (
                    "a list as part, a text as flag",
                    json!({"on": false, "part": ["a"], "flag": "later"}),
                    false,
                ),
            ],
        )?;
    }
    Ok(())
}

/// A name that a comparison chooses is one scalar of a decoded text, so the field beside it stays
/// known. A name that breaks the text leaves an `Error` entry in place of every field, so a file
/// that reads one of them gets nothing, which every type accepts.
#[test]
fn a_chosen_name_keeps_or_breaks_the_field_decoded_beside_it() -> eyre::Result<()> {
    let template = indoc! {r#"
        {{- define "fullname" -}}
        {{- $name := default "demo" .Values.name -}}
        {{- if contains $name .Values.release -}}
          {{- .Values.release | trunc 63 | trimSuffix "-" -}}
        {{- else -}}
          {{- printf "%s-%s" .Values.release $name | trunc 63 | trimSuffix "-" -}}
        {{- end -}}
        {{- end -}}
        {{- define "body" -}}
        name: {{ template "fullname" . }}
        value: {{ .Values.value }}
        {{- end -}}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: demo
        data:
          part: {{ (include "body" . | fromYaml).value }}
    "#};
    check_chart(
        "chosen name",
        &[("config.yaml", template)],
        &json!({"release": "rel", "value": "a"}),
        &[
            ("defaults", json!({}), true),
            ("a flag as value", json!({"value": true}), false),
            (
                "the release holds the name, a flag as value",
                json!({"release": "a-demo", "value": true}),
                false,
            ),
            (
                "a second key",
                json!({"release": "a: b", "value": true}),
                true,
            ),
            ("an entry", json!({"release": "- a", "value": true}), true),
            ("a key", json!({"release": "demo:", "value": true}), true),
        ],
    )
}

/// A map merged from other maps can be printed, read and merged again. The schema leaves open what is
/// printed behind it, and refuses nothing valid there.
#[test]
fn a_merged_map_printed_and_decoded_again_keeps_its_keys() -> eyre::Result<()> {
    let template = indoc! {r#"
        {{- define "merged" -}}
        {{- $labels := dict -}}
        {{- range . -}}
          {{- $labels = merge $labels (fromYaml .) -}}
        {{- end -}}
        {{- with $labels -}}
          {{- toYaml . -}}
        {{- end -}}
        {{- end -}}
        {{- define "own" -}}
        {{- template "merged" (list (include "part" .) "app: demo") -}}
        {{- end -}}
        {{- define "part" -}}
        part: x-{{ .Values.part }}
        {{- end -}}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: demo
          labels:
            {{- include "merged" (list (include "own" .)) | nindent 4 }}
          {{- with .Values.notes }}
          annotations:
            {{- toYaml . | nindent 4 }}
          {{- end }}
    "#};
    let defaults = json!({"part": "x", "notes": {}});
    check_chart(
        "merged twice",
        &[("config.yaml", template)],
        &defaults,
        &[
            ("defaults", json!({}), true),
            ("a note", json!({"notes": {"a": "b"}}), true),
            ("a number as part", json!({"part": 1}), true),
        ],
    )
}

#[test]
fn a_second_rendered_map_keeps_what_the_first_merge_proved() -> eyre::Result<()> {
    let pod = indoc! {r#"
        {{- $labels := include "render.merge" (dict "values" (list .Values.own .Values.common) "context" .) -}}
        {{- $labels = default (dict) $labels -}}
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
          labels: {{- merge (pick (include "render" (dict "value" $labels "context" $) | fromYaml) "app") (dict "app" "demo") | toYaml | nindent 4 }}
        spec:
          terminationGracePeriodSeconds: {{ .Values.grace }}
          containers:
            - name: main
              image: nginx
    "#};
    check_chart(
        "labels merged from two rendered values",
        &[("_helpers.tpl", RENDERED_MAPS), ("pod.yaml", pod)],
        &json!({"own": {}, "common": {}, "grace": 5}),
        &[
            ("defaults", json!({}), true),
            (
                "labels",
                json!({"own": {"app": "one"}, "common": {"app": "two"}}),
                true,
            ),
            ("grace", json!({"grace": true}), false),
            (
                "grace beside labels",
                json!({"own": {"app": "one"}, "grace": true}),
                false,
            ),
        ],
    )?;
    let config = indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: config
        data:
          {{- $config := toYaml .Values.config | fromYaml }}
          {{- $own := include "render" (dict "value" .Values.own "context" .) | fromYaml }}
          {{- $common := include "render" (dict "value" .Values.common "context" .) | fromYaml }}
          {{- $config = mustMergeOverwrite $config $own $common }}
          properties: |-
            {{- range $key, $value := $config }}
            {{ $key }}={{ include "render" (dict "value" $value "context" $) }}
            {{- end }}
    "#};
    let repair = json!({"a": REPAIR_REPLICAS});
    check_chart(
        "configuration merged from two rendered values",
        &[
            ("_helpers.tpl", RENDERED_MAPS),
            ("z-config.yaml", config),
            ("a-deployment.yaml", SLOT_CONSUMER),
        ],
        &json!({"config": {"a": "0"}, "own": {"b": 1}, "common": {}, "replicas": 1}),
        &[
            ("defaults", json!({}), true),
            (
                "first repair",
                json!({"own": repair, "replicas": "abc"}),
                true,
            ),
            (
                "second repair",
                json!({"common": repair, "replicas": "abc"}),
                true,
            ),
        ],
    )
}

/// A map gets a key only where a condition says so, and its text is printed only where it is not
/// empty. Whether that text is printed says nothing about the other fields of the document.
#[test]
fn optional_text_of_a_changed_map_keeps_the_fields_beside_it() -> eyre::Result<()> {
    for edit in ["", " | trim"] {
        let source = formatdoc! {r#"
            {{{{- define "context" -}}}}
            {{{{- $context := deepCopy .Values.context -}}}}
            {{{{- if .Values.add -}}}}
            {{{{- $_ := set $context "fsGroup" 1000 -}}}}
            {{{{- end -}}}}
            {{{{- if gt (len $context) 0 -}}}}
            {{{{ toYaml $context }}}}
            {{{{- end -}}}}
            {{{{- end -}}}}
            apiVersion: apps/v1
            kind: Deployment
            metadata:
              name: x
            spec:
              replicas: {{{{ .Values.replicas }}}}
              selector:
                matchLabels: {{app: x}}
              template:
                metadata:
                  labels: {{app: x}}
                spec:
                  {{{{- $context := include "context" .{edit} }}}}
                  {{{{- if $context }}}}
                  securityContext:
                    {{{{- $context | nindent 8 }}}}
                  {{{{- end }}}}
                  containers:
                    - name: c
                      image: nginx
        "#};
        check_chart(
            &format!("optional text of a changed map keeps the fields beside it{edit}"),
            &[("manifest.yaml", &source)],
            &json!({"add": false, "context": {}, "replicas": 1}),
            &[
                ("neither", json!({}), true),
                ("added", json!({"add": true}), true),
                ("given", json!({"context": {"runAsUser": 5}}), true),
                (
                    "both",
                    json!({"add": true, "context": {"fsGroup": 5}}),
                    true,
                ),
                ("bad count", json!({"replicas": "a"}), false),
                (
                    "bad count, added",
                    json!({"add": true, "replicas": "a"}),
                    false,
                ),
                (
                    "bad count, given",
                    json!({"context": {"runAsUser": 5}, "replicas": "a"}),
                    false,
                ),
            ],
        )?;
    }
    Ok(())
}

/// Optional lines the YAML reader refuses, or whose text nobody knows, cost the claims of the
/// document only where they are printed, wherever they stand and however many optional blocks
/// stand beside them.
#[test]
fn an_unreadable_arm_costs_only_the_documents_that_print_it() -> eyre::Result<()> {
    const FIELDS: [&str; 8] = [
        "serviceAccountName: a",
        "schedulerName: a",
        "subdomain: a",
        "nodeName: a",
        "priorityClassName: a",
        "dnsPolicy: Default",
        "restartPolicy: Always",
        "hostname: a",
    ];
    let unknown_text = concat!(
        "    {{- with .Values.text }}\n",
        "    {{ tpl . $ | nindent 4 }}\n",
        "    {{- end }}\n",
    );
    let refused_literal = concat!(
        "  {{- if .Values.text }}\n",
        "  runtimeClassName:{{ .Values.text }}\n",
        "  {{- end }}\n",
    );
    for blocks in [0, 1, 4, 8] {
        let optional: String = FIELDS.iter().take(blocks).enumerate().fold(
            String::new(),
            |mut text, (index, field)| {
                let _ = write!(
                    text,
                    "  {{{{- if .Values.f{index} }}}}\n  {field}\n  {{{{- end }}}}\n"
                );
                text
            },
        );
        let flags = |on: bool| {
            (0..blocks)
                .map(|index| (format!("f{index}"), json!(on)))
                .collect::<serde_json::Map<_, _>>()
        };
        let defaults = coalesced(&json!({"text": ""}), &Value::Object(flags(false)));
        let all_on = Value::Object(flags(true));
        let mut cases = vec![
            ("defaults".to_owned(), json!({}), true),
            ("blocks".to_owned(), all_on.clone(), true),
        ];
        cases.extend(wrong_types("", &json!({})));
        cases.extend(wrong_types("blocks-", &all_on));
        let printed = (
            "printed".to_owned(),
            json!({"text": "- name: d\n  image: nginx"}),
            true,
        );
        for (label, template, known) in [
            (
                "text before",
                pod_with(&format!("{unknown_text}{optional}"), ""),
                true,
            ),
            ("text after", pod_with(unknown_text, &optional), true),
            (
                "literal before",
                pod_with(refused_literal, &optional),
                false,
            ),
            ("literal after", pod_with(&optional, refused_literal), false),
        ] {
            let mut cases = cases.clone();
            if known {
                cases.push(printed.clone());
            }
            check_law(
                &format!("{label}, {blocks} blocks"),
                &template,
                &defaults,
                &cases,
            )?;
        }
    }
    Ok(())
}

/// The arm beside an unreadable one, a `fail` in or beside it, several of them, one in a loop and
/// one inside another arm.
#[test]
fn an_unreadable_arm_leaves_the_arms_around_it_alone() -> eyre::Result<()> {
    let item = indoc! {"
        - name: d
          image: nginx"};
    let with_else = pod_with(
        indoc! {"
            #
                {{- if .Values.text }}
                {{ tpl .Values.text $ | nindent 4 }}
                {{- else }}
                - name: e
                  image: nginx
                  stdin: {{ .Values.other }}
                {{- end }}
        "},
        "",
    );
    let mut cases = vec![
        ("defaults".to_owned(), json!({}), true),
        ("else".to_owned(), json!({"other": "text"}), false),
        ("printed".to_owned(), json!({"text": item}), true),
        (
            "printed, other arm not".to_owned(),
            json!({"text": item, "other": "text"}),
            true,
        ),
    ];
    cases.extend(wrong_types("", &json!({})));
    let defaults = json!({"text": "", "other": false});
    check_law("else arm", &with_else, &defaults, &cases)?;

    let with_fail = pod_with(
        indoc! {r#"
            #
                {{- if .Values.text }}
                {{- if eq .Values.text "no" }}{{ fail "no" }}{{ end }}
                {{ tpl .Values.text $ | nindent 4 }}
                {{- end }}
                {{- if .Values.other }}{{ fail "other" }}{{ end }}
        "#},
        "",
    );
    let mut cases = vec![
        ("defaults".to_owned(), json!({}), true),
        ("fail inside".to_owned(), json!({"text": "no"}), false),
        ("fail beside".to_owned(), json!({"other": true}), false),
        (
            "fail beside the printed arm".to_owned(),
            json!({"text": item, "other": true}),
            false,
        ),
        ("printed".to_owned(), json!({"text": item}), true),
    ];
    cases.extend(wrong_types("", &json!({})));
    check_law("fail", &with_fail, &defaults, &cases)?;

    let several = pod_with(
        indoc! {"
            #
                {{- range .Values.items }}
                {{ tpl . $ | nindent 4 }}
                {{- end }}
                {{- with .Values.text }}
                {{ tpl . $ | nindent 4 }}
                {{- end }}
        "},
        indoc! {"
            #
              {{- if .Values.outer }}
              hostIPC: {{ .Values.other }}
              {{- if .Values.inner }}
              runtimeClassName:{{ .Values.inner }}
              {{- end }} {{/* the outer block ends behind the inner one */}}
              {{- end }}
        "},
    );
    let defaults = json!({"text": "", "other": false, "items": [], "outer": false, "inner": ""});
    let mut cases = vec![
        ("defaults".to_owned(), json!({}), true),
        ("text".to_owned(), json!({"text": item}), true),
        ("items".to_owned(), json!({"items": [item]}), true),
        ("outer".to_owned(), json!({"outer": true}), true),
        ("inner alone".to_owned(), json!({"inner": "a"}), true),
        (
            "outer, other".to_owned(),
            json!({"outer": true, "other": "text"}),
            false,
        ),
    ];
    cases.extend(wrong_types("", &json!({})));
    cases.extend(wrong_types("outer-", &json!({"outer": true})));
    cases.extend(wrong_types("inner alone-", &json!({"inner": "a"})));
    check_law("several", &several, &defaults, &cases)
}

/// Helm splits a rendered file at its separator lines before it reads any YAML, so an unreadable
/// arm costs the claims of its own document only.
#[test]
fn an_unreadable_arm_leaves_the_other_documents_alone() -> eyre::Result<()> {
    let service = indoc! {"
        apiVersion: v1
        kind: Service
        metadata:
          name: x
        spec:
          publishNotReadyAddresses: {{ .Values.other }}
          ports:
            - port: 80
    "};
    let pod = pod_with(
        concat!(
            "    {{- with .Values.text }}\n",
            "    {{ tpl . $ | nindent 4 }}\n",
            "    {{- end }}\n",
        ),
        "",
    );
    let defaults = json!({"text": "", "other": false, "service": true});
    let item = indoc! {"
        - name: d
          image: nginx"};
    for (label, template) in [
        ("after", format!("{pod}---\n{service}")),
        ("before", format!("{service}---\n{pod}")),
        (
            "optional neighbour",
            format!("{pod}{{{{- if .Values.service }}}}\n---\n{service}{{{{- end }}}}\n"),
        ),
    ] {
        let mut cases = vec![
            ("defaults".to_owned(), json!({}), true),
            ("other".to_owned(), json!({"other": "text"}), false),
            ("printed".to_owned(), json!({"text": item}), true),
        ];
        cases.push((
            "printed, other".to_owned(),
            json!({"text": item, "other": "text"}),
            false,
        ));
        cases.extend(wrong_types("", &json!({})));
        check_law(label, &template, &defaults, &cases)?;
    }
    Ok(())
}

/// A serialized block that stands before an unreadable arm keeps its own reading: the reader stops
/// at the arm, not for want of the block's text.
#[test]
fn an_unreadable_arm_leaves_the_serialized_blocks_before_it_alone() -> eyre::Result<()> {
    let after = indoc! {r#"
        #
        {{- with .Values.context }}
          securityContext:
        {{- with .user }}
            runAsUser: {{ . }}
        {{- end }}
        {{ toYaml (omit . "user") | indent 4 }}
        {{- end }}
          hostIPC: {{ .Values.last }}
        {{- with .Values.text }}
          {{- tpl . $ | nindent 2 }}
        {{- end }}
    "#};
    let defaults = json!({"context": {}, "last": false, "text": ""});
    let printed = json!({"context": {"user": 3, "runAsGroup": 4}});
    let mut cases = vec![
        ("defaults".to_owned(), json!({}), true),
        ("last".to_owned(), json!({"last": "text"}), false),
        ("printed".to_owned(), printed.clone(), true),
        (
            "printed, last".to_owned(),
            coalesced(&printed, &json!({"last": "text"})),
            false,
        ),
        (
            "text".to_owned(),
            json!({"text": "hostname: a", "context": {"runAsGroup": 4}}),
            true,
        ),
    ];
    cases.extend(wrong_types("", &json!({})));
    cases.extend(wrong_types("printed, ", &printed));
    check_law("serialized block", &pod_with("", after), &defaults, &cases)
}

/// Entries whose parent another test prints are each unreadable without it, one after the other.
#[test]
fn a_run_of_entries_without_their_parent_costs_nothing_where_none_is_printed() -> eyre::Result<()> {
    let after = indoc! {r#"
        {{- if .Values.open }}
          affinity:
        {{- end }}
        {{- with .Values.node }}
            nodeAffinity: {{ toYaml . | nindent 6 }}
        {{- end }}
        {{- if eq .Values.pod "hard" }}
            podAntiAffinity:
              requiredDuringSchedulingIgnoredDuringExecution: []
        {{- end }}
        {{- if eq .Values.pod "soft" }}
            podAntiAffinity:
              preferredDuringSchedulingIgnoredDuringExecution: []
        {{- end }}
          hostIPC: {{ .Values.last }}
    "#};
    let defaults = json!({"open": false, "node": {}, "pod": "", "last": false});
    let mut cases = vec![
        ("defaults".to_owned(), json!({}), true),
        ("last".to_owned(), json!({"last": "text"}), false),
    ];
    cases.extend(wrong_types("", &json!({})));
    for pod in ["hard", "soft"] {
        let printed = json!({"open": true, "pod": pod});
        cases.push((format!("{pod}, open"), printed.clone(), true));
        cases.extend(wrong_types(&format!("{pod}, open, "), &printed));
    }
    check_law("affinity", &pod_with("", after), &defaults, &cases)
}

/// Spaces between an action and the end of its line are part of no block and of no entry.
#[test]
fn spaces_behind_an_action_do_not_multiply_the_layouts() -> eyre::Result<()> {
    const BLOCKS: usize = 7;
    let containers = (0..BLOCKS)
        .map(|index| {
            format!(
                concat!(
                    "    {{{{- if .Values.block{index} }}}} {{{{- /* a comment */}}}} \n",
                    "    - name: c{index}\n",
                    "      image: nginx\n",
                    "      stdin: {{{{ .Values.stdin }}}}\n",
                    "    {{{{- end }}}} \n",
                ),
                index = index,
            )
        })
        .collect::<Vec<_>>()
        .concat();
    let mut defaults = json!({"stdin": false});
    if let Some(entries) = defaults.as_object_mut() {
        entries.extend((0..BLOCKS).map(|index| (format!("block{index}"), json!(false))));
    }
    let mut cases = vec![
        ("defaults".to_owned(), json!({}), true),
        ("stdin, no block".to_owned(), json!({"stdin": "text"}), true),
    ];
    cases.extend(wrong_types("", &json!({})));
    for index in [0, BLOCKS - 1] {
        let block = format!("block{index}");
        let printed = json!({ block.as_str(): true });
        cases.push((block.clone(), printed.clone(), true));
        cases.push((
            format!("{block}, stdin"),
            json!({ block.as_str(): true, "stdin": "text" }),
            false,
        ));
        cases.extend(wrong_types(&format!("{block}, "), &printed));
    }
    check_law("spaces", &pod_with(&containers, ""), &defaults, &cases)
}

/// A pod has a dozen places for entries that the user may add. A place without entries prints a
/// blank line, so the file reads the same with and without it: all of them share one layout.
#[test]
fn places_that_may_print_nothing_share_one_layout() -> eyre::Result<()> {
    let part = indoc! {r#"
        {{- define "part" -}}
        {{- with . }}
        {{- toYaml . }}
        {{- end }}
        {{- end -}}
    "#};
    let container = |index: usize| {
        formatdoc! {r#"
            - name: c{index}
              image: demo
              env:
                - name: A
                  value: b
                {{{{- include "part" .Values.p{index} | nindent 6 }}}}
              ports:
                - containerPort: 80
        "#}
        .lines()
        .flat_map(|line| ["  ", line, "\n"])
        .collect::<String>()
    };
    let list = |range: std::ops::Range<usize>| range.map(container).collect::<String>();
    let pod = format!(
        "{}{}{}{}",
        indoc! {"
            apiVersion: v1
            kind: Pod
            metadata: {name: demo}
            spec:
              initContainers:
        "},
        list(0..3),
        indoc! {r#"
            #
              hostAliases:
              {{- include "part" .Values.hosts | nindent 4 }}
              containers:
        "#},
        list(3..11),
    );
    let mut defaults = json!({"hosts": []});
    for index in 0..11 {
        defaults[format!("p{index}")] = json!([]);
    }
    let entry = json!([{"name": "x", "value": "y"}]);
    check_chart(
        "eleven places and the aliases",
        &[("_part.tpl", part), ("pod.yaml", &pod)],
        &defaults,
        &[
            ("nothing", json!({}), true),
            ("aliases", json!({"hosts": [{"ip": "1.1.1.1"}]}), true),
            ("a number", json!({"hosts": 1.5}), false),
            ("a word", json!({"hosts": "word"}), false),
            ("an entry", json!({"p1": entry}), true),
            (
                "an entry before a number",
                json!({"p1": entry, "hosts": 1.5}),
                false,
            ),
            (
                "an entry behind a number",
                json!({"p10": entry, "hosts": 1.5}),
                false,
            ),
            (
                "two entries and a word",
                json!({"p1": entry, "p10": entry, "hosts": "word"}),
                false,
            ),
        ],
    )
}

/// Each choice of a file multiplies the ways to run it, but not what one of them prints. A field
/// behind many choices is checked like the first.
#[test]
fn many_choices_before_a_field_do_not_hide_it() -> eyre::Result<()> {
    let head = indoc! {r#"
        {{- define "pod" }}
        spec:
          containers:
          - name: app
            image: nginx
    "#};
    let choices = indoc! {"
        \x20 {{- if .Values.first }}
          # first
          {{- end }}
          {{- if .Values.second }}
          # second
          {{- end }}
    "}
    .repeat(700);
    for print in [
        r#"include "pod" ."#,
        r#"include "pod" . | fromYaml | toYaml"#,
    ] {
        let tail = indoc! {r"
              hostNetwork: {{ .Values.host }}
              {{- with .Values.nodeSelector }}
              nodeSelector:
                {{- toYaml . | nindent 4 }}
              {{- end }}
            {{- end }}
            apiVersion: v1
            kind: Pod
            metadata: {name: demo}
            {{ PRINT }}
        "}
        .replace("PRINT", print);
        check_chart(
            print,
            &[("pod.yaml", &format!("{head}{choices}{tail}"))],
            &json!({"first": false, "second": true, "host": false, "nodeSelector": {}}),
            &[
                ("defaults", json!({}), true),
                (
                    "both flags",
                    json!({"first": true, "nodeSelector": {"disk": "ssd"}}),
                    true,
                ),
                ("a list for a map", json!({"nodeSelector": ["ssd"]}), false),
                ("a word for a flag", json!({"host": "yes please"}), false),
            ],
        )?;
    }
    Ok(())
}

/// Choices inside a token do not multiply the layouts of a file, whatever the values print there.
#[test]
fn choices_inside_a_token_leave_the_file_typed() -> eyre::Result<()> {
    const HELPERS: usize = 8;
    let containers = (0..HELPERS)
        .map(|index| {
            format!(
                concat!(
                    "    - name: c{index}\n",
                    "      image: {{{{ if .Values.registry{index} }}}}",
                    "{{{{ printf \"%s/%s\" .Values.registry{index} .Values.image }}}}",
                    "{{{{ else }}}}{{{{ printf \"%s\" .Values.image }}}}{{{{ end }}}}\n",
                ),
                index = index,
            )
        })
        .collect::<Vec<_>>()
        .concat();
    let mut defaults = json!({"image": "nginx"});
    if let Some(entries) = defaults.as_object_mut() {
        entries.extend((0..HELPERS).map(|index| (format!("registry{index}"), json!(""))));
    }
    let mut cases = vec![("defaults".to_owned(), json!({}), true)];
    cases.extend(wrong_types("", &json!({})));
    for index in [0, HELPERS - 1] {
        let registry = format!("registry{index}");
        for (name, text, helm) in [
            ("word", json!("quay.io"), true),
            ("list", json!(["quay.io"]), false),
            ("pair", json!("a: b"), false),
        ] {
            cases.push((
                format!("{registry}, {name}"),
                json!({ registry.as_str(): text }),
                helm,
            ));
        }
        cases.extend(wrong_types(
            &format!("{registry}, "),
            &json!({ registry.as_str(): "quay.io" }),
        ));
    }
    check_law(
        "image helpers",
        &pod_with(&containers, ""),
        &defaults,
        &cases,
    )
}

/// The lines a block scalar opens with can depend on the values: the text differs, but every path
/// of the file stays where it is.
#[test]
fn optional_lines_of_block_scalars_leave_the_file_typed() -> eyre::Result<()> {
    const SCRIPTS: usize = 6;
    let containers = (0..SCRIPTS)
        .map(|index| {
            format!(
                concat!(
                    "    - name: c{index}\n",
                    "      image: nginx\n",
                    "      command:\n",
                    "        - sh\n",
                    "        - |\n",
                    "          {{{{- if .Values.tls{index} }}}}\n",
                    "          exec server --tls\n",
                    "          {{{{- else }}}}\n",
                    "          exec server\n",
                    "          {{{{- end }}}}\n",
                    "          {{{{- if .Values.probe{index} }}}}\n",
                    "            - indented: {{{{ .Values.probe{index} }}}}\n",
                    "          {{{{- end }}}}\n",
                ),
                index = index,
            )
        })
        .collect::<Vec<_>>()
        .concat();
    let mut defaults = json!({});
    if let Some(entries) = defaults.as_object_mut() {
        entries.extend((0..SCRIPTS).flat_map(|index| {
            [
                (format!("tls{index}"), json!(false)),
                (format!("probe{index}"), json!("")),
            ]
        }));
    }
    let mut cases = vec![("defaults".to_owned(), json!({}), true)];
    cases.extend(wrong_types("", &json!({})));
    for index in [0, SCRIPTS - 1] {
        let probe = json!({ format!("probe{index}"): "a: b" });
        cases.push((format!("probe {index}"), probe, true));
        let tls = json!({ format!("tls{index}"): true });
        cases.push((format!("tls {index}"), tls.clone(), true));
        cases.extend(wrong_types(&format!("tls {index}, "), &tls));
    }
    check_law(
        "block scalars",
        &pod_with(&containers, ""),
        &defaults,
        &cases,
    )
}

/// Helm deletes `<no value>` from a rendered file. A missing value costs no other claim of its
/// file: the choices beside it stay regions of one layout, and an arm the reader refuses is found
/// at its place in the text that is left.
#[test]
fn a_missing_value_leaves_the_rest_of_its_file_typed() -> eyre::Result<()> {
    const OPTIONS: usize = 6;
    let options = (0..OPTIONS)
        .map(|index| {
            format!(
                concat!(
                    "    {{{{- if .Values.option{index} }}}}\n",
                    "    option{index}: \"\"\n",
                    "    {{{{- end }}}}\n",
                ),
                index = index,
            )
        })
        .collect::<Vec<_>>()
        .concat();
    let after = indoc! {r#"
        {{- with .Values.prio }}
          priorityClassName: {{ . }}
        {{- end }}
        {{- if .Values.broken }}
          schedulerName: "x
        {{- end }}
    "#};
    let template = pod_with("", after).replacen(
        "spec:\n",
        &format!(
            concat!(
                "  labels:\n",
                "    a: {{{{ (dict).missing }}}}\n",
                "    b: x{{{{ (dict).missing }}}}\n",
                "    c: {{{{ (dict).missing }}}}\n",
                "  annotations:\n",
                "    d: e\n",
                "{options}",
                "spec:\n",
            ),
            options = options,
        ),
        1,
    );
    let printed = json!({"prio": "high", "option0": true, "option5": true});
    let mut cases = vec![
        ("defaults".to_owned(), json!({}), true),
        ("options".to_owned(), printed.clone(), true),
    ];
    cases.extend(wrong_types("", &json!({})));
    cases.extend(wrong_types("options, ", &printed));
    check_law(
        "missing value",
        &template,
        &json!({"prio": "", "broken": false}),
        &cases,
    )
}

/// The start of a container behind which each spelling below prints its lists.
const CONTAINER: &str = indoc! {"
    apiVersion: v1
    kind: Pod
    metadata:
      name: p
    spec:
      containers:
      - name: c
        image: nginx
"};

/// Lists printed at the column of their key, or below it, with a field behind them. Each comes with
/// Helm's verdict on the values of the law, for `fixed: true` and for `fixed: false`: `x` is a
/// render that fails, `-` one that Kubernetes refuses, `+` a valid one.
const LISTS_BEFORE_A_FIELD: &[(&str, &str, [&str; 2])] = &[
    (
        "behind the entries of its key",
        indoc! {"
            env:
            - name: a
              value: one
            {{- toYaml .Values.list | nindent 4 }}
        "},
        ["x++--+xxxx", "x++--+xxxx"],
    ),
    (
        "in a with",
        indoc! {"
            env:
            - name: a
              value: one
            {{- with .Values.list }}
            {{- toYaml . | nindent 4 }}
            {{- end }}
        "},
        ["+++--++x++", "+++--++x++"],
    ),
    (
        "behind entries that may be missing",
        indoc! {"
            env:
            {{- if .Values.fixed }}
            - name: a
              value: one
            {{- end }}
            {{- toYaml .Values.list | nindent 4 }}
        "},
        ["x++--+xxxx", "x++--+xxxx"],
    ),
    (
        "behind a key alone",
        indoc! {"
            env:
            {{- toYaml .Values.list | nindent 4 }}
        "},
        ["x++--+xxxx", "x++--+xxxx"],
    ),
    (
        "behind another list",
        indoc! {"
            env:
            - name: a
              value: one
            {{- toYaml .Values.more | nindent 4 }}
            {{- toYaml .Values.list | nindent 4 }}
        "},
        ["x++--+xxxx", "x++--+xxxx"],
    ),
    (
        "behind a list that may be missing",
        indoc! {"
            env:
            - name: a
              value: one
            {{- if .Values.fixed }}
            {{- toYaml .Values.more | nindent 4 }}
            {{- end }}
            {{- with .Values.list }}
            {{- toYaml . | nindent 4 }}
            {{- end }}
        "},
        ["+++--++x++", "+++--++x++"],
    ),
    (
        "joined with another list",
        indoc! {"
            env:
            - name: a
              value: one
            {{- toYaml (concat .Values.list .Values.more) | nindent 4 }}
        "},
        ["+++--xxxxx", "+++--xxxxx"],
    ),
    (
        "joined with an empty list, in a with",
        indoc! {"
            env:
            - name: a
              value: one
            {{- with concat .Values.list (list) }}
            {{- toYaml . | nindent 4 }}
            {{- end }}
        "},
        ["+++--xxxxx", "+++--xxxxx"],
    ),
    (
        "with an entry of the template",
        indoc! {"
            env:
            - name: a
              value: one
            {{- toYaml (append .Values.list (dict `name` `z` `value` `z`)) | nindent 4 }}
        "},
        ["+++--xxxxx", "+++--xxxxx"],
    ),
    // Without the key the list has nothing to go on.
    (
        "behind a key that may be missing",
        indoc! {"
            {{- if .Values.fixed }}
            env:
            - name: a
              value: one
            {{- end }}
            {{- toYaml .Values.list | nindent 4 }}
        "},
        ["x++--+xxxx", "xxxxx+xxxx"],
    ),
    (
        "behind another key",
        indoc! {"
            env:
            - name: a
              value: one
            tty: true
            {{- toYaml .Values.list | nindent 4 }}
        "},
        ["xxxxx+xxxx", "xxxxx+xxxx"],
    ),
    (
        "below its key",
        indoc! {"
            env:
              - name: a
                value: one
              {{- toYaml .Values.list | nindent 6 }}
        "},
        ["x++--xxxxx", "x++--xxxxx"],
    ),
];

/// A list that goes on the list before it ends where that list does, so the field behind it keeps
/// its place and its type.
#[test]
fn a_list_that_goes_on_the_list_before_it_keeps_the_field_behind_it() -> eyre::Result<()> {
    let item = json!({"name": "b", "value": "two"});
    let lists = [
        ("an empty list", json!([])),
        ("a list", json!([item])),
        ("two entries", json!([item, {"name": "d", "value": "four"}])),
        ("a list of lists", json!([[item]])),
        ("a list of texts", json!(["b"])),
        ("a table", json!({"stdin": true})),
        ("an empty table", json!({})),
        ("a text", json!("b")),
        ("an empty text", json!("")),
        ("null", Value::Null),
    ];
    // The root takes only the keys that a template reads or the defaults hold.
    let defaults = json!({
        "list": [], "more": [], "policy": "Always", "fixed": true,
    });
    let mut wrong = Vec::new();
    for (spelling, lines, verdicts_of_helm) in LISTS_BEFORE_A_FIELD {
        let mut template = CONTAINER.to_owned();
        for line in lines.lines() {
            writeln!(template, "    {line}")?;
        }
        template.push_str("    imagePullPolicy: {{ .Values.policy }}\n");
        for (fixed, helm) in [true, false].into_iter().zip(verdicts_of_helm) {
            let mut cases = Vec::new();
            for ((name, list), verdict) in lists.iter().zip(helm.chars()) {
                for (policy, valid) in [(json!("Always"), verdict == '+'), (json!(["a"]), false)] {
                    let values = json!({
                        "list": list, "more": [{"name": "m", "value": "more"}],
                        "policy": policy, "fixed": fixed,
                    });
                    cases.push((*name, values, valid, verdict));
                }
            }
            let asked: Vec<_> = cases
                .iter()
                .map(|(name, values, valid, _)| (*name, values.clone(), *valid))
                .collect();
            let (have, _) = verdicts(&template, &defaults, &asked)?;
            for ((_, accepted), (name, values, valid, verdict)) in have.into_iter().zip(&cases) {
                if accepted != *valid {
                    wrong.push(format!(
                        "{spelling}, fixed {fixed}, {name} with policy {}: accepted {accepted}, Helm {verdict}",
                        values["policy"]
                    ));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}:\n{}", wrong.len(), wrong.join("\n"));
    Ok(())
}

/// A script may contain YAML punctuation and indented separators. A newline can
/// end it and open a quote that swallows the next field, even in a folded block.
#[test]
fn text_on_a_block_line_keeps_the_following_number_placed() -> eyre::Result<()> {
    for style in ["|-", ">2-"] {
        let template = formatdoc! {r#"
            apiVersion: v1
            kind: Pod
            metadata:
              name: x
            spec:
              containers:
                - name: c
                  image: nginx
                  args:
                    - {style}
                      wait {{{{ int .Values.seconds }}}} {{{{ .Values.name | quote }}}}
                      run {{{{ printf "%s-%s" .Release.Name .Values.name | trunc 63 | trimSuffix "-" }}}}
                      {{{{ .Values.host }}}}
              terminationGracePeriodSeconds: {{{{ .Values.grace }}}}
        "#};
        let defaults = json!({"host":"db", "name":"app", "seconds":5, "grace":30, "flag":false});
        let cases = [
            ("defaults".to_owned(), json!({}), true),
            ("number".to_owned(), json!({"grace":"soon"}), false),
            (
                "separator".to_owned(),
                json!({"host":"---", "grace":"soon"}),
                false,
            ),
            (
                "punctuation".to_owned(),
                json!({"host":"a: b # c", "name":"d 'e'", "grace":"soon"}),
                false,
            ),
            (
                "two lines".to_owned(),
                json!({"host":"a\n          b","grace":"soon"}),
                false,
            ),
        ];
        check_law(style, &template, &defaults, &cases)?;

        // Helm 4.3.3 preserves these breaks in escaped JSON. A literal NEL in a
        // values file folds to a space, so check the escaped inputs directly.
        let escapes = ["\n", "\r", "\r\n", "\u{85}", "\u{2028}", "\u{2029}"].map(|newline| {
            let host = format!("a{newline}  subdomain: \"");
            (newline, json!({"host":host,"grace":"soon\""}), true)
        });
        let (have, want) = verdicts(&template, &defaults, &escapes)?;
        sim_assert_eq!(have: have, want: want, "{style}");
    }
    Ok(())
}

#[test]
fn an_optional_margin_can_end_a_block_before_single_line_text() -> eyre::Result<()> {
    let template = indoc! {r"
        apiVersion: v1
        kind: Pod
        metadata:
          name: x
        spec:
          containers:
            - name: c
              image: nginx
              args:
                - |
                  first
        {{ if .Values.wide }}          then {{ end }}{{ .Values.host }}
          terminationGracePeriodSeconds: {{ .Values.grace }}
    "};
    check_law(
        "optional margin",
        template,
        &json!({"wide":true,"host":"db","grace":30}),
        &[
            ("defaults".to_owned(), json!({}), true),
            ("number".to_owned(), json!({"grace":"soon"}), false),
            (
                "no margin".to_owned(),
                json!({"wide":false,"host":"status: {message: \"","grace":"soon\"}"}),
                true,
            ),
        ],
    )
}

/// A block scalar whose line begins with a word that may be missing keeps its indentation either
/// way. The text of the user behind that word ends no block, so the object stays checked.
#[test]
fn an_optional_word_leaves_the_line_it_begins() -> eyre::Result<()> {
    for text in [
        "{{ if .Values.debug }}--debug {{ end }}{{ .Values.options }}",
        r#"{{ if .Values.prefix }}--prefix={{ .Values.prefix }} {{ end }} --war {{ default "" .Values.options }}"#,
        "{{ if .Values.debug }}--debug {{ end }}{{ if .Values.options }}more{{ end }}",
    ] {
        let pod = formatdoc! {r"
            apiVersion: v1
            kind: Pod
            metadata: {{name: demo}}
            spec:
              containers:
                - name: app
                  image: demo
                  env:
                    - name: OPTIONS
                      value: >-
                        {text}
                  ports:
                    - containerPort: {{{{ .Values.port }}}}
        "};
        check_chart(
            text,
            &[("pod.yaml", &pod)],
            &json!({"debug": false, "prefix": "", "options": "", "port": 80}),
            &[
                ("defaults", json!({}), true),
                ("a word for the port", json!({"port": "x"}), false),
                ("with options", json!({"options": "-Xmx1g"}), true),
                (
                    "with options and a word for the port",
                    json!({"options": "-Xmx1g", "port": "x"}),
                    false,
                ),
                (
                    "both words",
                    json!({"debug": true, "prefix": "/j", "options": "-Xmx1g"}),
                    true,
                ),
                (
                    "both words and a word for the port",
                    json!({"debug": true, "prefix": "/j", "options": "-Xmx1g", "port": "x"}),
                    false,
                ),
            ],
        )?;
    }
    Ok(())
}

/// The blanks that one alternative prints belong to the line it begins: they place a field in its
/// map, or decide whether a line still belongs to the block text above it.
#[test]
fn a_choice_can_print_the_margin_of_the_line_it_begins() -> eyre::Result<()> {
    let source = indoc! {r"
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          containers:
            - name: app
              image: demo
              args:
                - |
                  first
        LINE
          terminationGracePeriodSeconds: {{ .Values.grace }}
    "};
    for line in [
        "{{ if .Values.wide }}  {{ .Values.key }}{{ else }}  hostPID{{ end }}: {{ .Values.on }}",
        "{{ if .Values.wide }}  hostNetwork{{ else }}  hostPID{{ end }}: {{ .Values.on }}",
    ] {
        check_chart(
            line,
            &[("pod.yaml", &source.replace("LINE", line))],
            &json!({"wide": true, "key": "hostNetwork", "on": true, "grace": 10}),
            &[
                ("wide", json!({}), true),
                ("narrow", json!({"wide": false}), true),
                ("narrow word", json!({"wide": false, "on": "word"}), false),
                ("wide grace", json!({"grace": "word"}), false),
                (
                    "narrow grace",
                    json!({"wide": false, "grace": "word"}),
                    false,
                ),
            ],
        )?;
    }
    check_chart(
        "a line of the block text",
        &[(
            "pod.yaml",
            &source.replace(
                "LINE",
                "{{ if .Values.wide }}          {{ end }}then {{ .Values.word }}",
            ),
        )],
        &json!({"wide": true, "word": "go", "grace": 10}),
        &[
            ("inside", json!({}), true),
            ("any text", json!({"word": "a: \""}), true),
            ("grace", json!({"grace": "word"}), false),
        ],
    )
}

#[test]
fn a_padded_block_can_end_at_an_unpadded_break() -> eyre::Result<()> {
    for expression in [
        r"run {{ .Values.name | quote }}{{ .Values.body | nindent 6 }}",
        indoc! {"
            run {{ .Values.name | quote }}
            {{ .Values.body | indent 6 }}"},
        r#"run {{ .Values.name | quote }}{{ include "body" . | nindent 6 }}"#,
    ] {
        let template = formatdoc! {r#"
            {{{{- define "body" -}}}}{{{{ .Values.body }}}}{{{{- end -}}}}
            apiVersion: v1
            kind: Pod
            metadata: {{name: demo}}
            spec:
              containers:
              - name: main
                image: busybox
                args:
                - |-
                  {expression}
                stdin: {{{{ .Values.flag }}}}
        "#};
        let defaults = json!({"name":"app", "body":"safe", "flag":false});
        // Only LF and CRLF get Sprig's spaces. With every other break, stdin
        // belongs to nodeSelector, which accepts a string.
        let cases = ["\n", "\r\n", "\r", "\u{85}", "\u{2028}", "\u{2029}"].map(|newline| {
            let body = format!("ok{newline}  nodeSelector:");
            (
                newline,
                json!({"body":body, "flag":"oops"}),
                !newline.ends_with('\n'),
            )
        });
        let (have, want) = verdicts(&template, &defaults, &cases)?;
        sim_assert_eq!(have: have, want: want, "{expression}");
    }
    Ok(())
}

#[test]
fn a_block_cannot_cross_an_unchecked_comment() -> eyre::Result<()> {
    let template = indoc! {r"
        apiVersion: v1
        kind: ConfigMap
        metadata: {name: demo}
        data:
          # {{ .Values.body }}
          script: |-
            run {{ .Values.name }}
        immutable: {{ .Values.flag }}
    "};
    let defaults = json!({"name":"app", "body":"safe", "flag":false});
    let cases = ["\n", "\r\n", "\r", "\u{85}", "\u{2028}", "\u{2029}"].map(|newline| {
        let body = format!("end{newline}  note: \"");
        (newline, json!({"body":body,"flag":"later\""}), true)
    });
    let (have, want) = verdicts(template, &defaults, &cases)?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

#[test]
fn a_block_uses_its_resolved_margin_on_every_line() -> eyre::Result<()> {
    let defaults = json!({"name":"app","body":"safe","items":[],"flag":false});
    for (script, inputs) in [
        (
            indoc! {"
                |2-
                      nested
                    run {{ .Values.name | quote }}"},
            vec![json!({})],
        ),
        (
            indoc! {"
                |-
                    run {{ range .Values.items }} --arg={{ . | quote }}{{ end }}"},
            vec![json!({"items":["abc", "def"]}), json!({"items":["one"]})],
        ),
        (
            indoc! {"
                |-
                    run {{ .Values.body }} end"},
            vec![
                json!({"body":"café"}),
                json!({"body":{}}),
                json!({"body":[]}),
                json!({"body":"a\n    b"}),
            ],
        ),
    ] {
        let template = formatdoc! {r"
            apiVersion: v1
            kind: ConfigMap
            metadata: {{name: demo}}
            data:
              script: {script}
            immutable: {{{{ .Values.flag }}}}
        "};
        let cases = inputs
            .into_iter()
            .map(|mut overlay| {
                overlay["flag"] = json!("oops");
                (overlay.to_string(), overlay, false)
            })
            .collect::<Vec<_>>();
        check_law(script, &template, &defaults, &cases)?;
    }
    Ok(())
}

#[test]
fn a_quoted_print_stays_in_its_comment() -> eyre::Result<()> {
    let template = indoc! {r"
        apiVersion: v1
        kind: ConfigMap
        metadata: {name: demo}
        data:
          # {{ .Values.name | quote }}
          script: |-
            hello
        immutable: {{ .Values.flag }}
    "};
    check_law(
        "quoted comment",
        template,
        &json!({"name":"app","flag":false}),
        &[
            ("plain".to_owned(), json!({"flag":"oops"}), false),
            (
                "escaped break".to_owned(),
                json!({"name":"app\n  note: \"","flag":"oops"}),
                false,
            ),
            (
                "good flag".to_owned(),
                json!({"name":"app\n  note: \""}),
                true,
            ),
        ],
    )
}

#[test]
fn quoted_arguments_inside_single_quotes_keep_the_next_field() -> eyre::Result<()> {
    check_fixture_verdicts(
        "single-command",
        &[
            ("defaults", json!({}), true, true),
            ("bad resources", json!({"resources":"bad"}), false, false),
            (
                "another argument",
                json!({"other":"other","resources":"bad"}),
                false,
                false,
            ),
            ("doubled apostrophe", json!({"arg":"a''b"}), true, true),
            ("line break", json!({"arg":"a\nb"}), true, true),
            ("double quote", json!({"arg":"a\"b"}), true, true),
            ("nil argument", json!({"arg":null}), true, true),
        ],
    )
}

#[test]
fn an_apostrophe_can_close_the_command_before_the_next_field() -> eyre::Result<()> {
    check_fixture_verdicts(
        "quoted-flow",
        &[
            ("defaults", json!({}), true, true),
            // Go quoting leaves the apostrophe intact, so the comment hides resources.
            (
                "early close",
                json!({"arg":"x']} #","resources":"bad"}),
                true,
                true,
            ),
        ],
    )
}

/// Quoting prints nothing or one closed scalar, whatever a lookup returns, so the fields behind it
/// keep their places.
#[test]
fn a_quoted_lookup_keeps_the_fields_behind_it() -> eyre::Result<()> {
    let template = indoc! {r"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: demo
          annotations:
            port: {{ quote (index .Values.ports .Values.entry).port }}
        immutable: {{ .Values.flag }}
    "};
    let defaults = json!({
        "ports": {"web": {"port": 80}, "metrics": {"port": "a\"\nb: ["}, "bare": {"port": null}},
        "entry": "web",
        "flag": false,
    });
    let mut cases = Vec::new();
    for entry in ["web", "metrics", "bare", "unknown"] {
        cases.push((entry.to_owned(), json!({"entry": entry}), true));
        cases.push((
            format!("{entry}, flag is a text"),
            json!({"entry": entry, "flag": "later"}),
            false,
        ));
    }
    check_chart("lookup", &[("config.yaml", template)], &defaults, &cases)
}

/// `fromYaml | toYaml` sorts the fields of a text and spells them again. Each keeps its place, so it
/// is checked like a field that is printed directly.
#[test]
fn a_map_decoded_and_printed_again_keeps_its_fields() -> eyre::Result<()> {
    let defaults = json!({
        "first": false,
        "second": false,
        "third": false,
        "host": "",
        "image": {"repository": "nginx", "tag": "1"},
        "ports": {"web": {"port": 80}},
        "resources": {},
        "arg": "a",
    });
    let mut cases = vec![("defaults".to_owned(), json!({}), true)];
    for (name, values) in [
        ("defaults", json!({})),
        ("a host", json!({"host": "demo"})),
        ("another port", json!({"ports": {"probe": {"port": 81}}})),
        ("limits", json!({"resources": {"limits": {"cpu": 1}}})),
    ] {
        cases.push((name.to_owned(), values.clone(), true));
        cases.extend(wrong_types(&format!("{name}: "), &values));
    }
    cases.extend([
        (
            "a comment behind a quote".to_owned(),
            json!({"arg": "a\" #"}),
            true,
        ),
        (
            "a text as port".to_owned(),
            json!({"ports": {"web": {"port": "http"}}}),
            false,
        ),
    ]);
    let pod = indoc! {r#"
        metadata:
          labels: {app: demo}
        spec:
          hostPID: {{ .Values.first }}
          {{- with .Values.host }}
          hostname: {{ . }}
          {{- end }}
          containers:
          - name: app
            image: {{ .Values.image.repository }}:{{ .Values.image.tag }}
            tty: {{ .Values.second }}
            args:
            - "{{ .Values.arg }}"
            resources:
              {{- toYaml .Values.resources | nindent WIDTH }}
            ports:
            {{- range $name, $port := .Values.ports }}
            - name: {{ $name }}
              containerPort: {{ $port.port }}
            {{- end }}
          hostNetwork: {{ .Values.third }}
    "#};
    for column in [0, 2, 4] {
        let pod = pod
            .replace("WIDTH", &(column + 6).to_string())
            .lines()
            .map(|line| format!("{:column$}{line}\n", ""))
            .collect::<Vec<_>>()
            .concat();
        let template = formatdoc! {r#"
            {{{{- define "pod" }}}}
            {pod}{{{{- end }}}}
            apiVersion: apps/v1
            kind: Deployment
            metadata: {{name: demo}}
            spec:
              selector:
                matchLabels: {{app: demo}}
              template: {{{{ include "pod" . | fromYaml | toYaml | nindent 4 }}}}
        "#};
        check_chart(
            &format!("column {column}"),
            &[("deployment.yaml", &template)],
            &defaults,
            &cases,
        )?;
    }
    Ok(())
}

/// Text that is no map decodes to `Error: …`, which a config map may hold. Then none of its fields
/// is printed, not even one that stands before the mistake.
#[test]
fn a_decoded_text_with_a_mistake_prints_none_of_its_fields() -> eyre::Result<()> {
    let defaults = json!({"text": "a", "data": "b", "flag": false});
    let wrong_data = |text: &str| json!({"text": text, "data": true});
    let cases = [
        ("defaults", json!({}), true),
        ("data is a flag", wrong_data("a"), false),
        ("an open quote", wrong_data("a\"b"), true),
        ("an escaped quote", wrong_data("a\\"), true),
        ("only an open quote", json!({"text": "a\"b"}), true),
        ("an open list", json!({"data": "["}), true),
    ];
    let quoted = r#"text: "{{ .Values.text }}""#;
    let plain = "data: {{ .Values.data }}";
    for (label, body) in [
        ("behind it", format!("{quoted}\n{plain}")),
        ("before it", format!("{plain}\n{quoted}")),
    ] {
        let template = formatdoc! {r#"
            {{{{- define "body" }}}}
            {body}
            {{{{- end }}}}
            apiVersion: v1
            kind: ConfigMap
            metadata: {{name: demo}}
            data: {{{{- include "body" . | fromYaml | toYaml | nindent 2 }}}}
            immutable: {{{{ .Values.flag }}}}
        "#};
        check_chart(label, &[("config.yaml", &template)], &defaults, &cases)?;
    }
    Ok(())
}

/// A write between decoding and printing replaces what the text said.
#[test]
fn a_decoded_map_changed_before_it_is_printed_is_not_its_text() -> eyre::Result<()> {
    let defaults = json!({"data": "b", "other": "c"});
    for (write, other_is_replaced) in [
        (r#"set $map "data" (dict "data" "x")"#, true),
        (r#"set $map.data "data" "x""#, false),
        (r#"unset $map.data "data""#, false),
        (r#"set (get $map "data") "data" "x""#, false),
    ] {
        let cases = [
            ("defaults", json!({}), true),
            ("data is a flag", json!({"data": true}), true),
            ("other is a flag", json!({"other": true}), other_is_replaced),
        ];
        let template = formatdoc! {r#"
            {{{{- define "body" }}}}
            data:
              data: {{{{ .Values.data }}}}
              other: {{{{ .Values.other }}}}
            {{{{- end }}}}
            {{{{- $map := include "body" . | fromYaml }}}}
            {{{{- $_ := {write} }}}}
            apiVersion: v1
            kind: ConfigMap
            metadata: {{name: demo}}
            {{{{ toYaml $map }}}}
        "#};
        check_chart(write, &[("config.yaml", &template)], &defaults, &cases)?;
    }
    Ok(())
}

/// The enabled arm is certain, even though the other arm depends on random output.
#[test]
fn later_writes_replace_a_captured_field_under_a_partial_guard() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- define "part" -}}
        {{- if .Values.base }}
        {{- toYaml .Values.base }}
        {{- end }}
        priority: {{ .Values.priority }}
        {{- end -}}
        {{- if or .Values.enabled (eq (randAlphaNum 1) "a") }}
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          {{- include "part" . | fromYaml | toYaml | nindent 2 }}
          {{- if .Values.extra }}
          {{- toYaml .Values.extra | nindent 2 }}
          {{- end }}
          {{- if .Values.key }}
          {{ .Values.key }}: 1
          {{- end }}
          containers: [{name: app, image: demo}]
        {{- end }}
    "#};
    check_chart(
        "captured member",
        &[("pod.yaml", source)],
        &json!({"enabled": true, "priority": 1, "base": {}, "extra": {}, "key": ""}),
        &[
            ("valid", json!({}), true),
            (
                "splice",
                json!({"priority": "bad", "extra": {"priority": 1}}),
                true,
            ),
            (
                "dynamic key",
                json!({"priority": "bad", "key": "priority"}),
                true,
            ),
        ],
    )
}

#[test]
fn a_sibling_cannot_hide_a_write_before_a_round_trip() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- $_ := set (index .Values "app-extra") "used" true }}
        {{- if .Values.replace }}
        {{- $_ := set .Values.app.sub "enabled" false }}
        {{- end }}
        {{- $copy := .Values.app | toJson | fromJson }}
        {{- if $copy.sub.enabled }}{{ fail "enabled" }}{{ end }}
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          containers: [{name: app, image: demo}]
    "#};
    check_chart(
        "write before round trip",
        &[("pod.yaml", source)],
        &json!({"app": {"sub": {"enabled": true}}, "app-extra": {}, "replace": true}),
        &[
            ("replaced", json!({}), true),
            ("kept", json!({"replace": false}), false),
            (
                "already off",
                json!({"replace": false, "app": {"sub": {"enabled": false}}}),
                true,
            ),
        ],
    )
}

#[test]
fn indented_collections_keep_the_following_field() -> eyre::Result<()> {
    let defaults = json!({"body":{"x":"abc"},"flag":false});
    for print in ["toJson", "toPrettyJson", "toString"] {
        let template = formatdoc! {r"
            apiVersion: v1
            kind: ConfigMap
            metadata: {{name: demo}}
            data:
              script: |-
                start
            {{{{ .Values.body | {print} | indent 4 }}}}
            immutable: {{{{ .Values.flag }}}}
        "};
        check_law(
            print,
            &template,
            &defaults,
            &[
                ("good flag".to_owned(), json!({}), true),
                ("map".to_owned(), json!({"flag":"oops"}), false),
                (
                    "list".to_owned(),
                    json!({"body":["a"],"flag":"oops"}),
                    false,
                ),
                (
                    "two lines".to_owned(),
                    json!({"body":{"x":"hello\nworld"},"flag":"oops"}),
                    false,
                ),
            ],
        )?;
        if matches!(print, "toJson" | "toPrettyJson") {
            let cases = [
                (
                    "leading spaces",
                    json!({"body":{"x":"  one\n  two"},"flag":"oops"}),
                    false,
                ),
                (
                    "line after NEL",
                    json!({"body":{"x":"hi\u{85}  note: '"},"flag":"later'"}),
                    true,
                ),
            ];
            let (have, want) = verdicts(&template, &defaults, &cases)?;
            sim_assert_eq!(have: have, want: want);
        }
        if print == "toString" {
            let cases = ["\r", "\u{85}", "\u{2028}", "\u{2029}"].map(|end| {
                let text = format!("app{end}  note: \"");
                (end, json!({"body":{"x":text},"flag":"later\""}), true)
            });
            let (have, want) = verdicts(&template, &defaults, &cases)?;
            sim_assert_eq!(have: have, want: want);
        }
    }
    Ok(())
}

#[test]
fn the_column_of_each_dash_determines_which_list_it_continues() -> eyre::Result<()> {
    let defaults = json!({"extra": [], "resources": {}});
    let extra = json!([{"name":"log","image":"busybox"}]);
    for (line, valid) in [
        (
            r#"  {{ toYaml (concat (list "end") .Values.extra) | indent 2 }}"#,
            true,
        ),
        (
            r#"{{ toYaml (concat (list "end") .Values.extra) | indent 4 }}"#,
            false,
        ),
    ] {
        let template = format!(
            "{CONTAINER}    args:\n    - fixed\n{line}\n    resources: {{{{ .Values.resources | toJson }}}}\n"
        );
        let cases = [
            ("extra container", json!({"extra":extra}), valid),
            ("no extra entries", json!({}), true),
        ];
        let (have, want) = verdicts(&template, &defaults, &cases)?;
        sim_assert_eq!(have: have, want: want, "{line}");
    }
    Ok(())
}

#[test]
fn a_mapping_can_close_one_list_and_start_another() -> eyre::Result<()> {
    let defaults = json!({"extra":[{"name":"EXTRA"}], "more":{}, "resources":{}});
    let template = formatdoc! {r"
        {CONTAINER}    env:
            - name: FIXED
        {{{{- toYaml (concat .Values.extra (list)) | nindent 4 }}}}
        {{{{- toYaml .Values.more | nindent 4 }}}}
            - two
            resources: {{{{ .Values.resources | toJson }}}}
    "};
    let cases = [
        ("open", json!({"more":{"args":["one"]}}), true),
        ("closed", json!({"more":{"args":[]}}), false),
        ("scalar", json!({"more":{"stdin":true}}), false),
    ];
    let (have, want) = verdicts(&template, &defaults, &cases)?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

#[test]
fn a_joined_list_keeps_each_input_at_the_item_destination() -> eyre::Result<()> {
    let defaults = json!({
        "extra":[{"name":"FOO"}], "more":[{"name":"BAR"}], "end":[{"name":"THIRD"}],
        "entry":{"name":"ITEM"}, "resources":{}
    });
    let head = format!("{CONTAINER}    env:\n");
    let started = format!("{head}    - name: FIXED\n");
    for (before, expr, width, wrong) in [
        (
            &head,
            "concat .Values.extra .Values.more",
            6,
            json!({"extra":["plain"]}),
        ),
        (
            &started,
            "concat (concat .Values.extra .Values.more) .Values.end",
            4,
            json!({"more":["plain"]}),
        ),
        (
            &started,
            "append .Values.extra .Values.entry",
            4,
            json!({"entry":["bad"]}),
        ),
    ] {
        let template = format!(
            "{before}{{{{- toYaml ({expr}) | nindent {width} }}}}\n    resources: {{{{ .Values.resources | toJson }}}}\n"
        );
        let cases = [
            ("defaults", json!({}), true),
            ("bad item", wrong, false),
            ("bad sibling", json!({"resources":[]}), false),
        ];
        let (have, want) = verdicts(&template, &defaults, &cases)?;
        sim_assert_eq!(have: have, want: want, "{expr}");
    }
    Ok(())
}

#[test]
fn guarded_sequence_checks_a_repeated_input_on_either_branch() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- $s := .Values.extra -}}
        {{- $a := list "first" -}}
        {{- if .Values.left -}}{{- $a = concat $a $s $s -}}{{- end -}}
        {{- if .Values.right -}}{{- $a = concat $a $s -}}{{- end -}}
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          containers:
            - name: app
              image: nginx
              args: {{- toYaml $a | nindent 8 }}
    "#};
    let mut cases = Vec::new();
    for left in [false, true] {
        for right in [false, true] {
            for (extra, valid) in [(json!(["ok"]), true), (json!([{}]), !left && !right)] {
                cases.push((
                    format!("{left} {right} {extra}"),
                    json!({"left":left,"right":right,"extra":extra}),
                    valid,
                ));
            }
        }
    }
    check_chart(
        "repeated input",
        &[("pod.yaml", source)],
        &json!({"extra":["ok"],"left":false,"right":false}),
        &cases,
    )
}

/// The user can add keys to the map that the loop reads, so the list has an open rest. What
/// stands behind the joined text is still checked where the map has only its own keys.
#[test]
fn a_joined_list_with_an_open_rest_keeps_what_stands_behind_it() -> eyre::Result<()> {
    let gates = indoc! {r#"
        {{- define "gates" -}}
        {{- $list := list -}}
        {{- range $key, $on := .Values.gates -}}
        {{- if $on -}}
        {{- $list = append $list (printf "%s" $key) -}}
        {{- else }}
        {{- $list = append $list (printf "-%s" $key) -}}
        {{- end -}}
        {{- end -}}
        {{ join "," $list }}
        {{- end }}
    "#};
    for (open, close) in [("", ""), ("{{- if .Values.gates }}", "{{- end }}")] {
        let pod = formatdoc! {r#"
            apiVersion: v1
            kind: Pod
            metadata: {{name: demo}}
            spec:
              containers:
                - name: app
                  image: demo
                  args:
                    - --first
                    {open}
                    - --gates={{{{ include "gates" . }}}}
                    {close}
              {{{{- with .Values.tolerations }}}}
              tolerations: {{{{ toYaml . | nindent 4 }}}}
              {{{{- end }}}}
        "#};
        check_chart(
            open,
            &[("_gates.tpl", gates), ("pod.yaml", &pod)],
            &json!({"gates": {"a.b": false}, "tolerations": []}),
            &[
                ("defaults", json!({}), true),
                ("a number", json!({"tolerations": 1.5}), false),
                ("a word", json!({"tolerations": "word"}), false),
                ("another gate", json!({"gates": {"c": true}}), true),
                (
                    "no gate and a number",
                    json!({"gates": null, "tolerations": 1.5}),
                    false,
                ),
            ],
        )?;
    }
    Ok(())
}

/// Joining a scalar list inside a serialized argument list preserves sibling manifest checks
/// while never refusing valid inputs containing newlines or nested arrays.
#[test]
fn joined_scalar_list_in_to_yaml_keeps_sibling_checks() -> eyre::Result<()> {
    let template = indoc! {r#"
        {{- $defaults := dict "events" (list) "helpers" (list "default" "google") -}}
        {{- $cfg := mergeOverwrite $defaults .Values.cfg -}}
        {{- $args := list "--head" -}}
        {{- with $cfg.events -}}
        {{- $args = append $args (printf "--omit=%s" (join "," .)) -}}
        {{- end -}}
        {{- with $cfg.helpers -}}
        {{- $args = append $args (printf "--helpers=%s" (join "," .)) -}}
        {{- end -}}
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: demo
        spec:
          selector:
            matchLabels:
              app: demo
          template:
            metadata:
              labels:
                app: demo
            spec:
              containers:
                - name: app
                  image: busybox
                  args:
                    {{- toYaml $args | nindent 12 }}
                  {{- with .Values.livenessProbe }}
                  livenessProbe:
                    {{- toYaml . | nindent 12 }}
                  {{- end }}
    "#};
    check_chart(
        "joined scalar list in toYaml keeps sibling checks",
        &[("deploy.yaml", template)],
        &json!({"cfg": {}, "livenessProbe": {}}),
        &[
            ("defaults", json!({}), true),
            (
                "bad probe on defaults",
                json!({"livenessProbe": "bad"}),
                false,
            ),
            (
                "valid probe repair",
                json!({"livenessProbe": {"tcpSocket": {"port": 8080}}}),
                true,
            ),
            (
                "valid helpers with newline accepted",
                json!({"cfg": {"helpers": ["a\nb"]}}),
                true,
            ),
            (
                "valid nested array helper accepted",
                json!({"cfg": {"helpers": [["a"]]}}),
                true,
            ),
            (
                "bad probe with scalar events override",
                json!({"cfg": {"events": ["Event", "Policy"]}, "livenessProbe": "bad"}),
                false,
            ),
        ],
    )
}

/// Printing a `default` choice into a plain YAML scalar item of a Kubernetes string list keeps
/// the string check on non-nil inputs both outside and inside a loop.
#[test]
fn plain_scalar_printed_from_default_in_string_list_keeps_k8s_type_check() -> eyre::Result<()> {
    let helpers = indoc! {r#"
        {{- define "demo.electionID" -}}
        {{- $def := printf "%s-leader" .Release.Name -}}
        {{- $id := default $def .Values.controller.electionID -}}
        {{- print $id -}}
        {{- end -}}
    "#};
    let role = |items: &str| {
        let indented = items
            .lines()
            .map(|line| format!("      {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        formatdoc! {r#"
            apiVersion: rbac.authorization.k8s.io/v1
            kind: Role
            metadata:
              name: demo
            rules:
              - apiGroups: ["coordination.k8s.io"]
                resources: ["leases"]
                resourceNames:
            {indented}
                verbs: ["get"]
        "#}
    };
    let election = |val: Value| json!({"controller": {"electionID": val}});
    let looped_election = |val: Value| json!({"rules": ["one"], "controller": {"electionID": val}});
    for (label, templates, defaults, cases) in [
        (
            "outside a loop",
            vec![
                ("_helpers.tpl", helpers.to_owned()),
                ("role.yaml", role(r#"- {{ include "demo.electionID" . }}"#)),
            ],
            election(json!("")),
            vec![
                ("default empty", election(json!("")), true),
                ("null falls back", election(json!(null)), true),
                ("valid string", election(json!("my-leader")), true),
                ("numeric string", election(json!("3")), false),
                ("float value", election(json!(1.5)), false),
                ("bool value", election(json!(true)), false),
            ],
        ),
        (
            "helper inside a loop",
            vec![
                ("_helpers.tpl", helpers.to_owned()),
                (
                    "role.yaml",
                    role(indoc! {r#"
                        {{- range .Values.rules }}
                        - {{ include "demo.electionID" $ }}
                        {{- end }}
                    "#}),
                ),
            ],
            looped_election(json!("")),
            vec![
                ("default empty", looped_election(json!("")), true),
                ("valid string", looped_election(json!("my-leader")), true),
                ("numeric string", looped_election(json!("3")), false),
                ("float value", looped_election(json!(1.5)), false),
                ("bool value", looped_election(json!(true)), false),
            ],
        ),
        (
            "item inside a loop",
            vec![(
                "role.yaml",
                role(indoc! {r#"
                    {{- range $item := .Values.items }}
                    - {{ print (default "fallback" $item) }}
                    {{- end }}
                "#}),
            )],
            json!({"items": ["ok"]}),
            vec![
                ("valid string", json!({"items": ["ok"]}), true),
                ("empty falls back", json!({"items": [""]}), true),
                ("null falls back", json!({"items": [null]}), true),
                ("numeric string", json!({"items": ["3"]}), false),
                ("float value", json!({"items": [1.5]}), false),
                ("bool value", json!({"items": [true]}), false),
            ],
        ),
    ] {
        let refs: Vec<(&str, &str)> = templates
            .iter()
            .map(|(name, body)| (*name, body.as_str()))
            .collect();
        check_chart(label, &refs, &defaults, &cases)?;
    }
    Ok(())
}

/// Joining a concatenated list skips nil entries in an unlisted rest part, so empty, all-null,
/// and non-null rests agree with Helm across the list family.
#[test]
fn joined_list_rest_handles_empty_null_and_non_null_items() -> eyre::Result<()> {
    let template = indoc! {r#"
        {{- $s := join "-" (concat (list "A") .Values.items) -}}
        {{- if ne $s "A" }}{{- fail "rest contributed" }}{{- end }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: demo
    "#};
    check_chart(
        "joined list rest handles empty, all-null, and non-null items",
        &[("cm.yaml", template)],
        &json!({"items": []}),
        &[
            ("empty rest", json!({"items": []}), true),
            ("all-null rest", json!({"items": [null]}), true),
            ("multi-null rest", json!({"items": [null, null]}), true),
            ("one string item", json!({"items": ["x"]}), false),
            ("absent rest", json!({"items": null}), false),
        ],
    )
}

/// `join` skips `null` items (`Sprig strslice`), so an all-null list behind a quoted scalar stays
/// valid and keeps following checks while a non-null bad item alongside `null` still fails.
#[test]
fn joined_list_with_null_items_skips_nils_after_quoted_scalar() -> eyre::Result<()> {
    for (name, line, check_downstream) in [
        (
            "joined-null-closed",
            r#"a: {{ .Values.p | quote }}{{ .Values.xs | join "" }}"#,
            true,
        ),
        (
            "joined-null-separated",
            r#"a: {{ .Values.p | quote }} {{ .Values.xs | join " " }}"#,
            false,
        ),
    ] {
        let pod = formatdoc! {r"
            apiVersion: v1
            kind: Pod
            metadata:
              name: demo
              annotations:
                {line}
            spec:
              containers:
                - name: app
                  image: nginx
              activeDeadlineSeconds: {{{{ .Values.deadline }}}}
        "};
        let mut cases = vec![
            ("defaults", json!({}), true),
            ("single null item is valid", json!({"xs": [null]}), true),
            (
                "multiple null items are valid",
                json!({"xs": [null, null]}),
                true,
            ),
            (
                "bad string after null item fails",
                json!({"xs": [null, "bar"]}),
                false,
            ),
            (
                "bad string before null item fails",
                json!({"xs": ["bar", null]}),
                false,
            ),
            ("number item fails", json!({"xs": [123]}), false),
            (
                "number after null item fails",
                json!({"xs": [null, 123]}),
                false,
            ),
        ];
        if check_downstream {
            cases.push((
                "null item preserves downstream check",
                json!({"xs": [null], "deadline": "bad"}),
                false,
            ));
        }
        check_chart(
            name,
            &[("pod.yaml", &pod)],
            &json!({"p": "foo", "xs": [], "deadline": 10}),
            &cases,
        )?;
    }

    let comma = indoc! {r#"
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
          annotations:
            a: {{ .Values.p | quote }}{{ .Values.xs | join "," }}
        spec:
          containers:
            - name: app
              image: nginx
          activeDeadlineSeconds: {{ .Values.deadline }}
    "#};
    check_chart(
        "joined-null-comma-separator",
        &[("pod.yaml", comma)],
        &json!({"p": "foo", "xs": [], "deadline": 10}),
        &[
            ("defaults", json!({}), true),
            ("single null item is valid", json!({"xs": [null]}), true),
            (
                "null item preserves downstream check",
                json!({"xs": [null], "deadline": "bad"}),
                false,
            ),
            (
                "bad string before null item fails",
                json!({"xs": ["bar", null]}),
                false,
            ),
        ],
    )
}

/// A piece of a split text is a part of it: where the whole text cannot leave its quotes, no piece
/// can.
#[test]
fn a_printed_piece_of_a_split_text_keeps_the_next_field() -> eyre::Result<()> {
    let digest = "1.2@sha256:ab";
    let second =
        r#"{{ if contains "@" .Values.tag }}{{ index (splitList "@" .Values.tag) 1 }}{{ end }}"#;
    // The last column is a tag with a quote in another piece than the printed one.
    for (image, other) in [
        (r#"{{ first (splitList "@" .Values.tag) }}"#, "1.2@\""),
        (r#"{{ index (splitList "@" .Values.tag) 0 }}"#, "1.2@\""),
        (r#"{{ index (regexSplit "@" .Values.tag -1) 0 }}"#, "1.2@\""),
        (r#"{{ last (splitList "@" .Values.tag) }}"#, "1\"2@a"),
        (second, "1\"2@a"),
    ] {
        let source = formatdoc! {r#"
            apiVersion: v1
            kind: Pod
            metadata:
              name: x
            spec:
              containers:
                - name: c
                  image: "a:{image}"
              terminationGracePeriodSeconds: {{{{ .Values.grace }}}}
        "#};
        check_chart(
            image,
            &[("pod.yaml", &source)],
            &json!({"tag": "1.2", "grace": 10}),
            &[
                ("one piece", json!({}), true),
                ("one piece, wrong field", json!({"grace": "later"}), false),
                ("two pieces", json!({"tag": digest}), true),
                (
                    "two pieces, wrong field",
                    json!({"tag": digest, "grace": "later"}),
                    false,
                ),
                ("a quote in the other piece", json!({"tag": other}), true),
            ],
        )?;
    }
    Ok(())
}

#[test]
fn regex_split_follows_go_re2_literals_not_rust_class_intersection() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- if eq (len (regexSplit "[a&&a]" "x&y" -1)) 1 }}
        {{- fail "Rust class intersection would make [a&&a] match only a" }}
        {{- end }}
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
        spec:
          containers:
            - name: app
              image: demo
              args:
                {{- range (regexSplit "\n" "first\nsecond" -1) }}
                - {{ . | quote }}
                {{- end }}
          terminationGracePeriodSeconds: {{ .Values.grace }}
    "#};
    check_chart(
        "go re2 literal regexSplit",
        &[("pod.yaml", source)],
        &json!({"grace": 10}),
        &[
            ("defaults", json!({}), true),
            ("wrong grace", json!({"grace": "ten"}), false),
        ],
    )
}

/// `compact`, `uniq`, `without`, `initial` and `rest` drop items and leave the others as they are.
/// Each item left is still a piece of the text that was split, and the list can be shorter.
#[test]
fn an_item_of_a_shortened_split_is_a_piece_of_its_text() -> eyre::Result<()> {
    for kept in [
        r"compact $all",
        r#"regexSplit "\n" .Values.lines -1 | compact"#,
        r"uniq $all",
        r#"without $all "a""#,
        r"initial $all",
        r"rest $all",
        r"rest (initial (compact $all))",
    ] {
        let template = indoc! {r#"
            {{- $all := splitList "\n" .Values.lines }}
            {{- $kept := LIST }}
            apiVersion: v1
            kind: Pod
            metadata: {name: demo}
            spec:
              containers:
              - name: app
                image: nginx
                args:
                {{- range $kept }}
                - "--{{ . }}"
                {{- end }}
              {{- if eq (len $kept) (len $all) }}
              hostPID: nothing was dropped
              {{- end }}
              {{- with .Values.nodeSelector }}
              nodeSelector:
                {{- toYaml . | nindent 4 }}
              {{- end }}
        "#}
        .replace("LIST", kept);
        check_chart(
            kept,
            &[("pod.yaml", &template)],
            &json!({"nodeSelector": {}, "lines": "a\n\na\nb"}),
            &[
                ("one line is dropped", json!({}), true),
                (
                    "text with special characters",
                    json!({"lines": "a\nb: 1 #\n\na\nc"}),
                    true,
                ),
                ("a node", json!({"nodeSelector": {"disk": "ssd"}}), true),
                ("a list for a map", json!({"nodeSelector": ["ssd"]}), false),
                (
                    "a number as label",
                    json!({"nodeSelector": {"disk": 1}}),
                    false,
                ),
            ],
        )?;
    }
    Ok(())
}

#[test]
fn guarded_text_members_keep_their_spelling_in_filters_and_joins() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- define "message" -}}{{- if . -}}error{{- end -}}{{- end -}}
        {{- $messages := append (list) (include "message" .Values.filter) -}}
        {{- if without $messages "" -}}{{- fail "filtered" -}}{{- end -}}
        {{- $other := append (list) (include "message" .Values.join) -}}
        {{- with join "\n" $other -}}{{- fail . -}}{{- end }}
        apiVersion: v1
        kind: ConfigMap
        metadata: {name: demo}
    "#};
    check_chart(
        "read the captured member",
        &[("cm.yaml", source)],
        &json!({"filter":false,"join":false}),
        &[
            ("empty messages", json!({}), true),
            ("retained message", json!({"filter":true}), false),
            ("joined message", json!({"join":true}), false),
        ],
    )
}

#[test]
fn a_mapping_can_close_one_list_before_a_serialized_list() -> eyre::Result<()> {
    let template = formatdoc! {r"
        {CONTAINER}    env:
            - name: FIXED
        {{{{- toYaml .Values.first | nindent 4 }}}}
        {{{{- toYaml .Values.second | nindent 4 }}}}
    "};
    let defaults = json!({"first":{"args":["one"]},"second":["two"]});
    let cases = [
        ("arguments", json!({}), true),
        ("env entries", json!({"first":[{"name":"OTHER"}]}), false),
    ];
    let (have, want) = verdicts(&template, &defaults, &cases)?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

#[test]
fn conditional_list_entries_keep_the_field_after_the_list() -> eyre::Result<()> {
    for count in [5, 7, 12] {
        let mut entries = String::new();
        let mut options = json!({});
        let mut empty = json!({});
        for i in 0..count {
            let name = format!("option{i}");
            options[&name] = json!({"value": "a"});
            empty[&name] = Value::Null;
            writeln!(
                entries,
                "{{{{- with .{name} -}}}}{{{{- $items = append $items (print \"--opt=\" .value) -}}}}{{{{- end -}}}}"
            )?;
        }
        let source = formatdoc! {r#"
            {{{{- define "options" -}}}}
            {{{{- $items := list -}}}}
            {entries}
            {{{{- with $items -}}}}{{{{- toYaml . -}}}}{{{{- end -}}}}
            {{{{- end -}}}}
            apiVersion: v1
            kind: Pod
            metadata:
              name: demo
            spec:
              containers:
                - name: app
                  image: nginx
                  args:
                    - --first
                    {{{{- include "options" .Values.options | nindent 8 }}}}
                  tty: {{{{ .Values.tty }}}}
        "#};
        check_chart(
            &format!("{count} optional entries"),
            &[("pod.yaml", &source)],
            &json!({"options": options, "tty": false}),
            &[
                ("all", json!({}), true),
                ("all, wrong tty", json!({"tty": "bad"}), false),
                ("some", json!({"options": {"option1": null}}), true),
                (
                    "some, wrong tty",
                    json!({"options": {"option1": null}, "tty": "bad"}),
                    false,
                ),
                ("none", json!({"options": empty}), true),
                (
                    "none, wrong tty",
                    json!({"options": empty, "tty": "bad"}),
                    false,
                ),
                (
                    "lines",
                    json!({"options": {"option3": {"value": "x\ny"}}}),
                    true,
                ),
            ],
        )?;
    }
    Ok(())
}

#[test]
fn guarded_sequence_keeps_the_field_after_nested_ranges() -> eyre::Result<()> {
    let template = indoc! {r#"
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
        spec:
          {{- $p := list }}
          {{- range (list .Values.img1 .Values.img2 .Values.img3) }}
            {{- range .pullSecrets }}
              {{- if kindIs "map" . }}{{- $p = append $p .name }}{{- else }}{{- $p = append $p . }}{{- end }}
            {{- end }}
          {{- end }}
          {{- if $p }}
          hostname: {{ .Values.x }}
          {{- end }}
          automountServiceAccountToken: {{ .Values.automount }}
          containers:
            - name: c
              image: nginx
    "#};
    check_chart(
        "several image sources",
        &[("pod.yaml", template)],
        &json!({
            "img1": {"pullSecrets": []}, "img2": {"pullSecrets": []},
            "img3": {"pullSecrets": []}, "x": "ok", "automount": true
        }),
        &[
            ("empty", json!({}), true),
            (
                "string",
                json!({"img1":{"pullSecrets":["my-secret"]},"x":"my-host"}),
                true,
            ),
            (
                "map",
                json!({"img3":{"pullSecrets":[{"name":"secret"}]}}),
                true,
            ),
            ("skipped", json!({"x":"a\nb"}), true),
            (
                "sibling",
                json!({"x":"a\nb","automount":"not-a-bool"}),
                false,
            ),
        ],
    )
}

#[test]
fn guarded_sequence_keeps_the_field_before_merged_flags() -> eyre::Result<()> {
    let template = indoc! {r#"
        {{- define "ff" -}}{{- $flags := list -}}
        {{- with .k0 }}{{- $flags = append $flags (print "--k0=" .enabled) }}{{- with .sub }}{{- $flags = append $flags (print "--sub=" .) }}{{- end }}{{- end }}
        {{- with .k1 }}{{- $flags = append $flags (print "--k1=" .enabled) }}{{- end }}
        {{- with .k2 }}{{- $flags = append $flags (print "--k2=" .enabled) }}{{- end }}
        {{- with .k3 }}{{- $flags = append $flags (print "--k3=" .enabled) }}{{- end }}
        {{- with .k4 }}{{- $flags = append $flags (print "--k4=" .enabled) }}{{- end }}
        {{- with $flags -}}{{- toYaml . -}}{{- end -}}
        {{- end -}}
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: demo
        spec:
          revisionHistoryLimit: {{ .Values.rev }}
          selector:
            matchLabels:
              app: demo
          template:
            metadata:
              labels:
                app: demo
            spec:
              containers:
                - name: c
                  image: nginx
                  args:
                    {{- include "ff" (mergeOverwrite (deepCopy .Values.features) .Values.override) | nindent 12 }}
    "#};
    check_chart(
        "flags from a merged map",
        &[("deployment.yaml", template)],
        &json!({
            "rev": 3, "override": {},
            "features": {
                "k0":{"enabled":true,"sub":""}, "k1":{"enabled":true},
                "k2":{"enabled":true}, "k3":{"enabled":true}, "k4":{"enabled":true}
            }
        }),
        &[
            ("defaults", json!({}), true),
            ("nested", json!({"override":{"k0":{"sub":"extra"}}}), true),
            ("wrong revision", json!({"rev":{"unknown":true}}), false),
        ],
    )
}

#[test]
fn guarded_sequence_keeps_the_zero_arm_across_four_loops() -> eyre::Result<()> {
    let template = indoc! {r"
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
        spec:
          {{- $ps := list }}
          {{- $x1 := .Values.i1 }}{{- range $x1.pullSecrets }}{{- $ps = EDIT }}{{- end }}
          {{- $x2 := .Values.i2 }}{{- range $x2.pullSecrets }}{{- $ps = EDIT }}{{- end }}
          {{- $x3 := .Values.i3 }}{{- range $x3.pullSecrets }}{{- $ps = EDIT }}{{- end }}
          {{- $x4 := .Values.i4 }}{{- range $x4.pullSecrets }}{{- $ps = EDIT }}{{- end }}
          READ
          hostname: {{ $.Values.x }}
          {{- end }}
          automountServiceAccountToken: {{ .Values.automount }}
          containers:
            - name: c
              image: nginx
    "};
    for edit in ["append $ps .", "concat $ps (list .)"] {
        for read in ["{{- if not (eq (len $ps) 0) }}", "{{- range $ps }}"] {
            let pod = template.replace("EDIT", edit).replace("READ", read);
            check_chart(
                &format!("{edit} followed by {read}"),
                &[("pod.yaml", &pod)],
                &json!({
                    "i1":{"pullSecrets":[]}, "i2":{"pullSecrets":[]},
                    "i3":{"pullSecrets":[]}, "i4":{"pullSecrets":[]},
                    "x":"ok", "automount":true
                }),
                &[
                    ("empty", json!({"x":"a\nb"}), true),
                    ("first", json!({"i1":{"pullSecrets":["a"]}}), true),
                    ("last", json!({"i4":{"pullSecrets":["b"]}}), true),
                    ("sibling", json!({"x":"a\nb","automount":"wrong"}), false),
                ],
            )?;
        }
    }
    Ok(())
}

#[test]
fn guarded_sequence_keeps_following_text_on_an_undecided_test() -> eyre::Result<()> {
    let template = indoc! {r#"
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
        spec:
          {{- $args := list }}
          {{- if eq (sha256sum .Values.mode) "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824" }}
          {{- $args = append $args "ok" }}
          {{- end }}
          {{- with $args }}
          hostname: example
          {{- end }}
          automountServiceAccountToken: {{ .Values.automount }}
          containers:
            - name: c
              image: nginx
    "#};
    check_chart(
        "undecided list test with a common suffix",
        &[("pod.yaml", template)],
        &json!({"mode":"hello","automount":true}),
        &[
            ("taken", json!({}), true),
            ("skipped", json!({"mode":"bye"}), true),
            ("taken wrong", json!({"automount":"wrong"}), false),
            (
                "skipped wrong",
                json!({"mode":"bye","automount":"wrong"}),
                false,
            ),
        ],
    )
}

#[test]
fn a_joined_list_keeps_each_input_through_an_action_free_template() -> eyre::Result<()> {
    let template = formatdoc! {r"
        {CONTAINER}    env:
            - name: FIXED
        {{{{- with concat .Values.extra .Values.more }}}}
        {{{{- tpl (toYaml .) $ | nindent 4 }}}}
        {{{{- end }}}}
            resources: {{{{ .Values.resources | toJson }}}}
    "};
    let defaults = json!({"extra":[],"more":[],"resources":{}});
    let cases = [
        ("skipped", json!({}), true),
        ("populated", json!({"more":[{"name":"FOO"}]}), true),
        (
            "sibling",
            json!({"more":[{"name":"FOO"}], "resources":[]}),
            false,
        ),
        ("item", json!({"more":["plain"]}), false),
    ];
    let (have, want) = verdicts(&template, &defaults, &cases)?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

#[test]
fn reusing_a_join_keeps_the_same_item_and_sibling_checks() -> eyre::Result<()> {
    let defaults = json!({"more": [], "requests": {}});
    let cases = [
        ("empty", json!({}), true),
        (
            "valid",
            json!({"more":[{"name":"FOO","value":"hello"}]}),
            true,
        ),
        ("bad item", json!({"more":["hello"]}), false),
        (
            "bad sibling",
            json!({"more":[{"name":"FOO"}],"requests":[]}),
            false,
        ),
    ];
    for depth in [1, 3] {
        let joins = "{{- $items = concat $items $items }}\n".repeat(depth);
        let template = formatdoc! {r"
            apiVersion: v1
            kind: Pod
            metadata:
              name: demo
            spec:
              containers:
              - name: app
                image: nginx
                env:
                - name: FIXED
            {{{{- $items := .Values.more }}}}
            {joins}{{{{- with $items }}}}
            {{{{- toYaml . | nindent 4 }}}}
            {{{{- end }}}}
                resources: {{{{ .Values.requests | toJson }}}}
        "};
        let (have, want) = verdicts(&template, &defaults, &cases)?;
        sim_assert_eq!(have: have, want: want, "depth {depth}");
    }
    Ok(())
}

#[test]
fn either_arm_of_a_disjunction_reaches_a_field_selection() -> eyre::Result<()> {
    let template = indoc! {"
        {{- if or .Values.autoscale (gt (int .Values.count) 0) }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: worker
          annotations:
            {{- toYaml .Values.service.annotations | nindent 4 }}
        {{- end }}
    "};
    let defaults = json!({"autoscale": false, "count": 2, "service": {"annotations": {}}});
    let cases = [
        ("defaults", json!({}), true),
        ("positive count", json!({"service":"x"}), false),
        (
            "first arm",
            json!({"autoscale":true, "count":0, "service":"x"}),
            false,
        ),
        ("null", json!({"count":null, "service":"x"}), true),
        (
            "fraction below one",
            json!({"count":0.5,"service":"x"}),
            true,
        ),
        (
            "overflowing text",
            json!({"count":"9223372036854775808","service":"x"}),
            true,
        ),
        ("invalid octal", json!({"count":"08","service":"x"}), true),
        (
            "first arm with a map",
            json!({"autoscale":true, "count":{}, "service":"x"}),
            false,
        ),
        ("zero", json!({"count":0, "service":"x"}), true),
        ("negative", json!({"count":-1, "service":"x"}), true),
        ("uncastable", json!({"count":"text", "service":"x"}), true),
    ];
    let (have, want) = verdicts(template, &defaults, &cases)?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

#[test]
fn either_arm_of_a_disjunction_reaches_a_field_selection_for_each_order() -> eyre::Result<()> {
    let defaults = json!({"autoscale": false, "count": 0, "service": {"annotations": {}}});
    for (comparison, [negative, zero, positive]) in [
        ("gt", [true, true, false]),
        ("lt", [false, true, true]),
        ("ge", [true, false, false]),
        ("le", [false, false, true]),
        ("eq", [true, false, true]),
        ("ne", [false, true, false]),
    ] {
        let template = formatdoc! {r"
            {{{{- if or .Values.autoscale ({comparison} (int .Values.count) 0) }}}}
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: worker
              annotations:
                {{{{- toYaml .Values.service.annotations | nindent 4 }}}}
            {{{{- end }}}}
        "};
        let cases = [
            ("negative", json!({"count":-2, "service":"x"}), negative),
            ("zero", json!({"count":0, "service":"x"}), zero),
            ("positive", json!({"count":2, "service":"x"}), positive),
            (
                "whole number",
                json!({"count":2.0, "service":"x"}),
                positive,
            ),
        ];
        let (have, want) = verdicts(&template, &defaults, &cases)?;
        sim_assert_eq!(have: have, want: want, "{comparison}");
    }
    Ok(())
}

#[test]
fn a_positive_cast_still_checks_fields_beyond_the_exact_integer_interval() -> eyre::Result<()> {
    for cast in ["int", "int64"] {
        let template = indoc! {"
            {{- if or .Values.autoscale (gt (CAST .Values.count) 0) }}
            apiVersion: v1
            kind: Pod
            metadata:
              name: worker
            spec:
              containers:
              - name: main
                image: nginx
                resources:
                  {{- toYaml .Values.requests | nindent 10 }}
            {{- end }}
        "}
        .replace("CAST", cast);
        let defaults = json!({"autoscale": false, "count": 2, "requests": {}});
        let cases = [
            ("valid", json!({"count": 9_007_199_254_740_992_i64}), true),
            (
                "last exact",
                json!({"count": 9_007_199_254_740_991_i64, "requests": []}),
                false,
            ),
            (
                "next",
                json!({"count": 9_007_199_254_740_992_i64, "requests": []}),
                false,
            ),
            (
                "signed maximum",
                json!({"count": i64::MAX, "requests": []}),
                false,
            ),
            (
                "overflowing text",
                json!({"count":"9223372036854775808", "requests": []}),
                true,
            ),
            (
                "negative",
                json!({"count": -9_007_199_254_740_992_i64, "requests": []}),
                true,
            ),
        ];
        let (have, want) = verdicts(&template, &defaults, &cases)?;
        sim_assert_eq!(have: have, want: want, "{cast}");
    }
    Ok(())
}

/// A choice of strings on its own line can print a complete field, even when
/// neither string contains a line break.
#[test]
fn a_choice_of_lines_can_print_a_field() -> eyre::Result<()> {
    let defaults = json!({"show":false, "flag":false});
    for line in [
        r#"{{ include "label" . | indent 2 }}"#,
        r#"{{ $s := "" }}{{ if .Values.show }}{{ $s = "  zone: east" }}{{ end }}{{ $s }}"#,
        r#"{{ ternary "  zone: east" "  zone: west" .Values.show }}"#,
    ] {
        let template = formatdoc! {r#"
            {{{{- define "label" -}}}}{{{{ if .Values.show }}}}zone: east{{{{ end }}}}{{{{- end -}}}}
            apiVersion: v1
            kind: ConfigMap
            metadata: {{name: demo}}
            data:
              app: worker
            {line}
            immutable: {{{{ .Values.flag }}}}
        "#};
        check_law(
            line,
            &template,
            &defaults,
            &[
                ("hidden".to_owned(), json!({}), true),
                ("shown".to_owned(), json!({"show":true}), true),
                ("bad flag".to_owned(), json!({"flag":"oops"}), false),
                (
                    "bad flag after label".to_owned(),
                    json!({"show":true,"flag":"oops"}),
                    false,
                ),
            ],
        )?;
    }
    let template = indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata: {name: demo}
        data:
          app: worker
        {{ ternary "  note: \"" "  zone: west" .Values.show }}
        immutable: {{ .Values.flag }}
    "#};
    check_law(
        "a line that opens a quote",
        template,
        &defaults,
        &[
            ("plain field".to_owned(), json!({}), true),
            (
                "part of the string".to_owned(),
                json!({"show":true,"flag":"later\""}),
                true,
            ),
        ],
    )
}

/// Choosing the lines of an included map independently can produce many
/// strings. The lines still end before the next field.
#[test]
fn optional_lines_in_a_helper_keep_the_next_field() -> eyre::Result<()> {
    let mut defaults = json!({"flag":false, "h":false});
    let mut all = json!({"h":true});
    let mut lines = String::new();
    for key in ["a", "b", "c", "d", "e", "f", "g"] {
        defaults[key] = json!(false);
        all[key] = json!(true);
        writeln!(lines, "{{{{ if .Values.{key} }}}}{key}: word")?;
        lines.push_str("{{ end }}");
    }
    let template = indoc! {r#"
        {{- define "extra" -}}{{- end -}}
        {{- define "labels" -}}{{ if .Values.h }}FIRST{{ end }}LINES{{- end -}}
        apiVersion: v1
        kind: ConfigMap
        metadata: {name: demo}
        data:
          app: worker
        {{ include "labels" . | EDIT nindent 2 }}
        immutable: {{ .Values.flag }}
    "#}
    .replace("LINES", &lines);
    let mut bad = all.clone();
    bad["flag"] = json!("oops");
    let cases = [
        ("empty".to_owned(), json!({}), true),
        ("all".to_owned(), all, true),
        (
            "bad flag after none".to_owned(),
            json!({"flag":"oops"}),
            false,
        ),
        ("bad flag after all".to_owned(), bad, false),
        (
            "bad flag after two lines".to_owned(),
            json!({"h":true,"a":true,"d":true,"flag":"oops"}),
            false,
        ),
    ];
    for (label, first, edit) in [
        ("eight lines", "h: word\n", ""),
        (
            "seven lines after an empty call",
            r#"{{ include "extra" . }}"#,
            "trim |",
        ),
    ] {
        let chart = template.replace("FIRST", first).replace("EDIT", edit);
        check_law(label, &chart, &defaults, &cases)?;
    }
    Ok(())
}

/// A loop can stay inside one argument or start a new document on a later
/// iteration. In the second document the same line is a string in a map.
#[test]
fn the_field_after_a_loop_on_one_line() -> eyre::Result<()> {
    let defaults = json!({"copies":2, "word":"node"});
    let moved = indoc! {"
            \"
            ---
            apiVersion: v1
            kind: ConfigMap
            metadata: {name: other}
            data:
              label: \""};
    let mut cases = vec![
        ("defaults".to_owned(), json!({}), true),
        (
            "no copies".to_owned(),
            json!({"copies":0,"third":"later"}),
            false,
        ),
        ("two copies".to_owned(), json!({"third":"later"}), false),
        (
            "descending".to_owned(),
            json!({"copies":-2,"third":"later"}),
            false,
        ),
    ];
    let argument = |text: &str| pod_with(&format!("      args:\n        - {text}\n"), "");
    let plain = argument("{{ range $i := until (int .Values.copies) }}node-{{ $i }} {{ end }}end");
    check_law("plain", &plain, &defaults, &cases)?;
    cases.push((
        "second document".to_owned(),
        json!({"word":moved,"third":"later"}),
        true,
    ));
    for (name, line) in [
        (
            "loop",
            r#""{{ range $i := until (int .Values.copies) }}{{ if $i }}{{ $.Values.word }}{{ end }}node-{{ $i }} {{ end }}""#,
        ),
        (
            "last line",
            r#""{{ range $i := until (int .Values.copies) }}{{ if $i }}{{ $.Values.word }}{{ break }}{{ end }}node-{{ $i }} {{ end }}""#,
        ),
    ] {
        check_law(name, &argument(line), &defaults, &cases)?;
    }

    check_map_key_loop_recovery()?;
    check_map_key_loop_checks_kept(&argument)?;
    Ok(())
}

/// A number prints as one word, so the line after the loop keeps its place if every round prints a
/// number or a safe text. One text that opens a second document moves that line there.
#[test]
fn the_field_after_a_loop_that_prints_numbers() -> eyre::Result<()> {
    let moved = indoc! {"
        80
        ---
        apiVersion: v1
        kind: ConfigMap
        metadata: {name: other}
        data:
          label: x"};
    let sidecars = |ports: &[Value]| {
        let members = ports
            .iter()
            .enumerate()
            .map(|(index, port)| json!({"name": format!("s{index}"), "port": port}));
        Value::from_iter(members)
    };
    let defaults = json!({
        "probes": true,
        "sidecars": sidecars(&[json!(8080), json!(8081)]),
    });
    let mut cases = vec![("defaults".to_owned(), json!({}), true)];
    for (name, ports) in [
        ("numbers", sidecars(&[json!(80), json!(443)])),
        ("a large number", sidecars(&[json!(1_000_000)])),
        ("a negative number", sidecars(&[json!(-5), json!(80)])),
        ("names", sidecars(&[json!("http"), json!("web")])),
        ("a number and a name", sidecars(&[json!(80), json!("http")])),
        ("no sidecars", json!([])),
        ("a map of sidecars", json!({"a": {"name": "a", "port": 80}})),
    ] {
        cases.push((name.to_owned(), json!({"sidecars": ports}), true));
        cases.push((
            format!("{name}, third is a text"),
            json!({"sidecars": ports, "third": "later"}),
            false,
        ));
    }
    cases.push((
        "the last port opens a second document".to_owned(),
        json!({"sidecars": sidecars(&[json!(80), json!(moved)]), "third": "later"}),
        true,
    ));
    // Comparing the name aborts for a member that is no map, and behind the switch it may not run.
    let end = concat!('\n', "      {{- end }}");
    for (label, open, close) in [
        ("every round", "", ""),
        ("by name", r#"{{ if ne .name "quiet" }}"#, end),
        (
            "by switch and name",
            r#"{{ if and $.Values.probes (ne .name "quiet") }}"#,
            end,
        ),
    ] {
        let template = pod_with(&sidecar_loop("range .Values.sidecars", open, close), "");
        check_law(label, &template, &defaults, &cases)?;
    }
    Ok(())
}

/// A container with a probe for every round of the loop.
fn sidecar_loop(range: &str, open: &str, close: &str) -> String {
    formatdoc! {"
        {{{{- {range} }}}}
            - name: {{{{ .name }}}}
              image: nginx{open}
              livenessProbe:
                httpGet:
                  port: {{{{ .port }}}}{close}
        {{{{- end }}}}
    "}
}

/// A count below 1 runs no round, so no demand of the body applies to it; from 1 on the body asks
/// an integer for its field.
///
/// Only `--set` passes a count: a values file holds floats, which `range` refuses. A loop with an
/// index refuses every count.
#[test]
fn a_loop_over_a_count_below_one_runs_no_round() -> eyre::Result<()> {
    let sidecar = json!({"name": "a", "port": 80});
    let defaults = json!({"sidecars": [sidecar]});
    let end = concat!('\n', "      {{- end }}");
    for (label, range, open, close, counts) in [
        ("every round", "range .Values.sidecars", "", "", true),
        (
            "by name",
            "range .Values.sidecars",
            r#"{{ if eq .name "a" }}"#,
            end,
            true,
        ),
        (
            "with an index",
            "range $i, $sidecar := .Values.sidecars",
            "",
            "",
            false,
        ),
    ] {
        let cases = [
            ("zero", json!(0), counts),
            ("minus one", json!(-1), counts),
            ("one", json!(1), false),
            (
                "a list",
                json!([sidecar, {"name": "b", "port": "http"}]),
                true,
            ),
            ("a map", json!({"b": sidecar}), true),
            ("null", json!(null), true),
        ]
        .map(|(name, sidecars, helm)| (name.to_owned(), json!({ "sidecars": sidecars }), helm));
        let template = pod_with(&sidecar_loop(range, open, close), "");
        check_law(label, &template, &defaults, &cases)?;
    }
    Ok(())
}

/// The same holds where the body prints nothing of the member and only reads it.
#[test]
fn a_body_that_reads_a_member_runs_no_round_for_a_count_below_one() -> eyre::Result<()> {
    for (range, body, counts) in [
        ("range .Values.items", "{{- $_ := .name }}", true),
        (
            "range .Values.items",
            r#"{{- $_ := hasKey . "name" }}"#,
            true,
        ),
        (
            "range .Values.items",
            r#"{{- if eq .name "a" }}{{ "\n" }}  c: d{{ end }}"#,
            true,
        ),
        (
            "range $i, $item := .Values.items",
            "{{- $_ := $item.name }}",
            false,
        ),
    ] {
        let template = formatdoc! {"
            apiVersion: v1
            kind: ConfigMap
            metadata: {{name: demo}}
            data:
              a: b
              {{{{- {range} }}}}
              {body}
              {{{{- end }}}}
        "};
        let cases = [
            ("zero", json!(0), counts),
            ("minus one", json!(-1), counts),
            ("one", json!(1), false),
            ("two", json!(2), false),
            ("a list", json!([{"name": "a"}]), true),
            ("no member", json!([]), true),
            ("a text in a list", json!(["a"]), false),
            ("null", json!(null), true),
        ]
        .map(|(name, items, helm)| (name.to_owned(), json!({ "items": items }), helm));
        check_law(body, &template, &json!({"items": []}), &cases)?;
    }
    Ok(())
}

/// A number keeps the field after the loop wherever a round prints it as it is: in quotes, beside
/// other text, and in or as a key.
#[test]
fn the_places_a_loop_prints_a_number_at() -> eyre::Result<()> {
    let defaults = json!({"flag": false, "ports": [{"port": 80}]});
    let numbers = json!([{"port": 80}, {"port": 1_000_000}, {"port": -5}, {"port": 1.5}]);
    let mut cases = vec![("defaults".to_owned(), json!({}), true)];
    for (name, ports) in [("numbers", numbers), ("no ports", json!([]))] {
        cases.push((name.to_owned(), json!({"ports": ports}), true));
        cases.push((
            format!("{name}, flag is a text"),
            json!({"ports": ports, "flag": "later"}),
            false,
        ));
    }
    for line in [
        r#"p{{ $i }}: "{{ $p.port }}""#,
        r"p{{ $i }}: '{{ $p.port }}'",
        r"p{{ $i }}: {{ $p.port }}Mi",
        r"p{{ $i }}: x-{{ $p.port }}",
        r"p{{ $i }}: {{ $p.port }}:80",
        r"p{{ $i }}: v{{ $p.port | int }}",
        r"p{{ $p.port }}: x",
        r"{{ $p.port }}: x",
    ] {
        let template = formatdoc! {r"
            apiVersion: v1
            kind: ConfigMap
            metadata: {{name: demo}}
            data:
              a: b
              {{{{- range $i, $p := .Values.ports }}}}
              {line}
              {{{{- end }}}}
            immutable: {{{{ .Values.flag }}}}
        "};
        check_law(line, &template, &defaults, &cases)?;
    }
    Ok(())
}

/// A round that prints nothing leaves a map open for the lines below it, a number closes it.
#[test]
fn a_loop_that_prints_nothing_before_nested_lines() -> eyre::Result<()> {
    let template = indoc! {"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: demo
          annotations: {{ range .Values.items }}{{ .port }}{{ end }}
            word: {{ .Values.word }}
    "};
    let cases = [
        ("no items".to_owned(), json!({"items": []}), true),
        ("no port".to_owned(), json!({"items": [{}]}), true),
        (
            "a null port".to_owned(),
            json!({"items": [{"port": null}]}),
            true,
        ),
        (
            "an empty port".to_owned(),
            json!({"items": [{"port": ""}]}),
            true,
        ),
    ];
    check_law(
        "nested lines",
        template,
        &json!({"items": [], "word": "node"}),
        &cases,
    )
}

/// A loop that mutates a copied map on a fixed key without printing any bytes leaves the
/// following `toYaml` as the helper's sole emitted value, keeping sibling checks intact.
#[test]
fn a_silent_range_before_to_yaml_keeps_sibling_checks() -> eyre::Result<()> {
    let pod = indoc! {r#"
        {{- define "probe" -}}
        {{- $p := deepCopy .Values.probe -}}
        {{- range .Values.extra -}}
          {{- $_ := unset $p "extra" -}}
        {{- end -}}
        {{- toYaml $p -}}
        {{- end -}}
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
        spec:
          containers:
            - name: app
              image: nginx
              livenessProbe:
                {{- include "probe" . | nindent 8 }}
          terminationGracePeriodSeconds: {{ .Values.grace }}
    "#};
    check_chart(
        "a silent range before toYaml",
        &[("pod.yaml", pod)],
        &json!({"probe": {"httpGet": {"path": "/healthz", "port": 8080}}, "extra": [], "grace": 10}),
        &[
            ("defaults", json!({}), true),
            ("wrong grace", json!({"grace": "later"}), false),
            (
                "non-empty range, wrong grace",
                json!({"extra": [1], "grace": "later"}),
                false,
            ),
            (
                "non-empty range strips extra key, valid",
                json!({"extra": [1], "probe": {"httpGet": {"path": "/healthz", "port": 8080}, "extra": true}}),
                true,
            ),
        ],
    )
}

/// A helper with several silent collection loops before a printing loop called inside an outer
/// `range` keeps sibling checks on the enclosing resource instead of duplicating the capture.
#[test]
fn a_multi_branch_silent_loop_helper_inside_range_keeps_sibling_checks() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- define "pullSecrets" -}}
        {{- $secrets := list -}}
        {{- range ((.global).imagePullSecrets) -}}
          {{- if kindIs "map" . -}}{{- $secrets = append $secrets .name -}}{{- else -}}{{- $secrets = append $secrets . -}}{{- end -}}
        {{- end -}}
        {{- range .images -}}
          {{- range .pullSecrets -}}
            {{- if kindIs "map" . -}}{{- $secrets = append $secrets .name -}}{{- else -}}{{- $secrets = append $secrets . -}}{{- end -}}
          {{- end -}}
        {{- end -}}
        {{- if not (empty $secrets) }}
        imagePullSecrets:
        {{- range $secrets }}
          - name: {{ . }}
        {{- end }}
        {{- end }}
        {{- end -}}
        {{- $shards := .Values.shards | int -}}
        {{- range $shard := until $shards }}
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo-{{ $shard }}
        spec:
          {{- include "pullSecrets" (dict "images" (list $.Values.i1 $.Values.i2 $.Values.i3) "global" $.Values.global) | nindent 2 }}
          {{- with $.Values.podSecurityContext }}
          securityContext:
            {{- toYaml . | nindent 4 }}
          {{- end }}
          containers:
            - name: app
              image: nginx
        ---
        {{- end }}
    "#};
    check_chart(
        "multi-branch silent loops inside outer range",
        &[("pod.yaml", source)],
        &json!({
            "shards": 1,
            "podSecurityContext": {"runAsNonRoot": true},
            "global": {"imagePullSecrets": []},
            "i1": {"pullSecrets": []},
            "i2": {"pullSecrets": []},
            "i3": {"pullSecrets": []}
        }),
        &[
            ("defaults", json!({}), true),
            (
                "wrong securityContext field type",
                json!({"podSecurityContext": {"runAsNonRoot": "yes"}}),
                false,
            ),
            (
                "one pull secret, valid",
                json!({"i1": {"pullSecrets": ["reg"]}}),
                true,
            ),
            (
                "zero shards skips bad pod",
                json!({"shards": 0, "podSecurityContext": {"runAsNonRoot": "yes"}}),
                true,
            ),
        ],
    )
}

const LOOP_OUTPUT_TEMPLATES: [(&str, &str); 3] = [
    (
        "a document for each name",
        indoc! {r"
        {{- range $name := .Values.names }}
        ---
        apiVersion: v1
        kind: Pod
        metadata:
          name: {{ $name }}
        spec:
          containers:
          - name: app
            image: nginx
          nodeSelector:
            {{- toYaml $.Values.nodeSelector | nindent 4 }}
        {{- end }}
    "},
    ),
    (
        "a flag set by the loop",
        indoc! {r#"
        {{- $name := "demo" }}
        {{- $any := false }}
        {{- range .Values.names }}
        {{- $any = true }}
        {{- end }}
        {{- if $any }}
        apiVersion: v1
        kind: Pod
        metadata:
          name: {{ $name }}
        spec:
          containers:
          - name: app
            image: nginx
          nodeSelector:
            {{- toYaml $.Values.nodeSelector | nindent 4 }}
        {{- end }}
    "#},
    ),
    (
        "a loop inside another",
        indoc! {r"
        {{- range $name := .Values.names }}
        {{- range $.Values.zones }}
        ---
        apiVersion: v1
        kind: Pod
        metadata:
          name: {{ $name }}-{{ . }}
        spec:
          containers:
          - name: app
            image: nginx
          nodeSelector:
            {{- toYaml $.Values.nodeSelector | nindent 4 }}
        {{- end }}
        {{- end }}
    "},
    ),
];

/// What a loop prints is checked where it runs, also when it prints nothing of its items. Without
/// an item nothing of it is asked.
#[test]
fn what_a_loop_prints_is_checked_where_it_runs() -> eyre::Result<()> {
    for (name, template) in LOOP_OUTPUT_TEMPLATES {
        check_chart(
            name,
            &[("a.yaml", template)],
            &json!({"names": [], "zones": ["north"], "nodeSelector": {}}),
            &[
                ("defaults", json!({}), true),
                (
                    "one name",
                    json!({"names": ["a"], "nodeSelector": {"disk": "ssd"}}),
                    true,
                ),
                (
                    "one name, a list for a map",
                    json!({"names": ["a"], "nodeSelector": ["ssd"]}),
                    false,
                ),
                (
                    "two names, a number for a text",
                    json!({"names": ["a", "b"], "nodeSelector": {"disk": 1}}),
                    false,
                ),
                (
                    "no name, a list for a map",
                    json!({"nodeSelector": ["ssd"]}),
                    true,
                ),
                (
                    "no name, a text for a map",
                    json!({"names": null, "nodeSelector": "ssd"}),
                    true,
                ),
                (
                    "no zone, a list for a map",
                    json!({"names": ["a"], "zones": [], "nodeSelector": ["ssd"]}),
                    name.contains("inside"),
                ),
            ],
        )?;
    }
    Ok(())
}

/// Helm refuses some members of the included loop, and which ones depends on their keys. The
/// workload still answers for its own fields: a list printed at the column of its key has to be one.
#[test]
fn a_file_answers_for_its_fields_beside_an_included_loop() -> eyre::Result<()> {
    let workload = indoc! {r#"
        apiVersion: apps/v1
        kind: StatefulSet
        metadata: {name: demo}
        spec:
          serviceName: demo
          selector: {matchLabels: {app: demo}}
          template:
            metadata:
              labels: {app: demo}
              annotations:
                seed: x
                {{- if .Values.secrets }}
                hash: {{ include (print .Template.BasePath "/secrets.yaml") . | sha256sum | trunc 63 }}
                {{- end }}
            spec:
              {{- with .Values.tolerations }}
              tolerations:
        {{ toYaml . | indent 6 }}
              {{- end }}
              containers: [{name: c, image: nginx}]
    "#};
    let secrets = |range: &str, file: &str, text: &str| {
        formatdoc! {r#"
            {{{{- if .Values.secrets }}}}
            {{{{- {range} }}}}
            ---
            apiVersion: v1
            kind: Secret
            metadata:
              name: {{{{ printf "x-%s" .name | quote }}}}
            data:
            {{{{- range $key, $value := .value }}}}
              {{{{- if hasSuffix "file" $key }}}}
              {{{{ $key }}}}: {{{{ {file} | quote }}}}
              {{{{- else }}}}
              {{{{ $key }}}}: {{{{ {text} | quote }}}}
              {{{{- end }}}}
            {{{{- end }}}}
            {{{{- end }}}}
            {{{{- end }}}}
        "#}
    };
    let some = json!([{"name": "a", "value": {"k": "v"}}]);
    let cases = [
        ("defaults", json!({}), true),
        ("a text", json!({"tolerations": "text"}), false),
        ("secrets", json!({"secrets": some}), true),
        (
            "secrets and a text",
            json!({"secrets": some, "tolerations": "text"}),
            false,
        ),
        (
            "secrets and a list",
            json!({"secrets": some, "tolerations": [{"key": "a", "operator": "Exists"}]}),
            true,
        ),
    ];
    for (label, secrets) in [
        (
            "one variable",
            secrets(
                "range .Values.secrets",
                "$.Files.Get $value | b64enc",
                "$value | b64enc",
            ),
        ),
        (
            "two variables",
            secrets(
                "range $index, $secret := .Values.secrets",
                "$.Files.Get $value",
                "$value",
            ),
        ),
    ] {
        check_chart(
            label,
            &[("workload.yaml", workload), ("secrets.yaml", &secrets)],
            &json!({"secrets": [], "tolerations": []}),
            &cases,
        )?;
    }
    Ok(())
}

/// A key test speaks about one round of a map loop, not every round: a later sorted key can
/// restore valid plain or double-quoted text on the same line.
fn check_map_key_loop_recovery() -> eyre::Result<()> {
    let empty_items = json!({"items": {}});
    for (label, test, items) in [
        (
            "plain map key eq",
            r#"eq $k "good""#,
            json!({"good": 1, "other": 2}),
        ),
        (
            "plain map key prefix",
            r#"hasPrefix "a" $k"#,
            json!({"alpha": 1, "zeta": 2}),
        ),
    ] {
        let chart = formatdoc! {r"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: x
            data:
              a: foo:{{{{ range $k, $v := .Values.items }}}}{{{{ if {test} }}}}bar:{{{{ else }}}}ok{{{{ end }}}}{{{{ else }}}}ok{{{{ end }}}} end
        "};
        check_law(
            label,
            &chart,
            &empty_items,
            &[
                ("defaults".to_owned(), json!({}), true),
                (
                    "later key restores".to_owned(),
                    json!({"items": items}),
                    true,
                ),
            ],
        )?;
    }
    for (label, test, items) in [
        (
            "quoted map key eq",
            r#"eq $k "good""#,
            json!({"good": 1, "other": 2}),
        ),
        (
            "quoted map key ne",
            r#"ne $k "zeta""#,
            json!({"alpha": 1, "zeta": 2}),
        ),
        (
            "quoted map key prefix",
            r#"hasPrefix "a" $k"#,
            json!({"alpha": 1, "zeta": 2}),
        ),
        (
            "quoted map key match",
            r#"regexMatch "^a" $k"#,
            json!({"alpha": 1, "zeta": 2}),
        ),
    ] {
        let chart = formatdoc! {r#"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: x
            data:
              a: "\{{{{ range $k, $v := .Values.items }}}}{{{{ if {test} }}}}n\{{{{ else }}}}n{{{{ end }}}}{{{{ else }}}}n{{{{ end }}}}"
        "#};
        check_law(
            label,
            &chart,
            &empty_items,
            &[
                ("defaults".to_owned(), json!({}), true),
                (
                    "later key restores".to_owned(),
                    json!({"items": items}),
                    true,
                ),
            ],
        )?;
    }
    Ok(())
}

/// A key test inside an inline or multi-line map loop must not erase checks on later fields or
/// earlier text on the same line when the map uses defaults, is empty, or is null.
fn check_map_key_loop_checks_kept(argument: &dyn Fn(&str) -> String) -> eyre::Result<()> {
    let map_defaults = json!({"items": {"good": 1}, "word": "node"});
    let map_cases = vec![
        ("defaults".to_owned(), json!({}), true),
        (
            "default map bad third".to_owned(),
            json!({"third": "later"}),
            false,
        ),
        (
            "empty map bad third".to_owned(),
            json!({"items": {}, "third": "later"}),
            false,
        ),
        (
            "null map bad third".to_owned(),
            json!({"items": null, "third": "later"}),
            false,
        ),
    ];
    for (label, test) in [
        ("after map loop eq", r#"eq $k "good""#),
        ("after map loop ne", r#"ne $k "bad""#),
        ("after map loop prefix", r#"hasPrefix "good" $k"#),
        ("after map loop match", r#"regexMatch "^good" $k"#),
    ] {
        let line = format!(
            r#""{{{{ range $k, $v := .Values.items }}}}{{{{ if {test} }}}}ok {{{{ else }}}}{{{{ $.Values.word }}}} {{{{ end }}}}{{{{ end }}}}""#
        );
        check_law(label, &argument(&line), &map_defaults, &map_cases)?;
    }
    let multiline_map = pod_with(
        concat!(
            "      env:\n",
            "        {{- range $k, $v := .Values.items }}\n",
            "        - name: {{ $k }}\n",
            "          value: \"{{ if eq $k \"good\" }}ok{{ else }}bad\"{{ end }}\"\n",
            "        {{- end }}\n",
        ),
        "",
    );
    check_law(
        "after multi-line map loop",
        &multiline_map,
        &map_defaults,
        &map_cases,
    )?;

    let same_line_map = indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: x
        data:
          a: "{{ .Values.x }}{{ range $k, $v := .Values.items }}{{ if eq $k "good" }}"\{{ else }}n{{ end }}{{ end }}"
    "#};
    check_law(
        "same line before map loop",
        same_line_map,
        &json!({"x": "ok", "items": {}}),
        &[
            ("defaults".to_owned(), json!({}), true),
            (
                "trailing backslash with empty map".to_owned(),
                json!({"x": "a\\", "items": {}}),
                false,
            ),
        ],
    )?;
    Ok(())
}

#[test]
fn printed_map_keeps_the_supplied_branch_and_the_next_field() -> eyre::Result<()> {
    let template = indoc! {r#"
        {{- define "options" -}}
        {{- $m := dict -}}
        {{- if .Values.f1 }}{{ $_ := set $m "runAsUser" 1000 }}{{ end -}}
        {{- if .Values.f2 }}{{ $_ := set $m "runAsGroup" 1000 }}{{ end -}}
        {{- if .Values.f3 }}{{ $_ := set $m "runAsNonRoot" true }}{{ end -}}
        {{- if .Values.f4 }}{{ $_ := set $m "fsGroup" 1000 }}{{ end -}}
        {{- if .Values.f5 }}{{ $_ := set $m "supplementalGroups" (list 1000) }}{{ end -}}
        {{- if .Values.custom }}{{ toYaml .Values.custom }}{{ else }}{{ toYaml $m }}{{ end -}}
        {{- end -}}
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
        spec:
          securityContext:
            {{- include "options" . | nindent 4 }}
          terminationGracePeriodSeconds: {{ .Values.grace }}
          containers:
            - name: demo
              image: nginx
    "#};
    let defaults = json!({
        "f1": true, "f2": true, "f3": true, "f4": true, "f5": true,
        "custom": {}, "grace": 30
    });
    let cases = [
        ("built", json!({}), true),
        ("supplied", json!({"custom":{"runAsUser":1000}}), true),
        (
            "wrong supplied",
            json!({"custom":{"runAsUser":"bad"}}),
            false,
        ),
        ("wrong next", json!({"grace":"bad"}), false),
        ("fraction", json!({"grace":"1.5"}), false),
        (
            "padded fraction",
            json!({"grace":"1.5000000000000000000"}),
            false,
        ),
        ("zero", json!({"grace":".0"}), true),
        ("positive", json!({"grace":"+.0"}), true),
        ("negative", json!({"grace":"-.0"}), true),
        ("long fraction", json!({"grace":"3.141592653589793"}), false),
        (
            "padded",
            json!({"grace":"0x00000000000000000000000050"}),
            true,
        ),
    ];
    let (have, want) = verdicts(template, &defaults, &cases)?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

/// Executed multi-line `tpl` defaults printed through `nindent` keep later field checks active
/// while still accepting overrides that replace the text or repair a later field with `set`.
/// Expected verdicts verified against Helm 4.3.3 (`-f` and `--set`) with strict Kubernetes 1.29.
#[test]
fn tpl_multiline_default_nindent_keeps_later_fields() -> eyre::Result<()> {
    let template = indoc! {"
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
        spec:
          containers:
            - name: app
              image: nginx
              {{- if .Values.enabled }}
              {{- with .Values.probe }}
              livenessProbe:
                {{- tpl . $ | nindent 8 }}
              {{- end }}
              {{- end }}
              resources:
                {{- toYaml .Values.resources | nindent 8 }}
          terminationGracePeriodSeconds: {{ .Values.grace }}
    "};
    let default_probe = indoc! {r#"
        httpGet:
          path: '{{ tpl (coalesce .Values.altPath .Values.relPath) $ | trimSuffix "/" }}/health'
          port: 8080
        initialDelaySeconds: 5
    "#};
    let defaults = json!({
        "enabled": true,
        "relPath": "/",
        "altPath": "",
        "probe": default_probe,
        "grace": 30,
        "resources": {},
    });
    let plain_probe = indoc! {"
        httpGet:
          path: /ok
          port: 8080
    "};
    let custom_probe = indoc! {"
        tcpSocket:
          port: 8080
    "};
    let set_probe = format!(r#"{{{{ $_ := set .Values "grace" 10 }}}}{plain_probe}"#);
    let cases = [
        ("defaults", json!({}), true),
        ("bad grace", json!({"grace": "oops"}), false),
        ("good grace", json!({"grace": 15}), true),
        ("bad resources", json!({"resources": "oops"}), false),
        ("plain text override", json!({"probe": plain_probe}), true),
        ("prints other value", json!({"altPath": "/api"}), true),
        (
            "prints other value with bad grace",
            json!({"altPath": "/api", "grace": "oops"}),
            false,
        ),
        (
            "set repairs grace",
            json!({"probe": set_probe, "grace": "oops"}),
            true,
        ),
        (
            "nested tpl set repairs grace",
            json!({"altPath": r#"{{ $_ := set .Values "grace" 10 }}/ok"#, "grace": "oops"}),
            true,
        ),
        ("user replaces probe", json!({"probe": custom_probe}), true),
        ("null probe", json!({"probe": Value::Null}), true),
        (
            "null probe with bad grace",
            json!({"probe": Value::Null, "grace": "oops"}),
            false,
        ),
        ("empty probe", json!({"probe": ""}), true),
        (
            "empty probe with bad grace",
            json!({"probe": "", "grace": "oops"}),
            false,
        ),
    ];
    check_chart("probe", &[("pod.yaml", template)], &defaults, &cases)
}

/// A `typeOf == "string"` branch printing a default template through `tpl | nindent | trim` beside
/// a `toYaml` branch keeps document checks on defaults, map overrides, null, and empty strings,
/// while still accepting `set` repairs.
/// Expected verdicts verified against Helm 4.3.3 (`-f` and `--set`) with strict Kubernetes 1.29.
#[test]
fn tpl_or_to_yaml_trimmed_default_keeps_document_checks() -> eyre::Result<()> {
    let helpers = indoc! {r#"{{- define "demo.name" -}}{{ .Values.name }}{{- end -}}"#};
    let template = indoc! {r#"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: demo
        spec:
          replicas: {{ .Values.replicas }}
          selector:
            matchLabels:
              app: demo
          template:
            metadata:
              labels:
                app: demo
            spec:
              {{- if .Values.affinity }}
              affinity:
                {{ $tp := typeOf .Values.affinity }}
                {{- if eq $tp "string" }}
                  {{- tpl .Values.affinity . | nindent 8 | trim }}
                {{- else }}
                  {{- toYaml .Values.affinity | nindent 8 }}
                {{- end }}
              {{- end }}
              containers:
                - name: app
                  image: nginx
                  resources:
                    {{- toYaml .Values.resources | nindent 12 }}
    "#};
    let default_affinity = format!(
        "\n{}",
        indoc! {r#"
            podAntiAffinity:
              requiredDuringSchedulingIgnoredDuringExecution:
                - labelSelector:
                    matchLabels:
                      app: {{ template "demo.name" . }}
                  topologyKey: kubernetes.io/hostname
        "#}
    );
    let defaults = json!({
        "replicas": 1,
        "name": "demo",
        "affinity": default_affinity,
        "resources": {},
    });
    let repair = r#"{{ $_ := set .Values "resources" (dict) }}nodeAffinity: {}"#;
    let map = json!({"nodeAffinity": {}});
    let cases = [
        ("defaults", json!({}), true),
        ("bad replicas", json!({"replicas": "oops"}), false),
        ("good replicas", json!({"replicas": 2}), true),
        ("bad resources", json!({"resources": "oops"}), false),
        ("map affinity", json!({"affinity": map}), true),
        (
            "map bad replicas",
            json!({"affinity": map, "replicas": "oops"}),
            false,
        ),
        (
            "map bad resources",
            json!({"affinity": map, "resources": "oops"}),
            false,
        ),
        ("null affinity", json!({"affinity": Value::Null}), true),
        (
            "null bad replicas",
            json!({"affinity": Value::Null, "replicas": "oops"}),
            false,
        ),
        ("empty affinity", json!({"affinity": ""}), true),
        (
            "empty bad replicas",
            json!({"affinity": "", "replicas": "oops"}),
            false,
        ),
        (
            "custom string",
            json!({"affinity": "nodeAffinity: {}"}),
            true,
        ),
        (
            "set repairs resources",
            json!({"affinity": repair, "resources": "oops"}),
            true,
        ),
    ];
    check_chart(
        "affinity",
        &[("_helpers.tpl", helpers), ("dep.yaml", template)],
        &defaults,
        &cases,
    )
}

/// Passing a silent-loop serialized helper to `tpl` does not split execution across its resolved
/// and unresolved arms, keeping sibling `tpl` checks on the enclosing resource.
#[test]
fn tpl_over_a_silent_loop_serialized_helper_keeps_sibling_checks() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- define "sortedRefs" -}}
        {{- if . -}}
        {{- $secrets := list -}}
        {{- range . -}}
          {{- $secrets = append $secrets .name -}}
        {{- end -}}
        {{- $sortedSecrets := list -}}
        {{- if $secrets -}}
          {{- $sortedSecrets = sortAlpha $secrets -}}
        {{- end -}}
        {{- $sortedRefs := list -}}
        {{- range $sortedSecrets -}}
          {{- $sortedRefs = append $sortedRefs (dict "name" .) -}}
        {{- end -}}
        {{- toYaml $sortedRefs -}}
        {{- end -}}
        {{- end -}}
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
        spec:
          {{- with .Values.localSecrets | default .Values.globalSecrets }}
          imagePullSecrets:
            {{- tpl (include "sortedRefs" .) $ | nindent 4 }}
          {{- end }}
          {{- with .Values.podSecurityContext }}
          securityContext:
            {{- tpl (toYaml .) $ | nindent 4 }}
          {{- end }}
          containers:
            - name: app
              image: nginx
    "#};
    check_chart(
        "tpl over silent-loop serialized helper",
        &[("pod.yaml", source)],
        &json!({
            "localSecrets": [],
            "globalSecrets": [],
            "podSecurityContext": {"runAsNonRoot": true}
        }),
        &[
            ("defaults", json!({}), true),
            (
                "wrong securityContext field type",
                json!({"podSecurityContext": {"runAsNonRoot": "yes"}}),
                false,
            ),
            (
                "one pull secret, valid",
                json!({"localSecrets": [{"name": "reg"}]}),
                true,
            ),
        ],
    )
}

/// A map is run through `tpl`, decoded, and one of its members is printed. The demand on that member
/// belongs to the member in the input, not to the map it came from.
#[test]
fn a_member_of_a_rendered_map_carries_its_own_demand() -> eyre::Result<()> {
    let settings = |port: Value, nested: Value, label: Value| {
        let nested = json!({"port": nested});
        json!({"settings": {"port": port, "nested": nested, "labels": {"app": label}}})
    };
    let (port, nested, label) = (json!(80), json!(80), json!("demo"));
    check_fixture_verdicts(
        "rendered-map",
        &[
            ("defaults", json!({}), true, true),
            (
                "other ports",
                settings(json!(81), json!(82), label.clone()),
                true,
                true,
            ),
            (
                "another label",
                settings(port.clone(), nested.clone(), json!("x")),
                true,
                true,
            ),
            (
                "a program for a port",
                settings(json!("{{ 81 }}"), nested.clone(), label.clone()),
                true,
                true,
            ),
            (
                "a word for the first port",
                settings(port.clone(), json!("x"), label.clone()),
                false,
                false,
            ),
            // Open: the text of the first port is unknown to the second one.
            (
                "a word for the second port",
                settings(json!("x"), nested.clone(), label),
                false,
                true,
            ),
            (
                "a number for a label",
                settings(port, nested, json!(1)),
                false,
                false,
            ),
        ],
    )
}

/// Two nested loops may write to the values before a list is run through `tpl`, so the list is a
/// choice. Each branch of the call runs one arm of it and assumes only of that arm that it holds
/// no action, so the checks of the object stay in force.
#[test]
fn a_program_behind_a_choice_keeps_the_checks_of_its_object() -> eyre::Result<()> {
    let source = indoc! {r#"
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
        spec:
          containers:
            - name: app
              image: demo
              env:
                {{- if not .Values.automatic }}
                {{- if .Values.preset }}
                {{- range $outer := .Values.clouds }}
                {{- range $agent := $.Values.agents }}
                {{- $_ := set $.Values "agent" $agent }}
                {{- end }}
                {{- end }}
                {{- end }}
                {{- end }}
                {{- if .Values.env }}
                {{- tpl (toYaml .Values.env) . | nindent 8 }}
                {{- end }}
                - name: LAST
                  value: {{ .Values.last }}
    "#};
    let entry = |value: &str| json!([{"name": "FIRST", "value": value}]);
    let repair = r#"{{ $_ := set .Values "last" "z" }}"#;
    let cases = [
        ("defaults", json!({}), true),
        ("a list", json!({"env": entry("a")}), true),
        ("a word", json!({"env": "word"}), false),
        ("a number", json!({"env": 1.5}), false),
        (
            "a list after the loops",
            json!({"automatic": false, "env": entry("a")}),
            true,
        ),
        (
            "a word after the loops",
            json!({"automatic": false, "env": "word"}),
            false,
        ),
        (
            "a program that prints",
            json!({"env": entry(r#"{{ "a" }}"#)}),
            true,
        ),
        ("a number in the last value", json!({"last": 5}), false),
        (
            "a program that repairs it",
            json!({"last": 5, "env": entry(repair)}),
            true,
        ),
        (
            "a program that repairs it after the loops",
            json!({"automatic": false, "last": 5, "env": entry(repair)}),
            true,
        ),
    ];
    check_chart(
        "a program behind a choice",
        &[("pod.yaml", source)],
        &json!({
            "automatic": true, "preset": true, "clouds": {}, "agents": {},
            "agent": {"enabled": true}, "env": [], "last": "z"
        }),
        &cases,
    )
}

/// A text merged from several maps has more spellings than one call reads. Those it has read keep
/// the checks of the object behind it in force, and a program in any of the maps may still repair
/// that object.
#[test]
fn a_program_with_too_many_spellings_keeps_the_ones_it_read() -> eyre::Result<()> {
    let labels = indoc! {r#"
        {{- define "render" -}}
        {{- $text := typeIs "string" .value | ternary .value (toYaml .value) }}
        {{- if contains "{{" (toJson .value) }}
        {{- tpl $text .context }}
        {{- else }}
        {{- $text }}
        {{- end }}
        {{- end -}}
        {{- $merged := dict }}
        {{- range list .Values.first .Values.second (dict "fixed" "z") }}
        {{- $merged = include "render" (dict "value" . "context" $) | fromYaml | merge $merged }}
        {{- end }}
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
          labels:
            {{- include "render" (dict "value" (toYaml $merged) "context" $) | nindent 4 }}
        spec:
          hostNetwork: {{ .Values.host }}
          containers:
            - name: app
              image: demo
    "#};
    let two_words = indoc! {r#"
        {{- define "settings" -}}
        directory: {{ printf "%s-%s" .Values.name .Values.path }}
        {{- end -}}
        {{- $settings := include "settings" . | fromYaml }}
        {{- $settings = mergeOverwrite $settings (tpl (toYaml .Values.first) . | fromYaml) }}
        {{- $_ := tpl ($settings.directory | toString) $ }}
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
        spec:
          hostNetwork: {{ .Values.host }}
          containers:
            - name: app
              image: demo
    "#};
    let one_word = two_words
        .replace(r#""%s-%s" .Values.name"#, r#""%s""#)
        .replace(
            "(tpl (toYaml .Values.first) . | fromYaml)",
            "(tpl (toYaml .Values.first) . | fromYaml) (toYaml .Values.second | fromYaml)",
        );
    let two_maps = labels.replace(r#" (dict "fixed" "z")"#, "");
    let repair = r#"{{ $_ := set .Values "host" false }}"#;
    let cases = [
        ("defaults", json!({}), true),
        (
            "maps of words",
            json!({"first": {"a": "b"}, "second": {"directory": "d"}}),
            true,
        ),
        ("a word for the host network", json!({"host": "x"}), false),
        (
            "the same beside a map",
            json!({"host": "x", "first": {"a": "b"}}),
            false,
        ),
        (
            "a program in the first map repairs it",
            json!({"host": "x", "first": {"directory": repair}}),
            true,
        ),
    ];
    let second = json!({"host": "x", "second": {"directory": repair}});
    for (label, source, runs_second) in [
        ("two maps", two_maps.as_str(), true),
        ("two maps and a fixed one", labels, true),
        ("two words and a map", two_words, false),
        ("a word and two maps", one_word.as_str(), true),
    ] {
        let mut cases = cases.to_vec();
        cases.push(("a program in the second map", second.clone(), runs_second));
        check_chart(
            label,
            &[("pod.yaml", source)],
            &json!({"first": {}, "second": {}, "host": false, "name": "word", "path": "/data"}),
            &cases,
        )?;
    }
    Ok(())
}

/// The default program stops the render in one branch of the call and reads a key in the other. The
/// key counts as read although the first branch has run the program, whichever branch prints a text
/// that is not known, and with more branches than one call reads.
#[test]
fn a_default_program_names_what_it_reads_in_every_branch() -> eyre::Result<()> {
    let rest = indoc! {r#"
        {{- $out := tpl (include "pick" .) . }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: demo
        data:
          out: {{ $out | quote }}
    "#};
    let known_when_on = indoc! {r#"
        {{- define "pick" -}}
        {{- if .Values.on -}}
        {{ .Values.program }}
        {{- else -}}
        {{ .Values.program }}-{{ .Values.extra }}
        {{- end -}}
        {{- end -}}
    "#};
    let known_when_off = known_when_on.replace("if .Values.on", "if not .Values.on");
    let mut words = String::new();
    for index in 0..8 {
        write!(
            words,
            "{{{{ if .Values.w{index} }}}}a{{{{ else }}}}b{{{{ end }}}}"
        )?;
    }
    let many_when_on = known_when_on.replace("-{{ .Values.extra }}", "").replacen(
        "{{ .Values.program }}",
        &format!("{words}{{{{ .Values.program }}}}"),
        1,
    );
    let program = r#"{{ if .Values.on }}{{ fail "stop" }}{{ else }}{{ .Values.secret }}{{ end }}"#;
    for (label, pick) in [
        ("known when on", known_when_on),
        ("known when off", known_when_off.as_str()),
        ("many when on", many_when_on.as_str()),
    ] {
        check_chart(
            label,
            &[("config.yaml", &format!("{pick}{rest}"))],
            &json!({"on": false, "program": program}),
            &[
                ("defaults", json!({}), true),
                ("the key it reads", json!({"secret": "word"}), true),
                (
                    "a program of the user that reads it",
                    json!({"on": true, "program": "{{ .Values.secret }}", "secret": "word"}),
                    true,
                ),
            ],
        )?;
    }
    Ok(())
}

/// The defaults hold a program inside the map that is printed and run. What it prints is known, so
/// the next field keeps its place wherever that text stays inside its quotes.
#[test]
fn the_field_after_a_printed_map_whose_default_holds_a_program() -> eyre::Result<()> {
    let render = indoc! {r#"
        {{- define "render" -}}
        {{- $value := typeIs "string" .value | ternary .value (.value | toYaml) -}}
        {{- if contains "{{" (toJson .value) -}}
        {{- tpl $value .context -}}
        {{- else -}}
        {{- $value -}}
        {{- end -}}
        {{- end -}}
    "#};
    let direct = "{{- tpl (toYaml .Values.annotations) . | nindent 4 }}";
    let where_needed =
        r#"{{- include "render" (dict "value" .Values.annotations "context" $) | nindent 4 }}"#;
    let own = json!({"port": "{{ .Values.other }}"});
    for (label, annotations) in [
        ("run", direct),
        ("run where it holds a program", where_needed),
    ] {
        let source = formatdoc! {"
            {render}apiVersion: v1
            kind: Service
            metadata:
              name: x
              annotations: {annotations}
            spec:
              ports:
                - name: m
                  port: {{{{ .Values.port }}}}
                  targetPort: metrics
        "};
        check_chart(
            label,
            &[("service.yaml", &source)],
            &json!({
                "port": 80,
                "other": "a",
                "annotations": {"port": "{{ .Values.port }}", "scrape": "true"},
            }),
            &[
                ("defaults", json!({}), true),
                ("port is a text", json!({"port": "8081/tcp"}), false),
                ("port ends in a line break", json!({"port": "80\n"}), true),
                ("a program of its own", json!({"annotations": own}), true),
                (
                    "a program that sets the port",
                    json!({
                        "port": "later",
                        "annotations": {"port": r#"{{ $_ := set .Values "port" 81 }}"#},
                    }),
                    true,
                ),
            ],
        )?;
    }
    Ok(())
}

fn computed_key_set_chart_files() -> [(&'static str, &'static str); 3] {
    let helpers = indoc! {r#"
        {{- define "c3.getVal" -}}
        {{- $parts := splitList "." .key -}}
        {{- $cur := .ctx.Values -}}
        {{- range $parts -}}
          {{- $cur = index $cur . -}}
        {{- end -}}
        {{- printf "%v" (default "" $cur) -}}
        {{- end -}}
        {{- define "c3.pick" -}}
        {{- $k := "auth.password" -}}
        {{- range (list "auth.k0" "auth.k1" "auth.k2" "auth.k3" "auth.k4" "auth.k5" "global.app.secret") -}}
          {{- $v := include "c3.getVal" (dict "key" . "ctx" $.ctx) -}}
          {{- if $v -}}{{- $k = . -}}{{- end -}}
        {{- end -}}
        {{- $k -}}
        {{- end -}}
        {{- define "c3.pw" -}}
        {{- $k := include "c3.pick" (dict "ctx" .) -}}
        {{- $v := include "c3.getVal" (dict "key" $k "ctx" .) -}}
        {{- if $v -}}{{- tpl ($v | toString) . -}}{{- else -}}{{- randAlphaNum 8 -}}{{- end -}}
        {{- end -}}
    "#};
    let config = indoc! {r#"
        {{- if .Values.acl -}}
        {{- $pw := include "c3.pw" . -}}
        {{- $_ := set .Values.global.app "secret" $pw -}}
        {{- end -}}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: cfg
        data:
          ok: "1"
    "#};
    let deployment = indoc! {r#"
        {{- $pw := include "c3.pw" . -}}
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: demo
        spec:
          replicas: {{ .Values.replicas }}
          selector:
            matchLabels:
              app: demo
          template:
            metadata:
              labels:
                app: demo
              annotations:
                pw: {{ $pw | sha256sum }}
            spec:
              containers:
                - name: app
                  image: nginx
    "#};
    [
        ("_helpers.tpl", helpers),
        ("01-config.yaml", config),
        ("02-deployment.yaml", deployment),
    ]
}

/// Conditional `set` of a computed-key password followed by `tpl` keeps later Deployment checks
/// active for defaults, plain passwords, and null values while accepting `set` repairs.
/// Expected verdicts verified against Helm 4.3.3 (`-f` and `--set`) with strict Kubernetes 1.29.
#[test]
fn computed_key_set_then_tpl_keeps_later_field_checks() -> eyre::Result<()> {
    let defaults = json!({
        "acl": false,
        "global": {"app": {"secret": ""}},
        "auth": {"k0": "", "k1": "", "k2": "", "k3": "", "k4": "", "k5": "", "password": ""},
        "replicas": 1,
    });
    let repair = r#"{{ $_ := set .Values "replicas" 2 }}ok"#;
    let cases = [
        ("defaults", json!({}), true),
        ("bad replicas", json!({"replicas": "oops"}), false),
        ("good replicas", json!({"replicas": 3}), true),
        (
            "acl plain",
            json!({"acl": true, "auth": {"password": "plain"}}),
            true,
        ),
        (
            "acl bad",
            json!({"acl": true, "auth": {"password": "plain"}, "replicas": "oops"}),
            false,
        ),
        (
            "null pw",
            json!({"auth": {"password": Value::Null}, "global": {"app": {"secret": Value::Null}}}),
            true,
        ),
        (
            "null bad",
            json!({"auth": {"password": Value::Null}, "global": {"app": {"secret": Value::Null}}, "replicas": "oops"}),
            false,
        ),
        (
            "auth repair",
            json!({"auth": {"password": repair}, "replicas": "oops"}),
            true,
        ),
        (
            "global repair",
            json!({"global": {"app": {"secret": repair}}, "replicas": "oops"}),
            true,
        ),
        (
            "acl repair",
            json!({"acl": true, "auth": {"password": repair}, "replicas": "oops"}),
            true,
        ),
    ];
    let files = computed_key_set_chart_files();
    check_chart("computed key", &files, &defaults, &cases)
}

#[test]
fn a_skipped_write_leaves_every_computed_key_absent() -> eyre::Result<()> {
    for test in [
        "not (hasKey $m .Values.key)",
        r#"eq (get $m .Values.key) """#,
        "eq (index $m .Values.key) nil",
    ] {
        let pod = indoc! {r#"
            {{- $m := dict -}}
            {{- if .Values.put }}{{ $_ := set $m .Values.write "busy" }}{{ end }}
            apiVersion: v1
            kind: Pod
            metadata: {name: demo}
            spec:
              containers: [{name: app, image: demo}]
              {{- if TEST }}
              tolerations: {{ toJson .Values.tol }}
              {{- end }}
        "#}
        .replace("TEST", test);
        check_chart(
            test,
            &[("pod.yaml", &pod)],
            &json!({"key": "alpha", "write": "alpha", "tol": [], "put": false}),
            &[
                ("empty", json!({}), true),
                ("skipped", json!({"tol": 1.5}), false),
                ("written", json!({"put": true, "tol": 1.5}), true),
            ],
        )?;
    }
    Ok(())
}

#[test]
fn repeated_template_reads_see_the_previous_cache_write() -> eyre::Result<()> {
    let helper = indoc! {r#"
        {{- define "get.pw" -}}
        {{- if or .Values.auth.enabled .Values.global.auth.password -}}
        {{- $pw := .Values.global.auth.password | default .Values.auth.password -}}
        {{- if $pw -}}
          {{- $pw = tpl ($pw | toString) . -}}
        {{- else -}}
          {{- $sec := (lookup "v1" "Secret" .Release.Namespace "auth").data -}}
          {{- if and $sec (hasKey $sec "pw") -}}
            {{- $pw = index $sec "pw" | b64dec -}}
          {{- else -}}
            {{- $pw = randAlphaNum 8 -}}
          {{- end -}}
        {{- end -}}
        {{- $_ := set .Values.global.auth "password" $pw -}}
        {{- printf "%s" $pw -}}
        {{- end -}}
        {{- end -}}
    "#};
    let template = indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: secret
        data:
          a: {{ include "get.pw" . | quote }}
          {{- if .Values.f1 }}
          b: {{ include "get.pw" . | quote }}
          {{- end }}
          {{- if .Values.f2 }}
          c: {{ include "get.pw" . | quote }}
          {{- end }}
          d: {{ include "get.pw" . | quote }}
    "#};
    let cached =
        |password: Value| json!({"global": {"auth": {"password": password}}, "replicas": "abc"});
    check_chart(
        "successive guarded writes to one slot",
        &[
            ("_helpers.tpl", helper),
            ("z-secret.yaml", template),
            ("a-deployment.yaml", SLOT_CONSUMER),
        ],
        &json!({
            "auth": {"enabled": true, "password": ""}, "global": {"auth": {"password": ""}},
            "f1": true, "f2": false, "replicas": 1,
        }),
        &[
            ("defaults", json!({}), true),
            ("generated", json!({"replicas": "abc"}), false),
            (
                "generated, every branch",
                json!({"f2": true, "replicas": "abc"}),
                false,
            ),
            ("plain", cached(json!("secret")), false),
            ("cached repair", cached(json!(REPAIR_REPLICAS)), true),
            (
                "input repair",
                json!({"auth": {"password": REPAIR_REPLICAS}, "replicas": "abc"}),
                true,
            ),
            (
                "marker between braces",
                cached(json!(r#"{<no value>{ $_ := set .Values "replicas" 1 }}"#)),
                true,
            ),
            (
                "marker across items",
                cached(json!([
                    "{<no",
                    r#"value>{ $_ := set .Values "replicas" 1 }}"#
                ])),
                true,
            ),
        ],
    )
}

#[test]
fn guarded_version_identifies_the_autoscaler_on_the_literal_arm() -> eyre::Result<()> {
    let template = indoc! {r#"
        {{- define "version" -}}
        {{- if .Values.version -}}{{ .Values.version }}{{- else -}}autoscaling/v2{{- end -}}
        {{- end -}}
        apiVersion: {{ include "version" . }}
        kind: HorizontalPodAutoscaler
        metadata: {name: demo}
        spec:
          scaleTargetRef: {apiVersion: apps/v1, kind: Deployment, name: demo}
          maxReplicas: {{ .Values.limit }}
          {{- with .Values.policy }}
          behavior:
            {{- toYaml . | nindent 4 }}
          {{- end }}
    "#};
    check_chart(
        "autoscaler",
        &[("scale.yaml", template)],
        &json!({"version":"","limit":5,"policy":{}}),
        &[
            ("defaults", json!({}), true),
            ("text", json!({"policy":"slow"}), false),
            (
                "sibling",
                json!({"policy":{"scaleDown":{}, "stabilizationWindowSeconds":30}}),
                false,
            ),
            (
                "nested",
                json!({"policy":{"scaleDown":{"stabilizationWindowSeconds":30}}}),
                true,
            ),
            ("count", json!({"limit":"two"}), false),
            ("digits", json!({"limit":"10"}), true),
            (
                "override",
                json!({"version":"autoscaling/v1","limit":8}),
                true,
            ),
        ],
    )
}

/// Either placement of the choice names the same helper body.
#[test]
fn guarded_text_selects_a_name_from_output_or_a_value() -> eyre::Result<()> {
    for name in [
        "{{ if .Values.pick }}checked{{ else }}plain{{ end }}",
        r#"{{ ternary "checked" "plain" .Values.pick }}"#,
    ] {
        let template = indoc! {r#"
            {{- define "name" -}}NAME{{- end -}}
            {{- define "checked" -}}{{ if .Values.nested.flag }}on{{ else }}off{{ end }}{{- end -}}
            {{- define "plain" -}}ok{{- end -}}
            apiVersion: v1
            kind: ConfigMap
            metadata: {name: demo}
            data:
              state: {{ include (include "name" .) . | quote }}
        "#}
        .replace("NAME", name);
        check_chart(
            name,
            &[("cm.yaml", &template)],
            &json!({"pick":false,"nested":{"flag":true}}),
            &[
                ("checked", json!({"pick":true}), true),
                ("bad read", json!({"pick":true,"nested":"bad"}), false),
                ("no read", json!({"nested":"bad"}), true),
            ],
        )?;
    }
    Ok(())
}

#[test]
fn guarded_text_reads_a_version_with_two_independent_parts() -> eyre::Result<()> {
    for version in [
        r"{{ if .Values.use }}2{{ else }}{{ .Values.tag }}{{ end }}.{{ if .Values.gate }}0{{ else }}10{{ end }}.0",
        r#"{{ ternary "2" .Values.tag .Values.use }}.{{ ternary "0" "10" .Values.gate }}.0"#,
    ] {
        for test in [
            r#"eq $s "2.0.0""#,
            "eq (len $s) 5",
            r#"regexMatch "^2" $s"#,
            r#"semverCompare ">=2.0.0" $s"#,
        ] {
            let source = indoc! {r#"
                {{- define "version" -}}VERSION{{- end -}}
                {{- $s := include "version" . -}}
                apiVersion: v1
                kind: ConfigMap
                metadata: {name: demo}
                {{- if TEST }}
                immutable: {{ .Values.flag.check }}
                {{- end }}
            "#}
            .replace("VERSION", version)
            .replace("TEST", test);
            check_chart(
                test,
                &[("cm.yaml", &source)],
                &json!({"use":true,"tag":"1","gate":true,"flag":{"check":true}}),
                &[
                    ("read", json!({}), true),
                    ("bad receiver", json!({"flag":"bad"}), false),
                    (
                        "skipped",
                        json!({"use":false,"gate":false,"flag":"bad"}),
                        true,
                    ),
                ],
            )?;
        }
    }
    Ok(())
}

#[test]
fn guarded_text_keeps_an_invalid_literal_prefix_on_the_selected_path() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- define "image" -}}
        {{- $repo := .Values.repo -}}
        {{- if .Values.mirror -}}{{- $repo = .Values.mirror -}}{{- end -}}
        {{- printf "%s:%s" $repo (.Values.tag | default "stable") -}}
        {{- end -}}
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          containers:
            - name: app
              image: {{ include "image" .EDIT }}
    "#};
    for edit in ["", " | trim"] {
        let source = source.replace("EDIT", edit);
        check_chart(
            edit,
            &[("pod.yaml", &source)],
            &json!({"repo":"demo","mirror":"","tag":""}),
            &[
                ("plain", json!({}), true),
                ("empty list", json!({"repo":[]}), false),
                ("erased", json!({"repo":null}), false),
                ("unused", json!({"repo":[],"mirror":"demo"}), true),
            ],
        )?;
    }
    Ok(())
}

/// A header can come from a helper that chooses between names.
#[test]
fn a_kind_printed_by_a_helper_is_every_kind_it_prints() -> eyre::Result<()> {
    let template = indoc! {r#"
        {{- define "kind" -}}
        {{- if .Values.perNode -}}DaemonSet{{- else -}}Deployment{{- end -}}
        {{- end -}}
        apiVersion: apps/v1
        kind: {{ include "kind" . }}
        metadata: {name: demo}
        spec:
          selector: {matchLabels: {app: demo}}
          template:
            metadata: {labels: {app: demo}}
            spec:
              terminationGracePeriodSeconds: {{ .Values.grace }}
              containers: [{name: app, image: demo}]
    "#};
    check_chart(
        "kind from a helper",
        &[("workload.yaml", template)],
        &json!({"perNode": false, "grace": 5}),
        &[
            ("deployment", json!({}), true),
            ("daemon set", json!({"perNode": true}), true),
            ("deployment, bad grace", json!({"grace": true}), false),
            (
                "daemon set, bad grace",
                json!({"perNode": true, "grace": true}),
                false,
            ),
        ],
    )
}

#[test]
fn joining_repeated_words_keeps_their_single_choice() -> eyre::Result<()> {
    let template = indoc! {r#"
        {{- $x := ternary "a" "b" .Values.flip -}}
        {{- if eq (join "," (list $x $x $x $x $x $x $x)) "a,a,a,a,a,a,a" }}{{ fail "a" }}{{ end }}
        apiVersion: v1
        kind: ConfigMap
        metadata: {name: demo}
    "#};
    check_chart(
        "join",
        &[("words.yaml", template)],
        &json!({"flip":false}),
        &[
            ("same", json!({}), true),
            ("changed", json!({"flip":true}), false),
        ],
    )
}

#[test]
fn ranging_over_one_item_keeps_both_nine_way_choices() -> eyre::Result<()> {
    fn assignment(prefix: &str, start: usize, end: usize, level: usize) -> String {
        if end == start + 1 {
            return format!(r#"{{{{- $items = list "{prefix}{start}" -}}}}"#);
        }
        let middle = start.midpoint(end);
        format!(
            "{{{{- if .Values.f{level} -}}}}{}{{{{- else -}}}}{}{{{{- end -}}}}",
            assignment(prefix, start, middle, level + 1),
            assignment(prefix, middle, end, level + 1),
        )
    }

    let template = formatdoc! {r#"
        {{{{- $items := list "initial" -}}}}
        {{{{- if .Values.flip -}}}}{}{{{{- else -}}}}{}{{{{- end -}}}}
        {{{{- range $items -}}}}{{{{- if eq . "b0" -}}}}{{{{ fail "b0" }}}}{{{{- end -}}}}{{{{- end }}}}
        apiVersion: v1
        kind: ConfigMap
        metadata: {{name: demo}}
    "#, assignment("a", 0, 9, 0), assignment("b", 0, 9, 0)};
    check_chart(
        "range",
        &[("items.yaml", &template)],
        &json!({"flip":true,"f0":true,"f1":true,"f2":true,"f3":true}),
        &[
            ("first", json!({}), true),
            ("second", json!({"flip":false}), false),
            ("other item", json!({"flip":false,"f1":false}), true),
        ],
    )
}

#[test]
fn joined_argument_text_keeps_the_following_field() -> eyre::Result<()> {
    check_fixture_verdicts(
        "joined-argument-text",
        &[
            ("boolean hostPID", json!({"isolate":false}), true, true),
            ("string hostPID", json!({"isolate":"bad"}), false, false),
        ],
    )
}

#[test]
fn tpl_requires_only_the_selected_program_to_be_read_only() -> eyre::Result<()> {
    check_fixture_verdicts(
        "selected-program",
        &[
            ("defaults", json!({}), true, true),
            ("original word", json!({"pid":"bad"}), false, false),
            (
                "empty merge source",
                json!({"options":{}, "pid":"bad"}),
                false,
                false,
            ),
            (
                "program repairs the field",
                json!({"word":r#"{{ $_ := set .Values "pid" true }}"#, "pid":"bad"}),
                true,
                true,
            ),
        ],
    )
}

#[test]
fn stored_tpl_text_can_change_a_later_read_only_by_running_an_action() -> eyre::Result<()> {
    let bad = |text: &str, fallback: &str| json!({"cache":{"text":text}, "fallback":fallback, "flag":"wrong"});
    let repair = r#"{{ $_ := set .Values "flag" true }}ok"#;
    check_fixture_verdicts(
        "stored-text",
        &[
            ("defaults", json!({}), true, true),
            ("generated", bad("", ""), false, false),
            ("stored", bad("one", ""), false, false),
            ("fallback", bad("", "seed"), false, false),
            ("fallback writes", bad("", repair), true, true),
            (
                "map contains an action",
                json!({"cache":{"text":{"part":repair}}, "flag":"wrong"}),
                true,
                true,
            ),
            (
                "list contains an action",
                json!({"cache":{"text":[repair]}, "flag":"wrong"}),
                true,
                true,
            ),
            (
                "marker deletion exposes an action",
                bad(r#"{<no value>{ $_ := set .Values "flag" true }}ok"#, ""),
                true,
                true,
            ),
            (
                "one action prints another",
                bad(r#"{{ print "{{" }} $_ := set .Values "flag" true }}ok"#, ""),
                true,
                true,
            ),
        ],
    )
}

#[test]
fn tpl_checks_the_assembled_program_across_piece_boundaries() -> eyre::Result<()> {
    let parts = |left: &str, right: &str| json!({"left":left, "right":right, "settings":1.5});
    let action = r#"{ $_ := set .Values "settings" (dict "enabled" true) }}"#;
    check_fixture_verdicts(
        "assembled-text",
        &[
            ("defaults", json!({}), true, true),
            ("plain", parts("safe", "text"), false, false),
            ("split opener", parts("{", action), true, true),
            (
                "split marker",
                parts("{<n", &format!("o value>{action}")),
                true,
                true,
            ),
        ],
    )
}

#[test]
fn tpl_removes_a_marker_split_over_a_choice_before_the_next_field() -> eyre::Result<()> {
    let program = indoc! {r"
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          <no{{ if .Values.flag }} value>{{ else }} value><no value>{{ end }}containers:
          - name: runner
            image: {{ .Values.image | quote }}
          terminationGracePeriodSeconds: {{ .Values.grace }}
    "};
    check_chart(
        "assembled marker",
        &[("pod.yaml", "{{ tpl .Values.body . }}")],
        &json!({"body":program,"image":"example","grace":5,"flag":false}),
        &[
            ("one", json!({"flag":true}), true),
            ("two", json!({}), true),
            ("one wrong", json!({"flag":true,"grace":"many"}), false),
            ("two wrong", json!({"grace":"many"}), false),
        ],
    )
}

#[test]
fn plain_member_after_a_part_that_needs_text_to_print() -> eyre::Result<()> {
    for function in ["regexFind", "mustRegexFind"] {
        let template = formatdoc! {r#"
            {{{{- if {function} .Values.pattern (toString .Values.subject) }}}}
            {{{{- $_ := set .Values "count" 3 }}}}
            {{{{- end }}}}
            apiVersion: apps/v1
            kind: Deployment
            metadata:
              name: example
            spec:
              replicas: {{{{ .Values.count }}}}
              selector:
                matchLabels: {{app: x}}
              template:
                metadata:
                  labels: {{app: x}}
                spec:
                  containers:
                  - name: app
                    image: nginx
        "#};
        let defaults = json!({"pattern": "^go", "subject": "", "count": 3});
        let cases = [
            ("correct", json!({}), true),
            ("wrong type", json!({"count":"8s"}), false),
            ("empty match", json!({"count":"8s","pattern":".*"}), false),
            ("map", json!({"count":{}}), false),
            ("list", json!({"count":[]}), false),
            ("map corrected", json!({"count":{},"subject":"go"}), true),
            ("list corrected", json!({"count":[],"subject":"go"}), true),
            ("digits", json!({"count":"8"}), true),
            ("changed", json!({"count":"8s","subject":"go"}), true),
            ("no match", json!({"count":3,"subject":"wait"}), true),
            (
                "zero as text",
                json!({"count":"8s","pattern":"0","subject":0}),
                true,
            ),
            (
                "false as text",
                json!({"count":"8s","pattern":"false","subject":false}),
                true,
            ),
        ];
        check_chart(function, &[("workload.yaml", &template)], &defaults, &cases)?;
    }
    Ok(())
}

/// A document printed once per round keeps its field checks, also when Helm can stop in a round or
/// a round can be the last.
/// Without a round there is nothing to check.
#[test]
fn a_document_printed_per_round_keeps_its_field_checks() -> eyre::Result<()> {
    let defaults = json!({"copies": 1, "mode": "ok", "stop": false, "tolerations": []});
    let wrong = json!({"key": "a"});
    let right = json!([{"key": "a", "operator": "Exists"}]);
    for (label, before, behind) in [
        ("plain", "", ""),
        (
            "fails",
            r#"{{- if eq $.Values.mode "bad" }}{{ fail "mode" }}{{ end }}"#,
            "",
        ),
        ("stops", "", "{{- if $.Values.stop }}{{ break }}{{ end }}"),
    ] {
        let template = formatdoc! {r#"
            {{{{- $seen := "" }}}}
            {{{{- range $index := until (int .Values.copies) }}}}
            {before}
            ---
            apiVersion: v1
            kind: Pod
            metadata:
              name: demo-{{{{ $index }}}}
              annotations: {{seen: {{{{ $seen | quote }}}}}}
            spec:
              containers: [{{name: app, image: nginx}}]
              tolerations: {{{{- toYaml $.Values.tolerations | nindent 4 }}}}
            {{{{- $seen = printf "demo-%d" $index }}}}
            {behind}
            {{{{- end }}}}
        "#};
        let cases = [
            ("defaults", json!({}), true),
            ("one", json!({"tolerations": right}), true),
            ("one, wrong", json!({"tolerations": wrong}), false),
            ("two", json!({"copies": 2, "tolerations": right}), true),
            (
                "two, wrong",
                json!({"copies": 2, "tolerations": wrong}),
                false,
            ),
            (
                "last round, wrong",
                json!({"copies": 3, "stop": true, "tolerations": wrong}),
                false,
            ),
            (
                "none, wrong",
                json!({"copies": 0, "tolerations": wrong}),
                true,
            ),
        ];
        check_chart(label, &[("pods.yaml", &template)], &defaults, &cases)?;
    }

    // Only the second round prints the field, so one copy accepts whatever it holds.
    let second = indoc! {r#"
        {{- $seen := "" }}
        {{- range $index := until (int .Values.copies) }}
        ---
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo-{{ $index }}
        spec:
          containers: [{name: app, image: nginx}]
          {{- if $seen }}
          tolerations: {{- toYaml $.Values.tolerations | nindent 4 }}
          {{- end }}
        {{- $seen = printf "demo-%d" $index }}
        {{- end }}
    "#};
    let cases = [
        ("defaults", json!({}), true),
        ("one copy", json!({"tolerations": wrong}), true),
        (
            "two copies",
            json!({"copies": 2, "tolerations": right}),
            true,
        ),
    ];
    check_chart("second round", &[("pods.yaml", second)], &defaults, &cases)
}

/// `regexFind` prints a part of its text, so the checks of the document hold wherever the whole
/// text would keep it readable.
#[test]
fn a_regex_find_prints_a_part_of_its_text() -> eyre::Result<()> {
    let template = indoc! {r#"
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          containers:
            - name: app
              image: nginx
              args:
                {{- range $key, $value := .Values.flags }}
                - --{{ $key | mustRegexFind "^[^_]+" }}={{ $value }}
                {{- end }}
          terminationGracePeriodSeconds: {{ .Values.grace }}
    "#};
    let defaults = json!({"flags": {"verbose": 4, "level_two": "info"}, "grace": 5});
    let cases = [
        ("defaults", json!({}), true),
        ("wrong grace", json!({"grace": "many"}), false),
        ("other flag", json!({"flags": {"quiet": true}}), true),
        (
            "other flag, wrong grace",
            json!({"flags": {"quiet": true}, "grace": "many"}),
            false,
        ),
        ("no match", json!({"flags": {"_tail": 1}}), true),
        (
            "part behind the match",
            json!({"flags": {"a_: b": 1}}),
            true,
        ),
    ];
    check_chart("flags", &[("pod.yaml", template)], &defaults, &cases)
}

/// The default list of a `join` is known text, so `tpl` runs it like any other default program.
#[test]
fn a_joined_default_list_is_a_known_program() -> eyre::Result<()> {
    let template = indoc! {r#"
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          containers:
            - name: app
              image: nginx
              args:
                - --tags={{ tpl (join "," .Values.tags) . }}
          terminationGracePeriodSeconds: {{ .Values.grace }}
    "#};
    let defaults = json!({
        "tags": ["enabled", "{{ .Values.name }}"],
        "name": "demo",
        "grace": 5,
    });
    let writes = r#"{{ $_ := set .Values "grace" 10 }}own"#;
    let cases = [
        ("defaults", json!({}), true),
        ("wrong grace", json!({"grace": "many"}), false),
        ("other name", json!({"name": "other"}), true),
        (
            "other name, wrong grace",
            json!({"name": "other", "grace": "many"}),
            false,
        ),
        ("own tags", json!({"tags": ["a", "b"]}), true),
        ("numbers", json!({"tags": [1, 2]}), true),
        ("no tags", json!({"tags": []}), true),
        (
            "own tags correct the grace",
            json!({"tags": [writes], "grace": "many"}),
            true,
        ),
    ];
    check_chart("tags", &[("pod.yaml", template)], &defaults, &cases)
}

/// `join` over a list that a condition chose prints the list of that condition, whichever function
/// made the list and also where one of the two lists is not known.
#[test]
fn a_choice_between_two_lists_joins_as_the_chosen_one() -> eyre::Result<()> {
    for list in [
        r#"toStrings (list "a" (ternary "z" "b" .Values.on))"#,
        r#"sortAlpha (list "z" (ternary "a" "b" .Values.on))"#,
        r#"splitList "," (ternary "a,z" "a,b" .Values.on)"#,
        r#"sortAlpha (ternary (list "z" "a") (list "b") .Values.on)"#,
        r#"ternary (toStrings (list "a" "z")) .Values.names .Values.on"#,
        r#"reverse (ternary (list "z" "a") .Values.names .Values.on)"#,
        r#"sortAlpha (default (list "k") (ternary (list "z" "a") (list "z" "b") .Values.on))"#,
    ] {
        let template = formatdoc! {r#"
            {{{{- if eq (join "|" ({list})) "a|z" }}}}
            {{{{- fail "both names are taken" }}}}
            {{{{- end }}}}
        "#};
        check_chart(
            list,
            &[("names.yaml", &template)],
            &json!({"on": false, "names": ["n"]}),
            &[
                ("off", json!({}), true),
                ("on", json!({"on": true}), false),
                (
                    "on with other names",
                    json!({"on": true, "names": ["m"]}),
                    false,
                ),
            ],
        )?;
    }
    Ok(())
}

/// A list that `default` or a condition chose is still a list. Go refuses to compare two lists that
/// hold items, and names their kind and type.
#[test]
fn a_list_that_was_chosen_is_still_a_list() -> eyre::Result<()> {
    for (test, off, on) in [
        (
            r#"eq (default (list "k") (list "a")) (list "z")"#,
            false,
            false,
        ),
        (
            r#"and .Values.on (eq (default (list "k") (ternary (list "a") (list "b") .Values.on)) (list "z"))"#,
            true,
            false,
        ),
        (
            r#"eq (kindOf (default (list "k") (ternary (list "a") (list "b" "c") .Values.on))) "slice""#,
            false,
            false,
        ),
        (
            r#"eq (typeOf (default (list "k") (ternary (list "a") (list "b" "c") .Values.on))) "[]string""#,
            true,
            true,
        ),
    ] {
        let template = formatdoc! {r#"
            {{{{- if {test} }}}}
            {{{{- fail "refused" }}}}
            {{{{- end }}}}
        "#};
        check_chart(
            test,
            &[("lists.yaml", &template)],
            &json!({"on": false}),
            &[("off", json!({}), off), ("on", json!({"on": true}), on)],
        )?;
    }
    Ok(())
}

/// `coalesce` returns nil when all of its arguments are empty.
/// A template prints that as `<no value>`, and Helm takes it out of the file again, so the fields
/// behind it keep their checks.
#[test]
fn an_empty_coalesce_costs_no_claim_behind_it() -> eyre::Result<()> {
    let defaults = json!({"registry": "", "shared": "", "image": "nginx", "grace": 5});
    let registry = indoc! {r#"
        {{- define "slash" }}{{ if hasSuffix "/" . }}{{ . }}{{ else }}{{ . }}/{{ end }}{{ end }}
        {{- define "registry" -}}
        {{- $own := .Values.registry -}}
        {{- if ne $own "" }}{{ $own = include "slash" $own }}{{ end -}}
        {{- $shared := "" -}}
        {{- if .Values.shared }}{{ $shared = include "slash" .Values.shared }}{{ end -}}
        {{ coalesce $own $shared "" }}
        {{- end -}}
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          containers:
            - name: app
              image: "{{ printf "%s%s" (include "registry" .) .Values.image }}:v1"
          terminationGracePeriodSeconds: {{ .Values.grace }}
    "#};
    check_chart(
        "registry",
        &[("pod.yaml", registry)],
        &defaults,
        &[
            ("defaults", json!({}), true),
            ("wrong grace", json!({"grace": "many"}), false),
            ("own registry", json!({"registry": "r.io"}), true),
            (
                "own registry, wrong grace",
                json!({"registry": "r.io", "grace": "many"}),
                false,
            ),
            ("shared registry", json!({"shared": "s.io/a"}), true),
            (
                "shared registry, wrong grace",
                json!({"shared": "s.io/a", "grace": "many"}),
                false,
            ),
        ],
    )?;

    let plain = indoc! {r"
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
          annotations:
            note: {{ coalesce .Values.registry .Values.shared }}
        spec:
          containers: [{name: app, image: nginx}]
          terminationGracePeriodSeconds: {{ .Values.grace }}
    "};
    check_chart(
        "plain",
        &[("pod.yaml", plain)],
        &defaults,
        &[
            ("nothing", json!({}), true),
            ("nothing, wrong grace", json!({"grace": "many"}), false),
            ("note", json!({"shared": "text"}), true),
            (
                "note, wrong grace",
                json!({"shared": "text", "grace": "many"}),
                false,
            ),
        ],
    )
}

/// Only a rendered file loses the `<no value>` of a missing value: a decoder reads it as a text, and
/// an edit can cut it.
#[test]
fn a_decoder_and_an_edit_see_a_missing_value() -> eyre::Result<()> {
    let defaults = json!({"registry": "", "shared": "", "image": "nginx", "grace": 5});
    let decoded = indoc! {r#"
        {{- define "note" }}note: {{ coalesce .Values.registry .Values.shared }}{{ end }}
        {{- $decoded := fromYaml (include "note" .) }}
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          containers: [{name: app, image: nginx}]
          terminationGracePeriodSeconds: {{ if $decoded.note }}7{{ else }}{{ .Values.grace }}{{ end }}
    "#};
    check_chart(
        "decoded",
        &[("pod.yaml", decoded)],
        &defaults,
        &[
            ("marker is a text", json!({"grace": "many"}), true),
            ("note", json!({"shared": "text", "grace": "many"}), true),
        ],
    )?;

    let cut = indoc! {r#"
        {{- define "note" }}{{ coalesce .Values.registry .Values.shared }}{{ end }}
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
          annotations:
            note: "{{ include "note" . | trunc 4 }}"
        spec:
          containers: [{name: app, image: nginx}]
          terminationGracePeriodSeconds: {{ .Values.grace }}
    "#};
    check_chart(
        "cut",
        &[("pod.yaml", cut)],
        &defaults,
        &[
            ("marker is cut", json!({}), true),
            ("note", json!({"registry": "longer text"}), true),
        ],
    )
}

/// `urlParse` returns a new map of eight texts, and a printed path or host is a part of the URL.
#[test]
fn a_parsed_url_is_a_map_of_known_texts() -> eyre::Result<()> {
    let probe = indoc! {r#"
        {{- $url := .Values.context | default "" | printf "%s/health" | urlParse }}
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          containers:
            - name: app
              image: nginx
              livenessProbe:
                httpGet:
                  path: {{ get $url "path" }}
                  port: 80
          terminationGracePeriodSeconds: {{ .Values.grace }}
    "#};
    check_chart(
        "probe",
        &[("pod.yaml", probe)],
        &json!({"context": null, "grace": 5}),
        &[
            ("defaults", json!({}), true),
            ("wrong grace", json!({"grace": "many"}), false),
            ("context", json!({"context": "/app"}), true),
            (
                "whole URL",
                json!({"context": "http://example.com:80/app"}),
                true,
            ),
            ("escaped", json!({"context": "/a%20b"}), true),
        ],
    )?;

    let members = indoc! {r"
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
          annotations:
            host: {{ (urlParse .Values.url).host }}
            path: {{ with urlParse .Values.url }}{{ .path }}{{ end }}/health
        spec:
          containers: [{name: app, image: nginx}]
          terminationGracePeriodSeconds: {{ .Values.grace }}
    "};
    check_chart(
        "members",
        &[("pod.yaml", members)],
        &json!({"url": "http://user@example.com:8080/base?q=1#top", "grace": 5}),
        &[
            ("defaults", json!({}), true),
            ("wrong grace", json!({"grace": "many"}), false),
            ("path alone", json!({"url": "/base"}), true),
            (
                "path alone, wrong grace",
                json!({"url": "/base", "grace": "many"}),
                false,
            ),
            ("nothing", json!({"url": ""}), true),
            ("no URL", json!({"url": "http://example.com:port/"}), false),
            ("number", json!({"url": 5}), false),
        ],
    )?;

    let written = indoc! {r#"
        {{- $url := urlParse .Values.url }}
        {{- $_ := set $url "path" 9 }}
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          containers: [{name: app, image: nginx}]
          terminationGracePeriodSeconds: {{ if eq (len $url) 8 }}{{ get $url "path" }}{{ else }}{{ .Values.grace }}{{ end }}
    "#};
    check_chart(
        "written",
        &[("pod.yaml", written)],
        &json!({"url": "/base", "grace": "many"}),
        &[
            ("written path", json!({}), true),
            ("other URL", json!({"url": "http://example.com"}), true),
        ],
    )
}

/// Of an empty text a `regexFind` is empty, so a branch on it is not taken.
#[test]
fn a_find_in_an_empty_text_is_empty() -> eyre::Result<()> {
    let template = indoc! {r#"
        {{- if regexFind "^go" .Values.subject }}{{ $_ := set .Values "grace" 3 }}{{ end }}
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
          annotations: {note: "{{ regexFind "[a-z]+" .Values.subject }}"}
        spec:
          containers: [{name: app, image: nginx}]
          terminationGracePeriodSeconds: {{ .Values.grace }}
    "#};
    check_chart(
        "find",
        &[("pod.yaml", template)],
        &json!({"subject": "", "grace": 5}),
        &[
            ("defaults", json!({}), true),
            ("wrong grace", json!({"grace": "many"}), false),
            (
                "match corrects the grace",
                json!({"subject": "go", "grace": "many"}),
                true,
            ),
            ("match", json!({"subject": "going"}), true),
        ],
    )
}

/// An edit that is not executed still leaves a known text on its line.
#[test]
fn a_known_text_keeps_its_line_through_any_edit() -> eyre::Result<()> {
    let template = indoc! {r#"
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
          annotations:
            note: {{ regexReplaceAll "^ab$|x$" "text" "" }}
        spec:
          containers: [{name: app, image: nginx}]
          terminationGracePeriodSeconds: {{ .Values.grace }}
    "#};
    check_chart(
        "known",
        &[("pod.yaml", template)],
        &json!({"grace": 5}),
        &[
            ("defaults", json!({}), true),
            ("wrong grace", json!({"grace": "many"}), false),
            ("right grace", json!({"grace": 7}), true),
        ],
    )
}

/// Go prints a flag, a number or a text into a helper's text. An edit of that text sees the printed
/// characters, whatever the type was.
#[test]
fn an_edited_text_holds_the_flags_and_numbers_printed_into_it() -> eyre::Result<()> {
    for pieces in [
        r#"regexSplit "\n" (include "arguments" . | trim) -1 | compact"#,
        r#"splitList "\n" (include "arguments" . | lower)"#,
        r#"list (include "arguments" . | replace "\n" " ")"#,
    ] {
        let template = indoc! {r#"
            {{- define "arguments" -}}
            --one={{ .Values.one }}
            {{- range $key, $value := .Values.many }}
            --{{ $key }}={{ $value }}
            {{- end }}
            {{- end -}}
            apiVersion: v1
            kind: Pod
            metadata: {name: demo}
            spec:
              containers:
              - name: app
                image: nginx
                args:
                {{- range PIECES }}
                - "{{ . }}"
                {{- end }}
              {{- with .Values.nodeSelector }}
              nodeSelector:
                {{- toYaml . | nindent 4 }}
              {{- end }}
        "#}
        .replace("PIECES", pieces);
        check_chart(
            pieces,
            &[("pod.yaml", &template)],
            &json!({"nodeSelector": {}, "one": true, "many": {"a": "b"}}),
            &[
                ("defaults", json!({}), true),
                ("flag", json!({"one": false}), true),
                (
                    "flag, a list for a map",
                    json!({"one": false, "nodeSelector": ["ssd"]}),
                    false,
                ),
                ("zero", json!({"one": 0}), true),
                (
                    "zero, a list for a map",
                    json!({"one": 0, "nodeSelector": ["ssd"]}),
                    false,
                ),
                ("large number", json!({"one": 1_000_000}), true),
                (
                    "large number, a list for a map",
                    json!({"one": 1_000_000, "nodeSelector": ["ssd"]}),
                    false,
                ),
                ("fraction", json!({"one": 1.5}), true),
                (
                    "fraction, a list for a map",
                    json!({"one": 1.5, "nodeSelector": ["ssd"]}),
                    false,
                ),
                ("empty text", json!({"one": ""}), true),
                (
                    "empty text, a list for a map",
                    json!({"one": "", "nodeSelector": ["ssd"]}),
                    false,
                ),
                ("no value", json!({"one": null}), true),
                (
                    "no value, a list for a map",
                    json!({"one": null, "nodeSelector": ["ssd"]}),
                    false,
                ),
                ("text", json!({"one": "word"}), true),
                (
                    "text, a list for a map",
                    json!({"one": "word", "nodeSelector": ["ssd"]}),
                    false,
                ),
                (
                    "members of several types",
                    json!({"many": {"flag": false, "number": -3, "large": 12_345_678, "gone": null}}),
                    true,
                ),
                (
                    "members of several types, a list for a map",
                    json!({"many": {"flag": false, "number": -3, "large": 12_345_678, "gone": null}, "nodeSelector": ["ssd"]}),
                    false,
                ),
            ],
        )?;
    }
    Ok(())
}

#[test]
fn an_opener_assembled_across_a_choice_can_still_write() -> eyre::Result<()> {
    let template = indoc! {r#"
        {{- $left := ternary "{" "plain" .Values.run -}}
        {{- $body := printf "%s%s" $left "{ $_ := set .Values \"grace\" 3 }}" -}}
        {{- $_ := tpl $body . -}}
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          containers: [{name: app, image: example}]
          terminationGracePeriodSeconds: {{ .Values.grace }}
    "#};
    check_chart(
        "assembled action",
        &[("pod.yaml", template)],
        &json!({"run":false, "grace":5}),
        &[
            ("plain", json!({}), true),
            ("no write", json!({"grace":"many"}), false),
            ("repair", json!({"run":true,"grace":"many"}), true),
        ],
    )
}

#[test]
fn from_yaml_respects_the_render_boundary_inside_an_include() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- define "doc" -}}
        other: ok
        CONTENT
        {{- end -}}
        {{- $doc := fromYaml (include "doc" .) -}}
        {{- $found := hasKey $doc "KEY" -}}
        {{- if and .Values.check (not $found) }}{{ fail "missing key" }}{{ end }}
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          containers: [{name: app, image: example}]
          terminationGracePeriodSeconds: {{ if $found }}7{{ else }}wrong{{ end }}
    "#};
    for (name, content, key) in [
        (
            "raw include",
            "re<no value>ady: {{ b64enc .Values.word | quote }}",
            "re<no value>ady",
        ),
        (
            "one pass",
            r#"{{ tpl "re<no value>ady: {{ b64enc .Values.word | quote }}" . }}"#,
            "ready",
        ),
        (
            "formed by deletion",
            r#"{{ tpl "re<no<no value> value>ady: {{ b64enc .Values.word | quote }}" . }}"#,
            "re<no value>ady",
        ),
        (
            "split over a choice",
            r#"{{ tpl "re<no{{ if .Values.flag }} value>{{ else }} value><no value>{{ end }}ady: {{ b64enc .Values.word | quote }}" . }}"#,
            "ready",
        ),
    ] {
        let pod = source.replace("CONTENT", content).replace("KEY", key);
        check_chart(
            name,
            &[("pod.yaml", &pod)],
            &json!({"word":"demo", "flag":false, "check":false}),
            &[
                ("defaults", json!({}), true),
                ("present", json!({"check":true}), true),
                (
                    "changed",
                    json!({"check":true, "flag":true, "word":"other"}),
                    true,
                ),
            ],
        )?;
    }
    Ok(())
}

#[test]
fn an_unrendered_include_keeps_the_literal_marker_in_a_key() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- define "doc" -}}
        other: ok
        re<no value>ady: {{ b64enc .Values.word | quote }}
        {{- end -}}
        {{- $doc := fromYaml (include "doc" .) -}}
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          containers: [{name: app, image: example}]
          terminationGracePeriodSeconds: {{ if hasKey $doc "re<no value>ady" }}{{ .Values.grace }}{{ else }}7{{ end }}
    "#};
    check_chart(
        "raw include",
        &[("pod.yaml", source)],
        &json!({"word":"demo", "grace":7}),
        &[
            ("defaults", json!({}), true),
            ("used", json!({"grace":"many"}), false),
            (
                "used after change",
                json!({"word":"other", "grace":"many"}),
                false,
            ),
        ],
    )
}

#[test]
fn a_render_removes_markers_from_nested_keys_and_quoted_values() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- define "inner" -}}BODY{{- end -}}
        {{- $doc := fromYaml (tpl `PROGRAM` .) -}}
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          containers: [{name: app, image: example}]
          {{- if WRONG }}
          hostNetwork: wrong
          {{- end }}
    "#};
    for (body, program, wrong) in [
        (
            r#"re{{ index (dict) "k" }}ady: {{ .Values.flag }}"#,
            r#"{{ include "inner" . }}"#,
            "not $doc.ready",
        ),
        (
            "re<no value>ady: {{ .Values.flag }}",
            r#"{{ include "inner" . }}"#,
            "not $doc.ready",
        ),
        (
            "",
            "a: {{ .Values.x | quote }}",
            r#"eq $doc.a "<no value>""#,
        ),
        (
            "re<no value>ady",
            r#"a: "{{ include "inner" . }}""#,
            r#"eq $doc.a "re<no value>ady""#,
        ),
        (
            "re{{ .Values.x }}ady",
            r#"a: "{{ include "inner" . }}""#,
            r#"eq $doc.a "re<no value>ady""#,
        ),
    ] {
        let pod = source
            .replace("BODY", body)
            .replace("PROGRAM", program)
            .replace("WRONG", wrong);
        check_chart(
            program,
            &[("pod.yaml", &pod)],
            &json!({"flag":true,"x":"ok"}),
            &[
                ("defaults", json!({}), true),
                ("marker", json!({"x":"<no value>"}), true),
            ],
        )?;
    }
    Ok(())
}

#[test]
fn a_rendered_program_keeps_the_decoded_choice() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- define "doc" -}}PROGRAM{{- end -}}
        {{- $doc := fromYaml (tpl (include "doc" .) .) -}}
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          containers: [{name: app, image: example}]
          {{- if $doc.ready }}
          hostNetwork: {{ .Values.first }}
          {{- else }}
          hostNetwork: {{ .Values.second }}
          {{- end }}
    "#};
    for program in [
        "{{ if .Values.pick }}re<no value>ady: true{{ else }}ready: false{{ end }}",
        r#"ready: {{ if .Values.pick }}{{ "{{ print true }}" }}{{ else }}false{{ end }}"#,
        indoc! {"
            ready: {{ if .Values.pick }}true{{ else }}false{{ end }}
            other: {{ b64enc .Values.word | quote }}"},
    ] {
        check_chart(
            program,
            &[("pod.yaml", &source.replace("PROGRAM", program))],
            &json!({"pick":false,"first":false,"second":true,"word":"hello"}),
            &[
                ("unused first", json!({"first":"bad"}), true),
                ("second", json!({"second":"bad"}), false),
                ("unused second", json!({"pick":true,"second":"bad"}), true),
                ("first", json!({"pick":true,"first":"bad"}), false),
            ],
        )?;
    }
    Ok(())
}

#[test]
fn guarded_text_prints_a_shared_string_before_running_it() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- $text := toString .Values.code -}}
        {{- range list "a" "b" "c" "d" "e" -}}
          {{- if index $.Values . -}}
            {{- if index $.Values (print . "x") -}}{{- $text = "first" -}}{{- end -}}
          {{- else -}}
            {{- if index $.Values (print . "y") -}}{{- $text = "second" -}}{{- end -}}
          {{- end -}}
        {{- end -}}
        {{- $_ := set .Values "code" (printf "%s" $text) -}}
        {{- $_ := tpl .Values.code . -}}
        apiVersion: v1
        kind: ConfigMap
        metadata: {name: demo}
        immutable: {{ .Values.flag }}
    "#};
    let repair = r#"{{ $_ := set .Values "flag" true }}"#;
    check_chart(
        "print the selected program",
        &[("cm.yaml", source)],
        &json!({"flag":true,"code":""}),
        &[
            ("empty", json!({}), true),
            ("unchanged", json!({"code":"plain","flag":"bad"}), false),
            ("program", json!({"code":repair,"flag":"bad"}), true),
            ("replaced", json!({"ay":true,"flag":"bad"}), false),
            (
                "overwritten",
                json!({"code":repair,"ay":true,"flag":"bad"}),
                false,
            ),
        ],
    )
}

#[test]
fn guarded_text_decodes_an_array_before_testing_the_enclosing_helper() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- define "resources" -}}
        {{- if .Values.mode.extra -}}{{- toYaml .Values.mode.extra -}}{{- end -}}
        {{- end -}}
        {{- define "needed" -}}
        {{- if not .Values.mode.enabled -}}false{{- else -}}
        {{- $use := true -}}
        {{- range $key, $_ := .Values.files -}}{{- if eq "custom.yaml" $key -}}{{- $use = false -}}{{- end -}}{{- end -}}
        {{- if and $use (eq (len (include "resources" . | fromYamlArray)) 0) (not .Values.mode.manual) -}}{{- $use = false -}}{{- end -}}
        {{- $use -}}
        {{- end -}}
        {{- end -}}
        {{- if or .Values.files .Values.always (eq (include "needed" .) "true") }}
        apiVersion: v1
        kind: ConfigMap
        metadata: {name: demo}
        immutable: {{ .Values.flag }}
        data:
        {{- if .Values.files }}
        {{ toYaml .Values.files | indent 2 }}
        {{- end }}
        {{- end }}
    "#};
    // A decision that is older than the helper sorts below it in the joined guard.
    for before in [
        "",
        "{{- if or .Values.files .Values.always -}}{{- end -}}\n",
    ] {
        check_chart(
            "decode inside a captured condition",
            &[("cm.yaml", &format!("{before}{source}"))],
            &json!({"files":{},"always":true,"flag":true,"mode":{"enabled":true,"extra":[],"manual":false}}),
            &[
                ("present", json!({}), true),
                ("string entry", json!({"files":{"entry":"ok"}}), true),
                ("wrong container", json!({"files":[{}]}), false),
                ("wrong entry", json!({"files":{"entry":true}}), false),
                ("absent", json!({"always":false,"flag":"bad"}), true),
                (
                    "nonempty array",
                    json!({"always":false,"mode":{"extra":[1]}}),
                    true,
                ),
            ],
        )?;
    }
    Ok(())
}

#[test]
fn an_action_free_default_still_renders_its_marker() -> eyre::Result<()> {
    let source = indoc! {r#"
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          containers: [{name: app, image: example}]
          {{- if not (contains "{{" .Values.program) }}
          {{- $doc := fromYaml (tpl .Values.program .) }}
          {{- if $doc.ready }}
          hostNetwork: {{ .Values.tail }}
          {{- end }}
          {{- end }}
    "#};
    check_chart(
        "marker in a guarded default",
        &[("pod.yaml", source)],
        &json!({"program":"re<no value>ady: true","tail":false}),
        &[
            ("defaults", json!({}), true),
            (
                "inactive",
                json!({"program":"ready: false","tail":"bad"}),
                true,
            ),
        ],
    )
}

#[test]
fn a_rendered_plain_hole_is_null_for_a_missing_input() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- define "cfg" -}}
        {{- tpl .Values.cfg . -}}
        {{- end -}}
        {{- $m := fromYaml (include "cfg" .) -}}
        {{- if and $m.port (not (kindIs "float64" $m.port)) }}{{ fail "port must be number" }}{{ end }}
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
        spec:
          containers:
            - name: app
              image: nginx
              {{- if $m.port }}
              ports:
                - containerPort: {{ $m.port }}
              {{- end }}
    "#};
    check_chart(
        "a rendered plain hole is null for a missing input",
        &[("pod.yaml", source)],
        &json!({"cfg":"port: {{ .Values.port }}\nname: {{ .Values.name }}\n","port":null,"name":"app"}),
        &[("0", json!({}), true), ("1", json!({"port":8080}), true)],
    )
}

#[test]
fn a_rendered_quoted_hole_is_empty_for_a_missing_input() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- define "cfg" -}}
        {{- tpl .Values.cfg . -}}
        {{- end -}}
        {{- $m := fromYaml (include "cfg" .) -}}
        {{- if $m.disabled }}{{ fail "disabled" }}{{ end }}
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
        spec:
          containers:
            - name: app
              image: nginx
    "#};
    check_chart(
        "a rendered quoted hole is empty for a missing input",
        &[("pod.yaml", source)],
        &json!({"cfg":"disabled: \"{{ .Values.disabled }}\"\nname: \"{{ .Values.name }}\"\n","disabled":null,"name":"app"}),
        &[("0", json!({}), true), ("1", json!({"disabled":""}), true)],
    )
}

#[test]
fn an_action_free_program_removes_the_nil_marker() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- define "raw" -}}
        port: {{ .Values.port }}
        name: {{ b64enc .Values.name }}
        {{- end -}}
        {{- define "cfg" -}}
        {{- tpl (include "raw" .) . -}}
        {{- end -}}
        {{- if not (contains "{{" (toString .Values.port)) -}}
        {{- $m := fromYaml (include "cfg" .) -}}
        {{- if and $m.port (not (kindIs "float64" $m.port)) }}{{ fail "port must be number" }}{{ end }}
        {{- end -}}
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
        spec:
          containers:
            - name: app
              image: nginx
    "#};
    check_chart(
        "an action free program removes the nil marker",
        &[("pod.yaml", source)],
        &json!({"port":null,"name":"app"}),
        &[("0", json!({}), true), ("1", json!({"port":8080}), true)],
    )
}

#[test]
fn a_selected_block_payload_keeps_the_following_field() -> eyre::Result<()> {
    let source = indoc! {r"
        {{- $cfg := .Values.first -}}
        {{- if .Values.useSecond -}}
          {{- $cfg = .Values.second -}}
        {{- end -}}
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
          annotations:
            cfg: |
              {{- toYaml $cfg | nindent 6 }}
        spec:
          containers:
            - name: app
              image: nginx
          terminationGracePeriodSeconds: {{ .Values.grace }}
    "};
    check_chart(
        "a selected block payload keeps the following field",
        &[("pod.yaml", source)],
        &json!({"first":{"a":1},"second":{"b":2},"useSecond":false,"grace":10}),
        &[
            ("0", json!({}), true),
            ("1", json!({"useSecond":true}), true),
            ("2", json!({"grace":"wrong"}), false),
            ("3", json!({"useSecond":true,"grace":"wrong"}), false),
        ],
    )
}

#[test]
fn a_selected_quoted_payload_keeps_the_following_field() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- $v := .Values.first -}}
        {{- if .Values.useSecond -}}
          {{- $v = .Values.second -}}
        {{- end -}}
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
          annotations:
            val: "{{ toYaml $v }}"
        spec:
          containers:
            - name: app
              image: nginx
          terminationGracePeriodSeconds: {{ .Values.grace }}
    "#};
    check_chart(
        "a selected quoted payload keeps the following field",
        &[("pod.yaml", source)],
        &json!({"first":true,"second":false,"useSecond":false,"grace":10}),
        &[
            ("0", json!({}), true),
            ("1", json!({"useSecond":true}), true),
            ("2", json!({"grace":"wrong"}), false),
            ("3", json!({"useSecond":true,"grace":"wrong"}), false),
        ],
    )
}

#[test]
fn a_selected_append_keeps_its_entries_and_the_following_field() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- $env := .Values.baseEnv -}}
        {{- if .Values.addExtra -}}
          {{- $env = append $env .Values.extraEnv -}}
        {{- end -}}
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
        spec:
          containers:
            - name: app
              image: nginx
              env:
                - name: BASE
                  value: "0"
                {{- toYaml $env | nindent 8 }}
          terminationGracePeriodSeconds: {{ .Values.grace }}
    "#};
    check_chart(
        "a selected append keeps its entries and the following field",
        &[("pod.yaml", source)],
        &json!({"baseEnv":[{"name":"INIT","value":"1"}],"addExtra":false,"extraEnv":{"name":"A","value":"1"},"grace":10}),
        &[
            ("0", json!({}), true),
            ("1", json!({"addExtra":true}), true),
            ("2", json!({"addExtra":true,"extraEnv":"wrong"}), false),
            ("3", json!({"addExtra":true,"extraEnv":{"badKey":1}}), false),
            ("4", json!({"addExtra":true,"baseEnv":["wrong"]}), false),
            ("5", json!({"addExtra":true,"grace":"wrong"}), false),
            ("6", json!({"extraEnv":"wrong"}), true),
        ],
    )
}

#[test]
fn a_selected_serialized_map_decodes_under_the_original_guard() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- $d := dict "grace" .Values.first -}}
        {{- if .Values.useSecond -}}
          {{- $d = dict "grace" .Values.second -}}
        {{- end -}}
        {{- $m := fromYaml (toYaml $d) -}}
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
        spec:
          containers:
            - name: app
              image: nginx
          terminationGracePeriodSeconds: {{ $m.grace }}
    "#};
    check_chart(
        "a selected serialized map decodes under the original guard",
        &[("pod.yaml", source)],
        &json!({"first":10,"second":20,"useSecond":false}),
        &[
            ("0", json!({}), true),
            ("1", json!({"second":"wrong"}), true),
            ("2", json!({"first":"wrong"}), false),
            ("3", json!({"useSecond":true,"second":"wrong"}), false),
        ],
    )
}

#[test]
fn trimmed_serializers_keep_fields_and_continuation_columns() -> eyre::Result<()> {
    let source = indoc! {r"
        apiVersion: v1
        kind: Pod
        metadata:
          name: x
        spec:
          containers:
            - name: c
              image: nginx
              securityContext:
                PAYLOAD
          hostNetwork: {{ .Values.tail }}
    "};
    let defaults = json!({"sc":{},"tail":false});
    let cases = &[
        ("defaults", json!({}), true),
        ("valid field", json!({"sc":{"runAsNonRoot":true}}), true),
        ("nil", json!({"sc":null}), true),
        ("bad field", json!({"sc":{"runAsNonRoot":"yes"}}), false),
        ("bad sibling", json!({"tail":"bad"}), false),
        ("null after trim", json!({"sc":"null\u{a0}"}), true),
        (
            "boolean after trim",
            json!({"sc":{"runAsNonRoot":"true\u{a0}"}}),
            true,
        ),
        (
            "key after trim",
            json!({"sc":{"\u{a0}runAsNonRoot":true}}),
            true,
        ),
        (
            "interior space",
            json!({"sc":{"seLinuxOptions":{"type":"some\u{a0}thing"}},"tail":"bad"}),
            false,
        ),
        (
            "trailing blank line",
            json!({"sc":{"seLinuxOptions":{"type":"foo\n\n"}},"tail":"bad"}),
            false,
        ),
    ];
    for form in [
        "{{- toYaml .Values.sc | trim | nindent 8 }}",
        "{{ toYaml .Values.sc | nindent 8 | trim }}",
        "{{- tpl (toYaml .Values.sc | trim) . | nindent 8 }}",
        "{{ tpl (.Values.sc | toYaml) . | indent 8 | trim }}",
    ] {
        check_chart(
            form,
            &[("pod.yaml", &source.replace("PAYLOAD", form))],
            &defaults,
            cases,
        )?;
    }
    Ok(())
}

#[test]
fn a_trimmed_optional_helper_uses_the_selected_whole_text() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- define "payload" }}
        {{- with .Values.sc }}
        {{ toYaml . }}
        {{- end }}
        {{- end }}
        apiVersion: v1
        kind: Pod
        metadata:
          name: x
        spec:
          containers:
            - name: c
              image: nginx
              {{- with include "payload" . | trim }}
              securityContext:
                {{- . | nindent 8 }}
              {{- end }}
          hostNetwork: {{ .Values.tail }}
    "#};
    check_chart(
        "a trimmed optional helper uses the selected whole text",
        &[("manifest.yaml", source)],
        &json!({"sc":{},"tail":false}),
        &[
            ("defaults", json!({}), true),
            ("valid field", json!({"sc":{"runAsNonRoot":true}}), true),
            ("bad field", json!({"sc":{"runAsNonRoot":"yes"}}), false),
            ("bad sibling", json!({"tail":"bad"}), false),
            ("empty after trim", json!({"sc":"\u{a0}"}), true),
            (
                "trimmed key",
                json!({"sc":{"\u{a0}runAsNonRoot":true}}),
                true,
            ),
        ],
    )
}

#[test]
fn an_untrimmed_optional_helper_keeps_the_next_field() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- define "payload" }}
        {{- with .Values.sc }}
        {{ toYaml . }}
        {{- end }}
        {{- end }}
        apiVersion: v1
        kind: Pod
        metadata:
          name: x
        spec:
          containers:
            - name: c
              image: nginx
              {{- with include "payload" .  }}
              securityContext:
                {{- . | nindent 8 }}
              {{- end }}
          hostNetwork: {{ .Values.tail }}
    "#};
    check_chart(
        "an untrimmed optional helper keeps the next field",
        &[("manifest.yaml", source)],
        &json!({"sc":{},"tail":false}),
        &[
            ("defaults", json!({}), true),
            ("valid field", json!({"sc":{"runAsNonRoot":true}}), true),
            ("bad sibling", json!({"tail":"bad"}), false),
        ],
    )
}

#[test]
fn trimmed_helper_keeps_the_serialized_arm_beside_raw_text() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- define "render" -}}
        {{- $v := typeIs "string" .value | ternary .value (.value | toYaml) }}
        {{- if contains "{{" (toJson .value) }}
          {{- tpl $v .context }}
        {{- else }}
          {{- $v }}
        {{- end }}
        {{- end -}}
        apiVersion: v1
        kind: Pod
        metadata:
          name: x
        spec:
          containers:
            - name: c
              image: nginx
              {{- if .Values.sc }}
              securityContext:
                {{- include "render" (dict "value" .Values.sc "context" $) | trim | nindent 8 }}
              {{- end }}
          hostNetwork: {{ .Values.tail }}
    "#};
    check_chart(
        "trimmed helper keeps the serialized arm beside raw text",
        &[("manifest.yaml", source)],
        &json!({"sc":{},"tail":false}),
        &[
            ("defaults", json!({}), true),
            ("valid field", json!({"sc":{"runAsNonRoot":true}}), true),
            ("bad field", json!({"sc":{"runAsNonRoot":"yes"}}), false),
            ("bad sibling", json!({"tail":"bad"}), false),
        ],
    )
}

/// `fail` aborts whatever its message says: a message that names every key it found, in any
/// combination, leaves the condition of the `fail` as it is.
#[test]
fn a_fail_whose_message_lists_what_it_found() -> eyre::Result<()> {
    let template = indoc! {r#"
        {{- $found := list -}}
        {{- if has .Values.driver.kind (list "ebpf" "gvisor") -}}
          {{- $found = append $found (printf "driver.kind=%s" .Values.driver.kind) -}}
        {{- end -}}
        {{- range $key := list "ebpf" "gvisor" -}}
          {{- if hasKey $.Values.driver $key -}}
            {{- $found = append $found (printf "driver.%s" $key) -}}
          {{- end -}}
        {{- end -}}
        {{- range $key := list "grpc" "grpc_output" -}}
          {{- if hasKey $.Values.falco $key -}}
            {{- $found = append $found (printf "falco.%s" $key) -}}
          {{- end -}}
        {{- end -}}
        {{- if gt (len $found) 0 -}}
          {{- fail (printf "no longer supported: %s" (join ", " $found)) -}}
        {{- end -}}
        apiVersion: v1
        kind: ConfigMap
        metadata: {name: demo}
    "#};
    let defaults = json!({"driver": {"kind": "auto"}, "falco": {"log": true}});
    let cases = [
        ("nothing removed", json!({}), true),
        ("another key", json!({"driver": {"other": {}}}), true),
        ("another kind", json!({"driver": {"kind": "kmod"}}), true),
        ("kind", json!({"driver": {"kind": "ebpf"}}), false),
        ("first key", json!({"driver": {"ebpf": {}}}), false),
        ("second key", json!({"driver": {"gvisor": {}}}), false),
        ("third key", json!({"falco": {"grpc": false}}), false),
        ("fourth key", json!({"falco": {"grpc_output": {}}}), false),
        (
            "all of them",
            json!({
                "driver": {"kind": "gvisor", "ebpf": {}, "gvisor": {}},
                "falco": {"grpc": false, "grpc_output": {}}
            }),
            false,
        ),
    ]
    .map(|(name, values, helm)| (name.to_owned(), values, helm));
    check_law("a list of removed keys", template, &defaults, &cases)
}

/// A quoted field of a member is one closed text, or nothing where the member has none. Either way
/// the fields behind the loop keep their place.
#[test]
fn the_field_after_a_loop_that_prints_quoted_fields() -> eyre::Result<()> {
    for printed in [
        "value: {{ .text | quote }}",
        r#"value: {{ .text | default "x" | quote }}"#,
        "{{ if .text }}value: {{ .text | quote }}{{ end }}",
    ] {
        let template = formatdoc! {"
            apiVersion: v1
            kind: Pod
            metadata: {{name: x}}
            spec:
              containers:
              - name: c
                image: nginx
                env:
                {{{{- range .Values.env }}}}
                - name: A
                  {printed}
                {{{{- end }}}}
              terminationGracePeriodSeconds: {{{{ .Values.grace }}}}
        "};
        let mut cases = vec![
            ("no member".to_owned(), json!({}), true),
            (
                "no member, wrong field".to_owned(),
                json!({"grace": "later"}),
                false,
            ),
        ];
        for (label, env) in [
            ("a text", json!([{"text": "a"}])),
            ("no text", json!([{}])),
            ("null", json!([{"text": null}, {"text": "a"}])),
            (
                "a number and a list",
                json!([{"text": 5}, {"text": ["a: b"]}]),
            ),
            ("indicators", json!([{"text": "a: b"}, {"text": "\"x\" #"}])),
            ("lines", json!([{"text": "a\nb: c"}, {"text": "---"}])),
        ] {
            cases.push((label.to_owned(), json!({"env": env}), true));
            cases.push((
                format!("{label}, wrong field"),
                json!({"env": env, "grace": "later"}),
                false,
            ));
        }
        check_chart(
            printed,
            &[("pod.yaml", &template)],
            &json!({"env": [], "grace": 5}),
            &cases,
        )?;
    }
    Ok(())
}

#[test]
fn trim_can_expose_an_opening_quote() -> eyre::Result<()> {
    let source = indoc! {r#"
        apiVersion: v1
        kind: Pod
        metadata:
          name: x
        spec:
          nodeName:
        {{- toYaml .Values.sc | trim | nindent 4 }}
          hostNetwork: {{ .Values.tail }}
          serviceAccountName: foo"
          containers:
            - name: c
              image: nginx
    "#};
    check_chart(
        "trim can expose an opening quote",
        &[("manifest.yaml", source)],
        &json!({"sc":"node-a","tail":false}),
        &[
            ("defaults", json!({}), true),
            ("bad sibling", json!({"tail":"bad"}), false),
            ("open scalar", json!({"sc":"\u{a0}\"","tail":"bad"}), true),
        ],
    )
}

#[test]
fn trim_can_expose_an_explicit_key() -> eyre::Result<()> {
    let source = indoc! {r"
        apiVersion: v1
        kind: Pod
        metadata:
          name: x
          annotations:
        {{- toYaml .Values.sc | trim | nindent 4 }}
            b: {{ .Values.tail }}
            c: x'
        spec:
          containers:
            - name: c
              image: nginx
    "};
    check_chart(
        "trim can expose an explicit key",
        &[("manifest.yaml", source)],
        &json!({"sc":{"a":"ok"},"tail":"ok"}),
        &[
            ("defaults", json!({}), true),
            ("bad string", json!({"tail":123}), false),
            ("one key", json!({"sc":{"\u{a0}? 'a":"x"},"tail":123}), true),
            (
                "first sorted key",
                json!({"sc":{"a":"ok","\u{a0}? 'z":"x"},"tail":123}),
                true,
            ),
        ],
    )
}

#[test]
fn trim_can_expose_the_document_end() -> eyre::Result<()> {
    let source = indoc! {r"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: cm
        {{- toYaml .Values.sc | trim | nindent 0 }}
        data:
          x: {{ .Values.tail }}
    "};
    check_chart(
        "trim can expose the document end",
        &[("manifest.yaml", source)],
        &json!({"sc":{"immutable":false},"tail":"ok"}),
        &[
            ("defaults", json!({}), true),
            ("end marker", json!({"sc":"\u{a0}...","tail":123}), true),
        ],
    )
}

#[test]
fn trimming_a_capture_keeps_quoted_and_plain_lexical_checks() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- define "probe.text" -}}registry/{{ .Values.text }}:latest{{- end -}}
        apiVersion: v1
        kind: Pod
        metadata:
          name: x
        spec:
          containers:
            - name: c
              image: IMAGE
          hostNetwork: {{ .Values.tail }}
    "#};
    let defaults = json!({"repo":"registry","text":"nginx","tail":false});
    let cases = &[
        ("defaults", json!({}), true),
        ("bad sibling", json!({"tail":"bad"}), false),
    ];
    for form in [
        r#"{{ include "probe.text" . | trim }}"#,
        r#""{{ include "probe.text" . | trim }}""#,
        r#"{{ print " registry/" .Values.text ":latest " | trim }}"#,
        r#""{{ print " registry/" .Values.text ":latest " | trim }}""#,
        r#"{{ printf " %s " .Values.text | trim }}"#,
        r#""{{ printf " %s " .Values.text | trim }}""#,
        r#"{{ printf " %s:%s " .Values.repo .Values.text | trim }}"#,
        r#""{{ printf " %s:%s " .Values.repo .Values.text | trim }}""#,
        r"{{ .Values.text | trim }}",
        r#""{{ .Values.text | trim }}""#,
        r#"{{ printf " %s " .Values.text | indent 2 | trim }}"#,
        r#""{{ printf " %s " .Values.text | indent 2 | trim }}""#,
        r#"{{ printf " %s " .Values.text | trim | lower }}"#,
        r#""{{ printf " %s " .Values.text | trim | lower }}""#,
    ] {
        check_chart(
            form,
            &[("pod.yaml", &source.replace("IMAGE", form))],
            &defaults,
            cases,
        )?;
    }
    Ok(())
}

/// `quote` always emits `""` or a double-quoted string, so piping it through `trim` is an
/// identity and keeps checks on later siblings.
#[test]
fn trimmed_quoted_scalar_keeps_sibling_checks() -> eyre::Result<()> {
    let pod = indoc! {r"
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
        spec:
          containers:
            - name: app
              image: nginx
              env:
                - name: LEVEL
                  value: {{ .Values.level | quote | trim }}
          terminationGracePeriodSeconds: {{ .Values.grace }}
    "};
    check_chart(
        "trimmed quoted scalar",
        &[("pod.yaml", pod)],
        &json!({"level": "info", "grace": 10}),
        &[
            ("defaults", json!({}), true),
            ("wrong grace", json!({"grace": "later"}), false),
            (
                "surrounding spaces and nbsp",
                json!({"level": " \u{a0}debug\u{a0} "}),
                true,
            ),
            ("nil level", json!({"level": null}), true),
        ],
    )
}

#[test]
fn cat_in_an_image_default_keeps_the_following_field() -> eyre::Result<()> {
    let source = indoc! {r#"
        apiVersion: v1
        kind: Pod
        metadata:
          name: x
        spec:
          containers:
            - name: c
              image: "{{ .Values.repo }}:{{ .Values.tag | default (cat "v" .Chart.AppVersion | replace " " "") }}"
          hostNetwork: {{ .Values.tail }}
    "#};
    check_chart(
        "cat in an image default keeps the following field",
        &[("manifest.yaml", source)],
        &json!({"repo":"example/app","tag":"","tail":false}),
        &[
            ("defaults", json!({}), true),
            ("bad sibling", json!({"tail":"bad"}), false),
            ("explicit tag", json!({"tag":"1.2.3","tail":"bad"}), false),
        ],
    )
}

/// A chart asks whether a helper prints anything before it prints it. What the helper prints may be
/// unknown where it is known to print something.
#[test]
fn a_list_printed_where_its_text_is_not_empty() -> eyre::Result<()> {
    for (label, test, empty_first) in [
        ("equal", r#"eq (include "entries" .) """#, true),
        ("not equal", r#"ne (include "entries" .) """#, false),
    ] {
        let none = r#"{{ toYaml list | printf " %s" }}"#;
        let some = concat!('\n', "{{ include \"entries\" . }}");
        let (first, second) = if empty_first {
            (none, some)
        } else {
            (some, none)
        };
        let source = formatdoc! {r#"
            {{{{- define "entries" -}}}}
            {{{{- if .Values.volumes }}}}
            {{{{ toYaml .Values.volumes }}}}
            {{{{- end }}}}
            {{{{- if .Values.agent }}}}
            - name: agent
              emptyDir: {{}}
            {{{{- end }}}}
            {{{{- end -}}}}
            {{{{- define "volumes" -}}}}
            {{{{- $unused := "" }}}}
            volumes:
            {{{{- if {test} -}}}}
            {first}
            {{{{- else -}}}}
            {second}
            {{{{- end -}}}}
            {{{{- end -}}}}
            apiVersion: v1
            kind: Pod
            metadata:
              name: x
            spec:
              {{{{- include "volumes" . | indent 2 }}}}
              containers:
                - name: c
                  image: nginx
        "#};
        let mut cases = vec![("defaults".to_owned(), json!({}), true)];
        for agent in [false, true] {
            for (name, volumes, valid) in [
                ("a volume", json!([{"name": "a", "emptyDir": {}}]), true),
                (
                    "a typing error",
                    json!([{"nme": "a", "emptyDir": {}}]),
                    false,
                ),
            ] {
                cases.push((
                    format!("{name}, agent {agent}"),
                    json!({"agent": agent, "volumes": volumes}),
                    valid,
                ));
            }
        }
        check_chart(
            label,
            &[("pod.yaml", &source)],
            &json!({"agent": false, "volumes": []}),
            &cases,
        )?;
    }
    Ok(())
}

#[test]
fn cat_omits_nil_but_keeps_empty_arguments() -> eyre::Result<()> {
    let source = indoc! {r#"
        apiVersion: v1
        kind: Pod
        metadata:
          name: x
        spec:
          containers:
            - name: c
              image: nginx
              env:
                - name: LABEL
                  value: "{{ cat "a" .Values.opt "b" }}"
          hostNetwork: {{ .Values.tail }}
    "#};
    check_chart(
        "cat omits nil but keeps empty arguments",
        &[("manifest.yaml", source)],
        &json!({"opt":"mid","tail":false}),
        &[
            ("defaults", json!({}), true),
            ("bad sibling", json!({"tail":"bad"}), false),
            ("nil", json!({"opt":null,"tail":"bad"}), false),
            ("empty", json!({"opt":"","tail":"bad"}), false),
        ],
    )
}

#[test]
fn cat_keeps_outer_spaces_and_handles_many_nil_arguments() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- if ne (cat " a" nil "" 7 "b ") " a  7 b " }}{{ fail "join changed spaces" }}{{ end }}
        apiVersion: v1
        kind: Pod
        metadata:
          name: x
        spec:
          containers:
            - name: c
              image: {{ cat "nginx"NILS | quote }}
          hostNetwork: {{ .Values.tail }}
    "#}
    .replace("NILS", &" nil".repeat(199));
    check_chart(
        "cat keeps outer spaces and handles many nil arguments",
        &[("manifest.yaml", &source)],
        &json!({"tail":false}),
        &[
            ("defaults", json!({}), true),
            ("bad sibling", json!({"tail":"bad"}), false),
        ],
    )
}

#[test]
fn two_trimmed_maps_keep_their_types_and_the_following_field() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- define "checks" -}}
        livenessProbe:
          {{- toYaml .Values.live | trim | nindent 2 }}
        readinessProbe:
          {{- toYaml .Values.ready | trim | nindent 2 }}
        {{- end }}
        apiVersion: v1
        kind: Pod
        metadata:
          name: x
        spec:
          containers:
            - name: c
              image: nginx
              {{- include "checks" . | nindent 6 }}
          hostNetwork: {{ .Values.tail }}
    "#};
    check_chart(
        "two trimmed maps keep their types and the following field",
        &[("manifest.yaml", source)],
        &json!({"live":{"httpGet":{"port":"http","path":"/live"}},"ready":{"tcpSocket":{"port":8080}},"tail":false}),
        &[
            ("defaults", json!({}), true),
            (
                "valid",
                json!({"live":{"failureThreshold":3},"ready":{"timeoutSeconds":2}}),
                true,
            ),
            (
                "first field",
                json!({"live":{"failureThreshold":"bad"}}),
                false,
            ),
            (
                "second field",
                json!({"ready":{"timeoutSeconds":"bad"}}),
                false,
            ),
            ("sibling", json!({"tail":"bad"}), false),
            (
                "trimmed key",
                json!({"live":{"\u{a0}failureThreshold":3}}),
                true,
            ),
        ],
    )
}

/// Trimming `toYaml` of a copied and modified map keeps both sibling and member checks, while
/// still accepting trailing Unicode whitespace that `trim` strips into valid YAML.
#[test]
fn trimmed_yaml_of_a_copied_map_keeps_sibling_and_member_checks() -> eyre::Result<()> {
    let pod = indoc! {r#"
        {{- define "sc" -}}
        {{- $sc := deepCopy .Values.securityContext -}}
        {{- $_ := set $sc "runAsUser" 1000 -}}
        {{- toYaml $sc -}}
        {{- end -}}
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
        spec:
          securityContext:
            {{- include "sc" . | trim | nindent 4 }}
          containers:
            - name: app
              image: nginx
          terminationGracePeriodSeconds: {{ .Values.grace }}
    "#};
    check_chart(
        "trimmed yaml of a copied map",
        &[("pod.yaml", pod)],
        &json!({"securityContext": {"fsGroup": 1000}, "grace": 10}),
        &[
            ("defaults", json!({}), true),
            ("wrong grace", json!({"grace": "later"}), false),
            (
                "wrong fsGroup",
                json!({"securityContext": {"fsGroup": "bad"}}),
                false,
            ),
            (
                "overwritten runAsUser ignores invalid input",
                json!({"securityContext": {"runAsUser": "bad"}}),
                true,
            ),
            (
                "trailing nbsp in bool turns valid after trim",
                json!({"securityContext": {"windowsOptions": {"hostProcess": "true\u{a0}"}}}),
                true,
            ),
        ],
    )
}

#[test]
fn trimming_adjacent_choices_keeps_the_inner_newline_and_next_field() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- define "fields" -}}
        {{- with .Values.local -}}
        {{- toYaml . -}}
        {{- else -}}
        {{- if .Values.first }}
        runAsUser: {{ .Values.uid }}
        privileged: false
        {{- end }}
        {{- if .Values.second }}
        readOnlyRootFilesystem: true
        {{- end }}
        {{- end -}}
        {{- end -}}
        apiVersion: v1
        kind: Pod
        metadata:
          name: x
        spec:
          containers:
            - name: c
              image: nginx
              {{- with include "fields" . }}
              securityContext:
                {{- trim . | nindent 8 }}
              {{- end }}
          tolerations:
            {{- toYaml .Values.items | nindent 4 }}
    "#};
    check_chart(
        "trimming adjacent choices keeps the inner newline and next field",
        &[("manifest.yaml", source)],
        &json!({"local":{},"first":true,"second":false,"uid":1000,"items":[]}),
        &[
            ("first only", json!({}), true),
            ("bad sibling", json!({"items":{"key":"a"}}), false),
            ("repaired sibling", json!({"items":[{"key":"a"}]}), true),
            ("both lines", json!({"second":true}), true),
            (
                "bad sibling after both",
                json!({"second":true,"items":{"key":"a"}}),
                false,
            ),
            (
                "second only",
                json!({"first":false,"second":true,"items":{"key":"a"}}),
                false,
            ),
            ("neither", json!({"first":false,"items":{"key":"a"}}), false),
            (
                "serialized instead",
                json!({"local":{"runAsNonRoot":true},"items":{"key":"a"}}),
                false,
            ),
        ],
    )
}

#[test]
fn trimming_a_built_list_can_empty_its_last_scalar() -> eyre::Result<()> {
    let source = indoc! {r#"
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
        spec:
          containers:
            {{- toYaml (concat (list (dict "name" "main" "image" "nginx")) .Values.extra) | trim | nindent 4 }}
    "#};
    check_chart(
        "trim removes the last unquoted space in a list",
        &[("pod.yaml", source)],
        &json!({"extra":[]}),
        &[(
            "empty after trim",
            json!({"extra":[{
                "name":"side", "image":"nginx", "securityContext":{"runAsNonRoot":"\u{a0}"}
            }]}),
            true,
        )],
    )
}

#[test]
fn a_trimmed_mapping_can_replace_an_earlier_key() -> eyre::Result<()> {
    let source = indoc! {r"
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
        spec:
          containers:
            - name: main
              image: nginx
          securityContext:
            runAsNonRoot: {{ .Values.first }}
            {{ toYaml .Values.later | nindent 4 | trim }}
    "};
    check_chart(
        "trim preserves a later write",
        &[("pod.yaml", source)],
        &json!({"first":false,"later":{}}),
        &[(
            "overwritten",
            json!({"first":"wrong","later":{"runAsNonRoot":true}}),
            true,
        )],
    )
}

#[test]
fn a_chosen_key_overwrites_only_its_own_member_of_a_spliced_map() -> eyre::Result<()> {
    let source = indoc! {"
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          containers: [{name: app, image: demo}]
          {{- if .Values.extra }}
          {{- toYaml .Values.extra | nindent 2 }}
          {{- end }}
          {{ if .Values.network }}hostNetwork{{ else }}terminationGracePeriodSeconds{{ end }}: {{ .Values.last }}
    "};
    check_chart(
        "overwrite a spliced member",
        &[("pod.yaml", source)],
        &json!({"network": false, "last": 10, "extra": {}}),
        &[
            ("no splice", json!({}), true),
            (
                "boolean survives",
                json!({"extra": {"hostNetwork": "bad"}}),
                false,
            ),
            (
                "boolean overwritten",
                json!({"extra": {"hostNetwork": "bad"}, "network": true, "last": true}),
                true,
            ),
            (
                "integer survives",
                json!({"extra": {"terminationGracePeriodSeconds": "bad"}, "network": true, "last": true}),
                false,
            ),
            (
                "integer overwritten",
                json!({"extra": {"terminationGracePeriodSeconds": "bad"}}),
                true,
            ),
        ],
    )
}

/// A key before a splice can supply a required field, but the splice can still replace it.
#[test]
fn a_chosen_key_before_a_splice_supplies_only_its_own_name() -> eyre::Result<()> {
    let source = indoc! {"
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          containers:
            - name: app
              image: demo
              readinessProbe:
                httpGet:
                  {{ if .Values.onlyPath }}path{{ else }}port{{ end }}: {{ .Values.val }}
                  {{- if .Values.extra }}
                  {{- toYaml .Values.extra | nindent 10 }}
                  {{- end }}
    "};
    check_chart(
        "supply a required member before a splice",
        &[("pod.yaml", source)],
        &json!({"onlyPath": false, "val": 80, "extra": {}}),
        &[
            (
                "template supplies port",
                json!({"extra": {"scheme": "HTTP"}}),
                true,
            ),
            (
                "splice supplies port",
                json!({"onlyPath": true, "val": "/health", "extra": {"port": 8080}}),
                true,
            ),
            (
                "neither supplies port",
                json!({"onlyPath": true, "val": "/health", "extra": {"scheme": "HTTP"}}),
                false,
            ),
        ],
    )
}

/// A key that a helper picks and prints reads the member that it names, in every keyed read.
#[test]
fn a_key_that_a_helper_picked_reads_the_member_it_names() -> eyre::Result<()> {
    let probed = indoc! {r#"
        {{- define "read" }}
        {{- index $.context.Values .key }}
        {{- end }}
        {{- define "pick" }}
        {{- $key := "alpha" }}
        {{- range list "alpha" "beta" }}
        {{- $probe := include "read" (dict "key" . "context" $.context) }}
        {{- if $probe }}
        {{- $key = . }}
        {{- end }}
        {{- end }}
        {{- printf "%s" $key }}
        {{- end }}
    "#};
    let printed = indoc! {r#"
        {{- define "read" }}
        {{- index $.context.Values .key }}
        {{- end }}
        {{- define "pick" }}
        {{- if .context.Values.beta }}beta{{ else }}alpha{{ end }}
        {{- end }}
    "#};
    for (way, helpers) in [("probed in a loop", probed), ("printed", printed)] {
        for read in [
            r#"include "read" (dict "key" $key "context" $)"#,
            "index .Values $key",
            "get .Values $key",
            r#"index (dict "all" .Values) "all" $key"#,
        ] {
            let deployment = formatdoc! {r#"
                {{{{- $key := include "pick" (dict "context" $) }}}}
                apiVersion: apps/v1
                kind: Deployment
                metadata:
                  name: demo
                spec:
                  replicas: {{{{ {read} }}}}
                  selector:
                    matchLabels: {{app: demo}}
                  template:
                    metadata:
                      labels: {{app: demo}}
                    spec:
                      containers:
                      - name: app
                        image: demo
            "#};
            check_chart(
                &format!("{way}, {read}"),
                &[("_helpers.tpl", helpers), ("a.yaml", &deployment)],
                &json!({"alpha": 1, "beta": ""}),
                &[
                    ("defaults", json!({}), true),
                    ("a word under the first key", json!({"alpha": "x"}), false),
                    (
                        "a map under the first key",
                        json!({"alpha": {"a": 1}}),
                        false,
                    ),
                    ("the second key", json!({"beta": 3}), true),
                    ("a word under the second key", json!({"beta": "x"}), false),
                    (
                        "a word under the key not picked",
                        json!({"alpha": "x", "beta": 3}),
                        true,
                    ),
                    ("the second key deleted", json!({"beta": null}), true),
                ],
            )?;
        }
    }
    Ok(())
}

/// YAML 1.1 literal keys follow Go's coercion and kind rules, including nondeterministic collisions
/// between distinct Go map key kinds (`"true"` vs `true`) that stringify to the same JSON key.
#[test]
fn mapping_keys_match_go_yaml_coercion_and_kind_collisions() -> eyre::Result<()> {
    let manifest_keys = indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: demo
        data:
          true: {{ .Values.v1 }}
          yes: "ok"
          8: {{ .Values.v2 }}
          010: "ok"
          "": {{ .Values.v3 }}
          '': "ok"
    "#};
    check_chart(
        "manifest-yaml11-keys",
        &[("cm.yaml", manifest_keys)],
        &json!({"v1": "a", "v2": "b", "v3": "c"}),
        &[
            ("defaults", json!({}), true),
            ("yes overwrites true", json!({"v1": 123}), true),
            ("010 overwrites 8", json!({"v2": 123}), true),
            (
                "single-quoted empty overwrites double-quoted",
                json!({"v3": 123}),
                true,
            ),
        ],
    )?;

    let kind_collision = indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: demo
        data:
          "true": "ok"
          true: {{ .Values.v1 }}
    "#};
    let directory = test_util::scratch::ScratchDir::new("layout-law")?;
    let root = directory.path();
    fs::create_dir(root.join("templates"))?;
    fs::write(root.join("Chart.yaml"), LAW_CHART)?;
    fs::write(root.join("values.yaml"), json!({"v1": "ok"}).to_string())?;
    fs::write(root.join("templates").join("cm.yaml"), kind_collision)?;
    let authoring = AuthoringPolicy {
        declared_types: DeclaredTypes::Annotate,
        ..Default::default()
    };
    let kubernetes = Kubernetes::shared(KUBERNETES_RELEASE)?;
    let schema = kubernetes.generated_schema(root, authoring, false)?;
    let runner = HelmRunner::shared()?;
    let chart = PinnedHelmChart::prepare(runner, root)?;
    // Go map iteration between string `"true"` and bool `true` is nondeterministic, so the
    // schema must accept `v1: 123` (valid whenever `"true": "ok"` wins).
    let verdict = kubernetes.judge_overlay(runner, &chart, &json!({"v1": 123}), &schema, false)?;
    sim_assert_eq!(have: verdict.schema, want: true, "nondet-key-kind-collision");
    Ok(())
}

const REQUIRED_KEY_EDITS: [(&str, &str, [bool; 6]); 9] = [
    (
        "set",
        indoc! {r#"
            {{- $volume := deepCopy .Values.volume }}
            {{- $_ := set $volume "name" "written" }}
        "#},
        [true, true, true, true, true, false],
    ),
    (
        "set on a condition",
        indoc! {r#"
            {{- $volume := deepCopy .Values.volume }}
            {{- if .Values.edit }}
            {{- $_ := set $volume "name" "written" }}
            {{- end }}
        "#},
        [false, true, true, true, true, false],
    ),
    (
        "set where it is missing",
        indoc! {r#"
            {{- $volume := deepCopy .Values.volume }}
            {{- if not (hasKey $volume "name") }}
            {{- $_ := set $volume "name" "written" }}
            {{- end }}
        "#},
        [true, true, true, true, true, false],
    ),
    (
        "merge",
        indoc! {r#"
            {{- $volume := merge (deepCopy .Values.volume) (dict "name" "written") }}
        "#},
        [true, true, true, true, true, false],
    ),
    (
        "mergeOverwrite",
        indoc! {r#"
            {{- $volume := mergeOverwrite (deepCopy .Values.volume) (dict "name" "written") }}
        "#},
        [true, true, true, true, true, false],
    ),
    (
        "omit, then set",
        indoc! {r#"
            {{- $volume := set (omit .Values.volume "name") "name" "written" }}
        "#},
        [true, true, true, true, true, false],
    ),
    (
        "set on decoded text",
        indoc! {r#"
            {{- $volume := include "volume" . | fromYaml }}
            {{- $_ := set $volume "name" "written" }}
        "#},
        [true, true, true, true, true, false],
    ),
    (
        "set another key",
        indoc! {r#"
            {{- $volume := deepCopy .Values.volume }}
            {{- $_ := set $volume "emptyDir" dict }}
        "#},
        [false, true, true, false, true, false],
    ),
    (
        "omit",
        indoc! {r#"
            {{- $volume := omit .Values.volume "name" }}
        "#},
        [false, true, false, false, true, false],
    ),
];

/// A required key beside a printed map is asked of the input only where neither a sibling nor an
/// edit of the map supplies it. A key that an edit took away is not there, whatever the input says.
#[test]
fn a_required_key_is_asked_where_the_finished_map_lacks_it() -> eyre::Result<()> {
    let decoded = indoc! {r#"
        {{- define "volume" }}
        {{- if .Values.sibling }}
        name: beside
        {{- end }}
        {{ toYaml .Values.volume }}
        {{- end }}
    "#};
    for (edit, change, expected) in REQUIRED_KEY_EDITS {
        for (place, pod) in [
            (
                "before",
                indoc! {r"
                    apiVersion: v1
                    kind: Pod
                    metadata:
                      name: demo
                    spec:
                      containers:
                      - name: app
                        image: nginx
                      volumes:
                      - {{- if .Values.sibling }}
                        name: beside
                        {{- end }}
                        {{- toYaml $volume | nindent 4 }}
                "},
            ),
            (
                "after",
                indoc! {r"
                    apiVersion: v1
                    kind: Pod
                    metadata:
                      name: demo
                    spec:
                      containers:
                      - name: app
                        image: nginx
                      volumes:
                      - {{- toYaml $volume | nindent 4 }}
                        {{- if .Values.sibling }}
                        name: beside
                        {{- end }}
                "},
            ),
        ] {
            check_chart(
                &format!("{edit}, a sibling {place}"),
                &[("a.yaml", &format!("{decoded}{change}{pod}"))],
                &json!({"sibling": false, "edit": false, "volume": {"emptyDir": {}}}),
                &[
                    ("neither names it", json!({}), expected[0]),
                    ("the sibling", json!({"sibling": true}), expected[1]),
                    ("the input", json!({"volume": {"name": "own"}}), expected[2]),
                    ("the edit", json!({"edit": true}), expected[3]),
                    (
                        "all of them",
                        json!({"sibling": true, "edit": true, "volume": {"name": "own"}}),
                        expected[4],
                    ),
                    (
                        "no map",
                        json!({"sibling": true, "edit": true, "volume": "text"}),
                        expected[5],
                    ),
                ],
            )?;
        }
    }
    Ok(())
}

/// A splice contributes its unshadowed members for every assignment of the independent keys.
#[test]
fn six_choices_replace_only_the_selected_members_of_a_splice() -> eyre::Result<()> {
    let source = indoc! {"
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          containers: [{name: app, image: demo}]
          {{- if .Values.extra }}
          {{- toYaml .Values.extra | nindent 2 }}
          {{- end }}
          {{ if .Values.k0 }}hostNetwork{{ else }}hostPID{{ end }}: true
          {{ if .Values.k1 }}hostIPC{{ else }}shareProcessNamespace{{ end }}: true
          {{ if .Values.k2 }}enableServiceLinks{{ else }}automountServiceAccountToken{{ end }}: true
          {{ if .Values.k3 }}setHostnameAsFQDN{{ else }}hostUsers{{ end }}: true
          {{ if .Values.k4 }}restartPolicy{{ else }}dnsPolicy{{ end }}: {{ if .Values.k4 }}Always{{ else }}ClusterFirst{{ end }}
          {{ if .Values.k5 }}terminationGracePeriodSeconds{{ else }}activeDeadlineSeconds{{ end }}: 10
    "};
    let mut cases = Vec::new();
    for mask in 0..64 {
        let mut flags = json!({});
        for bit in 0..6 {
            flags[format!("k{bit}")] = json!(mask & (1 << bit) != 0);
        }
        let network = mask & 1 != 0;
        for (key, replaced) in [("hostNetwork", network), ("hostPID", !network)] {
            flags["extra"] = json!({(key): "bad"});
            cases.push((format!("{mask:06b} {key}"), flags.clone(), replaced));
        }
    }
    check_chart(
        "independent choices beside a splice",
        &[("pod.yaml", source)],
        &json!({"extra": {}, "k0": false, "k1": false, "k2": false, "k3": false, "k4": false, "k5": false}),
        &cases,
    )
}

/// Each extra header travels with a complete document. Even when the reader cannot
/// tell which extras print, they cannot change the type of the first Pod's fields.
#[test]
fn repeated_documents_keep_the_first_pod() -> eyre::Result<()> {
    let mut source = indoc! {"
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          containers: [{name: app, image: demo}]
          terminationGracePeriodSeconds: {{ .Values.grace }}
    "}
    .to_owned();
    let defaults = json!({
        "grace": 10, "items": [],
        "f0": "off", "f1": "off", "f2": "off", "f3": "off", "f4": "off", "f5": "off",
    });
    for i in 0..6 {
        source.push_str(&formatdoc! {r#"
            {{{{- range .Values.items }}}}
            {{{{- if eq (upper $.Values.f{i}) "Y" }}}}
            ---
            apiVersion: v1
            kind: ConfigMap
            metadata: {{name: extra-{i}}}
            data: {{fixed: example}}
            {{{{- end }}}}
            {{{{- end }}}}
        "#});
    }
    check_chart(
        "repeated documents",
        &[("pods.yaml", &source)],
        &defaults,
        &[
            ("empty", json!({}), true),
            ("empty with wrong integer", json!({"grace": "later"}), false),
            ("extra", json!({"items": [{}], "f0": "y"}), true),
            (
                "extra with wrong integer",
                json!({"items": [{}], "f0": "y", "grace": "later"}),
                false,
            ),
        ],
    )
}

/// Every template works with maps of its own, and none of them is left for the next one to carry.
#[test]
fn maps_of_a_finished_template_leave_room_for_the_next() -> eyre::Result<()> {
    let maps = r#"{{- range until 25 -}}{{- $_ := dict "k" 1 -}}{{- end -}}"#.repeat(9);
    let earlier = indoc! {r"
        {{- range until 10 -}}
        MAPS
        {{- end -}}
    "}
    .replace("MAPS", &maps);
    let later = indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: later
        data:
          {{- if .Values.auth }}
          sum: {{ include (print $.Template.BasePath "/secret.yaml") . | sha256sum }}
          {{- end }}
    "#};
    let secret = indoc! {"
        apiVersion: v1
        kind: Secret
        metadata: {name: secret}
        data: {k: dmFsdWU=}
    "};
    let account = indoc! {"
        {{- if .Values.account.create }}
        apiVersion: v1
        kind: ServiceAccount
        metadata: {name: account}
        {{- end }}
    "};
    check_chart(
        "maps of finished templates",
        &[
            ("z-first.yaml", &earlier),
            ("y-second.yaml", &earlier),
            ("later.yaml", later),
            ("secret.yaml", secret),
            ("account.yaml", account),
        ],
        &json!({"auth": true, "account": {"create": false}}),
        &[
            ("defaults", json!({}), true),
            ("account is no map", json!({"account": []}), false),
        ],
    )
}

/// A list that a loop builds one entry at a time prints as one node, so the fields beside it
/// stay typed.
#[test]
fn a_list_built_in_a_loop_keeps_the_fields_beside_it() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- $secrets := list -}}
        {{- range .Values.secrets -}}
          {{- $secrets = append $secrets (dict "name" .) -}}
        {{- end -}}
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
        spec:
          imagePullSecrets: {{- toYaml $secrets | nindent 4 }}
          containers:
            - name: app
              image: nginx
          terminationGracePeriodSeconds: {{ .Values.grace }}
    "#};
    check_chart(
        "a list built in a loop keeps the fields beside it",
        &[("pod.yaml", source)],
        &json!({"secrets":[],"grace":10}),
        &[
            ("empty", json!({}), true),
            ("empty, wrong field", json!({"grace":"wrong"}), false),
            ("one round", json!({"secrets":["a"]}), true),
            (
                "one round, wrong field",
                json!({"secrets":["a"],"grace":"wrong"}),
                false,
            ),
            (
                "two rounds, wrong field",
                json!({"secrets":["a","b"],"grace":"wrong"}),
                false,
            ),
        ],
    )
}

#[test]
fn empty_range_keeps_the_initial_flag_for_the_collection_read_at_entry() -> eyre::Result<()> {
    check_fixture_verdicts(
        "saved-range",
        &[
            (
                "empty list",
                json!({"entries": [], "names": false}),
                false,
                false,
            ),
            (
                "empty map",
                json!({"entries": {}, "names": false}),
                false,
                false,
            ),
            (
                "valid append",
                json!({"entries": [], "names": ["red"]}),
                true,
                true,
            ),
            (
                "saved list contains a match",
                json!({"entries": [{"name": "red"}, {"name": "blue"}], "names": false}),
                true,
                true,
            ),
            (
                "saved map contains a match",
                json!({"entries": {"k": {"name": "blue"}}, "names": false}),
                true,
                true,
            ),
        ],
    )?;
    check_fixture_verdicts(
        "replaced-range",
        &[(
            "replacement sets the flag",
            json!({"entries": [], "names": false}),
            true,
            true,
        )],
    )
}

#[test]
fn a_list_built_in_successive_ranges_keeps_its_own_input_scope() -> eyre::Result<()> {
    let pod = indoc! {r#"
        {{- define "members" }}
        {{- if .Values.active }}
        {{- $items := list }}{{- $seen := dict }}{{- $i := 0 }}
        {{- range list .Values.a .Values.b }}{{- range . }}
          {{- $path := print "/" . }}
          {{- if not (hasKey $seen $path) }}
            {{- $items = append $items (dict "name" (printf "v%d" $i) "mountPath" $path) }}
            {{- $i = add $i 1 }}
            {{- $_ := set $seen $path true }}
          {{- end }}
        {{- end }}{{- end }}
        {{- if gt (len $items) 0 }}{{ toYaml $items }}{{ end }}
        {{- end }}{{- end }}
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          tolerations: {{ toJson .Values.tol }}
          containers:
          - name: app
            image: test
            volumeMounts: {{ include "members" . | nindent 6 }}
    "#};
    let defaults = json!({
        "a": ["a", "dup"], "b": ["b", "dup"], "active": true, "tol": [],
        "child": {"expr": "text"}
    });
    let values = defaults.to_string();
    let files = [
        (
            "Chart.yaml",
            indoc! {"
            apiVersion: v2
            name: example
            version: 0.1.0
            dependencies:
              - name: child
                version: 0.1.0
        "},
        ),
        ("values.yaml", values.as_str()),
        ("templates/pod.yaml", pod),
        (
            "charts/child/Chart.yaml",
            indoc! {"
            apiVersion: v2
            name: child
            version: 0.1.0
        "},
        ),
        ("charts/child/values.yaml", "expr: text"),
        (
            "charts/child/templates/test.yaml",
            "{{- $_ := tpl .Values.expr . -}}",
        ),
    ];
    let (have, want) = verdicts_for_chart_files(
        &files,
        true,
        DeclaredTypes::Annotate,
        &defaults,
        &[
            ("two lists", json!({}), true),
            (
                "only duplicates",
                json!({"a": ["a", "a"], "b": ["a"]}),
                true,
            ),
            ("empty", json!({"a": [], "b": []}), true),
            ("disabled", json!({"active": false}), true),
            (
                "valid toleration",
                json!({"tol": [{"key":"pool", "operator":"Exists"}]}),
                true,
            ),
            ("wrong list", json!({"tol": 1.5}), false),
            ("wrong key", json!({"tol": [{"key": 1.5}]}), false),
            (
                "first list empty",
                json!({"a": [], "b": ["b"], "tol": 1.5}),
                false,
            ),
            ("both empty", json!({"a": [], "b": [], "tol": 1.5}), false),
            (
                "disabled, wrong list",
                json!({"active": false, "tol": 1.5}),
                false,
            ),
        ],
    )?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

#[test]
fn a_loop_building_a_list_leaves_one_serialized_value_in_the_helper() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- define "refs" -}}
        {{- $refs := list -}}
        {{- range .Values.names -}}
          {{- $refs = append $refs (dict "name" .) -}}
        {{- end -}}
        {{- toYaml $refs -}}
        {{- end -}}
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          imagePullSecrets: {{- include "refs" . | nindent 4 }}
          containers: [{name: app, image: demo}]
          terminationGracePeriodSeconds: {{ .Values.grace }}
    "#};
    check_chart(
        "one value in a helper",
        &[("pod.yaml", source)],
        &json!({"names": [], "grace": 10}),
        &[
            ("empty", json!({}), true),
            ("empty, wrong grace", json!({"grace": "later"}), false),
            ("one", json!({"names": ["one"]}), true),
            (
                "one, wrong grace",
                json!({"names": ["one"], "grace": "later"}),
                false,
            ),
            ("two", json!({"names": ["one", "two"]}), true),
            (
                "two, wrong grace",
                json!({"names": ["one", "two"], "grace": "later"}),
                false,
            ),
        ],
    )
}

/// Optional list entries stream with their guards past 32 items without dropping later readers
/// or sibling Kubernetes manifest checks.
#[test]
fn grouped_optional_list_entries_stream_past_thirty_two() -> eyre::Result<()> {
    let mut defaults_entries = String::new();
    for index in 1..=36 {
        write!(defaults_entries, r#" "f{index}" (dict "enabled" true)"#)?;
    }
    let appends: String = (1..=36)
        .map(|index| {
            format!(
                r#"{{{{- with index $cfg "f{index}" -}}}}{{{{- $args = append $args (printf "--f{index}=%v" .enabled) -}}}}{{{{- end -}}}}"#
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let template = formatdoc! {r#"
        {{{{- $defaults := dict{defaults_entries} -}}}}
        {{{{- $cfg := mergeOverwrite $defaults .Values.flags -}}}}
        {{{{- $args := list "--head" -}}}}
        {appends}
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: demo
        spec:
          selector:
            matchLabels:
              app: demo
          template:
            metadata:
              labels:
                app: demo
            spec:
              containers:
                - name: app
                  image: busybox
                  args:
                    {{{{- toYaml $args | nindent 12 }}}}
                  {{{{- with .Values.livenessProbe }}}}
                  livenessProbe:
                    {{{{- toYaml . | nindent 12 }}}}
                  {{{{- end }}}}
    "#};
    check_chart(
        "grouped optional list entries stream past 32",
        &[("deploy.yaml", &template)],
        &json!({"flags": {}, "livenessProbe": {}}),
        &[
            ("defaults", json!({}), true),
            (
                "bad probe on defaults",
                json!({"livenessProbe": "bad"}),
                false,
            ),
            (
                "valid probe repair",
                json!({"livenessProbe": {"tcpSocket": {"port": 8080}}}),
                true,
            ),
            (
                "bad probe with flag override",
                json!({"flags": {"f35": {"enabled": false}}, "livenessProbe": "bad"}),
                false,
            ),
        ],
    )?;
    check_first_after_optional_entries(15, |index| format!(r#"index .Values.v "{index}""#))?;
    check_first_after_optional_entries(45, |index| {
        format!(r#"printf "%v" (index .Values.v "{index}")"#)
    })
}

fn check_first_after_optional_entries(
    optional_count: usize,
    entry: impl Fn(usize) -> String,
) -> eyre::Result<()> {
    let mut defaults = serde_json::Map::from_iter([
        ("host".to_owned(), json!(false)),
        ("tail".to_owned(), json!("safe")),
    ]);
    let mut items = serde_json::Map::new();
    let mut appends = String::new();
    for index in 0..optional_count {
        defaults.insert(format!("p{index}"), json!(false));
        items.insert(index.to_string(), json!("safe"));
        let entry = entry(index);
        writeln!(
            appends,
            "{{{{- if .Values.p{index} }}}}{{{{- $xs = append $xs ({entry}) }}}}{{{{- end }}}}"
        )?;
    }
    defaults.insert("v".to_owned(), Value::Object(items));
    let template = formatdoc! {r"
        {{{{- $xs := list }}}}
        {appends}
        {{{{- $xs = append $xs .Values.tail }}}}
        {{{{- $_ := tpl (toString (first $xs)) . }}}}
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
        spec:
          hostNetwork: {{{{ .Values.host }}}}
          containers:
          - name: app
            image: nginx
    "};
    check_chart(
        &format!("first after {optional_count} optional entries"),
        &[("pod.yaml", &template)],
        &Value::Object(defaults),
        &[
            ("defaults", json!({}), true),
            (
                "bad host with tail selected",
                json!({"host": "wrong"}),
                false,
            ),
            (
                "selected optional entry repairs host",
                json!({"host": "wrong", "p13": true, "v": {"13": "{{ $_ := set .Values \"host\" false }}"}}),
                true,
            ),
            (
                "tail repairs host",
                json!({"host": "wrong", "tail": "{{ $_ := set .Values \"host\" false }}"}),
                true,
            ),
        ],
    )
}

/// Repeated conditional `concat $xs $xs` builds a shared run DAG whose ordered stream stays
/// bounded by the caller's work allowance rather than unrolling every path.
#[test]
fn shared_doubled_list_dag_stays_within_work_budget() -> eyre::Result<()> {
    let doublings: String = (1..=18)
        .map(|level| {
            format!("{{{{- if .Values.g{level} }}}}{{{{- $xs = concat $xs $xs }}}}{{{{- end }}}}")
        })
        .collect::<Vec<_>>()
        .join("\n");
    for (name, body) in [
        (
            "join over doubled list DAG",
            formatdoc! {r#"
                {{{{- $xs := list "a" }}}}
                {doublings}
                {{{{- $s := join "," $xs }}}}
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  name: c
                data:
                  s: {{{{ $s | quote }}}}
            "#},
        ),
        (
            "range over doubled list DAG",
            formatdoc! {r#"
                {{{{- $xs := list "a" }}}}
                {doublings}
                {{{{- $n := 0 }}}}
                {{{{- range $xs }}}}{{{{- $n = add $n 1 }}}}{{{{- end }}}}
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  name: c
                data:
                  n: {{{{ $n | quote }}}}
            "#},
        ),
    ] {
        check_chart(
            name,
            &[("cm.yaml", &body)],
            &json!({}),
            &[
                ("all flags false", json!({}), true),
                ("first flag true", json!({"g1": true}), true),
            ],
        )?;
    }
    Ok(())
}

#[test]
fn the_iteration_that_breaks_can_be_the_only_one_that_prints() -> eyre::Result<()> {
    let source = indoc! {"
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          containers: [{name: app, image: demo}]
          terminationGracePeriodSeconds: {{ range .Values.flags }}{{ if . }}1 #{{ break }}{{ end }}{{ end }}{{ .Values.grace }}
    "};
    check_chart(
        "text before a break",
        &[("pod.yaml", source)],
        &json!({"flags": [], "grace": 10}),
        &[
            ("empty", json!({}), true),
            ("empty, wrong grace", json!({"grace": "later"}), false),
            (
                "the last iteration comments out the input",
                json!({"flags": [false, true], "grace": "later"}),
                true,
            ),
        ],
    )
}

/// `toStrings` makes a list that `sortAlpha` sorts in place. A list that was made from it before
/// holds copies of the items, in the order they had then.
#[test]
fn a_list_keeps_the_items_it_was_made_from() -> eyre::Result<()> {
    for (list, text) in [
        ("concat $names .Values.extra", "b,a"),
        (r#"append (concat $names .Values.extra) "c""#, "b,a,c"),
        (r#"prepend (concat $names .Values.extra) "c""#, "c,b,a"),
    ] {
        let template = formatdoc! {r#"
            {{{{- $names := toStrings (list "b" "a") }}}}
            {{{{- $list := {list} }}}}
            {{{{- $_ := sortAlpha $names }}}}
            {{{{- if ne (join "," $list) "{text}" }}}}
            {{{{- fail "the order changed" }}}}
            {{{{- end }}}}
        "#};
        check_chart(
            list,
            &[("names.yaml", &template)],
            &json!({"extra": []}),
            &[
                ("nothing added", json!({}), true),
                ("a null added", json!({"extra": [null]}), true),
                ("one name added", json!({"extra": ["x"]}), false),
            ],
        )?;
    }
    Ok(())
}

/// `join` prints no item and no separator for a null item. A list of the user that holds only such
/// items is not empty and still adds nothing to the text.
#[test]
fn join_leaves_the_empty_items_out() -> eyre::Result<()> {
    for (list, text) in [
        (r#"concat (list "a") .Values.names"#, "a"),
        (r#"append (concat (list "a") .Values.names) "b""#, "a-b"),
        (r#"concat .Values.names (list "a")"#, "a"),
        (r#"reverse (concat .Values.names (list "a"))"#, "a"),
    ] {
        let template = formatdoc! {r#"
            {{{{- if ne (join "-" ({list})) "{text}" }}}}
            {{{{- fail "the text changed" }}}}
            {{{{- end }}}}
        "#};
        check_chart(
            list,
            &[("names.yaml", &template)],
            &json!({"names": []}),
            &[
                ("no names", json!({}), true),
                ("one null", json!({"names": [null]}), true),
                ("two nulls", json!({"names": [null, null]}), true),
                ("one name", json!({"names": ["x"]}), false),
            ],
        )?;
    }
    Ok(())
}

/// The strings of a loop's members become the keys of a map. What is printed of them ends before
/// the next field.
#[test]
fn texts_a_loop_makes_keys_keep_the_next_field() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- define "mounts" -}}
        {{- $seen := dict -}}
        {{- range $socket := .Values.sockets -}}
        {{- $_ := set $seen $socket true -}}
        {{- end -}}
        {{- range $path, $_ := $seen -}}
        {{ printf "- %s\n" (toJson (dict "name" "a" "mountPath" (print "/" $path))) }}
        {{- end -}}
        {{- end -}}
        apiVersion: v1
        kind: Pod
        metadata:
          name: x
        spec:
          containers:
            - name: c
              image: nginx
              volumeMounts:
              {{- include "mounts" . | nindent 8 }}
                - name: last
                  mountPath: /last
          hostNetwork: {{ .Values.flag }}
    "#};
    let two = json!(["/run/a.sock", "/run/b.sock"]);
    let inner_break = json!(["/run/a\n b: c"]);
    check_chart(
        "texts a loop makes keys keep the next field",
        &[("pod.yaml", source)],
        &json!({"flag": false, "sockets": ["/run/a.sock"]}),
        &[
            ("one", json!({}), true),
            ("one, wrong field", json!({"flag": "later"}), false),
            ("two", json!({"sockets": two}), true),
            (
                "two, wrong field",
                json!({"sockets": two, "flag": "later"}),
                false,
            ),
            ("a line break inside", json!({"sockets": inner_break}), true),
            (
                "a line break inside, wrong field",
                json!({"sockets": inner_break, "flag": "later"}),
                false,
            ),
            ("a line break first", json!({"sockets": ["\n/run/a"]}), true),
        ],
    )
}

/// `toYaml` writes a long text or one with a line break differently as a key than as a value.
#[test]
fn a_map_keyed_by_a_loop_is_not_as_contained_as_its_values() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- $seen := dict -}}
        {{- range $socket := .Values.sockets -}}
        {{- $_ := set $seen $socket "x" -}}
        {{- end -}}
        apiVersion: v1
        kind: Pod
        metadata:
          name: x
          annotations:
            first: a
            {{- if $seen }}
            {{- toYaml $seen | nindent 4 }}
            {{- end }}
        spec:
          containers:
            - name: c
              image: nginx
          hostNetwork: {{ .Values.flag }}
    "#};
    check_chart(
        "a printed map keyed by a loop",
        &[("pod.yaml", source)],
        &json!({"flag": false, "sockets": ["a"]}),
        &[
            ("a key", json!({}), true),
            ("a long key", json!({"sockets": ["k".repeat(200)]}), true),
            ("a line break", json!({"sockets": ["a\n b: c"]}), true),
        ],
    )
}

/// `uniq` and `compact` take every list, a split text included, and stop at null.
#[test]
fn compact_and_uniq_take_every_list_and_no_null() -> eyre::Result<()> {
    for function in ["compact", "mustCompact", "uniq", "mustUniq"] {
        let source = formatdoc! {r#"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: x
            data:
              {{{{- if .Values.split }}}}
              split: {{{{ splitList "," "a,b,a" | {function} | toJson | quote }}}}
              strings: {{{{ toStrings (list "a" "a") | {function} | toJson | quote }}}}
              {{{{- end }}}}
              list: {{{{ .Values.list | {function} | toJson | quote }}}}
        "#};
        check_chart(
            function,
            &[("configmap.yaml", &source)],
            &json!({"split": false, "list": []}),
            &[
                ("empty", json!({}), true),
                ("strings", json!({"split": true}), true),
                ("a list", json!({"list": ["a", "a"]}), true),
                ("null", json!({"list": null}), false),
                ("a text", json!({"list": "a"}), false),
            ],
        )?;
    }
    Ok(())
}

/// A block is printed only where its map has enough members. A wrong member counts as one, and
/// says nothing where the map stays too small.
#[test]
fn a_member_count_decides_whether_a_map_is_printed() -> eyre::Result<()> {
    for more_than_one in [
        "gt (keys . | len) 1",
        "ge (len (keys .)) 2",
        "lt 1 (len .)",
        "not (le (len .) 1)",
        "not (or (eq (keys . | len) 0) (eq 1 (keys . | len)))",
    ] {
        let source = formatdoc! {r#"
            apiVersion: v1
            kind: Pod
            metadata:
              name: x
            spec:
              containers:
                - name: c
                  image: nginx
                  {{{{- with .Values.context }}}}
                  {{{{- if {more_than_one} }}}}
                  securityContext:
                    {{{{- omit . "enabled" | toYaml | nindent 8 }}}}
                  {{{{- end }}}}
                  {{{{- end }}}}
        "#};
        check_chart(
            more_than_one,
            &[("pod.yaml", &source)],
            &json!({"context": {}}),
            &[
                ("no member", json!({}), true),
                (
                    "one wrong member",
                    json!({"context": {"privileged": "later"}}),
                    true,
                ),
                (
                    "a wrong member and a right one",
                    json!({"context": {"privileged": "later", "runAsUser": 5}}),
                    false,
                ),
                (
                    "a wrong member and one that is not printed",
                    json!({"context": {"privileged": "later", "enabled": false}}),
                    false,
                ),
                (
                    "a wrong member and a null one",
                    json!({"context": {"privileged": "later", "runAsUser": null}}),
                    false,
                ),
                (
                    "two right members",
                    json!({"context": {"privileged": true, "runAsUser": 5}}),
                    true,
                ),
                (
                    "two unknown members",
                    json!({"context": {"privilegd": true, "user": 5}}),
                    false,
                ),
            ],
        )?;
    }
    Ok(())
}

/// A conditional `set` inside `with .Values` makes an empty map truthy so downstream demands fire.
#[test]
fn a_conditional_write_under_with_values_updates_map_truthiness() -> eyre::Result<()> {
    let template = indoc! {r#"
        {{- define "nats.fullname" -}}demo{{- end -}}
        {{- define "nats.defaultValues" -}}
        {{- if not .defaultValuesSet }}
          {{- $name := include "nats.fullname" . }}
          {{- with .Values }}
            {{- $_ := set .statefulSet "name" (.statefulSet.name | default $name) }}
          {{- end }}
          {{- $_ := set . "defaultValuesSet" true }}
        {{- end }}
        {{- end -}}
        {{- include "nats.defaultValues" . }}
        {{- with .Values.statefulSet }}
        apiVersion: apps/v1
        kind: StatefulSet
        metadata:
          name: {{ .name | quote }}
        spec:
          replicas: {{ $.Values.replicas }}
          serviceName: demo
          selector:
            matchLabels:
              app: demo
          template:
            metadata:
              labels:
                app: demo
            spec:
              containers:
                - name: app
                  image: {{ $.Values.image.repository | quote }}
        {{- end }}
    "#};
    check_chart(
        "conditional set under with .Values",
        &[("stateful-set.yaml", template)],
        &json!({"statefulSet": {}, "replicas": 1, "image": {"repository": "nats:2.10"}}),
        &[
            ("defaults", json!({}), true),
            (
                "custom name",
                json!({"statefulSet": {"name": "custom"}}),
                true,
            ),
            ("wrong replicas", json!({"replicas": "bad"}), false),
            ("wrong image", json!({"image": ["bad"]}), false),
            ("wrong statefulSet", json!({"statefulSet": "bad"}), false),
        ],
    )
}

/// A guarded `set` makes an empty map truthy on the write branch while preserving empty skips,
/// existing input keys, and non-map truthiness when the write does not run.
#[test]
fn a_guarded_conditional_write_preserves_empty_skip_and_nonmap_truthiness() -> eyre::Result<()> {
    let guarded = indoc! {r#"
        {{- if .Values.enable }}
        {{- $_ := set .Values.cfg "name" "demo" }}
        {{- end }}
        {{- if .Values.cfg }}
        apiVersion: apps/v1
        kind: StatefulSet
        metadata:
          name: demo
        spec:
          replicas: {{ .Values.replicas }}
          serviceName: demo
          selector:
            matchLabels:
              app: demo
          template:
            metadata:
              labels:
                app: demo
            spec:
              containers:
                - name: app
                  image: nginx
        {{- end }}
    "#};
    check_chart(
        "guarded set preserves empty skip and non-map truthiness",
        &[("guarded.yaml", guarded)],
        &json!({"enable": true, "cfg": {}, "replicas": 1}),
        &[
            ("defaults", json!({}), true),
            (
                "skip when disabled and empty",
                json!({"enable": false, "replicas": "bad"}),
                true,
            ),
            (
                "enabled writes key into empty map",
                json!({"enable": true, "replicas": "bad"}),
                false,
            ),
            (
                "disabled keeps non-empty map truthy",
                json!({"enable": false, "cfg": {"other": 1}, "replicas": "bad"}),
                false,
            ),
            (
                "disabled keeps existing written key truthy",
                json!({"enable": false, "cfg": {"name": "from-user"}, "replicas": "bad"}),
                false,
            ),
            (
                "disabled keeps non-map string truthy",
                json!({"enable": false, "cfg": "hello", "replicas": 2}),
                true,
            ),
            (
                "disabled catches bad replicas under truthy non-map",
                json!({"enable": false, "cfg": "hello", "replicas": "bad"}),
                false,
            ),
        ],
    )
}

/// Deleting an input map's explicit key excludes that key from remainder truth while keeping
/// unshadowed siblings and non-map values truthy.
#[test]
fn deleting_a_maps_only_key_excludes_it_from_input_remainder_truth() -> eyre::Result<()> {
    let template = indoc! {r#"
        {{- if .Values.drop }}
        {{- $_ := unset .Values.cfg "only" }}
        {{- end }}
        {{- if .Values.cfg }}
        apiVersion: apps/v1
        kind: StatefulSet
        metadata:
          name: cfg-sts
        spec:
          replicas: {{ .Values.replicas }}
          serviceName: demo
          selector:
            matchLabels:
              app: demo
          template:
            metadata:
              labels:
                app: demo
            spec:
              containers:
                - name: app
                  image: nginx
        {{- end }}
    "#};
    check_chart(
        "shadowed explicit unset on input map",
        &[("cfg.yaml", template)],
        &json!({"drop": true, "cfg": {"only": 1}, "replicas": 1}),
        &[
            ("defaults", json!({}), true),
            (
                "deleted sole input key skips",
                json!({"replicas": "bad"}),
                true,
            ),
            (
                "non-map truthy when drop false",
                json!({"drop": false, "cfg": "hello", "replicas": 2}),
                true,
            ),
            (
                "non-map truthy catches bad replicas",
                json!({"drop": false, "cfg": "hello", "replicas": "bad"}),
                false,
            ),
            (
                "kept key when drop false",
                json!({"drop": false, "replicas": "bad"}),
                false,
            ),
            (
                "unshadowed sibling in cfg",
                json!({"cfg": {"only": 1, "keep": 2}, "replicas": "bad"}),
                false,
            ),
        ],
    )
}

/// Deleting a merged map's explicit key excludes that key from both overwrite and non-overwrite
/// merge layers while respecting nil skipping on non-overwrite merges.
#[test]
fn deleting_a_maps_only_key_excludes_it_from_merged_remainder_truth() -> eyre::Result<()> {
    let template = indoc! {r#"
        {{- $mo := mergeOverwrite (deepCopy .Values.a) .Values.b }}
        {{- $_ := unset $mo "only" }}
        {{- if $mo }}
        apiVersion: apps/v1
        kind: StatefulSet
        metadata:
          name: overwrite-sts
        spec:
          replicas: {{ .Values.overwriteReplicas }}
          serviceName: demo
          selector:
            matchLabels:
              app: demo
          template:
            metadata:
              labels:
                app: demo
            spec:
              containers:
                - name: app
                  image: nginx
        {{- end }}
        ---
        {{- $m := merge (deepCopy .Values.a) .Values.b }}
        {{- $_ := unset $m "only" }}
        {{- if $m }}
          {{- if eq .Values.flag "bad" }}
            {{- fail "bad under nonempty non-overwrite merge" }}
          {{- end }}
        {{- end }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: merge-check
    "#};
    check_chart(
        "shadowed explicit unset on merged maps",
        &[("merged.yaml", template)],
        &json!({"a": {"only": 1}, "b": {}, "overwriteReplicas": 1, "flag": "ok"}),
        &[
            ("defaults", json!({}), true),
            (
                "deleted sole key in both overwrite merge arms skips",
                json!({"b": {"only": 2}, "overwriteReplicas": "bad"}),
                true,
            ),
            (
                "deleted sole key in both non-overwrite merge arms skips",
                json!({"b": {"only": 2}, "flag": "bad"}),
                true,
            ),
            (
                "nil sibling in non-overwrite merge skips",
                json!({"b": {"other": null}, "flag": "bad"}),
                true,
            ),
            (
                "nil sibling in overwrite merge is truthy",
                json!({"b": {"other": null}, "overwriteReplicas": "bad"}),
                false,
            ),
            (
                "unshadowed sibling in overwrite merge b",
                json!({"b": {"other": 2}, "overwriteReplicas": "bad"}),
                false,
            ),
            (
                "unshadowed sibling in overwrite merge a",
                json!({"a": {"only": 1, "keep": 2}, "overwriteReplicas": "bad"}),
                false,
            ),
            (
                "unshadowed sibling in non-overwrite merge b",
                json!({"b": {"other": 2}, "flag": "bad"}),
                false,
            ),
            (
                "unshadowed sibling in non-overwrite merge a",
                json!({"a": {"only": 1, "keep": 2}, "flag": "bad"}),
                false,
            ),
            (
                "valid repair under nonempty non-overwrite merge",
                json!({"b": {"other": 2}, "flag": "ok"}),
                true,
            ),
        ],
    )
}

/// One branch edits a map and nobody can tell from the input whether it is taken. The members
/// that no edit touches are the user's on both branches.
#[test]
fn a_map_edited_on_an_undecided_branch_keeps_its_other_members() -> eyre::Result<()> {
    for edit in [
        r#"$context = omit $context "runAsUser""#,
        r#"$context = mergeOverwrite (deepCopy $context) (dict "runAsUser" 5)"#,
        r#"$_ := set $context "runAsUser" 5"#,
        r#"$_ := unset $context "runAsUser""#,
    ] {
        for print in [r#"omit $context "enabled""#, "$context"] {
            let source = formatdoc! {r#"
                apiVersion: v1
                kind: Pod
                metadata:
                  name: x
                spec:
                  containers:
                    - name: c
                      image: nginx
                      {{{{- $context := .Values.context }}}}
                      {{{{- if or .Values.edit (.Capabilities.APIVersions.Has "example.org/v1") }}}}
                      {{{{- {edit} }}}}
                      {{{{- end }}}}
                      securityContext:
                        {{{{- {print} | toYaml | nindent 8 }}}}
            "#};
            let mut cases = vec![
                ("defaults", json!({}), true),
                (
                    "a flag",
                    json!({"context": {"privileged": false, "runAsUser": 5}}),
                    true,
                ),
                (
                    "a null flag",
                    json!({"context": {"privileged": null}}),
                    true,
                ),
                (
                    "a flag as text, edited",
                    json!({"edit": true, "context": {"privileged": "later"}}),
                    false,
                ),
                (
                    "a wrong member the edit takes away",
                    json!({"edit": true, "context": {"runAsUser": "later"}}),
                    true,
                ),
            ];
            // The schema leaves these open where the edit makes another map and all of it is printed.
            if print != "$context" || !edit.starts_with("$context = ") {
                cases.extend([
                    (
                        "a flag as text",
                        json!({"context": {"privileged": "later"}}),
                        false,
                    ),
                    (
                        "a default as text",
                        json!({"context": {"runAsNonRoot": "later"}}),
                        false,
                    ),
                    (
                        "an unknown member",
                        json!({"context": {"privilegd": false}}),
                        false,
                    ),
                ]);
            }
            check_chart(
                &format!("{edit}, then {print}"),
                &[("pod.yaml", &source)],
                &json!({"edit": false, "context": {"runAsNonRoot": true}}),
                &cases,
            )?;
        }
    }
    Ok(())
}

/// A chart writes one key into a map of the values where a switch is on. The other keys are the
/// user's on both branches, and so is the written one where the switch is off.
#[test]
fn a_map_written_on_one_branch_keeps_its_own_members() -> eyre::Result<()> {
    let mut cases = vec![("defaults".to_owned(), json!({}), true)];
    for read_only in [false, true] {
        for (name, context, valid) in [
            ("a flag", json!({"privileged": false}), true),
            ("a null flag", json!({"privileged": null}), true),
            ("a flag as text", json!({"privileged": "later"}), false),
            ("an unknown field", json!({"privilegd": false}), false),
            ("a list", json!(["a"]), false),
            (
                "the written key as text",
                json!({"readOnlyRootFilesystem": "later"}),
                read_only,
            ),
            (
                "the written key as null",
                json!({"readOnlyRootFilesystem": null}),
                true,
            ),
        ] {
            cases.push((
                format!("{name}, switch {read_only}"),
                json!({"readOnly": read_only, "context": context}),
                valid,
            ));
        }
    }
    for (context, print) in [
        (".Values.context", "$context"),
        (".Values.context | default dict", "$context"),
        (".Values.context", r#"omit $context "enabled""#),
    ] {
        let source = formatdoc! {r#"
            apiVersion: v1
            kind: Pod
            metadata:
              name: x
            spec:
              containers:
                - name: c
                  image: nginx
                  {{{{- $context := {context} }}}}
                  {{{{- if .Values.readOnly }}}}
                  {{{{- $_ := set $context "readOnlyRootFilesystem" true }}}}
                  {{{{- end }}}}
                  securityContext:
                    {{{{- {print} | toYaml | nindent 8 }}}}
        "#};
        check_chart(
            &format!("{context}, {print}"),
            &[("pod.yaml", &source)],
            &json!({"readOnly": false, "context": {}}),
            &cases,
        )?;
    }
    Ok(())
}

/// A pod prints the first context that a list of maps gives. An earlier file only tests one of
/// them, which changes no value.
#[test]
fn a_test_in_another_file_keeps_the_checks_of_a_chosen_map() -> eyre::Result<()> {
    let helpers = indoc! {r#"
        {{- define "context" -}}
        {{- $result := dict -}}
        {{- range . -}}
        {{- if and (hasKey . "contexts") (hasKey .contexts "pod") .contexts.pod -}}
        {{- $result = .contexts.pod -}}
        {{- break -}}
        {{- end -}}
        {{- if and (hasKey . "context") .context -}}
        {{- $result = .context -}}
        {{- break -}}
        {{- end -}}
        {{- end -}}
        {{- if $result }}{{ toYaml $result }}{{ end -}}
        {{- end -}}
    "#};
    let pod = indoc! {r#"
        apiVersion: v1
        kind: Pod
        metadata:
          name: x
        spec:
          securityContext: {{- include "context" (list .Values.own .Values) | nindent 4 }}
          containers:
            - name: c
              image: nginx
    "#};
    let test = indoc! {"
        {{- if .Values.context }}
        # printed
        {{- end }}
    "};
    let (wrong, right) = (json!({"runAsUser": "later"}), json!({"runAsUser": 5}));
    let cases = [
        ("defaults", json!({}), true),
        ("own", json!({"own": {"context": right}}), true),
        ("own as text", json!({"own": {"context": "later"}}), false),
        ("own wrong", json!({"own": {"context": wrong}}), false),
        (
            "own unknown field",
            json!({"own": {"context": {"runAsUsr": 5}}}),
            false,
        ),
        (
            "own pod wrong",
            json!({"own": {"contexts": {"pod": wrong}}}),
            false,
        ),
        (
            "own wrong, its pod taken",
            json!({"own": {"context": wrong, "contexts": {"pod": right}}}),
            true,
        ),
        ("shared wrong", json!({"context": wrong}), false),
        (
            "shared wrong, own taken",
            json!({"context": wrong, "own": {"context": right}}),
            true,
        ),
        (
            "shared pod wrong",
            json!({"contexts": {"pod": wrong}}),
            false,
        ),
        (
            "shared wrong, its pod taken",
            json!({"context": wrong, "contexts": {"pod": right}}),
            true,
        ),
    ];
    let defaults = json!({
        "context": {},
        "contexts": {"pod": {}},
        "own": {"context": {}, "contexts": {"pod": {}}},
    });
    check_chart(
        "a test in another file",
        &[
            ("_helpers.tpl", helpers),
            ("pod.yaml", pod),
            ("test.yaml", test),
        ],
        &defaults,
        &cases,
    )
}

/// Putting a map back into its own key changes no list inside it, so each item keeps its check.
#[test]
fn a_map_put_back_into_its_key_keeps_the_checks_of_its_items() -> eyre::Result<()> {
    let printed = indoc! {r"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: x
        data:
          {{- range $index, $item := .Values.agent.list }}
          i{{ $index }}: {{ $item.name | quote }}
          {{- end }}
    "};
    for (case, put) in [
        (
            "always",
            r#"{{- $_ := set .Values "agent" .Values.agent }}"#,
        ),
        (
            "on one path",
            r#"{{- if .Values.on }}{{- $_ := set .Values "agent" .Values.agent }}{{- end }}"#,
        ),
        (
            "after another map",
            r#"{{- $agent := .Values.agent }}{{- $_ := set .Values "agent" .Values.other }}{{- $_ := set .Values "agent" $agent }}"#,
        ),
    ] {
        check_chart(
            case,
            &[("configmap.yaml", &format!("{put}\n{printed}"))],
            &json!({"on": true, "agent": {"list": []}, "other": {}}),
            &[
                ("defaults", json!({}), true),
                ("items", json!({"agent": {"list": [{"name": "a"}]}}), true),
                ("a text item", json!({"agent": {"list": ["a"]}}), false),
                (
                    "a text item after a map",
                    json!({"agent": {"list": [{"name": "a"}, "b"]}}),
                    false,
                ),
            ],
        )?;
    }
    // The other map is what the loop reads once it stands at the key.
    check_chart(
        "another map at the key",
        &[(
            "configmap.yaml",
            &format!("{{{{- $_ := set .Values \"agent\" .Values.other }}}}\n{printed}"),
        )],
        &json!({"agent": {"list": []}, "other": {"list": []}}),
        &[
            ("defaults", json!({}), true),
            (
                "a text item, unread",
                json!({"agent": {"list": ["a"]}}),
                true,
            ),
            (
                "a text item, read",
                json!({"other": {"list": ["a"]}}),
                false,
            ),
        ],
    )
}

#[test]
fn merging_an_input_map_keeps_the_next_integer() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- $limits := default dict .Values.budget.limits }}
        {{- $result := mergeOverwrite .Values.budget (deepCopy (dict "limits" $limits)) }}
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          containers:
            - name: app
              image: demo
              resources: {{- toYaml $result | nindent 8 }}
          terminationGracePeriodSeconds: {{ .Values.grace }}
    "#};
    let prior = indoc! {r#"
        {{- if .Values.prepare }}
          {{- $extra := default dict .Values.budget.limits }}
          {{- $_ := mergeOverwrite .Values.budget (deepCopy (dict "limits" $extra)) }}
        {{- end }}
    "#};
    let defaults = json!({"budget": {"limits": {}, "requests": {}}, "prepare": false, "grace": 10});
    let files = [("pod.yaml", source), ("z.yaml", prior)];
    for count in 1..=files.len() {
        check_chart(
            "merged input",
            &files[..count],
            &defaults,
            &[
                ("integer", json!({}), true),
                ("string", json!({"grace": "later"}), false),
                ("earlier write", json!({"prepare": true}), true),
            ],
        )?;
    }
    Ok(())
}

/// Widening a mutated input-backed map keeps the unwritten input member leaf in `JoinedParts`.
///
/// Formatted `tpl` checks (`toString`) keep downstream Kubernetes validation on scalar and absent
/// values while still admitting action repairs and container-split `<no value>` marker repairs.
#[test]
fn a_widened_input_map_join_keeps_template_checks_and_repair_paths() -> eyre::Result<()> {
    // Nine dependent conditional `tpl` writes exceed `MAX_JOIN_LEAVES` (128), forcing both
    // `widened_join_member` (`Remainder::Input` -> `JoinedParts`) and same-epoch flattening.
    let writes = widened_redis_password_writes();
    let clear_resources = r#"{{ $_ := set .Values "resources" dict }}"#;
    let template = formatdoc! {r#"
        {{{{- $g := .Values.global.redis }}}}
        {writes}
        {{{{- $pw := index $g "password" }}}}
        {{{{- $out := tpl ($pw | toString) . }}}}
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: app
          annotations:
            pw: {{{{ $out | quote }}}}
        spec:
          selector:
            matchLabels:
              app: app
          template:
            metadata:
              labels:
                app: app
            spec:
              containers:
              - name: main
                image: nginx
                resources:
                  {{{{- toYaml .Values.resources | nindent 10 }}}}
    "#};
    let defaults = json!({
        "global": {"redis": {}},
        "fallback": "secret",
        "resources": {},
        "b1": false, "b2": false, "b3": false, "b4": false, "b5": false,
        "b6": false, "b7": false, "b8": false, "b9": false,
    });
    check_chart(
        "widened-input-map-join",
        &[("deploy.yaml", &template)],
        &defaults,
        &[
            ("defaults", json!({}), true),
            ("bad resources string", json!({"resources": "oops"}), false),
            (
                "bad resources requests string",
                json!({"resources": {"requests": "oops"}}),
                false,
            ),
            (
                "valid resources",
                json!({"resources": {"requests": {"cpu": "100m"}}}),
                true,
            ),
            (
                "plain string password still catches bad resources",
                json!({"global": {"redis": {"password": "plain"}}, "resources": "oops"}),
                false,
            ),
            (
                "null password still catches bad resources",
                json!({"global": {"redis": {"password": null}}, "resources": "oops"}),
                false,
            ),
            (
                "number password still catches bad resources",
                json!({"global": {"redis": {"password": 42}}, "resources": "oops"}),
                false,
            ),
            (
                "all branches active still catches bad resources",
                json!({
                    "b1": true, "b2": true, "b3": true, "b4": true, "b5": true,
                    "b6": true, "b7": true, "b8": true, "b9": true,
                    "resources": "oops",
                }),
                false,
            ),
            (
                "action repair in fallback when branch active",
                json!({
                    "b1": true,
                    "fallback": clear_resources,
                    "resources": "oops",
                }),
                true,
            ),
            (
                "action repair in password",
                json!({
                    "global": {"redis": {"password": clear_resources}},
                    "resources": "oops",
                }),
                true,
            ),
        ],
    )
}

fn widened_redis_password_writes() -> String {
    (1..=9)
        .map(|index| {
            formatdoc! {r#"
                {{{{- if .Values.b{index} }}}}
                {{{{- $v := index .Values.global.redis "password" | default .Values.fallback }}}}
                {{{{- $pw := tpl ($v | toString) . }}}}
                {{{{- $_ := set .Values.global.redis "password" $pw }}}}
                {{{{- end }}}}
            "#}
        })
        .collect()
}

/// Repeated widening over a cluster-secret `b64dec`, `randAlphaNum`, `tpl`, and input remainder
/// flattens same-epoch bounded `JoinedParts` and preserves downstream checks across calls.
#[test]
fn a_widened_join_with_cluster_secret_and_input_remainder_keeps_checks() -> eyre::Result<()> {
    let helpers = indoc! {r#"
        {{- define "chart.password" -}}
        {{- $g := .Values.global.redis -}}
        {{- $secret := lookup "v1" "Secret" .Release.Namespace "redis-secret" -}}
        {{- $pw := "" -}}
        {{- if .Values.useExplicit -}}
          {{- $pw = tpl (.Values.explicit | toString) . -}}
        {{- else if $secret -}}
          {{- $pw = index $secret.data "redis-password" | b64dec -}}
        {{- else if .Values.useGlobal -}}
          {{- $pw = index $g "password" -}}
        {{- else -}}
          {{- $pw = randAlphaNum 10 -}}
        {{- end -}}
        {{- $_ := set $g "password" $pw -}}
        {{- tpl ($pw | toString) . -}}
        {{- end -}}
    "#};
    let calls = (1..=8)
        .map(|index| {
            format!(
                r#"    p{index}: {{{{ if .Values.f{index} }}}}{{{{ include "chart.password" . | quote }}}}{{{{- else }}}}""{{{{- end }}}}"#
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let writer = r#"{{ $_ := set .Values "resources" dict }}"#;
    let template = formatdoc! {r"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: app
          annotations:
        {calls}
        spec:
          selector:
            matchLabels:
              app: app
          template:
            metadata:
              labels:
                app: app
            spec:
              containers:
              - name: main
                image: nginx
                resources:
                  {{{{- toYaml .Values.resources | nindent 10 }}}}
    "};
    let defaults = json!({
        "global": {"redis": {}},
        "explicit": "",
        "useExplicit": false,
        "useGlobal": true,
        "resources": {},
        "f1": false, "f2": false, "f3": false, "f4": false,
        "f5": false, "f6": false, "f7": false, "f8": false,
    });
    check_chart(
        "cluster-secret-and-input-remainder-8x",
        &[("_helpers.tpl", helpers), ("deploy.yaml", &template)],
        &defaults,
        &[
            ("defaults", json!({}), true),
            ("bad resources", json!({"resources": "oops"}), false),
            (
                "all branches active bad resources",
                json!({
                    "f1": true, "f2": true, "f3": true, "f4": true,
                    "f5": true, "f6": true, "f7": true, "f8": true,
                    "resources": "oops",
                }),
                false,
            ),
            (
                "action repair through global password",
                json!({
                    "f1": true,
                    "global": {"redis": {"password": writer}},
                    "resources": "oops",
                }),
                true,
            ),
        ],
    )
}

/// Widened `JoinedParts` respects nested input-map mutations, dynamic-key writes, and raw
/// `<no value>` emission on `null` or absent members.
#[test]
fn a_widened_input_map_join_respects_mutations_and_raw_nil_markers() -> eyre::Result<()> {
    // Nested map mutation on an input member that may also be a plain string.
    let nested_writes: String = (1..=9)
        .map(|index| {
            formatdoc! {r#"
                {{{{- if .Values.b{index} }}}}
                {{{{- $_ := set .Values.cfg "pw" (tpl (index .Values.cfg "pw" | toString) .) }}}}
                {{{{- end }}}}
            "#}
        })
        .collect();
    let nested_template = widened_nested_map_template(&nested_writes);
    let nested_defaults = json!({
        "cfg": {"pw": "plain"},
        "replicas": 1,
        "b1": false, "b2": false, "b3": false, "b4": false, "b5": false,
        "b6": false, "b7": false, "b8": false, "b9": false,
    });
    check_chart(
        "nested-map-mutation-widened-join",
        &[("deploy.yaml", &nested_template)],
        &nested_defaults,
        &[
            ("defaults", json!({}), true),
            (
                "string pw catches bad replicas",
                json!({"replicas": "bad"}),
                false,
            ),
            (
                "mutated map pw repairs bad replicas",
                json!({"cfg": {"pw": {}}, "replicas": "bad"}),
                true,
            ),
        ],
    )?;

    // Raw emission (`{{ .g.pw }}` inside `include` -> `tpl`) checks `strict_string == Some(false)`
    // over `JoinedParts`, catching bad replicas on plain strings while admitting container repairs.
    let raw_writes: String = (1..=9)
        .map(|index| {
            formatdoc! {r#"
                {{{{- if .Values.b{index} }}}}
                {{{{- $_ := set $g "pw" (tpl (index $g "pw" | toString) .) }}}}
                {{{{- end }}}}
            "#}
        })
        .collect();
    check_widened_raw_password_include(&raw_writes, &nested_defaults)?;

    // Raw emission (`{{ $v }}`) turns `null` or absent into `<no value>`, which `tpl` strips.
    let raw_template = formatdoc! {r#"
        {{{{- $g := dict "pw" .Values.cfg.pw }}}}
        {raw_writes}
        {{{{- $out := tpl (tpl "{{ {{{{- .g.pw -}}}}{{ $_ := set .Values \"replicas\" 1 }}}}" (dict "g" $g)) . }}}}
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: app
          annotations:
            out: {{{{ $out | quote }}}}
        spec:
          replicas: {{{{ .Values.replicas }}}}
          selector:
            matchLabels:
              app: app
          template:
            metadata:
              labels:
                app: app
            spec:
              containers:
              - name: main
                image: nginx
    "#};
    let raw_defaults = json!({
        "cfg": {},
        "replicas": 1,
        "b1": false, "b2": false, "b3": false, "b4": false, "b5": false,
        "b6": false, "b7": false, "b8": false, "b9": false,
    });
    check_chart(
        "raw-emit-nil-marker-widened-join",
        &[("deploy.yaml", &raw_template)],
        &raw_defaults,
        &[
            ("defaults", json!({}), true),
            (
                "null pw repairs bad replicas via stripped no-value marker",
                json!({"cfg": {"pw": null}, "replicas": "bad"}),
                true,
            ),
            (
                "absent pw repairs bad replicas via stripped no-value marker",
                json!({"replicas": "bad"}),
                true,
            ),
        ],
    )?;

    check_widened_dynamic_key_write(&nested_writes)
}

fn widened_nested_map_template(nested_writes: &str) -> String {
    formatdoc! {r#"
        {{{{- if kindIs "map" .Values.cfg.pw }}}}
        {{{{- $_ := set .Values.cfg.pw "injected" "{{{{ $_ := set .Values \"replicas\" 1 }}}}" }}}}
        {{{{- end }}}}
        {nested_writes}
        {{{{- $out := tpl (index .Values.cfg "pw" | toString) . }}}}
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: app
          annotations:
            out: {{{{ $out | quote }}}}
        spec:
          replicas: {{{{ .Values.replicas }}}}
          selector:
            matchLabels:
              app: app
          template:
            metadata:
              labels:
                app: app
            spec:
              containers:
              - name: main
                image: nginx
    "#}
}

fn check_widened_raw_password_include(
    raw_writes: &str,
    nested_defaults: &Value,
) -> eyre::Result<()> {
    let raw_include_helpers = indoc! {r#"
        {{- define "emit.pw" -}}{{- .g.pw -}}{{- end -}}
    "#};
    let raw_include_template = formatdoc! {r#"
        {{{{- $g := dict "pw" .Values.cfg.pw }}}}
        {raw_writes}
        {{{{- $out := tpl (include "emit.pw" (dict "g" $g)) . }}}}
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: app
          annotations:
            out: {{{{ $out | quote }}}}
        spec:
          replicas: {{{{ .Values.replicas }}}}
          selector:
            matchLabels:
              app: app
          template:
            metadata:
              labels:
                app: app
            spec:
              containers:
              - name: main
                image: nginx
    "#};
    let writer = r#"{{ $_ := set .Values "replicas" 1 }}"#;
    check_chart(
        "raw-emit-include-widened-join",
        &[
            ("_helpers.tpl", raw_include_helpers),
            ("deploy.yaml", &raw_include_template),
        ],
        nested_defaults,
        &[
            ("defaults", json!({}), true),
            (
                "plain string pw catches bad replicas",
                json!({"replicas": "bad"}),
                false,
            ),
            (
                "action repair in pw",
                json!({"cfg": {"pw": writer}, "replicas": "bad"}),
                true,
            ),
        ],
    )
}

fn check_widened_dynamic_key_write(nested_writes: &str) -> eyre::Result<()> {
    // Dynamic-key write to the input map invalidates direct input-leaf assumptions.
    let dyn_template = formatdoc! {r#"
        {nested_writes}
        {{{{- $_ := set .Values.cfg .Values.k "{{{{ $_ := set .Values \"replicas\" 1 }}}}" }}}}
        {{{{- $out := tpl (index .Values.cfg "pw" | toString) . }}}}
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: app
          annotations:
            out: {{{{ $out | quote }}}}
        spec:
          replicas: {{{{ .Values.replicas }}}}
          selector:
            matchLabels:
              app: app
          template:
            metadata:
              labels:
                app: app
            spec:
              containers:
              - name: main
                image: nginx
    "#};
    let dyn_defaults = json!({
        "cfg": {"pw": "plain"},
        "k": "other",
        "replicas": 1,
        "b1": false, "b2": false, "b3": false, "b4": false, "b5": false,
        "b6": false, "b7": false, "b8": false, "b9": false,
    });
    check_chart(
        "dynamic-key-write-widened-join",
        &[("deploy.yaml", &dyn_template)],
        &dyn_defaults,
        &[
            ("defaults", json!({}), true),
            (
                "dynamic key write to pw repairs bad replicas",
                json!({"k": "pw", "replicas": "bad"}),
                true,
            ),
        ],
    )
}

/// A text can bring its own quotes. Between them no character is an indicator, and only blanks or
/// a comment may follow the closing quote.
#[test]
fn a_text_in_its_own_quotes_is_one_scalar() -> eyre::Result<()> {
    // Each text, and whether it is a value without quotes. The schema leaves open what follows a
    // bare tag or anchor.
    let texts = [
        ("a: b", false),
        ("a:", false),
        (": a", false),
        ("a #b", true),
        ("- a: b", false),
        ("? a: b", false),
        ("[a: b", false),
        ("{a: b", false),
        ("&a", true),
        ("*a", false),
        ("!a", true),
        ("| a: b", false),
        ("> a: b", false),
        ("%a: b", false),
        ("@a: b", false),
        ("`a: b", false),
    ];
    let mut cases = Vec::new();
    for (text, bare) in texts {
        cases.push((text.to_owned(), bare));
        for quote in ['"', '\''] {
            for (after, valid) in [
                ("", true),
                (" ", true),
                ("# c", true),
                ("\t# c: d", true),
                (" x", false),
                ("x", false),
                (": x", false),
            ] {
                cases.push((format!("{quote}{text}{quote}{after}"), valid));
            }
        }
    }
    for (text, valid) in [
        // Escapes exist only in double quotes, and a doubled single quote stands for one.
        (r#""a\tb: c""#, true),
        (r#""a\"b: c""#, true),
        (r#""a: b\\""#, true),
        (r#""a\x41\u00e9\U0001F600: c""#, true),
        (r#""a\q: c""#, false),
        (r#""a\x4: c""#, false),
        (r#""a\ud800: c""#, false),
        (r#""a: b\""#, false),
        (r#""&a b: c""#, true),
        (r#""!a b: c""#, true),
        (r"'a\q: c'", true),
        ("'it''s: x'", true),
        ("'it's: x'", false),
        ("it's: x", false),
        ("\"a: b", false),
        ("'a: b", false),
        ("a: b\"", false),
        ("x \"a: b\"", false),
        ("\"a: b' ", false),
        ("\"a\u{1}: b\"", false),
    ] {
        cases.push((text.to_owned(), valid));
    }
    for (place, template) in [
        (
            "a mapping entry",
            indoc! {r"
                apiVersion: v1
                kind: ConfigMap
                metadata: {name: x}
                data:
                  a: b
                  text: {{ .Values.text }}
            "},
        ),
        (
            "a sequence item",
            indoc! {r"
                apiVersion: v1
                kind: Pod
                metadata: {name: x}
                spec:
                  containers:
                  - name: c
                    image: nginx
                    args:
                    - {{ .Values.text }}
            "},
        ),
    ] {
        let cases: Vec<_> = cases
            .iter()
            .map(|(text, valid)| (text, json!({"text": text}), *valid))
            .collect();
        check_chart(
            place,
            &[("text.yaml", template)],
            &json!({"text": "a"}),
            &cases,
        )?;
    }
    Ok(())
}

/// What a template prints in front of a fixed text still decides how the whole scalar is read: it
/// can open a comment, an alias, a list, a map or a quoted text.
#[test]
fn a_formatted_text_at_the_start_of_a_scalar_keeps_it_a_plain_text() -> eyre::Result<()> {
    let helper = indoc! {r#"
        {{- define "image" -}}
        {{- printf "%s:tag" .Values.name -}}
        {{- end -}}
    "#};
    for image in [
        r#"{{ printf "%s:tag" .Values.name }}"#,
        r#"{{ printf "%s:tag" (.Values.name | default "app") }}"#,
        r#"{{ include "image" . }}"#,
    ] {
        let pod = formatdoc! {"
            apiVersion: v1
            kind: Pod
            metadata: {{name: demo}}
            spec:
              containers:
                - name: app
                  image: {image}
        "};
        let name = |name: &str| json!({"name": name});
        check_chart(
            image,
            &[("_image.tpl", helper), ("pod.yaml", &pod)],
            &json!({"name": "app"}),
            &[
                ("word", json!({}), true),
                ("word that spells a bool", name("true"), true),
                ("comment behind a text", name("app #1"), true),
                ("comment behind a bool", name("true #1"), false),
                ("alias", name("*app"), false),
                ("open map", name("{app"), false),
                ("open list", name("[app"), false),
                ("text behind a quoted one", name("'app'"), false),
                ("key", name("app: 1"), false),
            ],
        )?;
    }
    Ok(())
}

/// `printf "%s"` prints a text as it is, so the scalar is read as the text itself is: a number, a
/// bool, a comment, an alias or a list where the text spells one.
#[test]
fn a_formatted_text_alone_is_read_as_its_input() -> eyre::Result<()> {
    let helper = indoc! {r#"
        {{- define "image" -}}
        {{- printf "%s" .Values.name -}}
        {{- end -}}
    "#};
    for image in [
        r#"{{ printf "%s" .Values.name }}"#,
        r#"{{ include "image" . }}"#,
    ] {
        let pod = formatdoc! {"
            apiVersion: v1
            kind: Pod
            metadata: {{name: demo}}
            spec:
              containers:
                - name: app
                  image: {image}
        "};
        let name = |name: &str| json!({"name": name});
        check_chart(
            image,
            &[("_image.tpl", helper), ("pod.yaml", &pod)],
            &json!({"name": "app"}),
            &[
                ("word", json!({}), true),
                ("comment behind a text", name("app #1"), true),
                ("number", name("12"), false),
                ("bool", name("true"), false),
                ("alias", name("*app"), false),
                ("open map", name("{app"), false),
                ("list item", name("- app"), false),
                ("key", name("app: 1"), false),
            ],
        )?;
    }
    Ok(())
}

#[test]
fn guarded_text_prints_a_string_written_back_to_its_source() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- define "read" -}}{{- printf "%v" (default "" .Values.code) -}}{{- end -}}
        {{- define "render" -}}
          {{- $s := toString (include "read" .) -}}
          {{- $v := "" -}}
          {{- if $s -}}{{- $v = tpl $s . -}}{{- else -}}{{- $v = randAlphaNum 10 -}}{{- end -}}
          {{- printf "%s" $v -}}
        {{- end -}}
        {{- range until 5 -}}{{- $_ := set $.Values "code" (include "render" $) -}}{{- end -}}
        apiVersion: v1
        kind: ConfigMap
        metadata: {name: demo}
        immutable: {{ .Values.flag }}
    "#};
    let repair = r#"{{ $_ := set .Values "flag" true }}ok"#;
    check_chart(
        "render into the same slot",
        &[("cm.yaml", source)],
        &json!({"flag":true,"code":""}),
        &[
            ("empty", json!({}), true),
            ("unchanged", json!({"code":"plain","flag":"bad"}), false),
            ("generated", json!({"flag":"bad"}), false),
            ("program", json!({"code":repair,"flag":"bad"}), true),
            (
                "marker exposes a program",
                json!({"code":"{<no value>{ $_ := set .Values \"flag\" true }}ok","flag":"bad"}),
                true,
            ),
        ],
    )
}

/// The json of a printed text says which of its words a condition chose.
#[test]
fn the_json_of_a_printed_choice_follows_the_choice() -> eyre::Result<()> {
    for text in [
        r#"print (ternary "zd" "abc" .Values.on)"#,
        r#"printf "%sd" (ternary "z" "abc" .Values.on)"#,
        r#"toString (ternary "zd" "abc" .Values.on)"#,
        r#"ternary "zd" "abc" .Values.on | quote | trimAll "\"""#,
    ] {
        let template = formatdoc! {r#"
            {{{{- if eq (toJson ({text})) (toJson "zd") }}}}
            {{{{- fail "refused" }}}}
            {{{{- end }}}}
        "#};
        check_chart(
            text,
            &[("json.yaml", &template)],
            &json!({"on": false}),
            &[("off", json!({}), true), ("on", json!({"on": true}), false)],
        )?;
    }
    Ok(())
}

/// The cases of a slot that prints a map or a list, or a raw text through `tpl`. A text that stays
/// one scalar however it is indented is none of `collections`.
fn slot_text_cases(field: &str, collections: [Value; 3]) -> Vec<(String, Value, bool)> {
    let accepted =
        collections
            .into_iter()
            .chain([json!(""), json!("# none"), json!("{{/* none */}}")]);
    let refused = [
        json!("not-a-value"),
        json!("3"),
        json!("true"),
        json!("a:b"),
        json!("'a: b'"),
        json!("one #two"),
        json!("one two"),
        json!(3),
        json!(true),
    ];
    accepted
        .map(|value| (value, true))
        .chain(refused.map(|value| (value, false)))
        .map(|(value, valid)| (format!("{field}: {value}"), json!({field: value}), valid))
        .collect()
}

/// A raw text printed in the slot of a map or a list may hold YAML of its own. One that stays a
/// scalar fills the slot with a scalar.
#[test]
fn a_text_in_the_slot_of_a_collection_is_no_plain_word() -> eyre::Result<()> {
    let source = indoc! {r#"
        apiVersion: v1
        kind: Pod
        metadata:
          name: x
          {{- if .Values.annotations }}
          annotations: {{- include "tplrender" (dict "value" .Values.annotations "context" $) | nindent 4 }}
          {{- end }}
        spec:
          priority: {{ .Values.priority }}
          {{- if .Values.nodeSelector }}
          nodeSelector: {{- include "tplrender" (dict "value" .Values.nodeSelector "context" $) | nindent 4 }}
          {{- end }}
          tolerations:
            {{- include "tplrender" (dict "value" .Values.tolerations "context" $) | nindent 4 }}
          containers:
            - name: app
              image: nginx
    "#};
    let mut cases = vec![
        ("defaults".to_owned(), json!({}), true),
        (
            "a wrong field".to_owned(),
            json!({"priority": "wrong"}),
            false,
        ),
        (
            "a wrong field before a text".to_owned(),
            json!({"priority": "wrong", "nodeSelector": "a: b"}),
            false,
        ),
        (
            "a quoted key".to_owned(),
            json!({"nodeSelector": r#""a": b"#}),
            true,
        ),
        // The program prints the colon that its own source does not show.
        (
            "a program that prints a map".to_owned(),
            json!({"nodeSelector": r#"a{{ ":" }} b"#}),
            true,
        ),
        (
            "an empty node".to_owned(),
            json!({"nodeSelector": "null", "tolerations": "~"}),
            true,
        ),
        (
            "flow collections".to_owned(),
            json!({"nodeSelector": "{a: b}", "tolerations": "[]"}),
            true,
        ),
    ];
    for field in ["annotations", "nodeSelector"] {
        cases.extend(slot_text_cases(
            field,
            [json!({"a": "b"}), json!("a: b"), json!("a:\n  b")],
        ));
    }
    cases.extend(slot_text_cases(
        "tolerations",
        [
            json!([{"key": "a"}]),
            json!("- key: a"),
            json!("-\n  key: a"),
        ],
    ));
    check_chart(
        "a text in the slot of a collection",
        &[("_helpers.tpl", TPLRENDER_HELPER), ("pod.yaml", source)],
        &json!({"priority": 1, "annotations": {}, "nodeSelector": {}, "tolerations": []}),
        &cases,
    )
}

/// Whether a loop over a number runs is known only for some spellings of the number. Inside the loop
/// a slot judges what it serializes and what it prints raw as it does outside.
#[test]
fn a_loop_over_a_number_keeps_the_demand_of_a_slot() -> eyre::Result<()> {
    let plain = indoc! {r#"
        {{- range $round := until (int .Values.count) }}
        apiVersion: v1
        kind: Pod
        metadata:
          name: x
        spec:
          nodeSelector: {{- include "tplrender" (dict "value" $.Values.nodeSelector "context" $) | nindent 4 }}
          priority: {{ $.Values.priority }}
          containers:
            - name: app
              image: nginx
        ---
        {{- end }}
    "#};
    // Each round prints what the round before left in a variable.
    let carried = indoc! {r#"
        {{- $seen := "" }}
        {{- range $round := until (int .Values.count) }}
        apiVersion: v1
        kind: Pod
        metadata:
          name: x
          annotations: {seen: {{ $seen | quote }}}
        spec:
          nodeSelector: {{- include "tplrender" (dict "value" $.Values.nodeSelector "context" $) | nindent 4 }}
          priority: {{ $.Values.priority }}
          containers:
            - name: app
              image: nginx
        ---
        {{- $seen = printf "%d" $round }}
        {{- end }}
    "#};
    let mut cases = vec![(
        "no round".to_owned(),
        json!({"count": 0, "nodeSelector": "word"}),
        true,
    )];
    cases.extend(slot_text_cases(
        "nodeSelector",
        [json!({"a": "b"}), json!("a: b"), json!("a:\n  b")],
    ));
    for (name, source) in [
        ("a slot in a loop over a number", plain),
        ("a slot in a loop that carries a variable", carried),
    ] {
        check_chart(
            name,
            &[("_helpers.tpl", TPLRENDER_HELPER), ("pod.yaml", source)],
            &json!({"count": 2, "priority": 1, "nodeSelector": {}}),
            &cases,
        )?;
    }
    Ok(())
}

/// Where not the type of the input decides how it is printed, a text can also be serialized, and
/// then it is one scalar whatever it spells.
#[test]
fn a_serialized_text_in_the_slot_of_a_collection_is_a_scalar() -> eyre::Result<()> {
    let source = indoc! {r"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: x
          labels: {{- ternary .Values.map (toYaml .Values.map) .Values.raw | nindent 4 }}
        data: {}
    "};
    check_chart(
        "a flag chooses the raw text",
        &[("configmap.yaml", source)],
        &json!({"raw": false, "map": {}}),
        &[
            ("defaults", json!({}), true),
            ("a serialized map", json!({"map": {"a": "b"}}), true),
            ("a serialized text", json!({"map": "a: b"}), false),
            ("a serialized word", json!({"map": "word"}), false),
            ("a raw text", json!({"raw": true, "map": "a: b"}), true),
            ("a raw word", json!({"raw": true, "map": "word"}), false),
            ("a raw map", json!({"raw": true, "map": {"a": "b"}}), false),
        ],
    )
}

const MAYBE_YAML_HELPER: &str = indoc! {r#"
    {{- define "maybe_yaml" -}}
    {{- if and .asYaml (not (typeIs "string" .value)) -}}
      {{- .value | toYaml -}}
    {{- else -}}
      {{- .value -}}
    {{- end -}}
    {{- end -}}
"#};

/// Where a non-text can also reach the raw-text branch, Go prints maps as `map[...]` and lists as
/// `[...]`, which YAML can still parse as a valid string or string list. Keep that arm under its
/// own guard, whether flat or inside a carried loop.
#[test]
fn a_raw_non_text_in_a_mixed_slot_keeps_its_raw_demand() -> eyre::Result<()> {
    let cm_flat = indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata: {name: demo}
        data:
          foo: {{- include "maybe_yaml" (dict "value" .Values.v "asYaml" .Values.asYaml) | nindent 4 }}
          bar: ok
    "#};
    let cm_carried = indoc! {r#"
        {{- $seen := "" }}
        {{- range $round := until (int .Values.count) }}
        apiVersion: v1
        kind: ConfigMap
        metadata: {name: demo, annotations: {seen: {{ $seen | quote }}}}
        data:
          foo: {{- include "maybe_yaml" (dict "value" $.Values.v "asYaml" $.Values.asYaml) | nindent 4 }}
          bar: ok
        ---
        {{- $seen = printf "%d" $round }}
        {{- end }}
    "#};
    let cm_cases = [
        ("defaults", json!({}), true),
        (
            "serialized map",
            json!({"asYaml": true, "v": {"a": "blue"}}),
            false,
        ),
        (
            "raw map",
            json!({"asYaml": false, "v": {"a": "blue"}}),
            true,
        ),
        ("raw string", json!({"asYaml": false, "v": "ok"}), true),
        ("raw int", json!({"asYaml": false, "v": 3}), false),
    ];
    for (name, source) in [
        ("raw map in flat configmap", cm_flat),
        ("raw map in carried loop configmap", cm_carried),
    ] {
        check_chart(
            name,
            &[("_helpers.tpl", MAYBE_YAML_HELPER), ("cm.yaml", source)],
            &json!({"count": 2, "asYaml": true, "v": "ok"}),
            &cm_cases,
        )?;
    }

    let pod_flat = indoc! {r#"
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          containers:
            - name: app
              image: nginx
              args: {{- include "maybe_yaml" (dict "value" .Values.v "asYaml" .Values.asYaml) | nindent 8 }}
              imagePullPolicy: Always
    "#};
    let pod_carried = indoc! {r#"
        {{- $seen := "" }}
        {{- range $round := until (int .Values.count) }}
        apiVersion: v1
        kind: Pod
        metadata: {name: demo, annotations: {seen: {{ $seen | quote }}}}
        spec:
          containers:
            - name: app
              image: nginx
              args: {{- include "maybe_yaml" (dict "value" $.Values.v "asYaml" $.Values.asYaml) | nindent 8 }}
              imagePullPolicy: Always
        ---
        {{- $seen = printf "%d" $round }}
        {{- end }}
    "#};
    let pod_cases = [
        ("defaults", json!({}), true),
        (
            "serialized int list",
            json!({"asYaml": true, "v": [1, 2]}),
            false,
        ),
        ("raw int list", json!({"asYaml": false, "v": [1, 2]}), true),
        ("raw word", json!({"asYaml": false, "v": "word"}), false),
    ];
    for (name, source) in [
        ("raw int list in flat pod", pod_flat),
        ("raw int list in carried loop pod", pod_carried),
    ] {
        check_chart(
            name,
            &[("_helpers.tpl", MAYBE_YAML_HELPER), ("pod.yaml", source)],
            &json!({"count": 2, "asYaml": true, "v": ["a"]}),
            &pod_cases,
        )?;
    }
    Ok(())
}

/// A place that takes a map or a list judges a raw text there alike, printed as it is or changed.
#[test]
fn a_raw_text_at_the_place_of_a_collection_is_no_plain_word() -> eyre::Result<()> {
    for change in ["", " | lower"] {
        let source = formatdoc! {r"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: x
              labels: {{{{ .Values.line{change} }}}}
              annotations: {{{{ .Values.block | lower | nindent 4 }}}}
            data: {{}}
        "};
        let first_column = formatdoc! {r"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: first-column
            data:
            {{{{ .Values.last{change} }}}}
        "};
        check_chart(
            change,
            &[
                ("configmap.yaml", &source),
                ("first-column.yaml", &first_column),
            ],
            &json!({"line": "{a: b}", "block": "a: b", "last": ""}),
            &[
                ("defaults", json!({}), true),
                ("null", json!({"line": "null", "block": "null"}), true),
                ("a flow map", json!({"block": "{a: b}"}), true),
                ("a colon at the end", json!({"block": "a:"}), true),
                ("a word", json!({"line": "word"}), false),
                ("a number", json!({"line": "3"}), false),
                (
                    "a word in a block",
                    json!({"line": "", "block": "word"}),
                    false,
                ),
                // The marker ends the document, and the next one is empty.
                ("a marker in the first column", json!({"last": "---"}), true),
                ("an end in the first column", json!({"last": "..."}), true),
            ],
        )?;
    }
    Ok(())
}

/// A chart prints maps of the values as text, some of it through `tpl`, decodes that text and
/// merges what comes out into one label map. Which map a label came from decides what is checked.
const MERGED_TEXTS: &str = indoc! {r#"
    {{- define "printed" -}}
    {{- $text := typeIs "string" .value | ternary .value (.value | toYaml) }}
    {{- if contains "{{" (toJson .value) }}
    {{- tpl $text .context }}
    {{- else }}
    {{- $text }}
    {{- end }}
    {{- end -}}
    {{- define "merged" -}}
    {{- $all := dict -}}
    {{- range .maps -}}
    {{- $all = include "printed" (dict "value" . "context" $.context) | fromYaml | merge $all -}}
    {{- end -}}
    {{ $all | toYaml }}
    {{- end -}}
    {{- define "labels" -}}
    {{- $own := dict "app" (printf "%s-app" .context.Release.Name) "chart" .context.Chart.Name -}}
    {{ template "merged" (dict "maps" (list .maps $own) "context" .context) }}
    {{- end -}}
"#};

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "the complete fixture scenario is clearest as one contiguous test"
)]
fn labels_merged_from_decoded_maps_keep_their_type() -> eyre::Result<()> {
    let cases = [
        ("defaults", json!({}), true),
        (
            "texts",
            json!({"first": {"a": "b"}, "second": {"c": "d"}}),
            true,
        ),
        (
            "a flag in the first map",
            json!({"first": {"a": true}}),
            false,
        ),
        (
            "a flag in the second map",
            json!({"second": {"a": true}}),
            false,
        ),
        ("a null member", json!({"first": {"a": null}}), true),
        (
            "null in both maps",
            json!({"first": {"a": null}, "second": {"a": null}}),
            true,
        ),
        (
            "a flag beside a null member",
            json!({"first": {"a": null, "b": true}}),
            false,
        ),
        ("a text that is no map", json!({"first": "text"}), true),
        ("a number as key", json!({"first": {"5": "x"}}), true),
        (
            "a number as key of a number",
            json!({"first": {"5": 1}}),
            false,
        ),
        (
            "a program",
            json!({"first": {"a": "{{ .Release.Name }}"}}),
            true,
        ),
        (
            "the same key",
            json!({"first": {"a": "b"}, "second": {"a": "c"}}),
            true,
        ),
    ];
    for (labels, first_wins, empty_wins) in [
        (
            "merge dict (fromYaml (toYaml .Values.first)) (fromYaml (toYaml .Values.second)) | toYaml",
            true,
            false,
        ),
        (
            "mergeOverwrite dict (fromJson (toJson .Values.second)) (fromJson (toJson .Values.first)) | toYaml",
            true,
            true,
        ),
        (
            r#"include "merged" (dict "maps" (list .Values.first .Values.second) "context" $)"#,
            true,
            false,
        ),
        (
            "merge dict (fromYaml (toYaml .Values.second)) (fromYaml (toYaml .Values.first)) | toYaml",
            false,
            false,
        ),
    ] {
        let source = formatdoc! {r"
            apiVersion: v1
            kind: Pod
            metadata:
              name: x
              labels: {{{{- {labels} | nindent 4 }}}}
            spec:
              containers: [{{name: c, image: nginx}}]
        "};
        let mut cases = cases.to_vec();
        cases.push((
            "a flag behind a null member",
            json!({"first": {"a": null}, "second": {"a": true}}),
            empty_wins,
        ));
        cases.push((
            "an empty text over a flag",
            json!({"first": {"a": ""}, "second": {"a": true}}),
            empty_wins,
        ));
        cases.push((
            "a list and a text",
            json!({"first": {"a": ["b"]}, "second": {"a": "c"}}),
            !first_wins,
        ));
        cases.push((
            "a flag behind a text",
            json!({"first": {"a": "b"}, "second": {"a": true}}),
            first_wins,
        ));
        cases.push((
            "a text behind a flag",
            json!({"first": {"a": true}, "second": {"a": "b"}}),
            !first_wins,
        ));
        check_chart(
            labels,
            &[("_helpers.tpl", MERGED_TEXTS), ("pod.yaml", &source)],
            &json!({"first": {}, "second": {}}),
            &cases,
        )?;
    }
    Ok(())
}

/// The label helper of a chart merges its own labels into those of the user, and the template
/// writes one more label below them. The printed map is never empty, whatever the user sets.
#[test]
fn a_label_written_below_merged_labels_leaves_them_checked() -> eyre::Result<()> {
    check_chart(
        "own labels",
        &[
            ("_helpers.tpl", MERGED_TEXTS),
            (
                "pod.yaml",
                indoc! {r#"
                    apiVersion: v1
                    kind: Pod
                    metadata:
                      name: x
                      labels: {{- include "labels" (dict "maps" .Values.labels "context" $) | nindent 4 }}
                        part: server
                    spec:
                      priority: {{ .Values.priority }}
                      containers: [{name: c, image: nginx}]
                "#},
            ),
        ],
        &json!({"labels": {}, "priority": 1}),
        &[
            ("defaults", json!({}), true),
            ("a text", json!({"labels": {"a": "b"}}), true),
            ("a flag", json!({"labels": {"a": true}}), false),
            ("a null label", json!({"labels": {"a": null}}), true),
            (
                "an own label as text",
                json!({"labels": {"app": "b"}}),
                true,
            ),
            (
                "an own label as number",
                json!({"labels": {"app": 1}}),
                false,
            ),
            (
                "an own label as null",
                json!({"labels": {"app": null}}),
                true,
            ),
            ("a text that is no map", json!({"labels": "text"}), true),
            ("a number as key", json!({"labels": {"5": "x"}}), true),
            ("a text as priority", json!({"priority": "high"}), false),
        ],
    )
}

/// The user may set the labels as a text, whose keys are not known. The map it is merged into is
/// not taken as empty then, and the label below it stays accepted.
#[test]
fn labels_from_a_text_are_not_taken_as_missing() -> eyre::Result<()> {
    check_chart(
        "labels as a text",
        &[
            ("_helpers.tpl", MERGED_TEXTS),
            (
                "pod.yaml",
                indoc! {r#"
                    apiVersion: v1
                    kind: Pod
                    metadata:
                      name: x
                      labels: {{- include "merged" (dict "maps" (list .Values.labels) "context" $) | nindent 4 }}
                        part: server
                    spec:
                      containers: [{name: c, image: nginx}]
                "#},
            ),
        ],
        &json!({"labels": {"tier": "web"}}),
        &[
            ("defaults", json!({}), true),
            ("a text of labels", json!({"labels": "a: b"}), true),
            (
                "a program",
                json!({"labels": {"a": "{{ .Release.Name }}"}}),
                true,
            ),
            ("no label", json!({"labels": {"tier": null}}), false),
            ("a flag", json!({"labels": {"a": true}}), false),
        ],
    )
}

/// Merged maps share the maps they hold with their sources. A key that the template writes into
/// one of those replaces the user's, wrong or not, and a source changed as a whole does not.
#[test]
fn a_map_written_after_its_merge_is_not_checked_as_the_user_set_it() -> eyre::Result<()> {
    for (written, cpu_replaced) in [
        (r#"$own.limits "cpu" "1""#, true),
        (r#"$merged.limits "cpu" "1""#, true),
        (r#"$own "limits" (dict "cpu" "1")"#, false),
    ] {
        let source = formatdoc! {r"
            apiVersion: v1
            kind: Pod
            metadata:
              name: x
            spec:
              priority: {{{{ .Values.priority }}}}
              containers:
                - name: c
                  image: nginx
                  {{{{- $own := fromYaml (toYaml .Values.resources) }}}}
                  {{{{- $merged := merge dict $own }}}}
                  {{{{- $_ := set {written} }}}}
                  resources: {{{{- toYaml $merged | nindent 8 }}}}
        "};
        check_chart(
            written,
            &[("pod.yaml", &source)],
            &json!({"resources": {"limits": {"memory": "1Gi"}}, "priority": 1}),
            &[
                ("defaults", json!({}), true),
                (
                    "a quantity",
                    json!({"resources": {"limits": {"cpu": "2"}}}),
                    true,
                ),
                (
                    "a flag as quantity",
                    json!({"resources": {"limits": {"cpu": true}}}),
                    cpu_replaced,
                ),
                ("a text as priority", json!({"priority": "high"}), false),
            ],
        )?;
    }
    Ok(())
}

/// The rounds of a loop print the same members beside the same rendered map, so what they prove
/// about its other members is one claim.
#[test]
fn a_loop_keeps_the_type_of_the_members_beside_a_written_one() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- range $shard := until (int .Values.shards) }}
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo-{{ $shard }}
        spec:
          containers:
            - name: app
              image: demo
              livenessProbe: {{- include "tplrender" (dict "value" (omit $.Values.probe "enabled") "context" $) | nindent 8 }}
                tcpSocket:
                  port: http
          terminationGracePeriodSeconds: {{ $.Values.grace }}
        ---
        {{- end }}
    "#};
    check_chart(
        "rendered probe in a loop",
        &[("_helpers.tpl", TPLRENDER_HELPER), ("pod.yaml", source)],
        &json!({"shards": 2, "grace": 10, "probe": {"enabled": true, "timeoutSeconds": 1}}),
        &[
            ("defaults", json!({}), true),
            ("text", json!({"probe": {"timeoutSeconds": "x"}}), false),
            ("fraction", json!({"probe": {"timeoutSeconds": 1.5}}), false),
            ("replaced below", json!({"probe": {"tcpSocket": 3}}), true),
            ("grace", json!({"grace": "x"}), false),
            (
                "no round",
                json!({"shards": 0, "grace": "x", "probe": {"timeoutSeconds": "x"}}),
                true,
            ),
        ],
    )
}

#[test]
fn an_alias_can_change_a_merged_map_before_it_is_printed() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- $result := mergeOverwrite .Values.options (dict "restartPolicy" "Always") }}
        {{- if .Values.repair }}
        {{- $_ := set .Values.options "<<" (dict "terminationGracePeriodSeconds" 10) }}
        {{- end }}
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          containers: [{name: app, image: demo}]
          terminationGracePeriodSeconds: {{ .Values.grace }}
          {{- toYaml $result | nindent 2 }}
    "#};
    check_chart(
        "write through the destination",
        &[("pod.yaml", source)],
        &json!({"options": {}, "grace": 10, "repair": false}),
        &[
            ("integer", json!({}), true),
            ("repaired", json!({"repair": true, "grace": "later"}), true),
        ],
    )
}

#[test]
fn a_merge_changes_a_map_an_earlier_merge_shared() -> eyre::Result<()> {
    let source = indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: config
        data:
        {{- $o := toYaml .Values.over | fromYaml }}
        {{- $p := toYaml .Values.extraOver | fromYaml }}
        {{- if .Values.merge }}
          MERGE
        {{- end }}
        {{- if .Values.peek }}
          {{- $_ := get $o "sub" }}
        {{- end }}
          val: {{ tpl (toString (get (get $o "sub") "b")) $ | quote }}
    "#};
    let defaults = json!({
        "merge": false, "peek": false, "config": {}, "over": {"sub": {"a": "1", "b": "ok"}},
        "extraOver": {}, "replicas": 1,
    });
    let repair = json!({"sub": {"b": REPAIR_REPLICAS}});
    let merges = [
        "{{- $c := toYaml .Values.config | fromYaml }}{{- $_ := mergeOverwrite (mergeOverwrite $c $o) $p }}",
        "{{- $_ := mergeOverwrite (dict) $o $p }}",
        "{{- $a := merge (dict) $o }}{{- $c := merge (dict) $a }}{{- $_ := mergeOverwrite $c $p }}",
        r#"{{- $c := omit $o "x" }}{{- $_ := mergeOverwrite $c $p }}"#,
    ];
    for merge in merges {
        check_chart(
            merge,
            &[
                ("z-config.yaml", &source.replace("MERGE", merge)),
                ("a-deployment.yaml", SLOT_CONSUMER),
            ],
            &defaults,
            &[
                ("defaults", json!({}), true),
                ("no merge", json!({"replicas": "abc"}), false),
                (
                    "unused repair",
                    json!({"extraOver": repair, "replicas": "abc"}),
                    false,
                ),
                (
                    "merge without a repair",
                    json!({"merge": true, "replicas": "abc"}),
                    false,
                ),
                (
                    "shared map",
                    json!({"merge": true, "extraOver": repair, "replicas": "abc"}),
                    true,
                ),
                (
                    "shared map used on one branch",
                    json!({
                        "merge": true, "peek": true, "extraOver": repair, "replicas": "abc"
                    }),
                    true,
                ),
            ],
        )?;
    }
    Ok(())
}

/// Two merges into decoded maps share a child. Each name of it reads what the merges left there.
#[test]
fn every_name_of_a_twice_merged_child_reads_the_same_member() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- $config := toYaml .Values.config | fromYaml }}
        {{- $over := toYaml .Values.over | fromYaml }}
        {{- $last := toYaml .Values.last | fromYaml }}
        {{- $_ := mustMergeOverwrite (mustMergeOverwrite $config $over) $last }}
        apiVersion: apps/v1
        kind: Deployment
        metadata: {name: worker}
        spec:
          replicas: {{ get (get $over "sub") "count" }}
          selector: {matchLabels: {app: worker}}
          template:
            metadata: {labels: {app: worker}}
            spec:
              containers: [{name: main, image: nginx}]
    "#};
    let count = |value: Value| json!({"sub": {"count": value}});
    check_chart(
        "child of two merges",
        &[("worker.yaml", source)],
        &json!({"config": {}, "over": {"sub": {"count": 1}}, "last": {}}),
        &[
            ("defaults", json!({}), true),
            ("wrong", json!({"over": count(json!("abc"))}), false),
            (
                "wrong in the last",
                json!({"last": count(json!("abc"))}),
                false,
            ),
            (
                "repaired by the last",
                json!({"over": count(json!("abc")), "last": count(json!(2))}),
                true,
            ),
            (
                "child of the first",
                json!({"config": count(json!(3)), "over": count(json!("abc"))}),
                false,
            ),
        ],
    )
}

/// Merging one map a second time brings its members nothing new, so a program printed from the
/// result holds only what the two maps held.
#[test]
fn a_map_merged_twice_brings_the_same_strings() -> eyre::Result<()> {
    let once = indoc! {"
        {{- $_ := mustMerge $copy.labels $copy.extra }}
        {{- $_ := tpl (toYaml $copy.labels) $ }}
    "};
    let account = indoc! {"
        {{- if .Values.account.create }}
        apiVersion: v1
        kind: ServiceAccount
        metadata: {name: account}
        {{- end }}
    "};
    for merges in [
        once.repeat(2),
        format!("{{{{- range list 1 2 }}}}{once}{{{{- end }}}}"),
    ] {
        let program = format!("{{{{- $copy := deepCopy .Values }}}}{merges}");
        let repair = r#"{{ $_ := set .Values "account" (dict "create" false) }}"#;
        check_chart(
            "map merged twice",
            &[("z.yaml", &program), ("account.yaml", account)],
            &json!({"labels": {}, "extra": {}, "account": {"create": false}}),
            &[
                ("defaults", json!({}), true),
                ("account is no map", json!({"account": []}), false),
                (
                    "plain labels",
                    json!({"labels": {"a": "x"}, "extra": {"b": "y"}, "account": []}),
                    false,
                ),
                (
                    "repaired by a label",
                    json!({"extra": {"b": repair}, "account": []}),
                    true,
                ),
            ],
        )?;
    }
    Ok(())
}

/// The arguments of `merge` are evaluated first, and a program of the user can take a key out of
/// the map that `merge` then reads.
#[test]
fn a_program_may_empty_the_map_before_the_merge() -> eyre::Result<()> {
    let unset = r#"{{ $_ := unset .Values.base "k" }}"#;
    for merged in [
        "merge .Values.base (fromYaml (tpl .Values.program .))",
        "merge (dict) .Values.base (fromYaml (tpl .Values.program .))",
    ] {
        let template = formatdoc! {r#"
            {{{{- if {merged} }}}}
            {{{{- fail "the map holds a key" }}}}
            {{{{- end }}}}
        "#};
        check_chart(
            merged,
            &[("base.yaml", &template)],
            &json!({"base": {}, "program": ""}),
            &[
                ("an empty map", json!({}), true),
                ("a key", json!({"base": {"k": 1}}), false),
                (
                    "a key that the program takes out",
                    json!({"base": {"k": 1}, "program": unset}),
                    true,
                ),
                (
                    "a key and a program that only prints",
                    json!({"base": {"k": 1}, "program": "j: 1"}),
                    false,
                ),
            ],
        )?;
    }
    Ok(())
}

/// A chart that adds a printed text to a copied map and then runs every member keeps its later
/// checks. The map either had the key or got it, so no condition may ask for both at once.
#[test]
fn a_text_added_to_a_map_that_runs_keeps_later_checks() -> eyre::Result<()> {
    let config = indoc! {r#"
        {{- $config := deepCopy .Values.config | merge (dict "core" dict) }}
        {{- if semverCompare ">=3.0.0" .Values.version -}}
        {{- if not (hasKey $config.core "url") -}}
        {{- $_ := set $config.core "url" (printf "http://%s/" .Values.name) -}}
        {{- end -}}
        {{- end }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: config
        data:
          app.cfg: |-
            {{- range $section, $settings := $config }}
            [{{ $section }}]
            {{- range $key, $value := $settings }}
            {{ $key }} = {{ tpl ($value | toString) $ }}
            {{- end }}
            {{ end }}
    "#};
    let deployment = indoc! {r"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: worker
        spec:
          replicas: {{ .Values.worker.replicas }}
          selector:
            matchLabels:
              app: worker
          template:
            metadata:
              labels:
                app: worker
            spec:
              containers:
                - name: main
                  image: nginx
    "};
    let writer = r#"{{ $_ := set .Values.worker "replicas" 1 }}"#;
    let mut cases = Vec::new();
    for version in ["2.9.0", "3.2.0"] {
        // Only a version that prints the name runs what the name holds.
        let prints = version.starts_with('3');
        for (case, values, valid) in [
            ("defaults", json!({}), true),
            ("replicas", json!({"worker": {"replicas": "abc"}}), false),
            (
                "replicas, another section",
                json!({"config": {"api": {"port": 1}}, "worker": {"replicas": "abc"}}),
                false,
            ),
            (
                "a name that repairs the replicas",
                json!({"name": writer, "worker": {"replicas": "abc"}}),
                prints,
            ),
            (
                "a member that repairs the replicas",
                json!({"config": {"core": {"more": writer}}, "worker": {"replicas": "abc"}}),
                true,
            ),
        ] {
            let mut values = values;
            values["version"] = json!(version);
            cases.push((format!("{version}: {case}"), values, valid));
        }
    }
    check_chart(
        "a text added to a map that runs",
        &[("z-config.yaml", config), ("deployment.yaml", deployment)],
        &json!({
            "version": "3.2.0",
            "name": "",
            "config": {"core": {"level": "info"}},
            "worker": {"replicas": 1},
        }),
        &cases,
    )
}

#[test]
fn suffix_after_a_compact_json_item_with_a_computed_key() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- define "ports" -}}
        {{- $ports := dict -}}
        {{- range .Values.servers -}}
          {{- $_ := set $ports (toString .port) true -}}
        {{- end -}}
        {{- range $port, $_ := $ports -}}
          {{- $item := dict "containerPort" ($port | int) "name" (printf "udp-%s" $port) -}}
          {{- printf "- %s\n" (toJson $item) -}}
        {{- end -}}
        {{- end -}}
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
        spec:
          containers:
          - name: demo
            image: nginx
            ports:
        {{ include "ports" . | indent 4 }}
          terminationGracePeriodSeconds: {{ .Values.grace }}
    "#};
    check_chart(
        "JSON item",
        &[("pod.yaml", source)],
        &json!({"servers": [{"port": 53}], "grace": 1}),
        &[
            ("integer", json!({}), true),
            ("text", json!({"grace": "later"}), false),
            ("escaped", json!({"servers": [{"port": "1\"\n#"}]}), true),
            (
                "escaped then text",
                json!({"servers": [{"port": "1\"\n#"}], "grace": "later"}),
                false,
            ),
        ],
    )
}

fn suffix_after_text(expression: &str, helpers: &str) -> eyre::Result<()> {
    let source = formatdoc! {"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: demo
        data:
          text: {expression}
        immutable: {{{{ .Values.flag }}}}
    "};
    check_chart(
        expression,
        &[("config.yaml", &source), ("_helpers.tpl", helpers)],
        &json!({"word": "demo.example--", "size": 20, "flag": false}),
        &[
            ("boolean", json!({}), true),
            ("text", json!({"flag": "later"}), false),
            ("changed", json!({"word": "other", "flag": true}), true),
            (
                "changed then text",
                json!({"word": "other", "flag": "later"}),
                false,
            ),
        ],
    )
}

#[test]
fn suffix_after_a_recursive_string_edit() -> eyre::Result<()> {
    let helpers = indoc! {r#"
        {{- define "strip" -}}
        {{- if hasSuffix "-" . -}}
        {{- include "strip" (trimSuffix "-" .) -}}
        {{- else -}}{{ . }}{{- end -}}
        {{- end -}}
    "#};
    suffix_after_text(
        r#"{{ include "strip" (printf "%s-%s" .Release.Namespace (.Values.word | replace "-" "--") | trunc 63) }}"#,
        helpers,
    )
}

#[test]
fn suffix_after_a_literal_regex_replacement() -> eyre::Result<()> {
    suffix_after_text(
        r#""{{ printf "$(%s_SERVICE_HOST)" (regexReplaceAll "-" .Values.word "_") | upper }}""#,
        "",
    )
}

#[test]
fn suffix_after_a_piece_of_a_digest() -> eyre::Result<()> {
    suffix_after_text(
        r#""{{ printf "%s-app-%s" .Values.word (substr 0 10 (.Values.word | sha256sum)) }}""#,
        "",
    )
}

#[test]
fn suffix_after_a_printed_float() -> eyre::Result<()> {
    suffix_after_text("--cache={{ print (mulf 5 .Values.size | floor) }}", "")
}

#[test]
fn suffix_after_printing_each_piece_of_a_split() -> eyre::Result<()> {
    let helpers = indoc! {r#"
        {{- define "parts" -}}
        {{- range $index, $part := split "." .Values.word -}}
        dc={{ $part }},
        {{- end -}}
        {{- end -}}
    "#};
    suffix_after_text(r#"{{ include "parts" . | trimSuffix "," }}"#, helpers)
}

#[test]
fn suffix_after_ten_edits_depends_on_all_ten_inputs() -> eyre::Result<()> {
    let mut source = String::from(indoc! {"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: demo
        data:
    "});
    let mut defaults = json!({"flag": false});
    for i in 0..10 {
        writeln!(source, "  text{i}: {{{{ substr 0 63 .Values.v{i} }}}}")?;
        defaults[format!("v{i}")] = json!("word");
    }
    source.push_str("immutable: {{ .Values.flag }}\n");
    check_chart(
        "each edit",
        &[("config.yaml", &source)],
        &defaults,
        &[
            ("boolean", json!({}), true),
            ("text", json!({"flag": "later"}), false),
            (
                "quote at start",
                json!({"v0": "\"open", "flag": "end\""}),
                true,
            ),
            (
                "quote in middle",
                json!({"v5": "'open", "flag": "end'"}),
                true,
            ),
            (
                "new line",
                json!({"v9": "x\n  b: \"open", "flag": "end\""}),
                true,
            ),
            ("block", json!({"v0": "|\n    a"}), true),
            (
                "headers",
                json!({"v1":"!!str word", "v2":"&a x", "v3":"x # y", "v4":"---"}),
                true,
            ),
        ],
    )
}

#[test]
fn suffix_after_an_edit_can_belong_to_an_open_flow_value() -> eyre::Result<()> {
    let source = indoc! {"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: demo
        data: {{ substr 0 63 .Values.fields }}
        immutable: {{ .Values.flag }}
    "};
    check_chart(
        "flow value",
        &[("config.yaml", source)],
        &json!({"fields": "{key: x}", "flag": false}),
        &[
            ("closed", json!({}), true),
            (
                "open",
                json!({"fields": "{key: \"open", "flag": "end\"}"}),
                true,
            ),
        ],
    )
}

#[test]
fn a_recursive_return_can_add_a_quote() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- define "label" -}}
        {{- if hasSuffix "-" . -}}
        {{- include "label" (trimSuffix "-" .) -}}
        {{- else -}}"hello{{- end -}}
        {{- end -}}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: demo
        data:
          text: {{ include "label" (printf "%s-%s" .Release.Namespace .Values.word) }}
        immutable: {{ .Values.flag }}
    "#};
    check_chart(
        "quote inside recursion",
        &[("config.yaml", source)],
        &json!({"word": "demo--", "flag": "end\""}),
        &[
            ("two calls", json!({}), true),
            ("no suffix", json!({"word": "word"}), true),
        ],
    )
}

#[test]
fn the_length_of_a_literal_split_decides_which_field_is_printed() -> eyre::Result<()> {
    for expression in [
        r#"eq 1 (len (split "." $value))"#,
        r#"le (len (splitn "." 2 $value)) 1"#,
        r#"lt (len (splitList "." $value)) 2"#,
    ] {
        let template = formatdoc! {r#"
            {{{{- $value := .Values.word | trimSuffix "-suffix" }}}}
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: demo
            {{{{- if {expression} }}}}
            immutable: {{{{ .Values.single }}}}
            {{{{- else }}}}
            immutable: {{{{ .Values.many }}}}
            {{{{- end }}}}
        "#};
        check_chart(
            expression,
            &[("config.yaml", &template)],
            &json!({ "word": "x", "single": false, "many": true }),
            &[
                ("single", json!({"single": "bad"}), false),
                ("unused", json!({"many": "bad"}), true),
                ("empty", json!({"word": "", "single": "bad"}), false),
                ("literal dot", json!({"word": ".", "single": "bad"}), true),
                ("two", json!({"word": "x.y", "many": "bad"}), false),
                ("repeated", json!({"word": "a..b", "single": "bad"}), true),
                (
                    "trailing",
                    json!({"word": "a.-suffix", "many": "bad"}),
                    false,
                ),
                ("leading", json!({"word": ".a", "single": "bad"}), true),
                ("default", json!({}), true),
            ],
        )?;
    }
    Ok(())
}

#[test]
fn range_length_and_json_observe_the_same_collection() -> eyre::Result<()> {
    // Each observed member triggers a second range whose operand distinguishes the two paths.
    for (name, source) in [
        (
            "frozen-map",
            indoc! {r#"
                {{- $m := dict "keep" (index (dict) "missing") "skip" 1 -}}
                {{- $_ := unset $m "skip" -}}
                {{- $saved := toJson $m -}}
                {{- $_ := set $m "next" "text" -}}
                {{- if and (eq (len $m) 2) (eq $saved "{\"keep\":null}") -}}
                  {{- range $k, $v := $m -}}
                    {{- if eq $k "keep" -}}{{- range $.Values.items -}}{{- end -}}{{- end -}}
                  {{- end -}}
                {{- end -}}
                apiVersion: v1
                kind: ConfigMap
                metadata: {name: demo}
            "#},
        ),
        (
            "subslice",
            indoc! {r#"
                {{- $s := slice (splitList "-" "x-y-z") 1 3 -}}
                {{- if and (eq (len $s) 2) (eq (toJson $s) "[\"y\",\"z\"]") -}}
                  {{- range $i, $v := $s -}}
                    {{- if and (eq $i 1) (eq $v "z") -}}{{- range $.Values.items -}}{{- end -}}{{- end -}}
                  {{- end -}}
                {{- end -}}
                apiVersion: v1
                kind: ConfigMap
                metadata: {name: demo}
            "#},
        ),
        (
            "live-slots",
            indoc! {r#"
                {{- $s := splitList "," "b,a" -}}
                {{- $saved := toJson $s -}}
                {{- range $i, $v := $s -}}
                  {{- if eq $i 0 -}}{{- $_ := sortAlpha $s -}}{{- end -}}
                  {{- if and (eq $i 0) (eq $v "a") (eq $saved "[\"b\",\"a\"]") -}}
                    {{- range $.Values.items -}}{{- end -}}
                  {{- end -}}
                {{- end -}}
                apiVersion: v1
                kind: ConfigMap
                metadata: {name: demo}
            "#},
        ),
        (
            "repeated",
            indoc! {r#"
                {{- $s := list "first" "last" -}}
                {{- $both := concat $s $s -}}
                {{- if and (eq (len $both) 4) (eq (toJson $both) "[\"first\",\"last\",\"first\",\"last\"]") -}}
                  {{- range $i, $v := $both -}}
                    {{- if eq $i 3 -}}{{- range $.Values.items -}}{{- end -}}{{- end -}}
                  {{- end -}}
                {{- end -}}
                apiVersion: v1
                kind: ConfigMap
                metadata: {name: demo}
            "#},
        ),
    ] {
        check_chart(
            name,
            &[("config.yaml", source)],
            &json!({"items": []}),
            &[
                ("empty", json!({}), true),
                ("one entry", json!({"items": ["entry"]}), true),
                ("cannot range over text", json!({"items": "wrong"}), false),
            ],
        )?;
    }
    Ok(())
}

/// An earlier true operand forces the read even when the final operand depends on a loop.
#[test]
fn len_of_decoded_silent_loop_list_keeps_guarded_resource_checks() -> eyre::Result<()> {
    let helpers = indoc! {r#"
        {{- define "items" -}}
        {{- $c := .Values.f | default list -}}
        {{- if (((.Values.dd.auto).w).enabled) -}}{{- $c = append $c "x" -}}{{- end -}}
        {{- $out := list -}}
        {{- range $x := $c -}}
        {{- if ne $x "z" -}}{{- $out = append $out $x -}}{{- end -}}
        {{- end -}}
        {{- $out | uniq | toYaml -}}
        {{- end -}}
        {{- define "add" -}}
        {{- if not .Values.d -}}false{{- else -}}
        {{- $u := true -}}
        {{- range $k, $v := .Values.a -}}{{- if eq "m" $k -}}{{- $u = false -}}{{- end -}}{{- end -}}
        {{- range $k, $v := .Values.c -}}{{- if eq "n" $k -}}{{- $u = false -}}{{- end -}}{{- end -}}
        {{- if eq $u true -}}
        {{- if and (eq (len (include "items" . | fromYamlArray)) 0) (not .Values.e) -}}
        {{- $u = false -}}
        {{- end -}}
        {{- end -}}
        {{- $u -}}
        {{- end -}}
        {{- end -}}
        {{- define "need" -}}
        {{- if or .Values.a .Values.b .Values.c (eq (include "add" .) "true") -}}
        true
        {{- else -}}
        false
        {{- end -}}
        {{- end -}}
    "#};
    let cm = indoc! {r#"
        {{- if .Values.ts }}{{- $x := include "need" . }}{{- end }}
        {{- if eq (include "need" .) "true" }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: demo
        data:
        {{- if .Values.nested.flag.enabled }}
          k: "v"
        {{- end }}
        {{- end -}}
    "#};
    check_chart(
        "len of decoded silent-loop list keeps guarded checks",
        &[("_helpers.tpl", helpers), ("cm.yaml", cm)],
        &json!({
            "a": {},
            "b": false,
            "c": {},
            "d": true,
            "e": false,
            "f": [],
            "dd": {"auto": {"w": {"enabled": false}}},
            "ts": false,
            "nested": {"flag": {"enabled": false}}
        }),
        &[
            ("defaults", json!({}), true),
            ("b enables cm, valid", json!({"b": true}), true),
            ("no read", json!({"b": false, "nested": "bad"}), true),
            (
                "b enables cm, bad nested parent",
                json!({"b": true, "nested": "bad"}),
                false,
            ),
            (
                "b enables cm, bad nested child",
                json!({"b": true, "nested": {"flag": "bad"}}),
                false,
            ),
        ],
    )
}

#[test]
fn guarded_sequence_readers_agree_on_the_surviving_positions() -> eyre::Result<()> {
    let optional = indoc! {r#"
        {{- $items := list "first" -}}
        {{- if .Values.flag -}}
          {{- $items = append $items "a" -}}
          {{- $items = append $items "b" -}}
        {{- end -}}
        {{- $items = append $items "last" -}}
    "#};
    let middle = indoc! {r#"
        {{- $items := list "first" "left" "last" -}}
        {{- if .Values.flag -}}
          {{- $items = list "first" "right" "last" -}}
        {{- end -}}
    "#};
    for (name, setup, condition, long_enough) in [
        (
            "length",
            optional,
            r"{{- if eq (len $items) 4 -}}{{- range $.Values.items -}}{{- end -}}{{- end -}}",
            true,
        ),
        (
            "index",
            optional,
            r#"{{- if eq (index $items 1) "a" -}}{{- range $.Values.items -}}{{- end -}}{{- end -}}"#,
            true,
        ),
        (
            "join",
            optional,
            r#"{{- if eq (join "," $items) "first,a,b,last" -}}{{- range $.Values.items -}}{{- end -}}{{- end -}}"#,
            true,
        ),
        (
            "has",
            optional,
            r#"{{- if has "b" $items -}}{{- range $.Values.items -}}{{- end -}}{{- end -}}"#,
            true,
        ),
        (
            "range",
            optional,
            r#"{{- range $i, $v := $items -}}{{- if and (eq $i 3) (eq $v "last") -}}{{- range $.Values.items -}}{{- end -}}{{- end -}}{{- end -}}"#,
            true,
        ),
        (
            "prepend",
            optional,
            r#"{{- if eq (index (prepend $items "zero") 2) "a" -}}{{- range $.Values.items -}}{{- end -}}{{- end -}}"#,
            true,
        ),
        (
            "shared ends",
            middle,
            r#"{{- if eq (index $items 1) "right" -}}{{- range $.Values.items -}}{{- end -}}{{- end -}}"#,
            true,
        ),
        (
            "short index",
            optional,
            r#"{{- if eq (index $items 3) "last" -}}{{- range $.Values.items -}}{{- end -}}{{- end -}}"#,
            false,
        ),
        (
            "reverse",
            optional,
            r#"{{- if eq (index (reverse $items) 1) "b" -}}{{- range $.Values.items -}}{{- end -}}{{- end -}}"#,
            true,
        ),
    ] {
        let template = formatdoc! {"
            {setup}{condition}
            apiVersion: v1
            kind: ConfigMap
            metadata: {{name: demo}}
        "};
        check_chart(
            name,
            &[("config.yaml", &template)],
            &json!({"flag": false, "items": []}),
            &[
                ("skipped", json!({}), long_enough),
                ("unused", json!({"items": "wrong"}), long_enough),
                ("present", json!({"flag": true}), true),
                ("used", json!({"flag": true, "items": "wrong"}), false),
            ],
        )?;
    }
    Ok(())
}

#[test]
fn two_branches_share_the_length_of_a_literal_split() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- $tag := .Values.label | toString | trimSuffix "-suffix" -}}
        {{- $count := len (split "." $tag) -}}
        {{- if and (eq $count 1) (eq $tag "1") -}}
          {{- $tag = "1.5.0" -}}
        {{- end -}}
        {{- if and (eq $count 1) (or (eq $tag "2") (eq $tag "next")) -}}
          {{- $tag = "3.7.2" -}}
        {{- end -}}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: demo
        {{- if eq $tag "3.7.2" }}
        immutable: {{ .Values.flag.check }}
        {{- end }}
    "#};
    check_chart(
        "shared length",
        &[("config.yaml", source)],
        &json!({"label": "3.7.2", "flag": {"check": false}}),
        &[
            ("read", json!({}), true),
            ("wrong receiver", json!({"flag": "bad"}), false),
            ("first", json!({"label": "1", "flag": "bad"}), true),
            ("second", json!({"label": "2", "flag": "bad"}), false),
            (
                "already dotted",
                json!({"label": "2.1.3", "flag": "bad"}),
                true,
            ),
            (
                "edited",
                json!({"label":"3.7.2-suffix","flag":"bad"}),
                false,
            ),
        ],
    )
}

#[test]
fn writing_list_members_preserves_empty_iteration_in_a_later_template() -> eyre::Result<()> {
    let init = indoc! {r#"
        {{- range $index, $item := .Values.items }}
        {{- $_ := set $item "tag" "ready" }}
        {{- end }}
    "#};
    let pod = indoc! {r#"
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
          annotations:
            fixed: "1"
            {{- range $index, $item := .Values.items }}
            item-{{ $index }}: "yes"
            {{- end }}
        spec:
          containers:
            - name: app
              image: nginx
          terminationGracePeriodSeconds: {{ .Values.grace }}
    "#};
    check_chart(
        "write members before a two-variable range",
        &[("z-init.yaml", init), ("pod.yaml", pod)],
        &json!({"items": [], "grace": 10}),
        &[
            ("empty", json!({}), true),
            ("empty, wrong grace", json!({"grace": "later"}), false),
            ("one item", json!({"items": [{}]}), true),
        ],
    )
}

#[test]
fn a_write_to_a_member_keeps_the_empty_arm_of_the_collection() -> eyre::Result<()> {
    for edit in [r#"unset . "key""#, "merge . $.Values.defaults"] {
        let source = formatdoc! {r"
            {{{{- if not .Values.read -}}}}
              {{{{- if .Values.active -}}}}
                {{{{- if .Values.entries -}}}}
                  {{{{- range .Values.entries -}}}}
                    {{{{- $_ := {edit} -}}}}
                  {{{{- end -}}}}
                {{{{- end -}}}}
              {{{{- end -}}}}
            {{{{- end -}}}}
            {{{{- if .Values.read -}}}}
              {{{{- if not .Values.entries -}}}}
                {{{{- range .Values.values -}}}}{{{{- end -}}}}
              {{{{- end -}}}}
            {{{{- end -}}}}
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: demo
        "};
        check_chart(
            edit,
            &[("config.yaml", &source)],
            &json!({"entries": {}, "defaults": {}, "values": [], "read": true, "active": true}),
            &[
                ("empty", json!({}), true),
                ("empty, wrong values", json!({"values": "bad"}), false),
                ("skipped", json!({"read": false, "values": "bad"}), true),
                (
                    "written",
                    json!({"read": false, "entries": {"a": {"key": 1}}, "values": "bad"}),
                    true,
                ),
                (
                    "present",
                    json!({"entries": {"a": {}}, "values": "bad"}),
                    true,
                ),
                ("list", json!({"entries": [], "values": "bad"}), false),
            ],
        )?;
    }
    Ok(())
}

#[test]
fn a_template_in_an_empty_range_cannot_replace_the_following_input() -> eyre::Result<()> {
    let source = indoc! {r#"
        {{- range .Values.entries -}}
          {{- $_ := merge . $.Values.defaults -}}
        {{- end -}}
        {{- range .Values.entries -}}
          {{- $_ := set $.Values "current" . -}}
          {{- $_ := tpl .text $ -}}
        {{- end -}}
        {{- range .Values.values -}}{{- end -}}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: demo
    "#};
    check_chart(
        "an empty range cannot write",
        &[("config.yaml", source)],
        &json!({"entries": {}, "defaults": {}, "values": []}),
        &[
            ("empty", json!({}), true),
            ("empty, wrong values", json!({"values": "bad"}), false),
            ("empty list", json!({"entries": []}), true),
            (
                "empty list, wrong values",
                json!({"entries": [], "values": "bad"}),
                false,
            ),
            ("present", json!({"entries": {"a": {"text": "ok"}}}), true),
            (
                "the program replaces values",
                json!({"entries": {"a": {"text": "{{ $_ := set .Values \"values\" (list) }}"}}, "values": "bad"}),
                true,
            ),
        ],
    )
}

#[test]
fn the_anchor_and_its_condition_use_the_same_literal_keys() -> eyre::Result<()> {
    let source = indoc! {r#"
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          containers: [{name: app, image: demo}]
          {{- $route := index .Values.routes "*" }}
          {{- $nested := index $route "a\\b" }}
          {{- if $nested.on }}
          terminationGracePeriodSeconds: {{ $route.grace }}
          {{- end }}
    "#};
    check_chart(
        "literal condition anchor",
        &[("pod.yaml", source)],
        &json!({"routes": {"*": {r"a\b": {"on": true}, "grace": 10}}}),
        &[
            ("defaults", json!({}), true),
            (
                "unrelated route",
                json!({"routes": {
                    "*": {r"a\b": {"on": false}, "grace": 10},
                    r"\*": {r"a\b": {"on": true}, "grace": "later"},
                }}),
                true,
            ),
            (
                "selected route",
                json!({"routes": {"*": {r"a\b": {"on": true}, "grace": "later"}}}),
                false,
            ),
        ],
    )
}

const SLOT_CONSUMER: &str = indoc! {r"
    apiVersion: apps/v1
    kind: Deployment
    metadata:
      name: worker
    spec:
      replicas: {{ .Values.replicas }}
      selector:
        matchLabels:
          app: worker
      template:
        metadata:
          labels:
            app: worker
        spec:
          containers:
            - name: main
              image: nginx
"};

const REPAIR_REPLICAS: &str = r#"{{ $_ := set .Values "replicas" 1 }}"#;

const RENDERED_MAPS: &str = indoc! {r#"
    {{- define "render" -}}
    {{- $value := typeIs "string" .value | ternary .value (.value | toYaml) -}}
    {{- if contains "{{" (toJson .value) -}}
      {{- tpl $value .context -}}
    {{- else -}}
      {{- $value -}}
    {{- end -}}
    {{- end -}}

    {{- define "render.merge" -}}
    {{- $dst := dict -}}
    {{- range .values -}}
      {{- $dst = include "render" (dict "value" . "context" $.context) | fromYaml | merge $dst -}}
    {{- end -}}
    {{ $dst | toYaml }}
    {{- end -}}
"#};

#[test]
fn trimming_a_copied_map_can_expose_a_valid_key() -> eyre::Result<()> {
    let pod = indoc! {r"
        {{- $context := deepCopy .Values.context -}}
        apiVersion: v1
        kind: Pod
        metadata:
          name: demo
        spec:
          containers:
            - name: app
              image: nginx
              securityContext:
                {{- $context | toYaml | trim | nindent 8 }}
          terminationGracePeriodSeconds: {{ .Values.grace }}
    "};
    check_chart(
        "trimmed first key",
        &[("pod.yaml", pod)],
        &json!({"context": {}, "grace": 10}),
        &[
            ("plain", json!({"context": {"runAsUser": 1000}}), true),
            (
                "invalid sibling",
                json!({"context": {"runAsUser": 1000}, "grace": "nope"}),
                false,
            ),
            (
                "leading space removed",
                json!({"context": {"\u{a0}runAsUser": 1000}}),
                true,
            ),
        ],
    )
}

#[test]
fn trimmed_yaml_of_a_copied_map_with_grafted_input_keeps_member_checks() -> eyre::Result<()> {
    let pod = indoc! {r#"
        {{- $m := deepCopy .Values.context -}}
        {{- $_ := set $m "windowsOptions" .Values.options -}}
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          containers:
            - name: app
              image: nginx
              securityContext:
                {{- $m | toYaml | trim | nindent 8 }}
    "#};
    check_chart(
        "trimmed yaml of a copied map with a grafted input",
        &[("pod.yaml", pod)],
        &json!({"context": {"runAsUser": 1000}, "options": {"hostProcess": false}}),
        &[
            ("defaults", json!({}), true),
            (
                "wrong grafted option",
                json!({"options": {"hostProcess": "not-bool"}}),
                false,
            ),
            (
                "wrong copied context",
                json!({"context": {"runAsUser": "bad"}}),
                false,
            ),
            (
                "trailing nbsp in grafted bool turns valid after trim",
                json!({"options": {"hostProcess": "true\u{a0}"}}),
                true,
            ),
        ],
    )
}

#[test]
fn copied_maps_enter_the_loop_only_for_surviving_keys() -> eyre::Result<()> {
    let body = indoc! {r"
        {{- range $key, $value := $m -}}
          {{- range $.Values.used -}}{{- end -}}
        {{- else -}}
          {{- range $.Values.empty -}}{{- end -}}
        {{- end -}}
        apiVersion: v1
        kind: ConfigMap
        metadata: {name: demo}
    "};
    let defaults = json!({"cfg": {"skip": 1}, "used": [], "empty": []});
    for (setup, enters, extra_enters) in [
        (r#"{{- $m := omit .Values.cfg "skip" -}}"#, false, true),
        (r#"{{- $m := pick .Values.cfg "keep" -}}"#, false, false),
        (
            indoc! {r#"
            {{- $m := deepCopy .Values.cfg -}}
            {{- $_ := unset $m "skip" -}}
        "#},
            false,
            true,
        ),
        (
            indoc! {r#"
            {{- $m := merge (dict "keep" true) (deepCopy .Values.cfg) -}}
            {{- $_ := unset $m "skip" -}}
        "#},
            true,
            true,
        ),
    ] {
        let template = format!("{setup}{body}");
        check_chart(
            setup,
            &[("test.yaml", &template)],
            &defaults,
            &[
                ("body", json!({"used": "bad"}), !enters),
                ("else", json!({"empty": "bad"}), enters),
                (
                    "body with extra key",
                    json!({"cfg": {"other": false}, "used": "bad"}),
                    !extra_enters,
                ),
                (
                    "else with extra key",
                    json!({"cfg": {"other": false}, "empty": "bad"}),
                    extra_enters,
                ),
                (
                    "false is present",
                    json!({"cfg": {"keep": false}, "used": "bad"}),
                    false,
                ),
                (
                    "else with false",
                    json!({"cfg": {"keep": false}, "empty": "bad"}),
                    true,
                ),
            ],
        )?;
    }
    Ok(())
}

#[test]
fn an_unresolved_choice_can_empty_a_copied_map() -> eyre::Result<()> {
    let template = indoc! {r#"
        {{- $cfg := omit .Values.cfg -}}
        {{- if eq (sha256sum .Values.mode) "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824" -}}
          {{- $cfg = dict -}}
        {{- end -}}
        {{- range $k, $v := omit $cfg -}}{{- $x := $v.dir -}}{{- end -}}
        apiVersion: v1
        kind: ConfigMap
        metadata: {name: demo}
    "#};
    check_chart(
        "copied map range partial",
        &[("test.yaml", template)],
        &json!({"cfg": {}, "mode": "hello"}),
        &[
            ("empty arm", json!({"cfg": {"x": 123}}), true),
            (
                "valid member",
                json!({"mode": "keep", "cfg": {"x": {"dir": "here"}}}),
                true,
            ),
        ],
    )
}

#[test]
fn a_failure_in_a_copied_map_requires_a_member() -> eyre::Result<()> {
    let template = indoc! {r#"
        {{- range $k, $v := omit .Values.cfg -}}
          {{- if $.Values.forbid -}}{{- fail "disallowed" -}}{{- end -}}
        {{- end -}}
        apiVersion: v1
        kind: ConfigMap
        metadata: {name: demo}
    "#};
    check_chart(
        "copied map range fail",
        &[("test.yaml", template)],
        &json!({"cfg": {}, "forbid": false}),
        &[
            ("empty", json!({"forbid": true}), true),
            ("permitted", json!({"cfg": {"x": 1}}), true),
            ("forbidden", json!({"cfg": {"x": 1}, "forbid": true}), false),
        ],
    )
}

#[test]
fn an_omitted_key_cannot_trigger_a_loop_failure() -> eyre::Result<()> {
    let template = indoc! {r#"
        {{- range $k, $v := omit .Values.cfg "skip" -}}
          {{- if $.Values.forbid -}}{{- fail "disallowed" -}}{{- end -}}
        {{- end -}}
        apiVersion: v1
        kind: ConfigMap
        metadata: {name: demo}
    "#};
    check_chart(
        "copied map range omitted_failure",
        &[("test.yaml", template)],
        &json!({"cfg": {"skip": true}, "forbid": false}),
        &[
            ("omitted only", json!({"forbid": true}), true),
            ("permitted", json!({"cfg": {"x": 1}}), true),
            ("forbidden", json!({"cfg": {"x": 1}, "forbid": true}), false),
        ],
    )
}

#[test]
fn shallow_repairs_leave_deep_copies_unchanged() -> eyre::Result<()> {
    let template = indoc! {r#"
        {{- $m := omit .Values.cfg "skip" -}}
        {{- $copy := deepCopy $m -}}
        {{- $_ := set $m.nested "items" list -}}
        {{- range $k, $v := $m -}}{{- range $v.items -}}{{- end -}}{{- end -}}
        {{- if .Values.check -}}
          {{- range $k, $v := $copy -}}{{- range $v.items -}}{{- end -}}{{- end -}}
        {{- end -}}
        apiVersion: v1
        kind: ConfigMap
        metadata: {name: demo}
    "#};
    check_chart(
        "copied map range nested_alias",
        &[("test.yaml", template)],
        &json!({"cfg": {"skip": 1, "nested": {"items": []}}, "check": false}),
        &[
            ("unchanged", json!({"check": true}), true),
            (
                "shallow repair",
                json!({"cfg": {"nested": {"items": "wrong"}}}),
                true,
            ),
            (
                "deep isolation",
                json!({"check": true, "cfg": {"nested": {"items": "wrong"}}}),
                false,
            ),
        ],
    )
}

#[test]
fn a_merge_overwrite_supplies_the_iterated_value() -> eyre::Result<()> {
    let template = indoc! {r#"
        {{- $m := mergeOverwrite (dict "x" list) (deepCopy .Values.cfg) -}}
        {{- range $k, $v := $m -}}{{- range $v -}}{{- end -}}{{- end -}}
        apiVersion: v1
        kind: ConfigMap
        metadata: {name: demo}
    "#};
    check_chart(
        "copied map range overwrite",
        &[("test.yaml", template)],
        &json!({"cfg": {"x": []}}),
        &[
            ("inherited", json!({"cfg": {"x": null}}), true),
            ("overwritten", json!({"cfg": {"x": "wrong"}}), false),
            ("kept", json!({}), true),
        ],
    )
}

#[test]
fn a_deletion_during_iteration_keeps_the_captured_value() -> eyre::Result<()> {
    let template = indoc! {r#"
        {{- $m := omit .Values.cfg "skip" -}}
        {{- range $k, $v := $m -}}
          {{- if eq $k "a" -}}{{- $_ := unset $m "b" -}}{{- end -}}
          {{- if eq $k "b" -}}{{- range $v -}}{{- end -}}{{- end -}}
        {{- end -}}
        apiVersion: v1
        kind: ConfigMap
        metadata: {name: demo}
    "#};
    check_chart(
        "copied map range snapshot",
        &[("test.yaml", template)],
        &json!({"cfg": {"skip": 1, "a": 1, "b": []}}),
        &[
            ("later member", json!({}), true),
            ("removed after entry", json!({"cfg": {"b": "wrong"}}), false),
        ],
    )
}

#[test]
fn from_yaml_of_to_yaml_accepts_keys_over_go_json_simple_key_limit() -> eyre::Result<()> {
    let pod = indoc! {r#"
        {{- $m := fromYaml (toYaml .Values.payload) -}}
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          containers:
            - name: app
              image: nginx
          hostPID: {{ get $m "hostPID" | default false }}
    "#};
    let directory = test_util::scratch::ScratchDir::new("layout-law-flow-key-limit")?;
    let root = directory.path();
    fs::create_dir(root.join("templates"))?;
    fs::write(root.join("Chart.yaml"), LAW_CHART)?;
    fs::write(
        root.join("values.yaml"),
        json!({"payload": {"hostPID": false}}).to_string(),
    )?;
    fs::write(root.join("templates/pod.yaml"), pod)?;
    let authoring = AuthoringPolicy {
        declared_types: DeclaredTypes::Annotate,
        ..Default::default()
    };
    let kubernetes = Kubernetes::shared(KUBERNETES_RELEASE)?;
    let schema = kubernetes.generated_schema(root, authoring, false)?;
    let runner = HelmRunner::shared()?;
    let chart = PinnedHelmChart::prepare_for_explicit_versions(runner, root)?;
    let kube_version =
        helm_schema_test_support::helm::kubernetes_version::chart_kubernetes_version(root)?;
    let key_1022 = "k".repeat(1_022);
    let key_1023 = "k".repeat(1_023);
    let cases = [
        ("defaults", "{}\n".to_owned(), true),
        (
            "wrong hostPID",
            indoc! {"
                payload:
                  hostPID: later
            "}
            .to_owned(),
            false,
        ),
        (
            "1022-char key keeps hostPID check",
            format!("payload:\n  hostPID: later\n  ? {key_1022}\n  : 1\n"),
            false,
        ),
        (
            "1023-char key empties toYaml so default false applies",
            format!("payload:\n  hostPID: later\n  ? {key_1023}\n  : 1\n"),
            true,
        ),
    ];
    let mut have = Vec::new();
    let mut want = Vec::new();
    for (name, document, expected) in &cases {
        let probe = chart.adjudicate_file(document.as_bytes(), kube_version)?;
        let (judged_chart::Verdicts { helm, schema }, lint) = kubernetes
            .judge(runner, &chart, kube_version, probe, &schema)
            .wrap_err_with(|| format!("flow-roundtrip key limit: {name}"))?;
        have.push((*name, helm, schema && lint.is_none()));
        want.push((*name, *expected, *expected));
    }
    sim_assert_eq!(
        have: have,
        want: want,
        "flow-roundtrip key limit: (case, Helm, schema)"
    );
    Ok(())
}

/// `fromYaml` decodes only the first YAML document, so second documents behind `---`, conditional
/// separators, `default`, or inline `---` are never judged against the outer Kubernetes schema.
#[test]
fn from_yaml_ignores_second_yaml_document_through_to_yaml() -> eyre::Result<()> {
    let wrap = |body: &str, tail: &str| {
        formatdoc! {r#"
            {{{{- define "d" }}}}
            {body}{{{{- end }}}}
            apiVersion: v1
            kind: ConfigMap
            metadata: {{name: demo}}
            data:
              first: x
              {{{{- include "d" . | fromYaml | toYaml | nindent 2 }}}}
              last: {{{{ .Values.last }}}}
            {tail}
        "#}
    };
    let two_docs = wrap(
        indoc! {"
            a: {{ .Values.x }}
            ---
            b: {{ .Values.flag }}
        "},
        "immutable: {{ .Values.imm }}",
    );
    check_chart(
        "from-yaml-two-docs",
        &[("cm.yaml", &two_docs)],
        &json!({"x": "a", "flag": "b", "last": "c", "imm": false}),
        &[
            ("defaults", json!({}), true),
            ("doc2 value ignored", json!({"flag": true}), true),
            (
                "doc2 syntax error ignored",
                json!({"flag": "[unclosed"}),
                true,
            ),
            ("doc1 wrong type fails", json!({"x": true}), false),
            ("sibling after splice fails", json!({"last": true}), false),
        ],
    )?;

    let cond_sep = wrap(
        indoc! {"
            a: {{ .Values.x }}
            {{- if .Values.sep }}
            ---
            {{- end }}
            b: {{ .Values.flag }}
        "},
        "",
    );
    check_chart(
        "from-yaml-conditional-sep",
        &[("cm.yaml", &cond_sep)],
        &json!({"x": "a", "flag": "b", "sep": false, "last": "c"}),
        &[
            ("defaults", json!({}), true),
            (
                "no sep keeps b check",
                json!({"sep": false, "flag": true}),
                false,
            ),
            (
                "with sep drops b check",
                json!({"sep": true, "flag": true}),
                true,
            ),
            ("sibling after splice fails", json!({"last": true}), false),
        ],
    )?;

    let default_sep = wrap(
        indoc! {r#"
            a: {{ default "ok\n---" .Values.x }}
            b: {{ .Values.flag }}
        "#},
        "",
    );
    check_chart(
        "from-yaml-default-sep",
        &[("cm.yaml", &default_sep)],
        &json!({"x": "ok", "flag": "b", "last": "c"}),
        &[
            ("empty x splits docs", json!({"x": "", "flag": true}), true),
            (
                "nonempty x keeps b check",
                json!({"x": "ok", "flag": true}),
                false,
            ),
            (
                "sibling after splice fails",
                json!({"x": "", "last": true}),
                false,
            ),
        ],
    )
}

/// Inline `---` separators and column-zero `toYaml` syntax errors inside `fromYaml` yield an
/// `Error` map, accepted by open maps like `ConfigMap.data` while valid siblings stay checked.
#[test]
fn from_yaml_col0_to_yaml_error_maps_accept_open_sinks() -> eyre::Result<()> {
    let wrap = |body: &str| {
        formatdoc! {r#"
            {{{{- define "d" }}}}
            {body}{{{{- end }}}}
            apiVersion: v1
            kind: ConfigMap
            metadata: {{name: demo}}
            data:
              first: x
              {{{{- include "d" . | fromYaml | toYaml | nindent 2 }}}}
              last: {{{{ .Values.last }}}}
        "#}
    };
    let inline_sep = wrap(indoc! {"
        a: {{ .Values.x }}
        --- b: {{ .Values.flag }}
    "});
    check_chart(
        "from-yaml-inline-sep",
        &[("cm.yaml", &inline_sep)],
        &json!({"x": "ok", "flag": "b", "last": "c"}),
        &[
            ("inline sep drops b check", json!({"flag": true}), true),
            ("doc1 wrong type fails", json!({"x": true}), false),
            ("sibling after splice fails", json!({"last": true}), false),
        ],
    )?;

    let col0_toyaml = wrap(indoc! {"
        a: {{ .Values.x }}
        {{ .Values.mid | toYaml }}
        b: {{ .Values.flag }}
    "});
    check_chart(
        "from-yaml-col0-toyaml-error-map",
        &[("cm.yaml", &col0_toyaml)],
        &json!({"x": "ok", "mid": {"k": "v"}, "flag": "b", "last": "c"}),
        &[
            (
                "mid dashes yields error map",
                json!({"mid": "---", "flag": true}),
                true,
            ),
            (
                "mid empty map yields error map",
                json!({"mid": {"k": null}, "flag": true}),
                true,
            ),
            (
                "mid null yields error map",
                json!({"mid": null, "flag": true}),
                true,
            ),
            (
                "mid map keeps b check",
                json!({"mid": {"k": "v"}, "flag": true}),
                false,
            ),
        ],
    )?;

    let cm_set_error = indoc! {r#"
        {{- define "d" }}
        {{- if .Values.sibling }}
        name: beside
        {{- end }}
        {{ toYaml .Values.extra }}
        {{- end }}
        {{- $d := include "d" . | fromYaml }}
        {{- $_ := set $d "name" "written" }}
        apiVersion: v1
        kind: ConfigMap
        metadata: {name: demo}
        data:
          {{- toYaml $d | nindent 2 }}
    "#};
    check_chart(
        "from-yaml-set-error-map-in-configmap",
        &[("cm.yaml", cm_set_error)],
        &json!({"sibling": false, "extra": {"k": "v"}}),
        &[
            ("defaults", json!({}), true),
            (
                "sibling + scalar error map",
                json!({"sibling": true, "extra": "text"}),
                true,
            ),
            (
                "map value still checked",
                json!({"extra": {"k": 123}}),
                false,
            ),
        ],
    )
}

/// `fromYaml` catches unsupported `null`/`~`/`uint64` keys into an `Error` map while keeping right
/// refusals on valid numeric, `< 2^63` integer, and `> 2^64-1` float dynamic keys.
#[test]
fn from_yaml_error_maps_accept_null_and_uint64_keys_and_keep_valid_dynamic_keys() -> eyre::Result<()>
{
    let from_yaml_null = indoc! {r#"
        {{- define "d" }}
        z: "0"
        {{- if .Values.bad }}
        null: "1"
        {{- end }}
        a: {{ .Values.v }}
        {{- end }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: demo
        data:
          first: x
          {{- include "d" . | fromYaml | toYaml | nindent 2 }}
          last: {{ .Values.last }}
    "#};
    check_chart(
        "from-yaml-null-key",
        &[("cm.yaml", from_yaml_null)],
        &json!({"v": "a", "bad": false, "last": "c"}),
        &[
            ("defaults", json!({}), true),
            (
                "without null key bad v fails",
                json!({"bad": false, "v": 123}),
                false,
            ),
            (
                "with null key error map accepted",
                json!({"bad": true, "v": 123}),
                true,
            ),
            (
                "sibling after splice still fails",
                json!({"bad": true, "last": true}),
                false,
            ),
        ],
    )?;

    let dynamic_keys = indoc! {r#"
        {{- define "d" }}
        z: "0"
        {{ .Values.k }}: "1"
        a: {{ .Values.v }}
        {{- end }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: demo
        data:
          first: x
          {{- include "d" . | fromYaml | toYaml | nindent 2 }}
          last: {{ .Values.last }}
    "#};
    check_chart(
        "from-yaml-dynamic-keys",
        &[("cm.yaml", dynamic_keys)],
        &json!({"k": "ok", "v": "a", "last": "c"}),
        &[
            (
                "numeric key 42 still fails",
                json!({"k": 42, "v": 123}),
                false,
            ),
            (
                "19-digit int below 2^63 still fails",
                json!({"k": "1000000000000000000", "v": 123}),
                false,
            ),
            (
                "float above 2^64-1 still fails",
                json!({"k": "18446744073709551616", "v": 123}),
                false,
            ),
            (
                "null string key yields error map",
                json!({"k": "null", "v": 123}),
                true,
            ),
            (
                "uint64 2^63 key yields error map",
                json!({"k": "9223372036854775808", "v": 123}),
                true,
            ),
            (
                "uint64 max key yields error map",
                json!({"k": "18446744073709551615", "v": 123}),
                true,
            ),
        ],
    )
}

/// A deployment that ends with its topology constraints, for a loop to print one by one.
const LOOPED_CONSTRAINTS: &str = indoc! {"
    apiVersion: apps/v1
    kind: Deployment
    metadata:
      name: worker
    spec:
      selector:
        matchLabels: {app: worker}
      template:
        metadata:
          labels: {app: worker}
        spec:
          containers:
            - {name: main, image: nginx}
          topologySpreadConstraints:
"};

fn looped_constraint_cases() -> Vec<(&'static str, Value, bool)> {
    let with = |field: &str, value: Value| {
        let mut constraint = json!({
            "maxSkew": 1,
            "topologyKey": "zone",
            "whenUnsatisfiable": "ScheduleAnyway",
        });
        if let Some(fields) = constraint.as_object_mut() {
            fields.insert(field.to_owned(), value);
        }
        constraint
    };
    let good = with("maxSkew", json!(2));
    let word = with("maxSkew", json!("one"));
    let without_key = json!({"maxSkew": 1, "whenUnsatisfiable": "ScheduleAnyway"});
    vec![
        ("no member", json!({}), true),
        ("a constraint", json!({"x": [good]}), true),
        ("a map of constraints", json!({"x": {"a": good}}), true),
        (
            "digits as text",
            json!({"x": [with("topologyKey", json!("5"))]}),
            true,
        ),
        ("a missing field", json!({"x": [without_key]}), false),
        (
            "a word in a later member",
            json!({"x": [good, word]}),
            false,
        ),
        (
            "a word in a member of a map",
            json!({"x": {"a": word}}),
            false,
        ),
        (
            "a field without a place",
            json!({"x": [with("extra", json!(1))]}),
            false,
        ),
        (
            "a number for text",
            json!({"x": [with("topologyKey", json!(5))]}),
            false,
        ),
        ("an empty member", json!({"x": [{}]}), false),
        ("text", json!({"x": ["a"]}), false),
        ("a list", json!({"x": [[good]]}), false),
    ]
}

/// A test of the member itself, such as the one `trim` leaves on its text or the one that adds a
/// field to it, stands beside the tests of the document and takes no demand away.
#[test]
fn a_list_item_printed_by_a_loop_keeps_its_demands() -> eyre::Result<()> {
    let cases = looped_constraint_cases();
    for (name, constraints) in [
        (
            "a fixed field behind the member",
            indoc! {"
                {{- range .Values.x }}
                      - {{ . | toYaml | indent 8 | trim }}
                        labelSelector:
                          matchLabels: {app: worker}
                {{- end }}
            "},
        ),
        (
            "a field where the member has none",
            indoc! {"
                {{- range $constraint := .Values.x }}
                      - {{ toYaml $constraint | nindent 8 | trim }}
                        {{- if not $constraint.labelSelector }}
                        labelSelector:
                          matchLabels: {app: worker}
                        {{- end }}
                {{- end }}
            "},
        ),
        (
            "a field where the member lacks the key",
            indoc! {r#"
                {{- range .Values.x }}
                      - {{ toYaml . | nindent 8 | trim }}
                        {{- if not (hasKey . "labelSelector") }}
                        labelSelector:
                          matchLabels: {app: worker}
                        {{- end }}
                {{- end }}
            "#},
        ),
        (
            "a member that brings a field or another one",
            indoc! {r#"
                {{- range .Values.x }}
                {{- if or .maxSkew .whenUnsatisfiable (kindIs "string" .) (kindIs "slice" .) (not .) }}
                      - {{ . | toYaml | indent 8 | trim }}
                {{- end }}
                {{- end }}
            "#},
        ),
        (
            "text members written in another way",
            indoc! {r#"
                {{- range .Values.x }}
                {{- if kindIs "string" . }}
                      - {{ . }}
                {{- else }}
                      - {{ . | toYaml | indent 8 | trim }}
                {{- end }}
                {{- end }}
            "#},
        ),
    ] {
        let template = format!("{LOOPED_CONSTRAINTS}{constraints}");
        check_chart(
            name,
            &[("deployment.yaml", &template)],
            &json!({"x": []}),
            &cases,
        )?;
    }
    Ok(())
}

/// Each alternative of a condition carries the demand to where its tests stand: the switch at the
/// document, the group's word at the group, the rule's kind at the rule.
#[test]
fn an_alternative_of_a_condition_prints_a_loop_member_by_itself() -> eyre::Result<()> {
    let good = json!({"maxSkew": 1, "topologyKey": "zone", "whenUnsatisfiable": "ScheduleAnyway"});
    let without_key = json!({"maxSkew": 1, "whenUnsatisfiable": "ScheduleAnyway"});
    let nested = indoc! {r#"
        {{- range $group := .Values.x }}
        {{- range $group.rules }}
        {{- if or $.Values.all $group.all (kindIs "map" .) }}
              - {{ . | toYaml | indent 8 | trim }}
        {{- end }}
        {{- end }}
        {{- end }}
    "#};
    check_chart(
        "a rule of a group",
        &[("deployment.yaml", &format!("{LOOPED_CONSTRAINTS}{nested}"))],
        &json!({"x": [], "all": false}),
        &[
            ("a rule", json!({"x": [{"rules": [good]}]}), true),
            ("text nobody prints", json!({"x": [{"rules": ["a"]}]}), true),
            (
                "a rule without its key",
                json!({"x": [{"rules": [without_key]}]}),
                false,
            ),
            (
                "text the group prints",
                json!({"x": [{"all": true, "rules": ["a"]}]}),
                false,
            ),
            (
                "text the switch prints",
                json!({"all": true, "x": [{"rules": ["a"]}]}),
                false,
            ),
        ],
    )?;
    for condition in [r#"hasKey . "topologyKey""#, ".topologyKey"] {
        let present = formatdoc! {"
            {{{{- range .Values.x }}}}
            {{{{- if {condition} }}}}
                  - {{{{ . | toYaml | indent 8 | trim }}}}
            {{{{- end }}}}
            {{{{- end }}}}
        "};
        check_chart(
            condition,
            &[("deployment.yaml", &format!("{LOOPED_CONSTRAINTS}{present}"))],
            &json!({"x": []}),
            &[
                ("a rule", json!({"x": [good]}), true),
                ("a rule nobody prints", json!({"x": [without_key]}), true),
                (
                    "a key alone",
                    json!({"x": [{"topologyKey": "zone"}]}),
                    false,
                ),
            ],
        )?;
    }
    Ok(())
}

/// A chart runs a text of its values: its own long program, or the short text a user puts there. A
/// document runs one of them, so the checks behind the run hold for the short text however much
/// work the long one takes. A text that holds a program may still repair what they read.
#[test]
fn a_long_default_program_leaves_the_users_text_its_checks() -> eyre::Result<()> {
    let helpers = indoc! {r#"
        {{- define "calculated" -}}
        {{ tpl (mergeOverwrite (tpl .Values.config . | fromYaml) .Values.extra | toYaml) . }}
        {{- end }}
    "#};
    let workload = indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: workload
          annotations:
            checksum: {{ include "calculated" . | sha256sum }}
    "#};
    let stop = indoc! {r#"
        {{- if not .Values.ready }}
        {{- fail "not ready" }}
        {{- end }}
    "#};
    for (label, members, prints) in [("a short program", 20, 5), ("a long program", 80, 20)] {
        let mut program = "{{- $settings := dict".to_owned();
        for member in 0..members {
            write!(program, r#" "k{member}" .Values.members.k{member}"#)?;
        }
        program.push_str(" }}\n");
        program.push_str("auth: x\n");
        for print in 0..prints {
            program.push_str(&formatdoc! {r#"
                {{{{- if .Values.members.k{print} }}}}
                {{{{- $_ := set $settings "last" .Values.members.k{print} }}}}
                part{print}:
                  {{{{- toYaml $settings | nindent 2 }}}}
                {{{{- end }}}}
            "#});
        }
        let values: serde_json::Map<_, _> = (0..members)
            .map(|member| (format!("k{member}"), json!("v")))
            .collect();
        check_chart(
            label,
            &[
                ("_helpers.tpl", helpers),
                ("validate.yaml", stop),
                ("workload.yaml", workload),
            ],
            &json!({"config": program, "extra": {}, "ready": true, "members": values}),
            &[
                ("defaults", json!({}), true),
                ("a word", json!({"config": "word"}), true),
                (
                    "a word, not ready",
                    json!({"config": "word", "ready": false}),
                    false,
                ),
                (
                    "no text, not ready",
                    json!({"config": "", "ready": false}),
                    false,
                ),
                (
                    "a map, not ready",
                    json!({"config": "a: b", "ready": false}),
                    false,
                ),
                (
                    "a program that repairs it",
                    json!({
                        "config": r#"{{ $_ := set .Values "ready" true }}a: b"#,
                        "ready": false,
                    }),
                    true,
                ),
            ],
        )?;
    }
    Ok(())
}

#[test]
fn a_conditional_splice_checks_each_extra_container() -> eyre::Result<()> {
    check_fixture_verdicts(
        "container-splice",
        &[
            (
                "container with image",
                json!({"extraContainers": [{"name": "extra", "image": "busybox"}]}),
                true,
                true,
            ),
            (
                "dormant scalar",
                json!({"sidecar": true, "extraContainers": 7}),
                true,
                true,
            ),
            (
                "numeric name",
                json!({"extraContainers": [{"name": 7}]}),
                false,
                false,
            ),
            (
                "unknown field",
                json!({"extraContainers": [{"name": "extra", "unknown": true}]}),
                false,
                false,
            ),
        ],
    )
}

#[test]
fn a_merge_checks_the_selected_copy() -> eyre::Result<()> {
    check_fixture_verdicts(
        "copied-merge-argument",
        &[
            (
                "map",
                json!({"options": {"merge": {"a": "new"}}}),
                true,
                true,
            ),
            ("default", json!({"options": {"merge": false}}), true, true),
            ("wrong kind", json!({"options": {"merge": 3}}), false, false),
        ],
    )
}

#[test]
fn a_later_write_cannot_change_the_copied_argument() -> eyre::Result<()> {
    check_fixture_verdicts(
        "copied-before-write",
        &[
            ("map", json!({}), true, true),
            (
                "replaced",
                json!({"options": {"source": "x"}}),
                false,
                false,
            ),
            (
                "unused",
                json!({"options": {"source": 3}, "useCopy": false}),
                true,
                true,
            ),
        ],
    )
}

#[test]
fn a_selected_loop_member_must_reach_upper_as_text() -> eyre::Result<()> {
    check_fixture_verdicts(
        "guarded-loop-member",
        &[
            (
                "selected string",
                json!({"enabled": true, "members": [{"selected": true, "name": "ready"}]}),
                true,
                true,
            ),
            (
                "selected list",
                json!({"enabled": true, "members": [{"selected": true, "name": ["wrong"]}]}),
                false,
                false,
            ),
            (
                "unselected list",
                json!({"enabled": true, "members": [{"selected": false, "name": ["wrong"]}]}),
                true,
                true,
            ),
            (
                "disabled range",
                json!({"members": [{"selected": true, "name": ["wrong"]}]}),
                true,
                true,
            ),
        ],
    )
}

#[test]
fn a_merge_keeps_both_inputs_as_maps_when_the_receiver_acquires_a_layer() -> eyre::Result<()> {
    check_fixture_verdicts(
        "merged-input-maps",
        &[
            (
                "the receiver and incoming layer are maps",
                json!({"config": {"name": "user"}, "defaults": {"name": "base"}}),
                true,
                true,
            ),
            (
                "the empty receiver takes the incoming layer",
                json!({"defaults": {"name": "base"}}),
                true,
                true,
            ),
            (
                "the receiver is text",
                json!({"config": "wrong", "defaults": {"name": "base"}}),
                false,
                false,
            ),
            (
                "the incoming layer is a list",
                json!({"config": {"name": "user"}, "defaults": []}),
                false,
                false,
            ),
        ],
    )
}

#[test]
fn an_outer_file_guard_keeps_the_pod_check_beside_optional_documents() -> eyre::Result<()> {
    check_fixture_verdicts(
        "outer-layout",
        &[
            ("whole file disabled", json!({"grace": "later"}), true, true),
            (
                "all documents, valid Pod",
                json!({"enabled": true, "a": true, "b": true, "c": true, "d": true, "e": true}),
                true,
                true,
            ),
            (
                "all documents, invalid Pod",
                json!({
                    "enabled": true, "a": true, "b": true, "c": true, "d": true, "e": true,
                    "grace": "later",
                }),
                false,
                false,
            ),
            (
                "only invalid Pod",
                json!({"enabled": true, "grace": "later"}),
                false,
                false,
            ),
        ],
    )
}

#[test]
fn a_widened_merge_keeps_possible_actions_in_borrowed_children() -> eyre::Result<()> {
    let action = "{{ $_ := set .Values .Values.key true }}";
    check_fixture_verdicts(
        "covering-sources",
        &[
            ("plain text", json!({}), true, true),
            ("no repair", json!({"flag": "wrong"}), false, false),
            (
                "action already in the source",
                json!({"doc": {"nested": {"message": action}}, "flag": "wrong"}),
                true,
                true,
            ),
            (
                "action written through the lender after the merge",
                json!({"edit": action, "flag": "wrong"}),
                true,
                true,
            ),
        ],
    )
}
