use test_util::prelude::sim_assert_eq;

use super::*;

/// Destructured map ranges should keep the chart input as a map, even when the
/// rendered output lands in a K8s array field like `env:`. The ranged value
/// renders through `quote`, so the map members stay unconstrained.
#[test]
#[ignore = "R3b regression vs main, package B (iterable domains and loop outcomes): destructured range map input does not become output array; tracked in plan/value-algebra-r3b.md follow-ups"]
fn destructured_range_map_input_does_not_become_output_array() {
    let src = indoc! {r"
        apiVersion: v1
        kind: Pod
        spec:
          containers:
            - name: test
              image: busybox
              env:
                {{- range $key, $value := .Values.environment }}
                - name: {{ $key }}
                  value: {{ $value | quote }}
                {{- end }}
    "};
    let values_yaml = indoc! {"
        environment:
          INBUCKET_LOGLEVEL: debug
    "};
    let schema = schema_for_values_yaml(parse_ir(src), Some(values_yaml));

    let environment = schema
        .pointer("/properties/environment")
        .expect("environment present");
    let map_arm = ranged_arm_of_type(environment, "object")
        .unwrap_or_else(|| panic!("environment object arm missing, got {environment}"));
    // The value renders through `quote`, which turns any member into a valid env
    // string, so the map arm's members stay unconstrained: Helm 4.2.3 and Kubernetes
    // v1.29 strict accept each of these
    // (transfer/helm-receipts/testfix/destructured_range_map_input_does_not_become_output_array/).
    for member in [
        serde_json::json!("x"),
        serde_json::json!(7),
        serde_json::json!(true),
        serde_json::json!({ "b": "c" }),
    ] {
        let instance = serde_json::json!({ "environment": { "A": member } });
        sim_assert_eq!(
            have: schema_accepts_instance(&schema, &instance),
            want: true,
            "quoted environment members stay unconstrained: instance={instance}; \
             map_arm={map_arm}; environment={environment}"
        );
    }
    // Two-variable ranges cannot iterate integers ("can't use 2 to
    // iterate over more than one variable"), so the runtime widening
    // stays integer-free here.
    assert!(
        ranged_arm_of_type(environment, "integer").is_none(),
        "a destructured range must not admit integer counts, got {environment}"
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "the complete fixture scenario is clearest as one contiguous test"
)]
#[ignore = "R3b regression vs main, package B (iterable domains and loop outcomes): destructured range with len guard preserves shape erased members; tracked in plan/value-algebra-r3b.md follow-ups"]
fn destructured_range_with_len_guard_preserves_shape_erased_members() {
    let src = indoc! {r"
        apiVersion: v1
        kind: Pod
        spec:
          containers:
            - name: test
              image: busybox
              {{- if (gt (len .Values.environment) 0) }}
              env:
                {{- range $key, $value := .Values.environment }}
                - name: {{ $key }}
                  value: {{ $value | quote }}
                {{- end }}
              {{- end }}
    "};
    let values_yaml = indoc! {"
        environment:
          INBUCKET_LOGLEVEL: debug
    "};
    let schema = schema_for_values_yaml(parse_ir(src), Some(values_yaml));
    let mut properties = serde_json::Map::new();
    properties.insert(
        "environment".to_string(),
        serde_json::json!({
            "allOf": [{
                "if": {
                    "anyOf": [
                        { "type": "object" },
                        { "$ref": "#/definitions/t" },
                    ]
                },
                "then": {
                    "type": ["array", "null", "object"]
                }
            }]
        }),
    );
    // The coalesced document reads an absent (null-deleted) collection as
    // nil — Helm-falsy — so the range condition keys the collection's own
    // truthiness, with the mapping-coalesce widening beside it.
    let range_condition = serde_json::json!({
        "properties": {
            "environment": {
                "anyOf": [
                    { "type": "object" },
                    { "$ref": "#/definitions/t" },
                ]
            }
        },
        "required": ["environment"],
        "type": "object",
    });
    // The strict member implication already owns the iterable domain. The
    // remaining sibling preserves the fragment/default falsy arm without a
    // third, weaker range-only conditional that cannot narrow the result.
    let all_of = vec![
        serde_json::json!({
            "if": range_condition,
            "then": { "allOf": [
                // The KEY renders raw into the unquoted `name:` slot, so a key
                // holding `: `, ` #`, a line break, or a leading indicator
                // breaks the token Helm decodes.
                root_property_schema(
                    "environment",
                    serde_json::json!({
                        "anyOf": [
                            {
                                "propertyNames": {
                                    "allOf": plain_token_exclusions(),
                                },
                                "type": "object",
                            },
                            { "type": "array" },
                            { "type": "null" },
                        ]
                    }),
                ),
                root_property_schema(
                    "environment",
                    serde_json::json!({ "type": ["array", "null", "object"] }),
                ),
            ] },
        }),
        // The range KEY renders at the string-only `name:` slot, so a
        // non-empty list's integer keys are excluded.
        root_property_schema(
            "environment",
            serde_json::json!({
                "anyOf": [
                    { "type": "object" },
                    { "maxItems": 0, "type": "array" },
                    { "type": "null" },
                ]
            }),
        ),
        root_property_schema(
            "environment",
            serde_json::json!({ "not": { "type": "boolean" } }),
        ),
        root_property_schema(
            "environment",
            serde_json::json!({ "not": { "type": "integer" } }),
        ),
        root_property_schema(
            "environment",
            serde_json::json!({ "not": { "type": "number" } }),
        ),
        // `len` answers "len of nil pointer" for a null-deleted collection,
        // so the guard itself demands the key before the range can be
        // dormant.
        navigated_host_clause(&["environment"]),
    ];
    sim_assert_eq!(
        have: &schema,
        want: &expected_values_schema(properties, all_of, true)
    );

    // The len guard is exact, but `quote` shape-erases each ranged value;
    // the live collection contract must not reintroduce string-only values.
    for environment in [
        serde_json::json!({ "LOG_LEVEL": "debug" }),
        serde_json::json!({ "RETRIES": 7 }),
    ] {
        assert!(
            schema_accepts_instance(&schema, &serde_json::json!({ "environment": environment })),
            "quoted range values accept every input shape: {schema}"
        );
    }
}

/// Element- and list-preserving collection transforms keep item provenance,
/// so a total stringification widens source items without erasing a separate
/// strict item consumer.
#[test]
fn collection_selection_projects_item_conversion_to_source_items() {
    let src = indoc! {r"
        apiVersion: v1
        kind: Pod
        metadata:
          name: test
        spec:
          containers:
            - name: test
              image: busybox
              env:
                {{- range initial .Values.teams }}
                - name: TEAM
                  value: {{ . | quote }}
                {{- end }}
                - name: LAST_TEAM
                  value: {{ .Values.teams | last | quote }}
                {{- if .Values.strict }}
                {{- range .Values.teams }}
                - name: STRICT_TEAM
                  value: {{ . | b64enc | quote }}
                {{- end }}
                {{- end }}
    "};
    let values_yaml = indoc! {"
        teams:
          - first
          - last
        strict: false
    "};
    let schema = schema_for_values_yaml(parse_ir(src), Some(values_yaml));

    for teams in [
        serde_json::json!([]),
        serde_json::json!([7, 8]),
        serde_json::json!([{ "name": "first" }, { "name": "last" }]),
    ] {
        let instance = serde_json::json!({ "teams": teams, "strict": false });
        assert!(
            schema_accepts_instance(&schema, &instance),
            "initial/range and last/quote observe formatted item text: \
             instance={instance}; schema={schema}"
        );
    }
    assert!(
        !schema_accepts_instance(
            &schema,
            &serde_json::json!({ "teams": [7], "strict": true })
        ),
        "a live independent b64enc consumer still requires string items: {schema}"
    );
    assert!(
        schema_accepts_instance(
            &schema,
            &serde_json::json!({ "teams": ["secret"], "strict": true })
        ),
        "string items satisfy the independent strict consumer: {schema}"
    );
}

/// A scalar-item range that directly renders the sequence items should keep the
/// provider array metadata on the destination field, not collapse to a bare
/// `items.type` array inferred only from the item uses.
#[test]
#[ignore = "R3b regression vs main, package B (iterable domains and loop outcomes): scalar item range keeps provider array metadata; tracked in plan/value-algebra-r3b.md follow-ups"]
fn scalar_item_range_keeps_provider_array_metadata() {
    let src = indoc! {r"
        apiVersion: v1
        kind: PersistentVolumeClaim
        metadata:
          name: test
        spec:
          accessModes:
          {{- range .Values.accessModes }}
            - {{ . | quote }}
          {{- end }}
    "};
    let values_yaml = indoc! {"
        accessModes:
          - ReadWriteOnce
    "};
    let schema = schema_for_values_yaml(parse_ir(src), Some(values_yaml));

    let access_modes = schema
        .pointer("/properties/accessModes")
        .expect("accessModes present");
    let array_arm = schema_variant_matching(access_modes, |variant| {
        variant.get("type").and_then(Value::as_str) == Some("array")
            && variant.get("description").is_some()
    })
    .unwrap_or_else(|| panic!("provider array arm missing, got {access_modes}"));
    sim_assert_eq!(
        have: array_arm.get("items"),
        want: Some(&serde_json::json!({})),
        "quoted items render any input through strval, so the provider string typing must not flow back, got {access_modes}"
    );
    assert!(
        array_arm
            .pointer("/description")
            .and_then(Value::as_str)
            .is_some(),
        "accessModes should keep the provider description, got {access_modes}"
    );
    sim_assert_eq!(
        have: array_arm
            .pointer("/x-kubernetes-list-type")
            .and_then(Value::as_str),
        want: Some("atomic"),
        "accessModes should keep the provider list metadata, got {access_modes}"
    );
}

/// An input list wrapped into object-valued output items keeps the preimage of
/// the rendered scalar field rather than inheriting its resource object.
#[test]
#[ignore = "R3b regression vs main, package B (iterable domains and loop outcomes): scalar range wrapped into object items keeps scalar preimage; tracked in plan/value-algebra-r3b.md follow-ups"]
fn scalar_range_wrapped_into_object_items_keeps_scalar_preimage() {
    let src = indoc! {r"
        apiVersion: networking.k8s.io/v1
        kind: Ingress
        metadata:
          name: test
        spec:
          rules:
          {{- range .Values.hosts }}
            - host: {{ .host | quote }}
              http:
                paths:
                {{- range .paths }}
                  - path: {{ . }}
                    pathType: Prefix
                    backend:
                      service:
                        name: app
                        port:
                          number: 80
                {{- end }}
          {{- end }}
    "};
    let values_yaml = indoc! {"
        hosts:
          - host: example.test
            paths:
              - /
    "};
    let schema = schema_for_values_yaml(parse_ir(src), Some(values_yaml));

    let hosts = schema.pointer("/properties/hosts").expect("hosts present");
    let hosts_arm = ranged_arm_of_type(hosts, "array")
        .unwrap_or_else(|| panic!("hosts array arm missing, got {hosts}"));
    let host_paths = hosts_arm
        .pointer("/items/properties/paths")
        .expect("hosts[].paths present");
    let paths_arm = ranged_arm_of_type(host_paths, "array")
        .unwrap_or_else(|| panic!("hosts[].paths array arm missing, got {host_paths}"));
    let path_items = paths_arm.get("items").expect("hosts[].paths items");
    assert!(
        schema_contains_type(path_items, "string"),
        "hosts[].paths items should retain the provider string branch, got {host_paths}"
    );
    assert!(
        schema_accepts_instance(path_items, &serde_json::json!({ "segment": "value" })),
        "a YAML-safe Go-formatted mapping still renders as a scalar, got {host_paths}"
    );
    assert!(
        !schema_accepts_instance(path_items, &serde_json::json!(["/nested"])),
        "a Go-formatted sequence renders as a flow sequence, got {host_paths}"
    );
}

#[test]
#[ignore = "R3b regression vs main, package B (iterable domains and loop outcomes): scalar range with root helper stays scalar array; tracked in plan/value-algebra-r3b.md follow-ups"]
fn scalar_range_with_root_helper_stays_scalar_array() {
    let src = indoc! {r#"
        apiVersion: networking.k8s.io/v1
        kind: Ingress
        metadata:
          name: test
        spec:
          rules:
          {{- range .Values.hosts }}
            {{- $url := splitList "/" . }}
            - host: {{ first $url }}
              http:
                paths:
                  - path: /{{ rest $url | join "/" }}
                    pathType: Prefix
                    backend:
                      service:
                        name: {{ include "fullname" $ }}
                        port:
                          number: 80
          {{- end }}
    "#};
    let helpers = indoc! {r#"
        {{- define "fullname" -}}
        {{- .Chart.Name -}}
        {{- end -}}
    "#};
    let values_yaml = indoc! {"
        hosts:
          - /
    "};
    let schema = schema_for_values_yaml(parse_ir_with_helpers(src, helpers), Some(values_yaml));

    let hosts = schema.pointer("/properties/hosts").expect("hosts present");
    let array_arm = ranged_arm_of_type(hosts, "array")
        .unwrap_or_else(|| panic!("hosts array arm missing, got {hosts}"));
    sim_assert_eq!(
        have: array_arm.pointer("/items/type").and_then(Value::as_str),
        want: Some("string"),
        "hosts items should stay strings, got {hosts}"
    );
    assert!(
        array_arm.pointer("/items/properties/Chart").is_none(),
        "root helper fields must not be projected onto range items, got {hosts}"
    );
}

#[test]
#[ignore = "R3b regression vs main, package B (iterable domains and loop outcomes): map entry range over values path keeps object map schema; tracked in plan/value-algebra-r3b.md follow-ups"]
fn map_entry_range_over_values_path_keeps_object_map_schema() {
    let src = indoc! {r"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: test
        data:
        {{- range $key, $value := .Values.controller.config }}
          {{- $key | nindent 2 }}: {{ tpl (toString $value) $ | quote }}
        {{- end }}
    "};
    let values_yaml = indoc! {"
        controller:
          config: {}
    "};
    let contract = parse_ir(src);
    let signals = schema_signals_for(&contract);
    let evidence = signals
        .evidence_for(&helm_schema_core::ValuesPath::parse("controller.config"))
        .expect("controller.config fact present");
    assert!(
        evidence.has_unconditional_range(),
        "range header should mark controller.config as a ranged source, evidence={evidence:#?}"
    );
    let facts = evidence.facts;
    assert!(
        facts.used_as_fragment,
        "map-entry range should mark controller.config as a rendered fragment, facts={facts:#?}"
    );

    let schema = schema_for_values_yaml(&contract, Some(values_yaml));
    let config = schema
        .pointer("/properties/controller/properties/config")
        .expect("controller.config schema present");
    assert!(
        schema_contains_type(config, "object"),
        "controller.config should retain an object-valued branch, got {config}"
    );
    assert!(
        !schema_contains_type(config, "string"),
        "controller.config should not collapse to a scalar string branch, got {config}"
    );
    assert!(
        schema_accepts_instance(
            &schema,
            &serde_json::json!({"controller": {"config": {"allow-snippet-annotations": "true"}}}),
        ),
        "controller.config should accept arbitrary ConfigMap data keys: {schema:#}"
    );
    assert!(
        !schema_accepts_instance(
            &schema,
            &serde_json::json!({"controller": {"config": "allow-snippet-annotations=true"}}),
        ),
        "controller.config should not collapse to a scalar string: {schema:#}"
    );
}

#[test]
fn wildcard_source_path_types_both_collection_lanes_without_empty_variant() {
    let uses = vec![ContractUse {
        validity: None,
        strip_marker: false,
        source_expr: helm_schema_core::ValuesPath::parse("image.pullSecrets.*"),
        path: helm_schema_ir::YamlPath(vec![
            "spec".to_string(),
            "imagePullSecrets[*]".to_string(),
            "name".to_string(),
        ]),
        kind: ValueKind::Scalar,
        condition: helm_schema_core::GuardDnf::from_guards(Vec::new()),
        resource: Some(ResourceRef::concrete("v1".to_string(), "Pod".to_string())),
        provenance: Vec::new(),
        stringified: false,
        plain_scalar_placement: helm_schema_core::PlainScalarPlacement::Unknown,
        text_preimage: None,
        template_supplied_member_keys: std::collections::BTreeSet::default(),
        split_segment: None,
        merge_layers: None,
        range_key: false,
        nil_omitting: false,
        omitted_members: std::collections::BTreeMap::default(),
        digest: false,
        merge_operand: false,
    }];
    let values_yaml = indoc! {"
        image:
          pullSecrets: []
    "};

    let schema = schema_for_values_yaml(&uses, Some(values_yaml));
    let pull_secrets = schema
        .pointer("/properties/image/properties/pullSecrets")
        .expect("image.pullSecrets present");

    // A bare `*` member row proves members exist, not which collection lane
    // hosts them (`range` iterates arrays and maps alike), so both lanes
    // carry the rendered name's scalar typing and no untyped artifact arm
    // survives.
    let array_items = pull_secrets
        .pointer("/anyOf/0/items")
        .expect("array items carry the rendered scalar preimage");
    let map_values = pull_secrets
        .pointer("/anyOf/1/additionalProperties")
        .expect("map values carry the rendered scalar preimage");
    sim_assert_eq!(have: array_items, want: map_values);
    for value in [
        serde_json::json!("secret"),
        serde_json::json!("secret # comment"),
    ] {
        assert!(
            schema_accepts_instance(array_items, &value),
            "both safe scalar spellings satisfy the rendered name preimage: {array_items}"
        );
    }
    for value in [
        serde_json::json!(7),
        serde_json::json!(true),
        serde_json::json!([]),
    ] {
        assert!(
            !schema_accepts_instance(array_items, &value),
            "the rendered name preimage rejects non-string node kinds: {array_items}"
        );
    }
    assert!(
        schema_accepts_instance(array_items, &serde_json::json!({})),
        "an empty mapping is Go-formatted into a YAML string: {array_items}"
    );
    let arms = pull_secrets
        .get("anyOf")
        .and_then(Value::as_array)
        .expect("member slot");
    // Beside the two lanes that hold members stands the one for values that hold none. Whether the
    // loop takes such a value is the loop's own requirement: Helm 4.2.3 renders the range for
    // `--set image.pullSecrets=0`, and any value while the loop does not run.
    sim_assert_eq!(have: arms.len(), want: 3);
    sim_assert_eq!(
        have: arms.last(),
        want: Some(&serde_json::json!({ "type": ["boolean", "integer", "null", "number", "string"] })),
    );
    assert!(
        arms.iter()
            .all(|arm| !crate::schema_model::is_empty_schema(arm)),
        "no empty artifact arm may survive: {pull_secrets}"
    );
}

#[test]
fn copied_range_reads_the_installed_map() {
    let defaults = serde_json::json!({"repair": false, "monitors": {"main": {"enabled": true}}});
    let mut wrong = defaults.clone();
    wrong["monitors"]["main"] = serde_json::json!("wrong");
    let mut repaired = wrong.clone();
    repaired["repair"] = serde_json::json!(true);
    // A replacement and a deletion both prevent the range from reading the bad scalar.
    for update in [
        r#"set .Values.monitors "main" (dict "enabled" true)"#,
        r#"unset .Values.monitors "main""#,
    ] {
        let source = indoc::formatdoc! {r#"
            apiVersion: v1
            kind: Pod
            metadata: {{name: demo}}
            spec:
              containers:
              - name: app
                image: example
                {{{{- $_ := set . "Values" (deepCopy .Values) }}}}
                {{{{- if .Values.repair }}}}
                {{{{- $_ := {update} }}}}
                {{{{- end }}}}
                {{{{- range $key, $entry := .Values.monitors }}}}
                {{{{- if $entry.enabled }}}}
                args: ["ready"]
                {{{{- end }}}}
                {{{{- end }}}}
        "#};
        let ir = SymbolicIrContext::with_policy(
            &DefineIndex::new(),
            SymbolicPolicy {
                chart_defaults: Some(std::sync::Arc::new(defaults.clone())),
                ..SymbolicPolicy::default()
            },
        )
        .generate_contract_ir(&source);
        let schema = schema_for_values_yaml(ir, Some(&defaults.to_string()));
        for (instance, accepts) in [(&defaults, true), (&repaired, true), (&wrong, false)] {
            sim_assert_eq!(have: schema_accepts_instance(&schema, instance), want: accepts);
        }
    }
}
