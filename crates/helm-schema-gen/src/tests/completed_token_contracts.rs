//! contracts of the COMPLETED YAML token a partial scalar assembles —
//! raw inputs that corrupt the assembled token abort rendering, while
//! totally-formatted embeddings tolerate any input kind.

use color_eyre::eyre;
use indoc::{formatdoc, indoc};
use test_util::prelude::sim_assert_eq;

use super::{parse_ir, schema_accepts_instance, schema_for_values_yaml, schema_signals_for};

#[path = "quoted_tpl_expectation.rs"]
mod quoted_tpl_expectation;

/// A numeric time format cannot introduce a new mapping before the probe.
#[test]
fn numeric_time_layout_preserves_the_next_field() {
    for expression in [
        r#"now | date "2006-01-02-15-04-05""#,
        r#"dateInZone "150405.999-0700" now "UTC""#,
        r#"date_in_zone "2006/01/02" now "UTC""#,
    ] {
        let src = formatdoc! {r#"
            apiVersion: v1
            kind: Pod
            metadata: {{name: demo}}
            spec:
              containers:
              - name: app
                image: example
                workingDir: /data/{{{{ {expression} }}}}
                readinessProbe:
                  timeoutSeconds: {{{{ .Values.seconds }}}}
        "#};
        let schema = schema_for_values_yaml(parse_ir(&src), Some("seconds: 3"));
        for (seconds, accepts) in [
            (serde_json::json!(3), true),
            (serde_json::json!("wrong"), false),
        ] {
            let values = serde_json::json!({ "seconds": seconds });
            sim_assert_eq!(have: schema_accepts_instance(&schema, &values), want: accepts);
        }
    }
}

/// A literal-prefixed splice (`--log-level={{ … }}`) embeds ANY rendered
/// value as argument text, so the `default "info"` fallback's string intent
/// must not close the branch against maps or lists.
#[test]
fn prefixed_argument_splice_keeps_fallback_typed_inputs_open() {
    let src = indoc! {r#"
        {{- if .Values.ctrl.create }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: test
        data:
          args: --log-level={{ .Values.logLevel | default "info" }}
        {{- end }}
    "#};
    let schema = schema_for_values_yaml(
        parse_ir(src),
        Some(indoc! {"
            ctrl:
              create: true
            logLevel: info
        "}),
    );
    // The `ctrl` host is navigated on every render, so it rides along in
    // every composed instance.
    for instance in [
        serde_json::json!({ "ctrl": { "create": true }, "logLevel": { "a": "b" } }),
        serde_json::json!({ "ctrl": { "create": true }, "logLevel": ["a"] }),
        serde_json::json!({ "ctrl": { "create": true }, "logLevel": "info" }),
        serde_json::json!({ "ctrl": { "create": true }, "logLevel": false }),
    ] {
        assert!(
            schema_accepts_instance(&schema, &instance),
            "an embedded splice totally formats every input: instance={instance}; schema={schema}"
        );
    }
}

/// A splice OPENING an unquoted token (`image: {{ .registry }}/…`) breaks
/// on a list value, whose rendering opens a flow sequence at the token
/// start; maps render as plain `map[…]` text and stay safe.
#[test]
fn token_initial_splice_excludes_lists() {
    let src = indoc! {r"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: test
        data:
          image: {{ .Values.tempo.registry }}/{{ .Values.tempo.repository }}:{{ .Values.tempo.tag }}
    "};
    let schema = schema_for_values_yaml(
        parse_ir(src),
        Some(indoc! {"
            tempo:
              registry: docker.io
              repository: grafana/tempo
              tag: latest
        "}),
    );
    for (instance, want) in [
        (serde_json::json!({ "tempo": { "registry": ["a"] } }), false),
        (
            serde_json::json!({ "tempo": { "registry": "docker.io" } }),
            true,
        ),
        (
            serde_json::json!({ "tempo": { "registry": { "a": "b" } } }),
            true,
        ),
        // The mid-token repository splice embeds after literal text.
        (
            serde_json::json!({ "tempo": { "repository": ["a"] } }),
            true,
        ),
    ] {
        assert!(
            schema_accepts_instance(&schema, &instance) == want,
            "a token-initial list opens a flow sequence and breaks the token: \
             instance={instance}; schema={schema}"
        );
    }
}

/// The same token-initial contract holds inside container list items (the
/// sibling tag's `default` arm split must not hide the registry's position;
/// tempo's assembled image scalar).
#[test]
fn token_initial_splice_survives_sibling_default_arm_split() {
    let src = indoc! {r"
        apiVersion: apps/v1
        kind: StatefulSet
        metadata:
          name: test
        spec:
          template:
            spec:
              containers:
              - args:
                - -config.file=/conf/tempo.yaml
                image: {{ .Values.tempo.registry }}/{{ .Values.tempo.repository }}:{{ .Values.tempo.tag | default .Chart.AppVersion }}
                name: tempo
    "};
    let schema = schema_for_values_yaml(
        parse_ir(src),
        Some(indoc! {"
            tempo:
              registry: docker.io
              repository: grafana/tempo
              tag: latest
        "}),
    );
    let instance = serde_json::json!({ "tempo": { "registry": ["a"] } });
    assert!(
        !schema_accepts_instance(&schema, &instance),
        "instance={instance}; schema={schema}"
    );
}

/// A splice inside MANUAL double quotes (`image: "{{ … }}/…"`) corrupts the
/// quoted token when the raw string is not valid double-quoted YAML content
/// (zalando's manually quoted image scalar). Valid escape sequences such as
/// `\"` and `\\` render, and non-string scalars format safely inside the
/// quotes.
#[test]
fn double_quoted_splice_excludes_invalid_quoted_content() {
    let src = indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: test
        data:
          image: "{{ .Values.image.registry }}/{{ .Values.image.repository }}:{{ .Values.image.tag }}"
    "#};
    let schema = schema_for_values_yaml(
        parse_ir(src),
        Some(indoc! {"
            image:
              registry: ghcr.io
              repository: op
              tag: v1
        "}),
    );
    for (instance, want) in [
        // Unescaped quote breaks the token
        (
            serde_json::json!({ "image": { "registry": "bad\"quote" } }),
            false,
        ),
        // Lone backslash starts an invalid escape
        (
            serde_json::json!({ "image": { "registry": "back\\slash" } }),
            false,
        ),
        // Dangling trailing backslash
        (
            serde_json::json!({ "image": { "registry": "trail\\" } }),
            false,
        ),
        // Escaped quote and doubled backslash are valid YAML escapes
        (
            serde_json::json!({ "image": { "registry": "esc\\\"ok" } }),
            true,
        ),
        (
            serde_json::json!({ "image": { "registry": "esc\\\\ok" } }),
            true,
        ),
        (
            serde_json::json!({ "image": { "registry": "ghcr.io" } }),
            true,
        ),
        (serde_json::json!({ "image": { "registry": 7 } }), true),
        (
            serde_json::json!({ "image": { "tag": "no\"quotes\"allowed" } }),
            false,
        ),
    ] {
        assert!(
            schema_accepts_instance(&schema, &instance) == want,
            "only invalid double-quoted content corrupts the token: \
             instance={instance}; schema={schema}"
        );
    }
}

/// `tpl` is the identity on action-free input, so manual quotes constrain
/// that input's lexical content. A real template program remains open because
/// its rendered result is not the source text.
#[test]
fn double_quoted_tpl_constrains_only_action_free_input() -> eyre::Result<()> {
    let src = indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: test
        data:
          image: "{{ tpl .Values.repository . }}:latest"
    "#};
    let schema = schema_for_values_yaml(parse_ir(src), Some("repository: quay.io/example\n"));

    // Helm 4.2.3 renders comment termination and rejects surrogate escapes.
    // The raw slot supplies an independent lexical contract for action-free inputs.
    let expected_source = indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: test
        data:
          image: "{{ replace "x" "x" .Values.repository }}:latest"
    "#};
    let expected_signals = quoted_tpl_expectation::action_free_contract(
        &schema_signals_for(parse_ir(expected_source)),
        "repository",
        false,
    )?;
    let expected = schema_for_values_yaml(
        expected_signals.clone(),
        Some("repository: quay.io/example\n"),
    );
    assert_tpl_controls(&schema, &expected, "repository");

    for (repository, want) in [
        ("quay.io/example", true),
        ("foo\" #", true),
        (r"\uD800", false),
        (r"\udfff", false),
        (r"\uD7FF", true),
        (r"\uE000", true),
        (r"\U00110000", false),
        (r#"esc\"ok"#, true),
        ("bad\"quote", false),
        (r"{{ .Values.registry }}", true),
    ] {
        let document = serde_json::json!({ "repository": repository });
        for (label, candidate) in [("analyzed", &schema), ("expected", &expected)] {
            sim_assert_eq!(
                have: schema_accepts_instance(candidate, &document),
                want: want,
                "{label}: repository={repository:?}",
            );
        }
    }
    Ok(())
}

/// `toString` makes `tpl` total while retaining its exact `%v` preimage:
/// action-free strings still reach the quote verbatim, and all other input
/// kinds use Helm's recursive formatting.
#[test]
fn double_quoted_tpl_of_to_string_keeps_its_serialization_preimage() -> eyre::Result<()> {
    let src = indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: test
        data:
          endpoint: "{{ tpl (toString .Values.endpoint) . }}"
    "#};
    let schema = schema_for_values_yaml(parse_ir(src), Some("endpoint: https://example.com\n"));

    // Helm 4.2.3 renders comment termination and rejects surrogate escapes.
    // See transfer/helm-conflicting-goldens.md for both original templates and verdicts.
    // The expected contract uses a tpl-free raw slot and Helm's action-free identity rule.
    let expected_source = indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: test
        data:
          endpoint: "{{ toString .Values.endpoint }}"
    "#};
    let expected_signals = quoted_tpl_expectation::action_free_contract(
        &schema_signals_for(parse_ir(expected_source)),
        "endpoint",
        true,
    )?;
    let expected = schema_for_values_yaml(
        expected_signals.clone(),
        Some("endpoint: https://example.com\n"),
    );
    assert_tpl_controls(&schema, &expected, "endpoint");

    for (endpoint, want) in [
        (serde_json::json!("https://example.com"), true),
        (serde_json::json!(["\" #"]), true),
        (serde_json::json!([r"\uD800"]), false),
        (serde_json::json!(r"\uD800"), false),
        (serde_json::json!(r"\uD7FF"), true),
        (serde_json::json!(r"\uE000"), true),
        (serde_json::json!(false), true),
        (serde_json::Value::Null, true),
        (serde_json::json!([]), true),
        (serde_json::json!({ "host": r"\uD800" }), false),
        (serde_json::json!("bad\"quote"), false),
        (serde_json::json!(r"{{ .Values.endpointOverride }}"), true),
        (serde_json::json!(7), true),
        (serde_json::json!({ "host": "example.com" }), true),
        (serde_json::json!({ "host": "bad\"quote" }), false),
    ] {
        let document = serde_json::json!({ "endpoint": endpoint });
        for (label, candidate) in [("analyzed", &schema), ("expected", &expected)] {
            sim_assert_eq!(
                have: schema_accepts_instance(candidate, &document),
                want: want,
                "{label}: endpoint={endpoint}",
            );
        }
    }
    Ok(())
}

#[test]
fn conditionally_rendered_double_quoted_tpl_keeps_its_placement_language() {
    let src = indoc! {r#"
        {{- if not (contains "home" (quote .Values.volumes)) }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: test
        data:
          endpoint: "{{ tpl .Values.endpoint . }}"
        {{- end }}
    "#};
    let schema = schema_for_values_yaml(
        parse_ir(src),
        Some(indoc! {"
            endpoint: https://example.com
            volumes: []
        "}),
    );
    for (instance, want) in [
        (serde_json::json!({"endpoint": "safe", "volumes": []}), true),
        (serde_json::json!({"endpoint": [], "volumes": []}), false),
        (
            serde_json::json!({"endpoint": {"url": "safe"}, "volumes": []}),
            false,
        ),
        (
            serde_json::json!({
                "endpoint": "bad\"quote",
                "volumes": [],
            }),
            false,
        ),
        (
            serde_json::json!({
                "endpoint": "bad\"quote",
                "volumes": ["home"],
            }),
            true,
        ),
        (
            serde_json::json!({
                "endpoint": r#"{{ "https://example.com" }}"#,
                "volumes": [],
            }),
            true,
        ),
        (serde_json::json!({ "volumes": [] }), false),
        (
            serde_json::json!({
                "endpoint": null,
                "volumes": [],
            }),
            false,
        ),
        (
            serde_json::json!({
                "endpoint": false,
                "volumes": [],
            }),
            false,
        ),
        (
            serde_json::json!({
                "endpoint": 7,
                "volumes": [],
            }),
            false,
        ),
        (
            serde_json::json!({
                "volumes": ["home"],
            }),
            true,
        ),
        (
            serde_json::json!({"endpoint": "bad\"quote", "volumes": ["other"]}),
            false,
        ),
    ] {
        sim_assert_eq!(
            have: schema_accepts_instance(&schema, &instance),
            want: want,
            "instance={instance}",
        );
    }
}

/// A splice inside MANUAL single quotes breaks on any apostrophe that is
/// not doubled — `''` is the only escape in single-quoted YAML (cilium's
/// `envoy.log.defaultLevel`, kube-state-metrics' `prometheusScrape`).
#[test]
fn single_quoted_splice_excludes_undoubled_apostrophes() {
    let src = indoc! {r"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: test
        data:
          level: 'trace|debug|{{ .Values.defaultLevel }}'
    "};
    let schema = schema_for_values_yaml(parse_ir(src), Some("defaultLevel: info\n"));
    for (instance, want) in [
        (serde_json::json!({ "defaultLevel": "a'b" }), false),
        (serde_json::json!({ "defaultLevel": "a''b" }), true),
        (serde_json::json!({ "defaultLevel": "info" }), true),
        (serde_json::json!({ "defaultLevel": 7 }), true),
    ] {
        assert!(
            schema_accepts_instance(&schema, &instance) == want,
            "an undoubled apostrophe corrupts the single-quoted token: \
             instance={instance}; schema={schema}"
        );
    }
}

/// A single-quoted SEQUENCE ITEM claims the same contract as a mapping
/// value: the item's scalar run carries its own quote context (cilium's
/// `- '--log-level {{ … }}'` container argument).
#[test]
fn single_quoted_sequence_item_excludes_undoubled_apostrophes() {
    let src = indoc! {r"
        apiVersion: v1
        kind: Pod
        metadata:
          name: test
        spec:
          containers:
            - name: main
              args:
                - '-c config.json'
                - '--log-level {{ .Values.defaultLevel }}'
    "};
    let schema = schema_for_values_yaml(parse_ir(src), Some("defaultLevel: info\n"));
    for (instance, want) in [
        (serde_json::json!({ "defaultLevel": "a'b" }), false),
        (serde_json::json!({ "defaultLevel": "info" }), true),
    ] {
        assert!(
            schema_accepts_instance(&schema, &instance) == want,
            "a single-quoted item claims the quoted contract: \
             instance={instance}; schema={schema}"
        );
    }
}

/// The claim survives an `else if` chain whose earlier arms carry
/// predicates the schema encoding cannot express (`has … (splitList …)`):
/// the capture's own ambient guard is the arm's decodable condition, and
/// abstaining conjuncts must not drop the whole capture when every arm
/// containing the splice agrees on it (cilium's envoy log-level chain).
#[test]
fn single_quoted_item_survives_undecodable_sibling_arms() {
    let src = indoc! {r#"
        apiVersion: v1
        kind: Pod
        metadata:
          name: test
        spec:
          containers:
            - name: main
              args:
                {{- if and (.Values.debug.enabled) (has "envoy" (splitList " " .Values.debug.verbose)) }}
                - '--log-level trace'
                {{- else if .Values.defaultLevel }}
                - '--log-level {{ .Values.defaultLevel }}'
                {{- else }}
                - '--log-level info'
                {{- end }}
    "#};
    let schema = schema_for_values_yaml(
        parse_ir(src),
        Some(indoc! {"
            debug:
              enabled: false
              verbose: ~
            defaultLevel: info
        "}),
    );
    for (instance, want) in [
        (
            serde_json::json!({ "debug": { "enabled": false }, "defaultLevel": "a'b" }),
            false,
        ),
        (
            serde_json::json!({ "debug": { "enabled": false }, "defaultLevel": "info" }),
            true,
        ),
    ] {
        assert!(
            schema_accepts_instance(&schema, &instance) == want,
            "the quoted contract holds under undecodable sibling arms: \
             instance={instance}; schema={schema}"
        );
    }
}

/// The quote context survives literal flow-content text, so a splice inside
/// a flow-style quoted item (`[ "prefix.{{ … }}" ]`) carries the same
/// double-quoted contract as a whole quoted token (cilium's clustermesh
/// hostname list).
#[test]
fn flow_style_quoted_splice_keeps_the_quoted_contract() {
    let src = indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: test
        data:
          hosts: [ "clustermesh.apiserver.{{ .Values.domain }}" ]
    "#};
    let schema = schema_for_values_yaml(parse_ir(src), Some("domain: mesh.cilium.io\n"));
    for (instance, want) in [
        (serde_json::json!({ "domain": "a\"b" }), false),
        (serde_json::json!({ "domain": "mesh.cilium.io" }), true),
    ] {
        assert!(
            schema_accepts_instance(&schema, &instance) == want,
            "flow-content quoting keeps the double-quoted contract: \
             instance={instance}; schema={schema}"
        );
    }
}

/// An inline control region completing the token (`"{{ x }}{{- with y
/// }}/{{ . }}{{- end }}"`) keeps the quoted contract of the splice BEFORE
/// it: the region only appends more content to the same double-quoted
/// scalar (grafana's sidecar folder env value).
#[test]
fn double_quoted_splice_before_inline_region_keeps_the_contract() {
    let src = indoc! {r#"
        apiVersion: v1
        kind: Pod
        metadata:
          name: test
        spec:
          containers:
            - name: main
              env:
                - name: FOLDER
                  value: "{{ .Values.folder }}{{- with .Values.defaultFolderName }}/{{ . }}{{- end }}"
    "#};
    let schema = schema_for_values_yaml(
        parse_ir(src),
        Some(indoc! {"
            folder: /tmp/dashboards
            defaultFolderName: ~
        "}),
    );
    for (instance, want) in [
        (serde_json::json!({ "folder": "a\"b" }), false),
        (serde_json::json!({ "folder": "a\\qb" }), false),
        (serde_json::json!({ "folder": "a\\\"b" }), true),
        (serde_json::json!({ "folder": "/tmp/dashboards" }), true),
    ] {
        assert!(
            schema_accepts_instance(&schema, &instance) == want,
            "the quoted contract holds before an inline region: \
             instance={instance}; schema={schema}"
        );
    }
}

/// The quote context reaches splices later in the token than a range
/// variable's member: the flow item's contract binds both the ranged member
/// and the root-scoped path spliced after it (cilium's clustermesh
/// `[ "{{ $cluster.name }}.{{ $.Values…domain }}" ]` hostnames).
#[test]
fn flow_quoted_splice_after_range_variable_keeps_the_contract() {
    let src = indoc! {r#"
        apiVersion: v1
        kind: Pod
        metadata:
          name: test
        spec:
          hostAliases:
            {{- range $cluster := .Values.clusters }}
            - ip: 10.0.0.1
              hostnames: [ "{{ $cluster.name }}.{{ $.Values.domain }}" ]
            {{- end }}
    "#};
    let schema = schema_for_values_yaml(
        parse_ir(src),
        Some(indoc! {"
            clusters: []
            domain: mesh.cilium.io
        "}),
    );
    for (instance, want) in [
        (
            serde_json::json!({ "clusters": [{ "name": "c1" }], "domain": "a\"b" }),
            false,
        ),
        (
            serde_json::json!({ "clusters": [{ "name": "a\"b" }], "domain": "mesh.cilium.io" }),
            false,
        ),
        (
            serde_json::json!({ "clusters": [{ "name": "c1" }], "domain": "mesh.cilium.io" }),
            true,
        ),
    ] {
        assert!(
            schema_accepts_instance(&schema, &instance) == want,
            "flow quoting binds ranged and root-scoped splices alike: \
             instance={instance}; schema={schema}"
        );
    }
}

/// A `toYaml … | indent N` splice in the VALUE slot of a same-line mapping
/// entry renders its first line directly after `key: `, so an object or
/// list member opens block structure mid-line and breaks the document
/// (coredns' `{{ .filename }}: {{ toYaml .contents | indent 4 }}` zone
/// files); scalars (and multi-line strings, which serialize as block
/// scalars with their own indicator) stay valid.
#[test]
fn same_line_yaml_serialized_value_rejects_structured_members() {
    let src = indoc! {r"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: test
        data:
          {{- range .Values.zoneFiles }}
          {{ .filename }}: {{ toYaml .contents | indent 4 }}
          {{- end }}
    "};
    let schema = schema_for_values_yaml(parse_ir(src), Some("zoneFiles: []\n"));

    for (instance, want) in [
        (
            serde_json::json!({ "zoneFiles": [{ "filename": "db.local", "contents": "zone data" }] }),
            true,
        ),
        (
            serde_json::json!({ "zoneFiles": [{ "filename": "db.local", "contents": "multi\nline" }] }),
            true,
        ),
        (
            serde_json::json!({ "zoneFiles": [{ "filename": "db.local", "contents": { "a": 1 } }] }),
            false,
        ),
        (
            serde_json::json!({ "zoneFiles": [{ "filename": "db.local", "contents": ["a"] }] }),
            false,
        ),
    ] {
        assert!(
            schema_accepts_instance(&schema, &instance) == want,
            "structured members break the same-line serialized slot: \
             instance={instance}; schema={schema}"
        );
    }
}

/// A COLLECTION value at a double-quoted splice renders through Go's fmt
/// (`map[k:v]` / `[a b]`) with every nested string and mapping key embedded
/// raw, so the quoted token survives exactly when those are valid
/// double-quoted content (zalando's map-valued registry inside manual
/// quotes). Non-string scalars format as plain digits/words and stay safe
/// at any depth.
#[test]
fn double_quoted_splice_composites_require_safe_nested_strings() {
    let src = indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: test
        data:
          image: "{{ .Values.image.registry }}/ui:v1"
    "#};
    let schema = schema_for_values_yaml(
        parse_ir(src),
        Some(indoc! {"
            image:
              registry: ghcr.io
        "}),
    );
    for (instance, want) in [
        // A nested unescaped quote embeds raw and breaks the token.
        (
            serde_json::json!({ "image": { "registry": { "x": "a\"b" } } }),
            false,
        ),
        (
            serde_json::json!({ "image": { "registry": ["a\"b"] } }),
            false,
        ),
        // Mapping keys embed raw too.
        (
            serde_json::json!({ "image": { "registry": { "a\"b": "v" } } }),
            false,
        ),
        // Depth does not launder the string.
        (
            serde_json::json!({ "image": { "registry": { "x": { "y": "a\"b" } } } }),
            false,
        ),
        (
            serde_json::json!({ "image": { "registry": { "x": ["a\"b"] } } }),
            false,
        ),
        // Safe nested content renders a parseable (if odd) quoted scalar.
        (
            serde_json::json!({ "image": { "registry": { "x": "ok" } } }),
            true,
        ),
        (
            serde_json::json!({ "image": { "registry": ["ok", 7, true] } }),
            true,
        ),
        (
            serde_json::json!({ "image": { "registry": { "x": { "y": 7 } } } }),
            true,
        ),
    ] {
        assert!(
            schema_accepts_instance(&schema, &instance) == want,
            "composite quoted splices constrain nested strings: \
             instance={instance}; want={want}; schema={schema}"
        );
    }
}

/// The single-quoted flavor of the composite contract: a nested apostrophe
/// that is not doubled breaks the manually quoted token (datadog's
/// `toJson`-shaped values inside single quotes carry nested apostrophes the
/// same way).
#[test]
fn single_quoted_splice_composites_require_safe_nested_strings() {
    let src = indoc! {r"
        apiVersion: v1
        kind: Pod
        metadata:
          name: test
        spec:
          containers:
            - name: main
              args:
                - '--log-level {{ .Values.defaultLevel }}'
    "};
    let schema = schema_for_values_yaml(parse_ir(src), Some("defaultLevel: info\n"));
    for (instance, want) in [
        (serde_json::json!({ "defaultLevel": { "x": "a'b" } }), false),
        (serde_json::json!({ "defaultLevel": ["a'b"] }), false),
        // A doubled apostrophe is the single-quote escape and renders.
        (serde_json::json!({ "defaultLevel": { "x": "a''b" } }), true),
        (serde_json::json!({ "defaultLevel": [7, true] }), true),
    ] {
        assert!(
            schema_accepts_instance(&schema, &instance) == want,
            "composite single-quoted splices constrain nested strings: \
             instance={instance}; want={want}; schema={schema}"
        );
    }
}

fn assert_tpl_controls(schema: &serde_json::Value, expected: &serde_json::Value, key: &str) {
    for value in [
        None,
        Some(serde_json::Value::Null),
        Some(serde_json::json!(false)),
        Some(serde_json::json!(7)),
        Some(serde_json::json!({})),
        Some(serde_json::json!([])),
        Some(serde_json::json!("safe")),
        Some(serde_json::json!("bad\"quote")),
        Some(serde_json::json!("{{ .Release.Service }}")),
        Some(serde_json::json!({"x": {"y": "bad\"quote"}})),
    ] {
        let mut instance = serde_json::json!({});
        if let Some(value) = value {
            instance[key] = value;
        }
        sim_assert_eq!(have: schema_accepts_instance(schema, &instance), want: schema_accepts_instance(expected, &instance), "semantic control: {instance}");
    }
    eprintln!("text semantic controls match the independent expected schema");
}

#[test]
fn quoted_tpl_oracles_include_comment_termination_and_invalid_unicode() {
    for (expression, value, want) in [
        ("tpl .Values.value .", serde_json::json!("foo\" #"), true),
        (
            "tpl (toString .Values.value) .",
            serde_json::json!(["\" #"]),
            true,
        ),
        ("tpl .Values.value .", serde_json::json!(r"\uD800"), false),
    ] {
        let source = formatdoc! {r#"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: test
            data:
              value: "{{{{ {expression} }}}}"
        "#};
        let schema = schema_for_values_yaml(parse_ir(&source), None);
        sim_assert_eq!(have: schema_accepts_instance(&schema, &serde_json::json!({"value":value})), want: want, "{expression}");
    }
}

/// Census §6.2 law (argo-workflows B2): a double-quoted edited scalar (`trunc 63 | trimSuffix "-"`)
/// keeps its prefix-closed double-quoted token language so later Kubernetes placements survive
/// without rejecting backslash or non-ASCII inputs.
#[test]
fn double_quoted_trunc_and_trim_suffix_keep_later_placements_under_safe_ascii_guard() {
    let src = indoc! {r#"
        apiVersion: v1
        kind: Pod
        metadata:
          name: test
        spec:
          containers:
            - name: controller
              args:
                - "{{ .Values.name | trunc 63 | trimSuffix "-" }}"
              resources:
                {{- toYaml .Values.resources | nindent 8 }}
    "#};
    let schema = schema_for_values_yaml(
        parse_ir(src),
        Some(indoc! {"
            name: app
            resources: {}
        "}),
    );
    for (instance, want, label) in [
        (
            serde_json::json!({ "name": "app", "resources": 0 }),
            false,
            "safe ASCII name rejects non-object resources",
        ),
        (
            serde_json::json!({ "name": "app", "resources": {} }),
            true,
            "safe ASCII name accepts object resources",
        ),
        (
            serde_json::json!({ "name": "", "resources": 0 }),
            false,
            "empty edited scalar stays one double-quoted token",
        ),
        (
            serde_json::json!({ "name": "-", "resources": 0 }),
            false,
            "full trimSuffix to empty stays one double-quoted token",
        ),
        (
            serde_json::json!({ "name": r"a\b", "resources": {} }),
            true,
            "backslash must not cause a false rejection",
        ),
        (
            serde_json::json!({ "name": "éé", "resources": {} }),
            true,
            "non-ASCII must not cause a false rejection",
        ),
        (
            serde_json::json!({ "name": r"a\b", "resources": 0 }),
            true,
            "backslash is excluded from the double-quoted prefix-closed guard",
        ),
    ] {
        sim_assert_eq!(
            have: schema_accepts_instance(&schema, &instance),
            want: want,
            "{label}: instance={instance}"
        );
    }
}

/// Design-check caveat (Astra §4): `trunc` cutting a multi-byte UTF-8 rune can be repaired by
/// `quote` or `toYaml`, so non-ASCII inputs through `trunc | quote` or `trunc | toYaml` must stay
/// accepted while safe ASCII inputs keep downstream Kubernetes placements.
#[test]
fn truncated_utf8_repaired_by_quote_or_to_yaml_is_never_falsely_rejected() {
    let quoted_src = indoc! {r"
        apiVersion: v1
        kind: Pod
        metadata:
          name: test
        spec:
          containers:
            - name: c
              env:
                - name: A
                  value: {{ .Values.x | trunc 3 | quote }}
          automountServiceAccountToken: {{ .Values.b }}
    "};
    let quoted_schema = schema_for_values_yaml(
        parse_ir(quoted_src),
        Some(indoc! {"
            x: ok
            b: true
        "}),
    );
    for (instance, want, label) in [
        (
            serde_json::json!({ "x": "éé", "b": true }),
            true,
            "repaired invalid UTF-8 through trunc | quote accepts",
        ),
        (
            serde_json::json!({ "x": "ok", "b": "3" }),
            false,
            "safe ASCII input through trunc | quote rejects bad boolean field",
        ),
    ] {
        sim_assert_eq!(
            have: schema_accepts_instance(&quoted_schema, &instance),
            want: want,
            "{label}: instance={instance}"
        );
    }

    let yaml_src = indoc! {r"
        apiVersion: v1
        kind: Pod
        metadata:
          name: test
        spec:
          containers:
            - name: c
              env:
                - name: B
                  value: {{ .Values.y | trunc 3 | toYaml }}
          automountServiceAccountToken: {{ .Values.b }}
    "};
    let yaml_schema = schema_for_values_yaml(
        parse_ir(yaml_src),
        Some(indoc! {"
            y: ok
            b: true
        "}),
    );
    sim_assert_eq!(
        have: schema_accepts_instance(&yaml_schema, &serde_json::json!({ "y": "éé", "b": true })),
        want: true,
        "repaired invalid UTF-8 through trunc | toYaml accepts"
    );
}

/// Representative x509-certificate-exporter B2 law: single-quoted `trim` keeps its substring-closed
/// single-quoted token language (including backslashes and empty-to-trimmed whitespace) so later
/// placements stay live.
#[test]
fn single_quoted_trim_keeps_later_placements_under_safe_single_quoted_guard() {
    let src = indoc! {r#"
        apiVersion: v1
        kind: Pod
        metadata:
          name: test
        spec:
          containers:
            - name: c
              args:
                - '{{ printf "%s %s" .Values.prefix "SourceErrors" | trim }}'
          automountServiceAccountToken: {{ .Values.b }}
    "#};
    let schema = schema_for_values_yaml(
        parse_ir(src),
        Some(indoc! {r#"
            prefix: ""
            b: true
        "#}),
    );
    for (instance, want, label) in [
        (
            serde_json::json!({ "prefix": "", "b": "3" }),
            false,
            "empty prefix with trim rejects bad boolean field",
        ),
        (
            serde_json::json!({ "prefix": "prod", "b": "3" }),
            false,
            "word prefix with trim rejects bad boolean field",
        ),
        (
            serde_json::json!({ "prefix": "", "b": true }),
            true,
            "empty prefix with valid boolean accepts",
        ),
        (
            serde_json::json!({ "prefix": r"a\b", "b": "3" }),
            false,
            "backslash is literal inside single quotes",
        ),
        (
            serde_json::json!({ "prefix": "a''b", "b": true }),
            true,
            "doubled single quote must not cause a false rejection",
        ),
    ] {
        sim_assert_eq!(
            have: schema_accepts_instance(&schema, &instance),
            want: want,
            "{label}: instance={instance}"
        );
    }
}

/// Chained edits across character-mapping and whole-text transforms (`trunc | trimSuffix | upper`),
/// flow-plain edited scalars, `trimPrefix`, and negative `trunc` all keep later placements alive.
#[test]
fn chained_edits_flow_plain_trim_prefix_and_negative_trunc_keep_later_placements() {
    let src = indoc! {r#"
        apiVersion: v1
        kind: Pod
        metadata:
          name: {{ .Values.name | trunc 63 | trimSuffix "-" | upper }}
        spec:
          containers:
            - name: c
              command: [{{ .Values.cmd | trunc 63 | trimSuffix "-" }}]
              args:
                - "{{ .Values.tag | trimPrefix "v" }}"
                - "{{ .Values.tail | trunc -8 }}"
          automountServiceAccountToken: {{ .Values.b }}
    "#};
    let schema = schema_for_values_yaml(
        parse_ir(src),
        Some(indoc! {"
            name: app-
            cmd: run-
            tag: v1.2
            tail: abcdef0123
            b: true
        "}),
    );
    for (instance, want, label) in [
        (
            serde_json::json!({
                "name": "app-",
                "cmd": "run-",
                "tag": "v1.2",
                "tail": "abcdef0123",
                "b": "3"
            }),
            false,
            "safe inputs across chained edits reject bad boolean field",
        ),
        (
            serde_json::json!({
                "name": "app-",
                "cmd": "run-",
                "tag": "v1.2",
                "tail": "abcdef0123",
                "b": true
            }),
            true,
            "safe inputs with valid boolean accept",
        ),
    ] {
        sim_assert_eq!(
            have: schema_accepts_instance(&schema, &instance),
            want: want,
            "{label}: instance={instance}"
        );
    }
}

/// `base` and `dir` leave a path on its line, so the fields behind it keep their places. Helm
/// renders `path: ---` for the unrooted path, which is a text.
#[test]
fn path_base_and_dir_edits_keep_later_placements() {
    let src = indoc! {r"
        apiVersion: v1
        kind: Pod
        metadata:
          name: test
        spec:
          containers:
            - name: kured
              args:
                - --reboot-sentinel=/sentinel/{{ base .Values.rebootSentinel }}
          volumes:
            - name: sentinel
              hostPath:
                path: {{ dir .Values.rebootSentinel }}
                type: Directory
          automountServiceAccountToken: {{ .Values.b }}
    "};
    let schema = schema_for_values_yaml(
        parse_ir(src),
        Some(indoc! {"
            rebootSentinel: /var/run/reboot-required
            b: true
        "}),
    );
    for (instance, want, label) in [
        (
            serde_json::json!({ "rebootSentinel": "/var/run/reboot-required", "b": "3" }),
            false,
            "rooted path rejects bad boolean field",
        ),
        (
            serde_json::json!({ "rebootSentinel": "/var/run/reboot-required", "b": true }),
            true,
            "rooted path with valid boolean accepts",
        ),
        (
            serde_json::json!({ "rebootSentinel": "a/../---/c", "b": true }),
            true,
            "unrooted dot-dot path must not cause a false rejection",
        ),
        (
            serde_json::json!({ "rebootSentinel": "a/../---/c", "b": "3" }),
            false,
            "unrooted dot-dot path rejects bad boolean field",
        ),
    ] {
        sim_assert_eq!(
            have: schema_accepts_instance(&schema, &instance),
            want: want,
            "{label}: instance={instance}"
        );
    }
}

/// Regression law for harbor's `topologySpreadConstraints` + `extraEnvVars` pattern:
/// `{{ . | toYaml | indent 8 | trim }}` inside `range .Values.spread` lifts its direct
/// collection member guard to `spread` without leaking a wildcard `Segment::EachMember`
/// into the document prefix, so downstream `extraEnv` terminal failures stay alive.
#[test]
fn trimmed_to_yaml_range_member_keeps_later_terminal_failures_live() {
    let src = indoc! {r"
        apiVersion: v1
        kind: Pod
        metadata:
          name: test
        spec:
          {{- with .Values.spread }}
          topologySpreadConstraints:
            {{- range . }}
            - {{ . | toYaml | indent 8 | trim }}
            {{- end }}
          {{- end }}
          containers:
            - name: c
              env:
                - name: BASE
                  value: ok
              {{- with .Values.extraEnv }}
              {{- toYaml . | nindent 8 }}
              {{- end }}
    "};
    let schema = schema_for_values_yaml(
        parse_ir(src),
        Some(indoc! {"
            spread: []
            extraEnv: []
        "}),
    );
    for (instance, want, label) in [
        (
            serde_json::json!({ "spread": [], "extraEnv": [] }),
            true,
            "default empty lists accept",
        ),
        (
            serde_json::json!({ "spread": [], "extraEnv": "3" }),
            false,
            "scalar extraEnv breaks YAML sequence and must be rejected",
        ),
        (
            serde_json::json!({ "spread": [], "extraEnv": true }),
            false,
            "boolean extraEnv breaks YAML sequence and must be rejected",
        ),
        (
            serde_json::json!({ "spread": [], "extraEnv": { "unknown": true } }),
            false,
            "mapping extraEnv breaks YAML sequence and must be rejected",
        ),
    ] {
        sim_assert_eq!(
            have: schema_accepts_instance(&schema, &instance),
            want: want,
            "{label}: instance={instance}"
        );
    }
}

/// A raw print with a literal suffix has to satisfy the destination as a complete word.
/// Only the selected branch contributes to the name.
#[test]
fn service_name_checks_the_selected_word() {
    use serde_json::json;

    let src = indoc! {r#"
        apiVersion: v1
        kind: Service
        metadata:
          name: {{ template "label" . }}
    "#};
    let helpers = indoc! {r#"
        {{- define "label" -}}
        {{- if .Values.replace -}}
        {{ .Values.replacement }}
        {{- else -}}
        {{ .Values.word }}-end
        {{- end -}}
        {{- end -}}
    "#};
    let signals = schema_signals_for(super::parse_ir_with_helpers(src, helpers));
    let provider = super::Chain::new(vec![Box::new(
        super::KubernetesJsonSchemaProvider::new("v1.29.0-standalone-strict")
            .with_cache_dir(super::bundle_cache_dir())
            .with_allow_download(false),
    )]);
    let schema = super::generate_values_schema(super::ValuesSchemaInput::new(&signals, &provider));
    for (word, replace, replacement, expected) in [
        (json!("a".repeat(59)), false, json!("9"), true),
        (json!("a".repeat(60)), false, json!("9"), false),
        (json!("a-"), false, json!({}), true),
        (json!(false), false, json!("9"), true),
        (json!(0), false, json!("ok"), false),
        (json!(1.5), false, json!("ok"), false),
        (json!({}), false, json!("ok"), false),
        (json!({"k": true}), false, json!("ok"), false),
        (json!(0), true, json!("a".repeat(63)), true),
        (json!("a"), true, json!("a".repeat(64)), false),
        (json!("a"), true, json!("a.b"), false),
        (json!("a"), true, json!({"k": true}), false),
    ] {
        let doc = json!({"word": word, "replace": replace, "replacement": replacement});
        sim_assert_eq!(have: schema_accepts_instance(&schema, &doc), want: expected, "{doc} against {schema}");
    }
    for separator in ['\n', '\r', '\u{85}', '\u{2028}', '\u{2029}'] {
        let replacement = format!("{}{separator}", "a".repeat(63));
        let doc = json!({"word":"ok", "replace":true, "replacement":replacement});
        sim_assert_eq!(have: schema_accepts_instance(&schema, &doc), want: true, "{doc}");
    }
}

#[test]
fn yaml_line_breaks_keep_the_ascii_check_on_a_transformed_name() {
    use serde_json::json;

    let src = indoc! {r"
        apiVersion: v1
        kind: Service
        metadata:
          name: {{ .Values.word | lower }}
    "};
    let signals = schema_signals_for(super::parse_ir(src));
    let provider = super::Chain::new(vec![Box::new(
        super::KubernetesJsonSchemaProvider::new("v1.29.0-standalone-strict")
            .with_cache_dir(super::bundle_cache_dir())
            .with_allow_download(false),
    )]);
    let schema = super::generate_values_schema(super::ValuesSchemaInput::new(&signals, &provider));
    for (word, expected) in [
        ("API", true),
        ("a.b", false),
        ("0", false),
        ("x-", false),
        ("0x", false),
        ("9-foo", false),
        ("API\r", true),
        ("API\n", true),
        ("API\u{85}", true),
        ("API\u{2028}", true),
        ("API\u{2029}", true),
    ] {
        let doc = json!({"word":word});
        sim_assert_eq!(have: schema_accepts_instance(&schema, &doc), want: expected, "{doc}");
    }
}
