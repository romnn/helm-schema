//! Facts about a map built by Sprig `merge` / `mergeOverwrite` hold under the exact condition on
//! the layers where Helm 4.2.3 behaves that way: a member's class decides which layer a key
//! reads, and the YAML judge and the whole-layer rows quantify over the merged map's members.
//!
//! Every verdict is Helm 4.2.3's, `helm template --kube-version 1.29.0` and Kubernetes v1.29
//! strict validation of the render, recorded per cell in `transfer/merge-facts-receipts/`.

use std::time::{Duration, Instant};

use indoc::{formatdoc, indoc};
use serde_json::json;

use helm_schema_k8s::{Chain, KubernetesJsonSchemaProvider};

use super::{
    SchemaSignalSource as _, bundle_cache_dir, parse_ir, prepared_values_documents,
    schema_accepts_instance, schema_for_values_yaml,
};
use crate::{ValuesSchemaInput, generate_values_schema};

/// The values Helm validates: `overrides` coalesced over the chart defaults. A null removes a key
/// the defaults declare and stays null where they do not (`pkg/chart/common/util/coalesce.go`).
fn coalesced(defaults: &serde_json::Value, overrides: &serde_json::Value) -> serde_json::Value {
    let (Some(defaults), Some(overrides)) = (defaults.as_object(), overrides.as_object()) else {
        return overrides.clone();
    };
    let mut result = defaults.clone();
    for (key, value) in overrides {
        match (defaults.get(key), value) {
            (Some(_), serde_json::Value::Null) => {
                result.remove(key);
            }
            (Some(declared), _) => {
                result.insert(key.clone(), coalesced(declared, value));
            }
            (None, _) => {
                result.insert(key.clone(), value.clone());
            }
        }
    }
    serde_json::Value::Object(result)
}

/// Asserts the schema's verdict on each document coalesced over the chart defaults.
fn assert_verdicts(src: &str, values_yaml: &str, cases: &[(&str, serde_json::Value, bool)]) {
    let schema = schema_for_values_yaml(parse_ir(src), Some(values_yaml));
    assert_schema_verdicts(&schema, values_yaml, cases);
}

/// [`assert_verdicts`] against the Kubernetes v1.29 strict schemas the cell receipts validate
/// the render with.
fn assert_receipt_verdicts(
    src: &str,
    values_yaml: &str,
    cases: &[(&str, serde_json::Value, bool)],
) {
    let provider = Chain::new(vec![Box::new(
        KubernetesJsonSchemaProvider::new("v1.29.0-standalone-strict")
            .with_cache_dir(bundle_cache_dir())
            .with_allow_download(false),
    )]);
    let signals = parse_ir(src).into_schema_signals();
    let schema = generate_values_schema(
        ValuesSchemaInput::new(&signals, &provider)
            .with_values_documents(&prepared_values_documents(Some(values_yaml))),
    );
    assert_schema_verdicts(&schema, values_yaml, cases);
}

fn assert_schema_verdicts(
    schema: &serde_json::Value,
    values_yaml: &str,
    cases: &[(&str, serde_json::Value, bool)],
) {
    let defaults = serde_yaml::from_str::<serde_json::Value>(values_yaml).unwrap_or_default();
    for (cell, overrides, want) in cases {
        let instance = coalesced(&defaults, overrides);
        assert!(
            schema_accepts_instance(schema, &instance) == *want,
            "cell {cell}: instance={instance}; want accept={want}; schema={schema}"
        );
    }
}

const OVERWRITE_ANNOTATIONS: &str = indoc! {r"
    {{- $m := mergeOverwrite (dict) .Values.group .Values.rule }}
    apiVersion: v1
    kind: ConfigMap
    metadata:
      name: test
    {{- if $m }}
      annotations:
    {{ toYaml $m | indent 4 }}
    {{- end }}
"};

const OVERWRITE_LAYERS: &str = indoc! {"
    group: {}
    rule: {}
"};

const MERGE_ANNOTATIONS: &str = indoc! {r"
    {{- $m := merge (dict) .Values.top .Values.low }}
    apiVersion: v1
    kind: ConfigMap
    metadata:
      name: test
    {{- if $m }}
      annotations:
    {{ toYaml $m | indent 4 }}
    {{- end }}
"};

const MERGE_LAYERS: &str = indoc! {"
    top: {}
    low: {}
"};

/// Law 2: a layer member that decides the annotation alone rejects whatever the other layer holds.
/// A list or map aborts Helm's metadata decoder; a number renders and Kubernetes rejects it.
#[test]
fn a_member_that_decides_the_merged_annotation_alone_rejects() {
    assert_verdicts(
        OVERWRITE_ANNOTATIONS,
        OVERWRITE_LAYERS,
        &[
            (
                "a1",
                json!({"group": {"foo": "x"}, "rule": {"bar": [1]}}),
                false,
            ),
            (
                "a2",
                json!({"group": {"foo": "x"}, "rule": {"bar": {"a": "b"}}}),
                false,
            ),
            (
                "a3",
                json!({"group": {"foo": "x"}, "rule": {"bar": 7}}),
                false,
            ),
            (
                "a4",
                json!({"group": {"foo": "x"}, "rule": {"bar": "y"}}),
                true,
            ),
            (
                "a7",
                json!({"group": {"foo": {"a": "1"}}, "rule": {"foo": {"b": "2"}}}),
                false,
            ),
        ],
    );
    assert_verdicts(
        MERGE_ANNOTATIONS,
        MERGE_LAYERS,
        &[
            ("b1", json!({"top": {"foo": [1]}}), false),
            ("b3", json!({"top": {"foo": 7}}), false),
            (
                "b15",
                json!({"top": {"foo": {"a": "b"}}, "low": {"foo": "x"}}),
                false,
            ),
            (
                "b16",
                json!({"top": {"foo": {"a": "b"}}, "low": {"foo": {"c": "d"}}}),
                false,
            ),
        ],
    );
}

/// Law 3: a member another layer replaces never renders. `mergeOverwrite` replaces with the later
/// layer's member, null included; `merge` keeps a non-empty earlier member and replaces an empty
/// one with the later layer's non-nil member.
#[test]
fn shadowed_and_replaced_layer_members_accept() {
    assert_verdicts(
        OVERWRITE_ANNOTATIONS,
        OVERWRITE_LAYERS,
        &[
            (
                "a8",
                json!({"group": {"foo": [1]}, "rule": {"foo": "x"}}),
                true,
            ),
            (
                "a9",
                json!({"group": {"foo": 7}, "rule": {"foo": "x"}}),
                true,
            ),
            (
                "a10",
                json!({"group": {"foo": {"a": "1"}}, "rule": {"foo": "x"}}),
                true,
            ),
            (
                "a11",
                json!({"group": {"foo": [1]}, "rule": {"foo": null}}),
                true,
            ),
            (
                "a12",
                json!({"group": {"foo": "x"}, "rule": {"foo": null}}),
                true,
            ),
        ],
    );
    assert_verdicts(
        MERGE_ANNOTATIONS,
        MERGE_LAYERS,
        &[
            (
                "b4",
                json!({"top": {"foo": "x"}, "low": {"foo": [1]}}),
                true,
            ),
            ("b7", json!({"top": {"foo": ""}, "low": {"foo": "x"}}), true),
            ("b8", json!({"top": {"foo": []}, "low": {"foo": "x"}}), true),
            ("b9", json!({"top": {"foo": 0}, "low": {"foo": "x"}}), true),
            (
                "b10",
                json!({"top": {"foo": false}, "low": {"foo": "x"}}),
                true,
            ),
            (
                "b11",
                json!({"top": {"foo": {}}, "low": {"foo": "x"}}),
                true,
            ),
            ("b17", json!({"top": {"foo": null}}), true),
            (
                "b18",
                json!({"top": {"foo": "x"}, "low": {"foo": null}}),
                true,
            ),
        ],
    );
}

/// Law 4: a member behind an empty or nil one still renders, and so does an empty member nothing
/// replaces.
#[test]
fn a_member_behind_an_empty_one_rejects() {
    assert_verdicts(
        MERGE_ANNOTATIONS,
        MERGE_LAYERS,
        &[
            ("b2", json!({"low": {"foo": [1]}}), false),
            (
                "b5",
                json!({"top": {"foo": ""}, "low": {"foo": [1]}}),
                false,
            ),
            (
                "b6",
                json!({"top": {"foo": null}, "low": {"foo": [1]}}),
                false,
            ),
            ("b12", json!({"top": {"foo": []}}), false),
            ("b13", json!({"top": {"foo": {}}}), false),
            (
                "b14",
                json!({"top": {"foo": {}}, "low": {"foo": {"a": "b"}}}),
                false,
            ),
        ],
    );
    assert_verdicts(
        OVERWRITE_ANNOTATIONS,
        OVERWRITE_LAYERS,
        &[("a5", json!({"group": {"foo": [1]}}), false)],
    );
}

/// Law 5: a merged map serialized inline breaks the line exactly when it has a member. `merge`
/// skips a nil member, so a layer of nil members renders `x: {}`; `mergeOverwrite` writes it.
#[test]
fn inline_merged_maps_reject_exactly_when_nonempty() {
    assert_verdicts(
        indoc! {"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: x
            data:
              x: {{ toYaml (mergeOverwrite (deepCopy .Values.a) .Values.b) }}
        "},
        indoc! {"
            a: {}
            b: {}
        "},
        &[
            ("c0", json!({}), true),
            ("c1", json!({"a": {"p": "q"}}), false),
            ("c2", json!({"b": {"r": "s"}}), false),
            ("c3", json!({"a": {"p": "q"}, "b": {"r": "s"}}), false),
            ("c4", json!({"a": {"r": "q"}, "b": {"r": "s"}}), false),
            ("c5", json!({"a": {"p": null}}), false),
            ("c6", json!({"b": {"p": null}}), false),
        ],
    );
    assert_verdicts(
        indoc! {"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: x
            data:
              x: {{ toYaml (merge (dict) .Values.top .Values.low) }}
        "},
        MERGE_LAYERS,
        &[
            ("d0", json!({}), true),
            ("d1", json!({"top": {"foo": null}}), true),
            ("d2", json!({"low": {"foo": null}}), true),
            ("d3", json!({"top": {"foo": ""}}), false),
            ("d4", json!({"low": {"p": "q"}}), false),
            ("d5", json!({"top": {"a": "b"}, "low": {"p": "q"}}), false),
        ],
    );
}

/// Law 6: the same table covers three layers.
#[test]
fn three_layer_merges_follow_the_member_table() {
    let layers = indoc! {"
        a: {}
        b: {}
        c: {}
    "};
    assert_verdicts(
        &OVERWRITE_ANNOTATIONS.replace(
            "mergeOverwrite (dict) .Values.group .Values.rule",
            "merge (dict) .Values.a .Values.b .Values.c",
        ),
        layers,
        &[
            ("e1", json!({"a": {"k": [1]}}), false),
            ("e3", json!({"c": {"k": [1]}}), false),
            ("e4", json!({"a": {"k": [1]}, "c": {"k": "s"}}), false),
            ("e5", json!({"a": {"k": ""}, "c": {"k": [1]}}), false),
            ("e6", json!({"a": {"k": "s"}, "c": {"k": [1]}}), true),
            ("e7", json!({"b": {"k": [1]}, "c": {"k": "s"}}), false),
        ],
    );
    assert_verdicts(
        &OVERWRITE_ANNOTATIONS.replace(
            ".Values.group .Values.rule",
            ".Values.a .Values.b .Values.c",
        ),
        layers,
        &[
            ("eo1", json!({"a": {"k": [1]}}), false),
            ("eo4", json!({"a": {"k": "s"}, "c": {"k": [1]}}), false),
            ("eo5", json!({"a": {"k": [1]}, "c": {"k": "s"}}), true),
        ],
    );
    // A layer that is itself a merge result: its member reaches the outer merge as the inner
    // table's outcome. Helm aborts on g1-g3 and renders g4 and g5.
    assert_verdicts(
        &OVERWRITE_ANNOTATIONS.replace(
            "mergeOverwrite (dict) .Values.group .Values.rule",
            "merge (dict) .Values.a (mergeOverwrite (deepCopy .Values.b) .Values.c)",
        ),
        layers,
        &[
            ("g1", json!({"c": {"k": [1]}}), false),
            ("g2", json!({"b": {"k": [1]}}), false),
            ("g3", json!({"a": {"k": ""}, "c": {"k": [1]}}), false),
            ("g4", json!({"b": {"k": [1]}, "c": {"k": "s"}}), true),
            ("g5", json!({"a": {"k": "s"}, "c": {"k": [1]}}), true),
        ],
    );
}

/// Law 7: pod-template labels type each layer as a whole where the merged map is that layer.
#[test]
fn whole_layer_typing_holds_where_the_merged_map_is_that_layer() {
    assert_verdicts(
        indoc! {"
            apiVersion: apps/v1
            kind: Deployment
            metadata:
              name: x
            spec:
              selector:
                matchLabels:
                  a: b
              template:
                metadata:
                  labels:
                    a: b
                    {{- with (mergeOverwrite (deepCopy .Values.global.podLabels) .Values.controller.podLabels) }}
                      {{- toYaml . | nindent 8 }}
                    {{- end }}
                spec:
                  containers:
                  - name: c
                    image: i
        "},
        indoc! {"
            global:
              podLabels: {}
            controller:
              podLabels: {}
        "},
        &[
            ("f1", json!({"global": {"podLabels": {"x": "s"}}}), true),
            ("f2", json!({"controller": {"podLabels": {"x": "s"}}}), true),
            (
                "f3",
                json!({"global": {"podLabels": {"x": true}}, "controller": {"podLabels": {"x": "s"}}}),
                true,
            ),
            ("f4", json!({"global": {"podLabels": {"x": true}}}), false),
            (
                "f5",
                json!({"controller": {"podLabels": {"x": true}}}),
                false,
            ),
        ],
    );
}

/// Law 8, the documented bound. Helm aborts on all three documents: the bad member is under a key
/// the other layer lacks, while that layer holds other members. No finite draft-07 schema states
/// that relation without rejecting the shadowed document Helm renders. A schema names finitely
/// many properties, patterns and constants, so two keys `K1`, `K2` it cannot tell apart exist;
/// `{top: {K1: x}, low: {K1: [1]}}` renders and `{top: {K2: x}, low: {K1: [1]}}` aborts, and the
/// schema gives both one verdict. A change that rejects these must still accept Law 3.
#[test]
fn the_same_key_relation_across_two_layers_is_accepted() {
    assert_verdicts(
        OVERWRITE_ANNOTATIONS,
        OVERWRITE_LAYERS,
        &[(
            "a13",
            json!({"group": {"foo": [1]}, "rule": {"bar": "x"}}),
            true,
        )],
    );
    assert_verdicts(
        MERGE_ANNOTATIONS,
        MERGE_LAYERS,
        &[
            (
                "b22",
                json!({"top": {"bar": "x"}, "low": {"foo": [1]}}),
                true,
            ),
            (
                "b23",
                json!({"top": {"foo": []}, "low": {"bar": "x"}}),
                true,
            ),
        ],
    );
}

/// The annotations of a `ConfigMap` set to the map `merge` builds, as in the second opinion's
/// probe charts (`target/opinion/confirm/charts`).
fn annotations_of(merge: &str) -> String {
    formatdoc! {r"
        {{{{- $m := {merge} }}}}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: opinion
          annotations:
        {{{{ toYaml $m | indent 4 }}}}
    "}
}

/// Law 10: the merged map is a layer only where that layer is a map. With `a` a falsy non-map,
/// `default (dict)` supplies a fresh empty map and Helm renders `nodeSelector: {}`, which
/// Kubernetes accepts; a list member of a map `a` renders and Kubernetes rejects it.
#[test]
fn a_non_map_layer_is_never_the_merged_map() {
    assert_receipt_verdicts(
        indoc! {r"
            {{- $m := mergeOverwrite (dict) (default (dict) .Values.a) (default (dict) .Values.b) }}
            apiVersion: v1
            kind: Pod
            metadata:
              name: opinion
            spec:
              containers:
              - name: app
                image: nginx
              nodeSelector:
            {{ toYaml $m | indent 4 }}
        "},
        "{}",
        &[
            ("vacuous-flat-0-0", json!({"a": false, "b": {}}), true),
            ("vacuous-flat-1-0", json!({"a": 0, "b": {}}), true),
            ("vacuous-flat-2-0", json!({"a": "", "b": {}}), true),
            ("vacuous-flat-3-0", json!({"a": [], "b": {}}), true),
            ("vacuous-flat-4-0", json!({"a": {}, "b": {}}), true),
            ("flat-list", json!({"a": {"k": [1]}, "b": {}}), false),
        ],
    );
}

/// Law 11: a member of the final `mergeOverwrite` layer replaces whatever an earlier layer holds,
/// a literal fallback map included. Helm aborts on both lists and renders the string.
#[test]
fn a_final_overwrite_member_survives_a_literal_fallback_layer() {
    assert_receipt_verdicts(
        &annotations_of(
            r#"mergeOverwrite (dict) (default (dict "k" "fixed") .Values.a) .Values.b"#,
        ),
        r#"{"a": {}, "b": {}}"#,
        &[
            ("fallback-overwrite", json!({"b": {"k": [1]}}), false),
            ("fallback-overwrite-other", json!({"b": {"q": [1]}}), false),
            ("fallback-overwrite-good", json!({"b": {"q": "ok"}}), true),
        ],
    );
}

/// Law 12: a layer that is itself a merge result keeps its member's type. Two maps under `k`
/// deep-merge into a map, which aborts Helm's annotation decoder under either outer merge, and
/// the last inner layer's list survives an empty outer layer.
#[test]
fn a_nested_merge_keeps_the_inner_member_type() {
    let layers = r#"{"a": {}, "b": {}, "c": {}}"#;
    assert_receipt_verdicts(
        &annotations_of("merge (dict) .Values.a (mergeOverwrite (deepCopy .Values.b) .Values.c)"),
        layers,
        &[(
            "nested-deep-map",
            json!({"b": {"k": {}}, "c": {"k": {}}}),
            false,
        )],
    );
    assert_receipt_verdicts(
        &annotations_of(
            "mergeOverwrite (dict) .Values.a (mergeOverwrite (deepCopy .Values.b) .Values.c)",
        ),
        layers,
        &[
            (
                "nested-deep-map-overwrite",
                json!({"b": {"k": {}}, "c": {"k": {}}}),
                false,
            ),
            ("nested-last-owner", json!({"c": {"k": [1]}}), false),
        ],
    );
}

/// Law 13: `mergeOverwrite` writes a present null and keeps the earlier member only where the key
/// is absent. Helm renders `k: null` for `pick-null`, which Kubernetes accepts, and aborts on the
/// list `a.k` nothing replaces.
#[test]
fn an_explicit_null_replaces_the_earlier_member() {
    assert_receipt_verdicts(
        &annotations_of(r#"mergeOverwrite (dict) (pick .Values.a "k") .Values.b"#),
        r#"{"a": {}, "b": {}}"#,
        &[
            (
                "pick-null",
                json!({"a": {"k": [1]}, "b": {"k": null}}),
                true,
            ),
            (
                "pick-good",
                json!({"a": {"k": [1]}, "b": {"k": "ok"}}),
                true,
            ),
            ("pick-bad", json!({"a": {"k": [1]}}), false),
        ],
    );
}

/// Law 14: past the member-table width cap, the final `mergeOverwrite` layer's present member
/// still survives whatever earlier layers hold. Helm aborts on both list documents and renders
/// both controls (`target/opinion/round2/edge/matrix.tsv`).
#[test]
fn a_capped_width_overwrite_keeps_the_final_layer_member() {
    assert_receipt_verdicts(
        &annotations_of("mergeOverwrite (dict) .Values.a .Values.b .Values.c .Values.d"),
        r#"{"a": {}, "b": {}, "c": {}, "d": {}}"#,
        &[
            ("mergeoverwrite-width4-0", json!({}), true),
            ("mergeoverwrite-width4-2", json!({"d": {"k": [1]}}), false),
            (
                "mergeoverwrite-width4-3",
                json!({"a": {"k": "ok"}, "d": {"k": [1]}}),
                false,
            ),
            (
                "mergeoverwrite-width4-4",
                json!({"a": {"k": [1]}, "d": {"k": "ok"}}),
                true,
            ),
        ],
    );
}

/// Law 15: a shared merge DAG 22 levels deep generates within a tight time bound and accepts the
/// valid `ConfigMap` Helm renders (`target/opinion/round2/stress/stress-22`).
#[test]
fn shared_merge_dag_truth_walk_stays_bounded() {
    let mut lines = vec!["{{- $m0 := mergeOverwrite (dict) .Values.a .Values.b }}".to_owned()];
    for level in 1..=22 {
        let prev = level - 1;
        lines.push(format!(
            "{{{{- $m{level} := mergeOverwrite (dict) $m{prev} $m{prev} }}}}"
        ));
    }
    lines.extend([
        "{{- if $m22 }}".to_owned(),
        "apiVersion: v1".to_owned(),
        "kind: ConfigMap".to_owned(),
        "metadata:".to_owned(),
        "  name: stress".to_owned(),
        "{{- end }}".to_owned(),
    ]);
    let src = lines.join("\n");
    let started = Instant::now();
    assert_receipt_verdicts(
        &src,
        r#"{"a": {}, "b": {}}"#,
        &[("stress-22", json!({"a": {"k": "s"}}), true)],
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "22-level shared merge DAG took {elapsed:?}, expected < 2s"
    );
}
