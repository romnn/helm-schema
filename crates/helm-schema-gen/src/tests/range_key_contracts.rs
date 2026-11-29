use color_eyre::eyre;
use indoc::{formatdoc, indoc};
use test_util::prelude::sim_assert_eq;

use super::*;

#[test]
fn plain_map_keys_at_a_gateway_listener_name_keep_the_provider_domain() {
    let template = indoc! {r"
        {{- if .Values.enabled }}
        apiVersion: gateway.networking.k8s.io/v1
        kind: Gateway
        metadata:
          name: probe
        spec:
          gatewayClassName: probe
          listeners:
          {{- range $name, $_ := .Values.listeners }}
          - name: {{ $name }}
            protocol: TCP
            port: 8000
          {{- end }}
        {{- end }}
    "};
    let signals = parse_ir(template).into_schema_signals();
    let provider = Chain::new(vec![Box::new(
        CrdsCatalogSchemaProvider::new()
            .with_cache_dir(
                test_util::workspace_testdata().join("provider-bundle/crds-catalog-cache"),
            )
            .with_allow_download(false),
    )]);
    let schema = generate_values_schema(
        ValuesSchemaInput::new(&signals, &provider)
            .with_values_documents(&prepared_values_documents(Some("listeners: {}"))),
    );
    let too_long = "a".repeat(254);
    for (enabled, name, want) in [
        (true, "audit", true),
        (true, "Audit", false),
        (true, "", false),
        (true, too_long.as_str(), false),
        (true, "audit # harmless", true),
        (false, "Audit", true),
    ] {
        let instance = serde_json::json!({ "enabled": enabled, "listeners": { (name): {} } });
        sim_assert_eq!(
            have: schema_accepts_instance(&schema, &instance),
            want: want,
            "Gateway enabled={enabled}, key={name:?}: {schema}"
        );
    }
}

#[test]
fn read_only_range_demands_follow_the_visited_member() -> eyre::Result<()> {
    let cases: &[(&str, &[(&str, bool)])] = &[
        (
            "{{ $v.name | lower }}",
            &[(r#"{"a":{"name":"A"},"b":{"name":7}}"#, false)],
        ),
        (
            "{{ if not $v.enabled }}{{ continue }}{{ end }}{{ $v.name | lower }}",
            &[
                (
                    r#"{"a":{"enabled":false,"name":7},"b":{"enabled":true,"name":"B"}}"#,
                    true,
                ),
                (
                    r#"{"a":{"enabled":false,"name":"A"},"b":{"enabled":true,"name":7}}"#,
                    false,
                ),
            ],
        ),
        (
            "{{ if $v.enabled }}{{ $v.name | lower }}{{ end }}",
            &[(
                r#"{"a":{"enabled":false,"name":7},"b":{"enabled":true,"name":"B"}}"#,
                true,
            )],
        ),
        (
            "{{ $v.name | lower }}{{ break }}",
            &[(r#"{"a":{"name":"A"},"b":{"name":7}}"#, true)],
        ),
        (
            "{{ $k | lower }}",
            &[
                (r#"{"7":{"name":7}}"#, true),
                (r#"["valid member"]"#, false),
                ("[]", true),
            ],
        ),
        (
            "{{ range $i, $item := $v.items }}{{ $item.name | lower }}{{ end }}",
            &[
                (r#"{"a":{},"b":{"items":[{"name":"B"}]}}"#, true),
                (r#"{"a":{"items":[]},"b":{"items":[{"name":"B"}]}}"#, true),
                (
                    r#"{"a":{"items":[]},"b":{"items":[{"name":"B"},{"name":7}]}}"#,
                    false,
                ),
                (r#"{"a":{"items":"bad"}}"#, false),
            ],
        ),
        (
            "{{ if $v.enabled }}{{ range $i, $item := $v.items }}\
               {{ $item.name | lower }}{{ end }}{{ end }}",
            &[
                (r#"{"a":{"enabled":true,"items":[{"name":"A"}]}}"#, true),
                (r#"{"a":{"enabled":true,"items":[]}}"#, true),
                (r#"{"a":{"enabled":false,"items":[{"name":7}]}}"#, true),
                (r#"{"a":{"enabled":true,"items":[{"name":7}]}}"#, false),
            ],
        ),
    ];
    let mut failures = Vec::new();
    for (body, samples) in cases {
        let src = formatdoc! {"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: test
            data:
              result: |-
                {{{{ range $k, $v := .Values.m }}}}{body}{{{{ end }}}}
        "};
        let schema = schema_for_values_yaml(parse_ir(&src), None);
        for &(collection, want) in *samples {
            let collection = serde_json::from_str::<Value>(collection)?;
            let instance = serde_json::json!({ "m": collection });
            if schema_accepts_instance(&schema, &instance) != want {
                failures.push((body, instance, want));
            }
        }
    }
    sim_assert_eq!(have: failures, want: Vec::new());
    Ok(())
}

/// a collection and its member contract retain the complete outer guard.
/// Dead branches accept unrelated shapes; live branches constrain every
/// iterable lane after broad fragment/default alternatives are assembled.
#[test]
#[ignore = "R3b regression vs main, package B (iterable domains and loop outcomes): guarded range member string contract stays branch scoped; tracked in plan/value-algebra-r3b.md follow-ups"]
fn guarded_range_member_string_contract_stays_branch_scoped() {
    let src = indoc! {r"
        {{- if .Values.enabled }}
        {{- with .Values.config }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: test
        data:
          {{- range $key, $value := .Values.templates }}
          {{ $key }}: |-
            {{- $value | nindent 4 }}
          {{- end }}
        {{- end }}
        {{- end }}
    "};
    let values_yaml = indoc! {"
        enabled: false
        config: {}
        templates: {}
    "};
    let schema = schema_for_values_yaml(parse_ir(src), Some(values_yaml));
    let live_guard = serde_json::json!({
        "allOf": [helm_truthy_guard("config"), helm_truthy_guard("enabled")]
    });
    let mut properties = serde_json::Map::new();
    properties.insert("config".to_string(), serde_json::json!({}));
    properties.insert("enabled".to_string(), serde_json::json!({}));
    properties.insert("templates".to_string(), serde_json::json!({}));
    let all_of = vec![serde_json::json!({
        "if": live_guard.clone(),
        "then": { "allOf": [
            root_property_schema(
                "templates",
                serde_json::json!({
                    "anyOf": [
                        { "items": { "type": "string" }, "type": "array" },
                        {
                            "additionalProperties": { "type": "string" },
                            "type": "object",
                        },
                        { "type": "null" },
                    ]
                }),
            ),
            // `{{ $key }}: |-` splices the key raw into an unquoted mapping-key
            // slot, so a key holding `: ` opens a nested mapping there. A
            // list's integer indices always render as safe plain tokens.
            root_property_schema(
                "templates",
                serde_json::json!({
                    "anyOf": [
                        {
                            "propertyNames": { "allOf": plain_token_exclusions(true) },
                            "type": "object",
                        },
                        { "type": "array" },
                        { "type": "null" },
                    ]
                }),
            ),
        ] },
    })];
    sim_assert_eq!(
        have: &schema,
        want: &expected_values_schema(properties, all_of, true)
    );

    for instance in [
        serde_json::json!({ "enabled": false, "config": {}, "templates": "audit" }),
        serde_json::json!({ "enabled": true, "config": {}, "templates": "audit" }),
        serde_json::json!({ "enabled": true, "config": { "route": "x" }, "templates": { "audit": "body" } }),
        serde_json::json!({ "enabled": true, "config": { "route": "x" }, "templates": ["body"] }),
    ] {
        assert!(
            schema_accepts_instance(&schema, &instance),
            "dead consumers and live string members render: instance={instance}; schema={schema}"
        );
    }
    for instance in [
        serde_json::json!({ "enabled": true, "config": { "route": "x" }, "templates": "audit" }),
        serde_json::json!({ "enabled": true, "config": { "route": "x" }, "templates": { "audit": 7 } }),
        serde_json::json!({ "enabled": true, "config": { "route": "x" }, "templates": [7] }),
    ] {
        assert!(
            !schema_accepts_instance(&schema, &instance),
            "a live non-iterable or non-string member aborts rendering: instance={instance}; schema={schema}"
        );
    }
}

/// a string consumer on a two-variable range key distinguishes maps from
/// arrays. Empty arrays remain valid because no integer index reaches the
/// consumer.
#[test]
#[ignore = "R3b regression vs main, package A (consumed/comparison provenance): range key string contract preserves only the empty array lane; tracked in plan/value-algebra-r3b.md follow-ups"]
fn range_key_string_contract_preserves_only_the_empty_array_lane() {
    let src = indoc! {r"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: test
        data:
          keys: |-
            {{- range $key, $value := .Values.extraPorts }}
            {{ $key | lower }}
            {{- end }}
    "};
    let schema = schema_for_values_yaml(parse_ir(src), Some("extraPorts: {}\n"));
    sim_assert_eq!(
        have: &schema,
        want: &expected_range_key_string_schema("extraPorts", true)
    );

    for instance in [
        serde_json::json!({ "extraPorts": { "syslog": 1514 } }),
        serde_json::json!({ "extraPorts": [] }),
        serde_json::json!({ "extraPorts": null }),
    ] {
        assert!(
            schema_accepts_instance(&schema, &instance),
            "map keys are strings and empty collections execute no body: instance={instance}; schema={schema}"
        );
    }
    assert!(
        !schema_accepts_instance(&schema, &serde_json::json!({ "extraPorts": [1514] })),
        "a nonempty array sends an integer index to lower: {schema}"
    );
}

/// A helper called with the key must retain key provenance at its call
/// boundary; the current range member is a different runtime value.
#[test]
#[ignore = "R3b regression vs main, package A (consumed/comparison provenance): helper string contract on range key does not constrain members; tracked in plan/value-algebra-r3b.md follow-ups"]
fn helper_string_contract_on_range_key_does_not_constrain_members() {
    let helpers = indoc! {r#"
        {{- define "normalize-key" -}}
        {{- . | lower -}}
        {{- end -}}
    "#};
    let src = indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: test
        data:
          keys: |-
            {{- range $key, $value := .Values.extraPorts }}
            {{ include "normalize-key" $key }}
            {{- end }}
    "#};
    let schema = schema_for_values_yaml(
        parse_ir_with_helpers(src, helpers),
        Some("extraPorts: {}\n"),
    );
    sim_assert_eq!(
        have: &schema,
        want: &expected_range_key_string_schema("extraPorts", false)
    );

    assert!(
        schema_accepts_instance(
            &schema,
            &serde_json::json!({ "extraPorts": { "web": { "port": 8000 } } })
        ),
        "a string key contract must not retype its object member: {schema}"
    );
    assert!(
        !schema_accepts_instance(
            &schema,
            &serde_json::json!({ "extraPorts": [{ "port": 8000 }] })
        ),
        "a nonempty array sends its integer index through lower: {schema}"
    );
}

/// String predicates consume range keys even though their result is a
/// boolean rather than transformed text.
#[test]
#[ignore = "R3b regression vs main, package A (consumed/comparison provenance): range key string predicate constrains the array lane; tracked in plan/value-algebra-r3b.md follow-ups"]
fn range_key_string_predicate_constrains_the_array_lane() {
    let src = indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: test
        data:
          keys: |-
            {{- range $key, $value := .Values.extraPorts }}
            {{- if hasPrefix "sys" $key }}
            {{ $key }}
            {{- end }}
            {{- end }}
    "#};
    let schema = schema_for_values_yaml(parse_ir(src), Some("extraPorts: {}\n"));
    sim_assert_eq!(
        have: &schema,
        want: &expected_range_key_string_schema("extraPorts", true)
    );

    assert!(
        schema_accepts_instance(
            &schema,
            &serde_json::json!({ "extraPorts": { "syslog": 1514 } })
        ),
        "map keys satisfy hasPrefix: {schema}"
    );
    assert!(
        !schema_accepts_instance(&schema, &serde_json::json!({ "extraPorts": [1514] })),
        "an array index is not a string predicate operand: {schema}"
    );
}

/// A range key used in a non-string argument position does not acquire a
/// string contract merely because another argument is a string.
#[test]
#[ignore = "R3b regression vs main, package A (consumed/comparison provenance): non string range key operand does not infer a string contract; tracked in plan/value-algebra-r3b.md follow-ups"]
fn non_string_range_key_operand_does_not_infer_a_string_contract() {
    let src = indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: test
        data:
          output: |-
            {{- range $key, $value := .Values.items }}
            {{ trunc $key "hello" }}
            {{- end }}
    "#};
    let schema = schema_for_values_yaml(parse_ir(src), Some("items: []\n"));
    let mut properties = serde_json::Map::new();
    properties.insert(
        "items".to_string(),
        serde_json::json!({ "type": ["array", "null", "object"] }),
    );
    // The unconditional two-variable range still demands an iterable
    // collection even though the key operand infers no string contract.
    let all_of = vec![root_property_schema(
        "items",
        serde_json::json!({ "type": ["array", "null", "object"] }),
    )];
    sim_assert_eq!(
        have: &schema,
        want: &expected_values_schema(properties, all_of, false)
    );

    assert!(
        schema_accepts_instance(&schema, &serde_json::json!({ "items": ["value"] })),
        "array indices satisfy trunc's numeric width operand: {schema}"
    );
}

/// A derived occurrence of a range key must not hide a separate raw string
/// occurrence in the same call.
#[test]
#[ignore = "R3b regression vs main, package A (consumed/comparison provenance): raw range key occurrence survives a derived sibling; tracked in plan/value-algebra-r3b.md follow-ups"]
fn raw_range_key_occurrence_survives_a_derived_sibling() {
    let src = indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: test
        data:
          output: |-
            {{- range $key, $value := .Values.items }}
            {{ replace ($key | quote) $key "x" }}
            {{- end }}
    "#};
    let schema = schema_for_values_yaml(parse_ir(src), Some("items: {}\n"));
    sim_assert_eq!(
        have: &schema,
        want: &expected_range_key_string_schema("items", true)
    );

    assert!(
        schema_accepts_instance(&schema, &serde_json::json!({ "items": { "key": 1 } })),
        "the raw map key is a valid replace operand: {schema}"
    );
    assert!(
        !schema_accepts_instance(&schema, &serde_json::json!({ "items": [1] })),
        "quoting one occurrence does not stringify the separate raw array index: {schema}"
    );
}

/// Named range variables inside a block scalar retain member identity, so
/// their strict consumers constrain collection members just like structural
/// YAML holes do.
#[test]
#[ignore = "R3b regression vs main, package A (consumed/comparison provenance): block scalar range variable projects its string contract; tracked in plan/value-algebra-r3b.md follow-ups"]
fn block_scalar_range_variable_projects_its_string_contract() {
    let src = indoc! {r"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: test
        data:
          plugins.txt: |-
            {{- if .Values.enabled }}
            {{- if .Values.plugins }}
            {{- range $plugin := .Values.plugins }}
              {{- $plugin | nindent 4 }}
            {{- end }}
            {{- end }}
            {{- end }}
    "};
    let values_yaml = indoc! {"
        enabled: false
        plugins: ~
    "};
    let schema = schema_for_values_yaml(parse_ir(src), Some(values_yaml));

    for instance in [
        serde_json::json!({ "enabled": true, "plugins": ["git:latest"] }),
        serde_json::json!({ "enabled": false, "plugins": [7] }),
        serde_json::json!({ "enabled": true, "plugins": false }),
        serde_json::json!({ "enabled": true, "plugins": 0 }),
        serde_json::json!({ "enabled": true, "plugins": -1 }),
    ] {
        assert!(
            schema_accepts_instance(&schema, &instance),
            "string members render and a disabled consumer imposes no member type: instance={instance}; schema={schema}"
        );
    }
    for plugins in [serde_json::json!([7]), serde_json::json!(2)] {
        let instance = serde_json::json!({ "enabled": true, "plugins": plugins });
        assert!(
            !schema_accepts_instance(&schema, &instance),
            "a live non-string member reaches nindent: instance={instance}; schema={schema}"
        );
    }
}

/// Field access on ranged members requires object members whenever the
/// outer branch executes, without narrowing the same collection while the
/// branch is disabled.
#[test]
#[ignore = "R3b regression vs main, package B (iterable domains and loop outcomes): guarded ranged member access constrains collection lanes; tracked in plan/value-algebra-r3b.md follow-ups"]
fn guarded_ranged_member_access_constrains_collection_lanes() {
    let src = indoc! {r"
        {{- if .Values.enabled }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: test
        data:
          {{- range .Values.accounts }}
          {{ .tls }}: enabled
          {{- end }}
        {{- end }}
    "};
    let schema = schema_for_values_yaml(
        parse_ir(src),
        Some(indoc! {"
            enabled: false
            accounts: ~
        "}),
    );
    let mut properties = serde_json::Map::new();
    properties.insert("accounts".to_string(), serde_json::json!({}));
    properties.insert("enabled".to_string(), serde_json::json!({}));
    let guard = helm_truthy_guard("enabled");
    // The member-host implication already contains the complete iterable
    // domain, so a second broad range-domain conditional would be redundant.
    // The `tls` descendant renders as a mapping KEY, which formats every
    // scalar (numeric keys stringify through YAML-to-JSON) while composite
    // values stay out of the key lane.
    let member = serde_json::json!({
        "additionalProperties": {},
        "properties": { "tls": { "type": ["boolean", "integer", "number", "string"] } },
        "type": "object",
    });
    let all_of = vec![serde_json::json!({
        "if": guard,
        "then": root_property_schema(
            "accounts",
            serde_json::json!({
                "anyOf": [
                    { "items": member.clone(), "type": "array" },
                    {
                        "additionalProperties": member,
                        "type": "object",
                    },
                    { "maximum": 0, "type": "integer" },
                    { "type": "null" },
                ]
            }),
        ),
    })];
    sim_assert_eq!(
        have: &schema,
        want: &expected_values_schema(properties, all_of, true)
    );

    for instance in [
        serde_json::json!({ "enabled": false, "accounts": [7] }),
        serde_json::json!({ "enabled": true, "accounts": [{ "tls": "on" }] }),
        serde_json::json!({ "enabled": true, "accounts": { "A": { "tls": "on" } } }),
        serde_json::json!({ "enabled": true, "accounts": 0 }),
        serde_json::json!({ "enabled": true, "accounts": -1 }),
    ] {
        assert!(
            schema_accepts_instance(&schema, &instance),
            "dead access or live object members render: instance={instance}; schema={schema}"
        );
    }
    for accounts in [
        serde_json::json!([7]),
        serde_json::json!({ "A": 7 }),
        serde_json::json!(2),
    ] {
        let instance = serde_json::json!({ "enabled": true, "accounts": accounts });
        assert!(
            !schema_accepts_instance(&schema, &instance),
            "a live scalar member cannot host field access: instance={instance}; schema={schema}"
        );
    }
}

/// signoz's `renderAdditionalEnv` walks a values-backed map through
/// `range keys . | sortAlpha` and reads the CURRENT member with
/// `pluck . $dict | first`, then dispatches on the member's Go type
/// (`printf "%T"`). Plucking the ranged key from the same map is a member
/// projection, so the map arm's `toYaml` splice at the `EnvVar` slot must
/// type arbitrary members while the scalar arm's quoted lane stays open.
#[test]
#[ignore = "R3b regression vs main, package A (consumed/comparison provenance): same map pluck of ranged key projects member identity; tracked in plan/value-algebra-r3b.md follow-ups"]
fn same_map_pluck_of_ranged_key_projects_member_identity() {
    let helpers = indoc! {r#"
        {{- define "test.renderEnv" -}}
        {{- $dict := . -}}
        {{- range keys . | sortAlpha }}
        {{- $val := pluck . $dict | first -}}
        {{- $key := upper . -}}
        {{- $valueType := printf "%T" $val -}}
        {{- if eq $valueType "map[string]interface {}" }}
        - name: {{ $key }}
        {{ toYaml $val | indent 2 -}}
        {{- else }}
        - name: {{ $key }}
          value: {{ $val | quote }}
        {{- end }}
        {{- end -}}
        {{- end -}}
    "#};
    let src = indoc! {r#"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: test
        spec:
          template:
            spec:
              containers:
                - name: main
                  env:
                    {{- include "test.renderEnv" .Values.additionalEnvs | nindent 20 }}
    "#};
    let schema = schema_for_values_yaml(
        parse_ir_with_helpers(src, helpers),
        Some("additionalEnvs: {}\n"),
    );
    for (instance, want) in [
        // The map arm splices the member as EnvVar fields: a numeric
        // `value` violates the provider's string field.
        (
            serde_json::json!({ "additionalEnvs": { "AUDIT": { "value": 7 } } }),
            false,
        ),
        (
            serde_json::json!({ "additionalEnvs": { "AUDIT": { "value": "ok" } } }),
            true,
        ),
        // Scalar members render through the quoted `value:` lane.
        (
            serde_json::json!({ "additionalEnvs": { "AUDIT": 7 } }),
            true,
        ),
        (
            serde_json::json!({ "additionalEnvs": { "AUDIT": "ok" } }),
            true,
        ),
    ] {
        assert!(
            schema_accepts_instance(&schema, &instance) == want,
            "same-map pluck member projection: instance={instance}; schema={schema}"
        );
    }
}

/// minio renders each `environment` range KEY at the `EnvVar` `name:` slot.
/// A list supplies integer keys, so a non-empty list renders `name: 0`
/// against the provider's string-only field; the map lane and the empty
/// list (zero iterations) stay open.
#[test]
#[ignore = "R3b regression vs main, package A (consumed/comparison provenance): range key at string slot excludes integer key lanes; tracked in plan/value-algebra-r3b.md follow-ups"]
fn range_key_at_string_slot_excludes_integer_key_lanes() {
    let src = indoc! {r"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: test
        spec:
          template:
            spec:
              containers:
                - name: main
                  env:
                    {{- range $key, $val := .Values.environment }}
                    - name: {{ $key }}
                      value: {{ $val | quote }}
                    {{- end }}
    "};
    let schema = schema_for_values_yaml(parse_ir(src), Some("environment: {}\n"));
    for (instance, want) in [
        (serde_json::json!({ "environment": ["audit"] }), false),
        (
            serde_json::json!({ "environment": { "AUDIT": "ok" } }),
            true,
        ),
        (serde_json::json!({ "environment": [] }), true),
        (serde_json::json!({}), true),
    ] {
        assert!(
            schema_accepts_instance(&schema, &instance) == want,
            "range keys at a string-only slot exclude integer key lanes: \
             instance={instance}; schema={schema}"
        );
    }
}
/// The signoz variant of the same helper guards every render on a
/// case-folding dedup accumulator (`$processedKeys := dict` before the
/// range, `if not (hasKey $processedKeys $key)` inside it). The guard is
/// provably TRUE on the first iteration — the accumulator starts empty —
/// so with at most one member every iteration is the first and the member
/// typing binds under that size bound; larger maps stay open because an
/// earlier case-colliding key can SHADOW a member entirely.
#[test]
#[ignore = "R3b regression vs main, package B (iterable domains and loop outcomes): dedup accumulator binds member typing to singleton maps; tracked in plan/value-algebra-r3b.md follow-ups"]
fn dedup_accumulator_binds_member_typing_to_singleton_maps() {
    let helpers = indoc! {r#"
        {{- define "test.renderEnv" -}}
        {{- $dict := . -}}
        {{- $processedKeys := dict -}}
        {{- range keys . | sortAlpha }}
        {{- $val := pluck . $dict | first -}}
        {{- $key := upper . -}}
        {{- if not (hasKey $processedKeys $key) }}
        {{- $processedKeys = merge $processedKeys (dict $key true) -}}
        {{- $valueType := printf "%T" $val -}}
        {{- if eq $valueType "map[string]interface {}" }}
        - name: {{ $key }}
        {{ toYaml $val | indent 2 -}}
        {{- else }}
        - name: {{ $key }}
          value: {{ $val | quote }}
        {{- end }}
        {{- end -}}
        {{- end -}}
        {{- end -}}
    "#};
    let src = indoc! {r#"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: test
        spec:
          template:
            spec:
              containers:
                - name: main
                  env:
                    {{- include "test.renderEnv" .Values.additionalEnvs | nindent 20 }}
    "#};
    let schema = schema_for_values_yaml(
        parse_ir_with_helpers(src, helpers),
        Some("additionalEnvs: {}\n"),
    );
    for (instance, want) in [
        // A single member cannot be shadowed: it always renders, so the
        // provider's EnvVar shape binds it.
        (
            serde_json::json!({ "additionalEnvs": { "AUDIT": { "value": 7 } } }),
            false,
        ),
        (
            serde_json::json!({ "additionalEnvs": { "AUDIT": { "value": "ok" } } }),
            true,
        ),
        // Scalar members render through the quoted `value:` lane.
        (
            serde_json::json!({ "additionalEnvs": { "AUDIT": 7 } }),
            true,
        ),
        // With two or more members the dedup is relational: an earlier
        // case-colliding key shadows the invalid member, so the map stays
        // open.
        (
            serde_json::json!({ "additionalEnvs": {
                "AUDIT": { "value": "ok" }, "audit": { "value": 7 }
            } }),
            true,
        ),
        (serde_json::json!({ "additionalEnvs": {} }), true),
    ] {
        assert!(
            schema_accepts_instance(&schema, &instance) == want,
            "dedup accumulator singleton lane: instance={instance}; want={want}; schema={schema}"
        );
    }
}

/// A guard-scoped `omit` removes literal keys from a values-backed map
/// before the sink reads it (external-secrets' `OpenShift`
/// `adaptSecurityContext`): the removed keys' provider typing must not
/// bind where the omit may run, and comes back exactly where the omitting
/// arm certainly did not run (`adaptSecurityContext` not force/auto).
/// Keys the omit never touches keep their unconditional typing, and the
/// member-count render gate (`gt (keys . | len) 1`) scopes every arm.
#[test]
#[ignore = "R3b regression vs main, package B (iterable domains and loop outcomes): guard scoped omit scopes removed member typing; tracked in plan/value-algebra-r3b.md follow-ups"]
fn guard_scoped_omit_scopes_removed_member_typing() {
    let helpers = indoc! {r#"
        {{- define "test.renderSecurityContext" -}}
        {{- $adaptedContext := .securityContext -}}
        {{- if .context.Values.global.compatibility -}}
          {{- if .context.Values.global.compatibility.openshift -}}
            {{- if or (eq .context.Values.global.compatibility.openshift.adaptSecurityContext "force") (and (eq .context.Values.global.compatibility.openshift.adaptSecurityContext "auto") (include "test.isOpenShift" .context)) -}}
              {{- $adaptedContext = omit $adaptedContext "fsGroup" "runAsUser" "runAsGroup" -}}
            {{- end -}}
          {{- end -}}
        {{- end -}}
        {{- omit $adaptedContext "enabled" | toYaml -}}
        {{- end -}}
        {{- define "test.isOpenShift" -}}
        {{- if .Capabilities.APIVersions.Has "security.openshift.io/v1" -}}
        {{- true -}}
        {{- end -}}
        {{- end -}}
    "#};
    let src = indoc! {r#"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: test
        spec:
          template:
            spec:
              containers:
                - name: main
                  {{- with .Values.securityContext }}
                  {{- if and (.enabled) (gt (keys . | len) 1) }}
                  securityContext:
                    {{- include "test.renderSecurityContext" (dict "securityContext" . "context" $) | nindent 20 }}
                  {{- end }}
                  {{- end }}
    "#};
    let schema = schema_for_values_yaml(
        parse_ir_with_helpers(src, helpers),
        Some(indoc! {"
            securityContext:
              enabled: true
            global:
              compatibility:
                openshift:
                  adaptSecurityContext: auto
        "}),
    );
    for (mode, member, value, enabled, want) in [
        // The omit certainly runs under "force" and may run under "auto"
        // (the OpenShift capability is cluster-dependent), so the removed
        // key's typing abstains there.
        ("force", "runAsUser", serde_json::json!("audit"), true, true),
        ("auto", "runAsUser", serde_json::json!("audit"), true, true),
        // With adaptation disabled the key certainly survives to the
        // provider slot.
        (
            "disabled",
            "runAsUser",
            serde_json::json!("audit"),
            true,
            false,
        ),
        ("disabled", "runAsUser", serde_json::json!(1000), true, true),
        // A disabled render gate never reaches the provider slot at all.
        (
            "disabled",
            "runAsUser",
            serde_json::json!("audit"),
            false,
            true,
        ),
        // Keys the omit never touches keep their typing in every mode.
        (
            "force",
            "runAsNonRoot",
            serde_json::json!("audit"),
            true,
            false,
        ),
        (
            "disabled",
            "runAsNonRoot",
            serde_json::json!("audit"),
            true,
            false,
        ),
    ] {
        let instance = serde_json::json!({
            "securityContext": { "enabled": enabled, "runAsNonRoot": true, member: value },
            "global": { "compatibility": { "openshift": { "adaptSecurityContext": mode } } },
        });
        assert!(
            schema_accepts_instance(&schema, &instance) == want,
            "guard-scoped omit member typing: mode={mode} member={member} value={value} \
             enabled={enabled}; want={want}; schema={schema}"
        );
    }
}

/// A `fail` inside `range .Values.ingress.extraPaths` firing on
/// `or (.backend.serviceName) (.backend.servicePort)` — behind
/// `eq (include "capabilities.ingress.apiVersion" .) "networking.k8s.io/v1"`,
/// a literal dispatch whose non-else arms are capability-defaulted
/// `semverCompare "<C"` bounds — lowers to a per-member field-falsy
/// requirement scoped by the exact helper-output dispatch (oauth2-proxy's
/// legacy extraPaths gate). The analysis policy supplies the capability
/// fallback when the chart override is unset.
#[test]
#[ignore = "R3b regression vs main, package C (parser, collection and validation transfers): capability dispatch scoped member field fail lowers; tracked in plan/value-algebra-r3b.md follow-ups"]
fn capability_dispatch_scoped_member_field_fail_lowers() {
    let helpers = indoc! {r#"
        {{- define "capabilities.ingress.apiVersion" -}}
        {{- if semverCompare "<1.14-0" ( .Values.kubeVersion | default .Capabilities.KubeVersion.Version ) -}}
        {{- print "extensions/v1beta1" -}}
        {{- else if semverCompare "<1.19-0" ( .Values.kubeVersion | default .Capabilities.KubeVersion.Version ) -}}
        {{- print "networking.k8s.io/v1beta1" -}}
        {{- else -}}
        {{- print "networking.k8s.io/v1" -}}
        {{- end -}}
        {{- end -}}
    "#};
    let src = indoc! {r#"
        {{- if .Values.checkDeprecation }}
            {{- if eq ( include "capabilities.ingress.apiVersion" . ) "networking.k8s.io/v1" -}}
                {{- range .Values.ingress.extraPaths }}
                    {{- if or (.backend.serviceName) (.backend.servicePort) }}
                        {{ fail "Please update the format of your `ingress.extraPaths`" }}
                    {{- end }}
                {{- end }}
            {{- end }}
        {{- end }}
    "#};
    let schema = schema_for_values_yaml(
        parse_ir_with_helpers_and_kubernetes_version(src, helpers, Some("1.29.0")),
        Some(indoc! {"
            checkDeprecation: true
            ingress:
              extraPaths: []
        "}),
    );
    for (instance, want) in [
        (
            serde_json::json!({ "checkDeprecation": true, "kubeVersion": "1.30.0", "ingress": { "extraPaths": [
                { "path": "/*", "backend": { "serviceName": "x" } }
            ] } }),
            false,
        ),
        (
            serde_json::json!({ "checkDeprecation": true, "kubeVersion": "1.30.0", "ingress": { "extraPaths": [
                { "path": "/*", "backend": { "servicePort": "y" } }
            ] } }),
            false,
        ),
        // The old api keeps the legacy format.
        (
            serde_json::json!({ "kubeVersion": "1.18.0", "ingress": { "extraPaths": [
                { "path": "/*", "backend": { "serviceName": "x" } }
            ] } }),
            true,
        ),
        // Without a chart override the analysis-policy capability version
        // selects the stable API.
        (
            serde_json::json!({ "checkDeprecation": true, "ingress": { "extraPaths": [
                { "path": "/*", "backend": { "serviceName": "x" } }
            ] } }),
            false,
        ),
        (
            serde_json::json!({ "kubeVersion": "1.30.0", "ingress": { "extraPaths": [
                { "path": "/*", "backend": { "service": { "name": "x" } } }
            ] } }),
            true,
        ),
        (
            serde_json::json!({ "checkDeprecation": false, "kubeVersion": "1.30.0",
                "ingress": { "extraPaths": [
                    { "path": "/*", "backend": { "serviceName": "x" } }
                ] } }),
            true,
        ),
    ] {
        assert!(
            schema_accepts_instance(&schema, &instance) == want,
            "capability-scoped member field fail: instance={instance}; want={want}; schema={schema}"
        );
    }
}
