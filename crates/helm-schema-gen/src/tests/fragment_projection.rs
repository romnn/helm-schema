use test_util::prelude::sim_assert_eq;

use super::*;

#[test]
fn exact_bound_helper_yaml_body_propagates_paths_from_with_bound_dot_arg() {
    let helpers = indoc! {r#"
        {{- define "common.ingress" -}}
        apiVersion: networking.k8s.io/v1
        kind: Ingress
        metadata:
          name: test
          {{- with .config.annotations }}
          annotations:
            {{- toYaml . | nindent 4 }}
          {{- end }}
        spec:
          {{- with .config.className }}
          ingressClassName: {{ . }}
          {{- end }}
          {{- if .config.tls }}
          tls:
            {{- range .config.tls }}
            - secretName: {{ .secretName }}
            {{- end }}
          {{- end }}
          rules:
            {{- range .config.hosts }}
            - host: {{ .host }}
              http:
                paths:
                  {{- range .paths }}
                  - path: {{ .path }}
                    backend:
                      service:
                        port:
                          number: {{ $.ctx.Values.service.port }}
                  {{- end }}
            {{- end }}
        {{- end -}}
    "#};
    let src = indoc! {r#"
        {{- with .Values.ingress -}}
        {{- if .enabled -}}
        {{ include "common.ingress" (dict "ctx" $ "config" .) }}
        {{- end -}}
        {{- end -}}
    "#};
    let values_yaml = indoc! {"
        ingress:
          enabled: true
          className: nginx
          annotations:
            cert-manager.io/cluster-issuer: letsencrypt
          tls:
            - secretName: ingress-tls
          hosts:
            - host: inbucket.local
              paths:
                - path: /
        service:
          port: 9000
    "};

    let ir = parse_ir_with_helpers(src, helpers);
    let signals = schema_signals_for(&ir);
    let secret_name = signals
        .evidence_for(&helm_schema_core::ValuesPath::parse(
            "ingress.tls.*.secretName",
        ))
        .expect("with-bound helper preserves ingress.tls member path");
    assert!(
        secret_name
            .conditional_overlays
            .iter()
            .any(|overlay| !overlay.evidence.provider_schema_uses.is_empty()),
        "with-bound helper keeps the guarded secretName provider use: {secret_name:#?}"
    );
    let schema = schema_for_values_yaml(&ir, Some(values_yaml));

    assert!(
        property_schema_with_type_exists(&schema, "className", "string"),
        "with-bound dot helper call should propagate ingress.className, got {schema}"
    );
    assert!(
        property_schema_with_type_exists(&schema, "className", "string"),
        "with-bound dot helper call should propagate ingress.className as string-like, got {schema}"
    );
    assert!(
        property_schema_contains_open_string_map(&schema, "annotations"),
        "with-bound dot helper call should propagate ingress.annotations, got {schema}"
    );
    assert!(
        property_schema_with_type_exists(&schema, "secretName", "string"),
        "with-bound dot helper call should propagate ingress.tls[*].secretName, got {schema}"
    );
    assert!(
        property_schema_with_type_exists(&schema, "host", "string"),
        "with-bound dot helper call should propagate ingress.hosts[*].host, got {schema}"
    );
    assert!(
        schema
            .pointer("/properties/service/properties/port")
            .is_some(),
        "with-bound dot helper call should preserve $.ctx.Values.service.port, got {schema}"
    );
}

#[test]
fn exact_bound_helper_with_bound_dot_arg_infers_classname_without_values_default() {
    let helpers = indoc! {r#"
        {{- define "common.ingress" -}}
        apiVersion: networking.k8s.io/v1
        kind: Ingress
        metadata:
          name: test
        spec:
          {{- with .config.className }}
          ingressClassName: {{ . }}
          {{- end }}
        {{- end -}}
    "#};
    let src = indoc! {r#"
        {{- with .Values.ingress -}}
        {{- if .enabled -}}
        {{ include "common.ingress" (dict "ctx" $ "config" .) }}
        {{- end -}}
        {{- end -}}
    "#};
    let values_yaml = indoc! {"
        ingress:
          enabled: true
    "};

    let ir = parse_ir_with_helpers(src, helpers);
    let schema = schema_for_values_yaml(&ir, Some(values_yaml));

    assert!(
        property_schema_with_type_exists(&schema, "className", "string"),
        "helper body should infer ingress.className from the output path even without a values.yaml example, got {schema}"
    );
}

#[test]
fn helper_list_bound_metadata_maps_stay_open_string_maps() {
    let helpers = indoc! {r#"
        {{- define "temporal.resourceAnnotations" -}}
        {{- $global := index . 0 -}}
        {{- $scope := index . 1 -}}
        {{- $resourceType := index . 2 -}}
        {{- $component := "server" -}}
        {{- if (or (eq $scope "admintools") (eq $scope "web")) -}}
        {{- $component = $scope -}}
        {{- end -}}
        {{- with $resourceType -}}
        {{- $resourceTypeKey := printf "%sAnnotations" . -}}
        {{- $componentAnnotations := (index $global.Values $component $resourceTypeKey) -}}
        {{- $scopeAnnotations := dict -}}
        {{- if hasKey (index $global.Values $component) $scope -}}
        {{- $scopeAnnotations = (index $global.Values $component $scope $resourceTypeKey) -}}
        {{- end -}}
        {{- $resourceAnnotations := merge $scopeAnnotations $componentAnnotations -}}
        {{- range $annotation_name, $annotation_value := $resourceAnnotations }}
        {{ $annotation_name }}: {{ $annotation_value | quote }}
        {{- end -}}
        {{- end -}}
        {{- range $annotation_name, $annotation_value := $global.Values.additionalAnnotations }}
        {{ $annotation_name }}: {{ $annotation_value | quote }}
        {{- end -}}
        {{- end -}}

        {{- define "temporal.resourceLabels" -}}
        {{- $global := index . 0 -}}
        {{- $scope := index . 1 -}}
        {{- $resourceType := index . 2 -}}
        {{- $component := "server" -}}
        {{- if (or (eq $scope "admintools") (eq $scope "web")) -}}
        {{- $component = $scope -}}
        {{- end -}}
        {{- with $resourceType -}}
        {{- $resourceTypeKey := printf "%sLabels" . -}}
        {{- $componentLabels := (index $global.Values $component $resourceTypeKey) -}}
        {{- $scopeLabels := dict -}}
        {{- if hasKey (index $global.Values $component) $scope -}}
        {{- $scopeLabels = (index $global.Values $component $scope $resourceTypeKey) -}}
        {{- end -}}
        {{- $resourceLabels := merge $scopeLabels $componentLabels -}}
        {{- range $label_name, $label_value := $resourceLabels }}
        {{ $label_name }}: {{ $label_value | quote }}
        {{- end -}}
        {{- end -}}
        {{- range $label_name, $label_value := $global.Values.additionalLabels }}
        {{ $label_name }}: {{ $label_value | quote }}
        {{- end -}}
        {{- end -}}
    "#};
    let src = indoc! {r#"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: test
          annotations:
            {{- include "temporal.resourceAnnotations" (list $ "admintools" "pod") | nindent 4 }}
          labels:
            {{- include "temporal.resourceLabels" (list $ "admintools" "pod") | nindent 4 }}
    "#};
    let values_yaml = indoc! {r"
        admintools:
          podAnnotations:
            team: platform
          podLabels:
            app: temporal
        additionalAnnotations:
          owner: infra
        additionalLabels:
          cluster: prod
    "};

    let schema = schema_for_values_yaml(parse_ir_with_helpers(src, helpers), Some(values_yaml));

    let instance = serde_json::json!({
        "admintools": {
            "podAnnotations": { "custom.example/annotation": "value" },
            "podLabels": { "custom.example/label": "value" }
        },
        "additionalAnnotations": { "custom.example/annotation": "value" },
        "additionalLabels": { "custom.example/label": "value" }
    });
    assert!(
        schema_accepts_instance(&schema, &instance),
        "helper-bound metadata maps should remain open to chart-defined string entries: instance={instance}; schema={schema}"
    );
}

#[test]
fn assigned_fragment_variable_keeps_open_string_map_when_reused_in_helper_call() {
    let helpers = bitnami_labels_helpers();
    let src = indoc! {r#"
        {{- $podLabels := include "common.tplvalues.merge" (dict "values" (list .Values.podLabels .Values.commonLabels) "context" .) }}
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          labels: {{- include "common.labels.standard" (dict "customLabels" $podLabels "context" .) | nindent 4 }}
    "#};
    let values_yaml = indoc! {r"
        commonLabels:
          team: platform
        podLabels:
          app: minio
          extra: enabled
    "};

    let schema = schema_for_values_yaml(parse_ir_with_helpers(src, &helpers), Some(values_yaml));

    assert_parsed_map_layer_domain(
        &schema,
        "podLabels",
        "podLabels reused through a local fragment variable",
    );
}

/// A parsed-map layer constrains mapping members at the provider sink while
/// keeping non-mapping inputs open: `fromYaml` turns those inputs into an
/// error map, and a raw string may itself contain a mapping document.
fn assert_parsed_map_layer_domain(schema: &serde_json::Value, property: &str, label: &str) {
    let segments: Vec<&str> = property.split('.').collect();
    for (value, want) in [
        (serde_json::json!("custom-key: x"), true),
        (serde_json::json!(7), true),
        (serde_json::json!(["custom-key"]), true),
        (serde_json::json!({ "custom-key": "x" }), true),
        (serde_json::json!({ "custom-key": 5 }), false),
    ] {
        let mut instance = value;
        for segment in segments.iter().rev() {
            instance = serde_json::json!({ *segment: instance });
        }
        assert!(
            schema_accepts_instance(schema, &instance) == want,
            "{label}: instance={instance}; want={want}; schema={schema}"
        );
    }
}

#[test]
fn assigned_annotations_fragment_variable_keeps_open_string_map() {
    let helpers = bitnami_tplvalues_helpers();
    let src = indoc! {r#"
        {{- $annotations := include "common.tplvalues.merge" (dict "values" (list .Values.serviceAccount.annotations .Values.commonAnnotations) "context" .) }}
        apiVersion: v1
        kind: ServiceAccount
        metadata:
          name: test
          annotations: {{- include "common.tplvalues.render" (dict "value" $annotations "context" .) | nindent 4 }}
    "#};
    let values_yaml = indoc! {r"
        commonAnnotations:
          owner: infra
        serviceAccount:
          annotations:
            team: platform
    "};

    let schema = schema_for_values_yaml(parse_ir_with_helpers(src, helpers), Some(values_yaml));

    assert_parsed_map_layer_domain(
        &schema,
        "serviceAccount.annotations",
        "serviceAccount.annotations reused through a local fragment variable",
    );
}

#[test]
fn direct_rendered_annotations_helper_keeps_open_string_map() {
    let helpers = bitnami_tplvalues_helpers();
    let src = indoc! {r#"
        apiVersion: apps/v1
        kind: Deployment
        spec:
          selector:
            matchLabels:
              app: demo
          template:
            metadata:
              {{- if .Values.podAnnotations }}
              annotations: {{- include "common.tplvalues.render" (dict "value" .Values.podAnnotations "context" .) | nindent 8 }}
              {{- end }}
            spec:
              containers:
                - name: demo
                  image: nginx
    "#};
    let values_yaml = indoc! {r"
        podAnnotations:
          owner: infra
    "};

    let schema = schema_for_values_yaml(parse_ir_with_helpers(src, helpers), Some(values_yaml));

    sim_assert_eq!(have: open_string_map_contract_mismatches(&schema, "podAnnotations"), want: Vec::<Value>::new());
}

#[test]
fn direct_rendered_annotations_helper_with_empty_default_keeps_open_string_map() {
    let helpers = bitnami_tplvalues_helpers();
    let src = indoc! {r#"
        apiVersion: apps/v1
        kind: Deployment
        spec:
          selector:
            matchLabels:
              app: demo
          template:
            metadata:
              annotations:
                checksum/config: abc
                {{- if .Values.podAnnotations }}
                {{- include "common.tplvalues.render" (dict "value" .Values.podAnnotations "context" .) | nindent 8 }}
                {{- end }}
            spec:
              containers:
                - name: demo
                  image: nginx
    "#};
    let values_yaml = indoc! {r"
        podAnnotations: {}
    "};

    let schema = schema_for_values_yaml(parse_ir_with_helpers(src, helpers), Some(values_yaml));

    sim_assert_eq!(have: open_string_map_contract_mismatches(&schema, "podAnnotations"), want: Vec::<Value>::new());
}

#[test]
fn tplvalues_render_of_omitted_probe_keeps_fragment_shape() {
    let helpers = bitnami_tplvalues_helpers();
    let src = indoc! {r#"
        apiVersion: apps/v1
        kind: Deployment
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
                  image: nginx
                  {{- if .Values.livenessProbe.enabled }}
                  livenessProbe: {{- include "common.tplvalues.render" (dict "value" (omit .Values.livenessProbe "enabled" "probeCommandTimeout") "context" $) | nindent 12 }}
                    exec:
                      command: ['/bin/bash', '-c', 'timeout {{ .Values.livenessProbe.probeCommandTimeout }} true']
                  {{- end }}
    "#};
    let values_yaml = indoc! {"
        livenessProbe:
          enabled: true
          initialDelaySeconds: 30
          periodSeconds: 10
          timeoutSeconds: 5
          failureThreshold: 6
          successThreshold: 1
          probeCommandTimeout: 2
    "};

    let ir = parse_ir_with_helpers(src, helpers);
    let schema = schema_for_values_yaml(&ir, Some(values_yaml));
    let probe = schema
        .pointer("/properties/livenessProbe")
        .expect("livenessProbe present");

    assert!(
        schema_property_contains_type(probe, "initialDelaySeconds", "integer"),
        "omitted probe fragment should retain rendered Kubernetes Probe fields, got {probe}; ir={ir:#?}"
    );
    assert!(
        schema_contains_property(probe, "probeCommandTimeout"),
        "explicit command interpolation should keep probeCommandTimeout represented, got {probe}"
    );
    for (overrides, want, label) in [
        (
            serde_json::json!({"livenessProbe": {"enabled": true, "probeCommandTimeout": "audit"}}),
            true,
            "partial scalar interpolation observes rendered text, not the declared integer shape",
        ),
        (
            serde_json::json!({"livenessProbe": {"enabled": true, "probeCommandTimeout": "can't"}}),
            false,
            "a live single-quoted interpolation rejects an unescaped apostrophe",
        ),
        (
            serde_json::json!({"livenessProbe": {"enabled": false, "probeCommandTimeout": "can't"}}),
            true,
            "the interpolation contract is dormant with the probe disabled",
        ),
        (
            serde_json::json!({"livenessProbe": {"enabled": true, "initialDelaySeconds": "bad"}}),
            false,
            "Probe fields reject invalid types when enabled",
        ),
        (
            serde_json::json!({"livenessProbe": {"enabled": false, "initialDelaySeconds": "bad"}}),
            true,
            "Probe fields are dormant when disabled",
        ),
    ] {
        let instance = composed_instance(values_yaml, overrides);
        assert!(
            schema_accepts_instance(&schema, &instance) == want,
            "probe command interpolation ({label}): instance={instance}; schema={schema}"
        );
    }
    // The whole render is gated on `if .Values.livenessProbe.enabled`, so the
    // Probe typing must live under that condition, not at the base.
    assert!(
        !probe
            .get("properties")
            .and_then(Value::as_object)
            .is_some_and(|properties| properties.contains_key("initialDelaySeconds")),
        "Probe fields must be guard-scoped, not unconditional, got {probe}"
    );
    let guard = schema_variant_matching(probe, |variant| variant.get("if").is_some())
        .and_then(|variant| variant.get("if"))
        .expect("probe overlay guard present");
    let resolved_guard = expand_definition_refs(guard, &schema);
    assert!(
        resolved_guard.to_string().contains("enabled"),
        "probe overlay must key on the enabled guard, got {guard} (expanded: {resolved_guard})"
    );
}

fn expand_definition_refs(value: &Value, root: &Value) -> Value {
    fn walk(value: &Value, root: &Value, seen: &mut std::collections::BTreeSet<String>) -> Value {
        match value {
            Value::Object(map) => {
                if let Some(reference) = map.get("$ref").and_then(Value::as_str)
                    && let Some(name) = reference.strip_prefix("#/definitions/")
                    && let Some(target) = root.pointer(&format!("/definitions/{name}"))
                    && seen.insert(name.to_owned())
                {
                    let expanded = walk(target, root, seen);
                    seen.remove(name);
                    return expanded;
                }
                Value::Object(
                    map.iter()
                        .map(|(k, v)| (k.clone(), walk(v, root, seen)))
                        .collect(),
                )
            }
            Value::Array(items) => {
                Value::Array(items.iter().map(|item| walk(item, root, seen)).collect())
            }
            other => other.clone(),
        }
    }
    walk(value, root, &mut std::collections::BTreeSet::new())
}

#[test]
fn assigned_fragment_variable_with_empty_defaults_keeps_open_string_map() {
    let helpers = bitnami_labels_helpers();
    let src = indoc! {r#"
        {{- $podLabels := include "common.tplvalues.merge" (dict "values" (list .Values.podLabels .Values.commonLabels) "context" .) }}
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          labels: {{- include "common.labels.standard" (dict "customLabels" $podLabels "context" .) | nindent 4 }}
            app.kubernetes.io/component: minio
    "#};
    let values_yaml = indoc! {r"
        commonLabels: {}
        podLabels: {}
    "};

    let schema = schema_for_values_yaml(parse_ir_with_helpers(src, &helpers), Some(values_yaml));

    assert_parsed_map_layer_domain(
        &schema,
        "podLabels",
        "empty-map podLabels rendered through the assigned fragment helper path",
    );
}

#[test]
fn helper_built_matchlabels_keeps_name_override_scalar() {
    let helpers = format!(
        "{}\n{}",
        bitnami_tplvalues_helpers(),
        indoc! {r#"
            {{- define "common.names.name" -}}
            {{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" -}}
            {{- end -}}

            {{- define "common.labels.matchLabels" -}}
            {{- if and (hasKey . "customLabels") (hasKey . "context") -}}
            {{ merge (pick (include "common.tplvalues.render" (dict "value" .customLabels "context" .context) | fromYaml) "app.kubernetes.io/name" "app.kubernetes.io/instance") (dict "app.kubernetes.io/name" (include "common.names.name" .context) "app.kubernetes.io/instance" .context.Release.Name ) | toYaml }}
            {{- else -}}
            app.kubernetes.io/name: {{ include "common.names.name" . }}
            app.kubernetes.io/instance: {{ .Release.Name }}
            {{- end -}}
            {{- end -}}
        "#}
    );
    let src = indoc! {r#"
        apiVersion: networking.k8s.io/v1
        kind: NetworkPolicy
        spec:
          podSelector:
            matchLabels: {{- include "common.labels.matchLabels" (dict "customLabels" .Values.podLabels "context" .) | nindent 6 }}
    "#};
    let values_yaml = indoc! {r#"
        nameOverride: ""
        podLabels: {}
    "#};

    let ir = parse_ir_with_helpers(src, &helpers);
    let schema = schema_for_values_yaml(&ir, Some(values_yaml));
    for (instance, want, label) in [
        (
            serde_json::json!({ "nameOverride": "" }),
            true,
            "empty string",
        ),
        (
            serde_json::json!({ "nameOverride": {} }),
            true,
            "empty object",
        ),
        (
            serde_json::json!({ "nameOverride": "name" }),
            true,
            "string",
        ),
        (
            serde_json::json!({ "nameOverride": 7 }),
            false,
            "truthy number",
        ),
        (
            serde_json::json!({ "nameOverride": { "bad": true } }),
            false,
            "truthy object",
        ),
    ] {
        assert!(
            schema_accepts_instance(&schema, &instance) == want,
            "helper-built matchLabels {label}: instance={instance}; schema={schema}; ir={ir:?}"
        );
    }
    for (pod_labels, want, label) in [
        (
            serde_json::json!({ "ignored": {} }),
            true,
            "an unselected custom label is discarded",
        ),
        // Sprig `merge` (mergo) treats an empty-map destination value as empty and
        // overwrites it with the default name, so Helm 4.2.3 renders a valid selector
        // (transfer/helm-receipts/testfix/helper_built_matchlabels_keeps_name_override_scalar/).
        (
            serde_json::json!({ "app.kubernetes.io/name": {} }),
            true,
            "a selected empty map is overwritten by the default name",
        ),
        (
            serde_json::json!({ "app.kubernetes.io/name": { "a": "b" } }),
            false,
            "a selected non-empty map reaches the string-valued sink",
        ),
        (
            serde_json::json!({ "app.kubernetes.io/name": 7 }),
            false,
            "a selected number reaches the string-valued sink",
        ),
    ] {
        let instance = serde_json::json!({ "podLabels": pod_labels });
        assert!(
            schema_accepts_instance(&schema, &instance) == want,
            "pick projection ({label}): instance={instance}; want={want}; schema={schema}"
        );
    }
}

#[test]
fn omitted_merge_members_do_not_regain_declared_types() {
    let helpers = indoc! {r#"
        {{- define "test.presets" -}}
        {{- $presets := dict -}}
        {{- $_ := set $presets "known-default" .Values.presetValue -}}
        {{- toYaml $presets }}
        {{- end -}}

        {{- define "test.params" -}}
        {{- $config := omit .Values.params "create" "annotations" -}}
        {{- $preset := include "test.presets" . | fromYaml | default dict -}}
        {{- range $key, $value := mergeOverwrite $preset $config }}
        {{ $key }}: {{ toString $value | toYaml }}
        {{- end }}
        {{- end -}}
    "#};
    let src = indoc! {r#"
        {{- if .Values.params.create }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: params
          {{- if .Values.params.annotations }}
          annotations:
            {{- range $key, $value := .Values.params.annotations }}
            {{ $key }}: {{ $value | quote }}
            {{- end }}
          {{- end }}
        data:
          {{- include "test.params" . | nindent 2 }}
        {{- end }}
    "#};
    let values_yaml = indoc! {"
        params:
          create: true
          annotations: {}
          known: value
        presetValue: value
    "};
    let schema = schema_for_values_yaml(parse_ir_with_helpers(src, helpers), Some(values_yaml));

    for (instance, label) in [
        (
            serde_json::json!({ "params": { "create": 7 } }),
            "the omitted control member",
        ),
        (
            serde_json::json!({ "params": { "create": true, "annotations": [] } }),
            "the omitted annotation member's iterable alternative",
        ),
        (
            serde_json::json!({ "params": { "create": true, "known": {} } }),
            "a total-stringified ranged value",
        ),
    ] {
        assert!(
            schema_accepts_instance(&schema, &instance),
            "{label} never reaches ConfigMap data: instance={instance}; schema={schema}"
        );
    }
}

#[test]
fn bitnami_standard_labels_merge_keeps_name_override_scalar() {
    let helpers = format!(
        "{}\n{}",
        bitnami_tplvalues_helpers(),
        indoc! {r#"
            {{- define "common.names.name" -}}
            {{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" -}}
            {{- end -}}

            {{- define "common.names.chart" -}}postgresql{{- end -}}

            {{- define "common.labels.standard" -}}
            {{- if and (hasKey . "customLabels") (hasKey . "context") -}}
            {{- $default := dict "app.kubernetes.io/name" (include "common.names.name" .context) "helm.sh/chart" (include "common.names.chart" .context) "app.kubernetes.io/instance" .context.Release.Name "app.kubernetes.io/managed-by" .context.Release.Service -}}
            {{ template "common.tplvalues.merge" (dict "values" (list .customLabels $default) "context" .context) }}
            {{- else -}}
            app.kubernetes.io/name: {{ include "common.names.name" . }}
            {{- end -}}
            {{- end -}}
        "#}
    );
    let src = indoc! {r#"
        apiVersion: v1
        kind: Secret
        metadata:
          labels: {{- include "common.labels.standard" (dict "customLabels" .Values.commonLabels "context" .) | nindent 4 }}
    "#};
    let values_yaml = indoc! {r#"
        commonLabels: {}
        nameOverride: ""
    "#};

    let ir = parse_ir_with_helpers(src, &helpers);
    let schema = schema_for_values_yaml(&ir, Some(values_yaml));
    for (instance, want, label) in [
        (
            serde_json::json!({ "nameOverride": "" }),
            true,
            "empty string",
        ),
        (
            serde_json::json!({ "nameOverride": {} }),
            true,
            "empty object",
        ),
        (
            serde_json::json!({ "nameOverride": "name" }),
            true,
            "string",
        ),
        (
            serde_json::json!({ "nameOverride": 7 }),
            false,
            "truthy number",
        ),
        (
            serde_json::json!({ "nameOverride": { "bad": true } }),
            false,
            "truthy object",
        ),
    ] {
        assert!(
            schema_accepts_instance(&schema, &instance) == want,
            "standard label merge {label}: instance={instance}; schema={schema}; ir={ir:?}"
        );
    }
}

#[test]
fn scalar_slot_rendered_array_preserves_formatted_item_preimage() {
    let src = indoc! {r"
        apiVersion: v1
        kind: Service
        spec:
          {{- if .Values.service.loadBalancerSourceRanges }}
          loadBalancerSourceRanges: {{ .Values.service.loadBalancerSourceRanges }}
          {{- end }}
    "};
    let values_yaml = indoc! {r"
        service:
          loadBalancerSourceRanges: []
    "};

    let schema = schema_for_values_yaml(parse_ir(src), Some(values_yaml));

    // Go formats [42, 43] as [42 43], which YAML parses as one string item.
    // The provider's item type therefore cannot constrain each raw input item.
    for (ranges, accepted) in [
        (serde_json::json!([42, 43]), true),
        (serde_json::json!([]), true),
        (serde_json::json!({ "safe": "value" }), false),
    ] {
        let instance = serde_json::json!({ "service": { "loadBalancerSourceRanges": ranges } });
        sim_assert_eq!(have: schema_accepts_instance(&schema, &instance), want: accepted, "instance={instance}; schema={schema}");
    }
}

#[test]
fn unresolved_workload_metadata_maps_still_infer_open_string_maps() {
    let helpers = bitnami_labels_helpers();
    let src = indoc! {r#"
        apiVersion: {{ ternary "apps/v1" "apps/v1" (eq .Values.mode "distributed") }}
        kind: {{ ternary "StatefulSet" "Deployment" (eq .Values.mode "distributed") }}
        {{- $podLabels := include "common.tplvalues.merge" (dict "values" (list .Values.podLabels .Values.commonLabels) "context" . ) }}
        metadata:
          name: test
        spec:
          template:
            metadata:
              labels: {{- include "common.labels.standard" (dict "customLabels" $podLabels "context" .) | nindent 8 }}
              {{- if .Values.podAnnotations }}
              annotations: {{- include "common.tplvalues.render" (dict "value" .Values.podAnnotations "context" .) | nindent 8 }}
              {{- end }}
    "#};
    let values_yaml = indoc! {r"
        mode: standalone
        commonLabels: {}
        podLabels:
          app: minio
        podAnnotations: {}
    "};

    let schema = schema_for_values_yaml(parse_ir_with_helpers(src, &helpers), Some(values_yaml));

    assert_parsed_map_layer_domain(
        &schema,
        "podLabels",
        "metadata.labels podLabels with unresolved workload kind",
    );

    let pod_annotations = schema
        .pointer("/properties/podAnnotations")
        .expect("podAnnotations present");
    assert_open_string_map_or_templated_string(
        pod_annotations,
        "metadata.annotations podAnnotations with unresolved workload kind",
    );
}

#[test]
fn inline_sequence_scalar_with_bound_dot_infers_string_type() {
    let src = indoc! {r"
        apiVersion: v1
        kind: Pod
        spec:
          containers:
            - name: app
              image: busybox
              args:
              {{- with .Values.leaderElection }}
              {{- if .leaseDuration }}
              - --leader-election-lease-duration={{ .leaseDuration }}
              {{- end }}
              {{- end }}
    "};
    let values_yaml = indoc! {"
        leaderElection: {}
    "};

    let schema = schema_for_values_yaml(parse_ir(src), Some(values_yaml));
    for (instance, want, label) in [
        (
            serde_json::json!({ "leaderElection": {} }),
            true,
            "empty map",
        ),
        (
            serde_json::json!({ "leaderElection": { "leaseDuration": "15s" } }),
            true,
            "string duration",
        ),
        (
            serde_json::json!({ "leaderElection": { "leaseDuration": 15 } }),
            true,
            "numeric duration",
        ),
        (
            serde_json::json!({
                "leaderElection": { "leaseDuration": { "bad": true } }
            }),
            true,
            "object duration",
        ),
        (
            serde_json::json!({ "leaderElection": false }),
            true,
            "falsy host",
        ),
        (
            serde_json::json!({ "leaderElection": 7 }),
            false,
            "truthy scalar host",
        ),
    ] {
        assert!(
            schema_accepts_instance(&schema, &instance) == want,
            "{label}: instance={instance}; schema={schema}"
        );
    }
}

#[test]
fn mixed_inline_template_gaps_in_scalar_sequence_item_keep_textual_paths_open() {
    let src = indoc! {r"
        apiVersion: v1
        kind: Pod
        spec:
          containers:
            - name: app
              image: busybox
              args:
                - --image={{- if .Values.image.registry -}}{{ .Values.image.registry }}/{{- end -}}{{ .Values.image.repository }}{{- if .Values.image.digest -}}@{{ .Values.image.digest }}{{- end -}}
    "};
    let values_yaml = indoc! {"
        image:
          repository: jetstack/cert-manager-acmesolver
    "};

    let schema = schema_for_values_yaml(parse_ir(src), Some(values_yaml));

    for (path, value) in [
        ("registry", serde_json::json!({ "host": "registry" })),
        ("repository", serde_json::json!(["example", "app"])),
        ("digest", serde_json::json!({ "algorithm": "sha256" })),
    ] {
        assert!(
            schema_accepts_instance(&schema, &serde_json::json!({ "image": { (path): value } }),),
            "a partial scalar formats {path} as text without imposing its input kind: {schema}"
        );
    }
}

#[test]
fn with_bound_mixed_inline_template_gaps_in_scalar_sequence_item_keep_string_paths() {
    let src = indoc! {r"
        apiVersion: v1
        kind: Pod
        spec:
          containers:
            - name: app
              image: busybox
              args:
                {{- with .Values.image }}
                - --image={{- if .registry -}}{{ .registry }}/{{- end -}}{{ .repository }}{{- if .digest -}}@{{ .digest }}{{- end -}}
                {{- end }}
    "};
    let values_yaml = indoc! {"
        image:
          repository: jetstack/cert-manager-acmesolver
    "};

    let schema = schema_for_values_yaml(parse_ir(src), Some(values_yaml));

    for (instance, want, label) in [
        (
            serde_json::json!({ "image": { "repository": "example/app" } }),
            true,
            "string repository",
        ),
        (
            serde_json::json!({ "image": { "repository": 7 } }),
            true,
            "numeric repository",
        ),
        (
            serde_json::json!({
                "image": { "repository": { "bad": true } }
            }),
            true,
            "object repository",
        ),
        (serde_json::json!({ "image": false }), true, "falsy image"),
        (
            serde_json::json!({ "image": 7 }),
            false,
            "truthy scalar image",
        ),
    ] {
        assert!(
            schema_accepts_instance(&schema, &instance) == want,
            "{label}: instance={instance}; schema={schema}"
        );
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "the complete fixture scenario is clearest as one contiguous test"
)]
fn exact_realistic_common_ingress_helper_propagates_paths() {
    let helpers = indoc! {r#"
        {{- define "common.fullname" -}}app{{- end -}}
        {{- define "common.labels" -}}
        app.kubernetes.io/name: app
        {{- end -}}
        {{- define "common.ingress" }}
        ---
        apiVersion: networking.k8s.io/v1
        kind: Ingress
        metadata:
          name: {{ include "common.fullname" .ctx }}
          labels:
            {{- include "common.labels" .ctx | nindent 4 }}
          {{- with .config.annotations }}
          annotations:
            {{- toYaml . | nindent 4 }}
          {{- end }}
        spec:
          {{- with .config.className }}
          ingressClassName: {{ . }}
          {{- end }}
          {{- if .config.tls }}
          tls:
            {{- range .config.tls }}
            - hosts:
                {{- range .hosts }}
                - {{ . | quote }}
                {{- end }}
              secretName: {{ .secretName }}
            {{- end }}
          {{- end }}
          rules:
            {{- range .config.hosts }}
            - host: {{ .host }}
              http:
                paths:
                  {{- range .paths }}
                  - path: {{ .path }}
                    {{- with .pathType }}
                    pathType: {{ . }}
                    {{- end }}
                    backend:
                      service:
                        name: {{ .serviceName | default (include "common.fullname" $.ctx) }}
                        {{ if .servicePort -}}
                        port:
                          {{- toYaml .servicePort | nindent 18 }}
                        {{ else -}}
                        port:
                          number: {{ $.ctx.Values.service.port }}
                        {{- end }}
                  {{- end }}
            {{- end }}
        {{- end -}}
    "#};
    let src = indoc! {r#"
        {{- with .Values.ingress -}}
        {{- if .enabled -}}
        {{ include "common.ingress" (dict "ctx" $ "config" .) }}
        {{- end -}}
        {{- end -}}
    "#};
    let values_yaml = indoc! {"
        ingress:
          enabled: true
          className: nginx
          annotations:
            cert-manager.io/cluster-issuer: letsencrypt
          tls:
            - hosts:
                - inbucket.local
              secretName: ingress-tls
          hosts:
            - host: inbucket.local
              paths:
                - path: /
                  pathType: Prefix
        service:
          port: 9000
    "};

    let ir = parse_ir_with_helpers(src, helpers);
    let signals = schema_signals_for(&ir);
    let secret_name = signals
        .evidence_for(&helm_schema_core::ValuesPath::parse(
            "ingress.tls.*.secretName",
        ))
        .expect("realistic helper preserves ingress.tls member path");
    assert!(
        secret_name
            .conditional_overlays
            .iter()
            .any(|overlay| !overlay.evidence.provider_schema_uses.is_empty()),
        "realistic helper keeps the guarded secretName provider use: {secret_name:#?}"
    );
    for path in [
        "ingress.tls.*.hosts.*",
        "ingress.hosts.*.host",
        "ingress.hosts.*.paths.*.path",
        "ingress.hosts.*.paths.*.pathType",
        "ingress.hosts.*.paths.*.serviceName",
        "ingress.hosts.*.paths.*.servicePort",
    ] {
        assert!(
            signals
                .evidence_for(&helm_schema_core::ValuesPath::parse(path))
                .is_some(),
            "realistic helper preserves nested input path {path}: {signals:#?}"
        );
    }
    let schema = schema_for_values_yaml(&ir, Some(values_yaml));

    assert!(
        property_schema_contains_open_string_map(&schema, "annotations"),
        "realistic common.ingress helper should keep ingress.annotations open, got {schema}"
    );
    assert!(
        property_schema_with_type_exists(&schema, "className", "string"),
        "realistic common.ingress helper should propagate ingress.className, got {schema}"
    );
    assert!(
        property_schema_with_type_exists(&schema, "secretName", "string"),
        "realistic common.ingress helper should propagate ingress.tls[*].secretName, got {schema}"
    );
    assert!(
        property_schema_with_type_exists(&schema, "host", "string"),
        "realistic common.ingress helper should propagate ingress.hosts[*].host, got {schema}"
    );
    assert!(
        schema
            .pointer("/properties/ingress/properties/hosts/items/properties/http")
            .is_none(),
        "realistic common.ingress helper should keep hosts input-shaped instead of projecting rendered http blocks, got {schema}"
    );
    assert!(
        schema
            .pointer("/properties/ingress/properties/hosts/items/properties/paths/items/properties/backend")
            .is_none(),
        "realistic common.ingress helper should keep paths input-shaped instead of projecting rendered backend blocks, got {schema}"
    );
    assert!(
        schema
            .pointer("/properties/service/properties/port")
            .is_some(),
        "realistic common.ingress helper should preserve $.ctx.Values.service.port, got {schema}"
    );
}

#[test]
fn direct_fragment_resource_requirements_keep_open_requests_and_limits() {
    let src = indoc! {r"
        apiVersion: v1
        kind: Pod
        spec:
          containers:
            - name: app
              image: busybox
              resources:
        {{ toYaml .Values.resources | indent 16 }}
    "};
    let values_yaml = indoc! {"
        resources:
          limits:
            cpu: 500m
            memory: 500Mi
          requests:
            cpu: 100m
            memory: 250Mi
    "};

    let schema = schema_for_values_yaml(parse_ir(src), Some(values_yaml));

    // `toYaml` preserves the object shape, including the provider's open
    // Quantity maps. Arbitrary resource names remain accepted while each
    // value keeps the provider's string-or-number domain.
    for member in ["requests", "limits"] {
        let node = schema
            .pointer(&format!("/properties/resources/properties/{member}"))
            .unwrap_or_else(|| panic!("resources.{member} present"));
        sim_assert_eq!(
            have: node.pointer("/additionalProperties"),
            want: Some(&serde_json::json!({
                "oneOf": [
                    { "type": "string" },
                    { "type": "number" }
                ]
            })),
            "resources.{member} stays an open map: {node}"
        );
    }
}

#[test]
fn provider_schema_for_container_resources_path_keeps_open_quantity_maps() {
    let provider = production_chain_provider();
    let use_ = ProviderSchemaUse {
        value_path: helm_schema_core::ValuesPath::parse("resources"),
        path: YamlPath(vec![
            "spec".to_string(),
            "template".to_string(),
            "spec".to_string(),
            "containers[*]".to_string(),
            "resources".to_string(),
        ]),
        kind: helm_schema_ir::ValueKind::Fragment,
        stringified: false,
        plain_scalar_placement: helm_schema_core::PlainScalarPlacement::Unknown,
        text_preimage: None,
        strip_marker: false,
        resource: ResourceRef::concrete("apps/v1".to_string(), "Deployment".to_string()),
        is_self_range_collection: false,
        source_reach: helm_schema_core::SourceReach::Any,
        template_supplied_member_keys: std::collections::BTreeSet::default(),
        split_segment: None,
        merge_layers: None,
        range_key: false,
        nil_omitting: false,
        omitted_members: std::collections::BTreeMap::default(),
        outer_guards: Vec::new(),
    };

    let schema = provider
        .schema_fragment_for_use(&use_)
        .expect("provider schema for container resources")
        .into_schema();

    assert!(
        schema
            .pointer("/properties/requests/additionalProperties")
            .is_some(),
        "provider should expose requests as an open quantity map, got {schema}"
    );
    assert!(
        schema
            .pointer("/properties/limits/additionalProperties")
            .is_some(),
        "provider should expose limits as an open quantity map, got {schema}"
    );
}

/// A value spliced as a mapping KEY formats every scalar kind — a numeric
/// label key renders `7:` and YAML-to-JSON stringifies it — and Go formats a
/// map as one plain scalar (`map[bad:1]`), so the declared string default
/// widens beyond strings. Lists, null and an absent key still abort the
/// render (external-secrets' `grafanaDashboard.sidecarLabel`).
#[test]
fn mapping_key_splice_accepts_every_scalar_kind() {
    let src = indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: test
          labels:
            {{ .Values.sidecarLabel }}: "1"
    "#};
    let schema = schema_for_values_yaml(parse_ir(src), Some("sidecarLabel: grafana_dashboard\n"));
    for (instance, want) in [
        (serde_json::json!({ "sidecarLabel": 7 }), true),
        (serde_json::json!({ "sidecarLabel": true }), true),
        (serde_json::json!({ "sidecarLabel": "ok" }), true),
        (serde_json::json!({ "sidecarLabel": { "bad": 1 } }), true),
        // Helm 4.2.3 aborts on each of these (transfer/receipts/mapping_key_splice_*{,-r2}): a list
        // renders an invalid map key, and null or absent render an empty key (`: "1"`).
        (serde_json::json!({ "sidecarLabel": ["a"] }), false),
        (serde_json::json!({ "sidecarLabel": null }), false),
        (serde_json::json!({}), false),
    ] {
        assert!(
            schema_accepts_instance(&schema, &instance) == want,
            "key positions accept scalars and safely formatted maps: \
             instance={instance}; schema={schema}"
        );
    }
}

/// A ranged member spliced as a whole fragment at column zero renders as
/// its own DOCUMENT, and Helm decodes every manifest as a mapping: present
/// non-null members must be objects while null members decode to empty
/// manifests (nats renders each `extraResources` item as a document).
#[test]
fn document_root_member_splices_require_object_items() {
    let src = indoc! {r"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: anchor
        data: {}
        {{- range .Values.extraResources }}
        ---
        {{ . | toYaml }}
        {{- end }}
    "};
    let schema = schema_for_values_yaml(parse_ir(src), Some("extraResources: []\n"));
    for (instance, want) in [
        (serde_json::json!({ "extraResources": [true] }), false),
        (serde_json::json!({ "extraResources": ["audit"] }), false),
        // The accepted object item is a complete manifest: a kind-only item renders a
        // document without apiVersion, which Kubernetes v1.29 strict rejects (Helm 4.2.3,
        // transfer/helm-receipts/testfix/document_root_member_splices_require_object_items/).
        (
            serde_json::json!({ "extraResources": [{
                "apiVersion": "v1",
                "kind": "ConfigMap",
                "metadata": { "name": "extra" },
            }] }),
            true,
        ),
        (serde_json::json!({ "extraResources": [null] }), true),
        (serde_json::json!({ "extraResources": [] }), true),
    ] {
        assert!(
            schema_accepts_instance(&schema, &instance) == want,
            "document-root member splice: instance={instance}; schema={schema}"
        );
    }
}

/// Rebinding `.Values` to a JSON-decoded tree preserves the ranged member's
/// source identity and its document-root sink. The decode changes range
/// semantics, but it does not make scalar documents valid Kubernetes
/// manifests.
#[test]
fn decoded_document_root_member_splices_require_object_items() {
    let helpers = indoc! {r#"
        {{- define "normalize" -}}
        {{- $values := get (dict "doc" .Values | toJson | fromJson) "doc" -}}
        {{- $_ := set . "Values" $values -}}
        {{- end -}}
    "#};
    let src = indoc! {r#"
        {{- include "normalize" . }}
        {{- range .Values.extraResources }}
        ---
        {{ . | toYaml }}
        {{- end }}
    "#};
    let schema = schema_for_values_yaml(
        parse_ir_with_helpers(src, helpers),
        Some("extraResources: []\n"),
    );

    for (instance, want) in [
        (serde_json::json!({ "extraResources": [true] }), false),
        (serde_json::json!({ "extraResources": [["audit"]] }), false),
        // A complete manifest, as in the direct variant: a kind-only item renders a
        // document without apiVersion that Kubernetes v1.29 strict rejects (Helm 4.2.3,
        // transfer/helm-receipts/testfix/decoded_document_root_member_splices_require_object_items/).
        (
            serde_json::json!({ "extraResources": [{
                "apiVersion": "v1",
                "kind": "ConfigMap",
                "metadata": { "name": "extra" },
            }] }),
            true,
        ),
        (serde_json::json!({ "extraResources": [null] }), true),
    ] {
        assert!(
            schema_accepts_instance(&schema, &instance) == want,
            "decoded document-root member splice: instance={instance}; schema={schema}"
        );
    }
}
