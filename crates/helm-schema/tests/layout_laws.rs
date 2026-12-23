//! Layout laws of the fa-cause B1 bucket: placements that survive independent regions, range
//! continuations, optional payloads and inline choices, and payload containment.
//!
//! Every expectation is Helm 4.2.3's verdict with the strict Kubernetes v1.29 bundle: a
//! document is accepted exactly when Helm renders it and every rendered resource validates.
//! Receipts: `transfer/helm-receipts/layout/` (`cell_matrix` over the same charts, written by
//! `gen.py`).

use std::fmt::Write as _;

use color_eyre::eyre::{self, WrapErr as _};
use helm_schema::AnalysisSession;
use helm_schema::generation::{AuthoringPolicy, DeclaredTypes, GenerateOptions, SchemaProfile};
use helm_schema::provider::ProviderOptions;
use indoc::{formatdoc, indoc};
use serde_json::{Value, json};
use test_util::prelude::sim_assert_eq;
use vfs::{MemoryFS, VfsPath};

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

fn schema_with_crd(
    template: &str,
    crd: Option<&str>,
    defaults: &Value,
    declared_types: DeclaredTypes,
) -> eyre::Result<Value> {
    let chart_dir = VfsPath::new(MemoryFS::new());
    test_util::write(
        &chart_dir.join("Chart.yaml")?,
        indoc! {"
            apiVersion: v2
            name: layout-law
            version: 1.0.0
            appVersion: 0.27.6
        "},
    )?;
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
#[ignore = "red on line 539e8364 (receipt matrix-base-8f335fb0.tsv): the `range` continuation is spelled `00000000` glued behind the closing quote, the prefix stops parsing and every later region doubles the layouts; owner layout S1 (Repeat as a repeatable local span)"]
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

#[test]
#[ignore = "red on line 539e8364 (receipt matrix-base-8f335fb0.tsv): the optional payload has no hostable spelling and the completion search multiplies the layouts; owner layout S1 (one slot spelling per payload)"]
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
    ];
    let (have, want) = verdicts(&template, &defaults, &cases)?;
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

#[test]
#[ignore = "red on line 539e8364 (receipt matrix-base-8f335fb0.tsv): exact inline choices are laid out as whole-file alternatives and pass the 32-layout bound; owner layout S1 (an inline Select as one term)"]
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
#[ignore = "red on line 539e8364 (receipt matrix-base-8f335fb0.tsv): the `kindIs` payload and the `range` continuation multiply the layouts; owner layout S1"]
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
#[ignore = "red on line 539e8364 (inherited false rejection): the judge takes the empty layer `b` as the whole merged payload; owner the merge-facts lane"]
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
        "\n                        k:\n",
        "\n                        num:\n",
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
