//! End-to-end command-line behavior regressions.

use std::path::PathBuf;

use clap::Parser;
use color_eyre::eyre::{self, OptionExt as _, WrapErr, eyre};
use helm_schema::AnalysisSession;
use helm_schema_cli::{Cli, GenerateOptions, ProviderOptions, SchemaProfile};
use indoc::indoc;
use test_util::prelude::sim_assert_eq;
use test_util::scratch::ScratchDir;
use vfs::VfsPath;

fn into_eyre(e: helm_schema_cli::CliError) -> eyre::Report {
    e.into()
}

fn generate_values_schema_for_chart(
    opts: &GenerateOptions,
) -> helm_schema::EngineResult<serde_json::Value> {
    AnalysisSession::new(opts.clone())
        .generated_schema()
        .map(|generated| generated.schema)
}

fn schema_accepts_type(schema: &serde_json::Value, schema_type: &str) -> bool {
    (match schema.get("type") {
        Some(serde_json::Value::String(value)) => value == schema_type,
        Some(serde_json::Value::Array(values)) => values
            .iter()
            .any(|value| value.as_str() == Some(schema_type)),
        _ => false,
    }) || schema
        .get("anyOf")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|variants| {
            variants
                .iter()
                .any(|variant| schema_accepts_type(variant, schema_type))
        })
        || schema
            .get("oneOf")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|variants| {
                variants
                    .iter()
                    .any(|variant| schema_accepts_type(variant, schema_type))
            })
}

/// An open map whose members are strings; the Kubernetes v1.29 destination
/// also admits null members (an annotation value of `null` validates).
fn schema_contains_open_string_map(schema: &serde_json::Value) -> bool {
    let member_type = schema.pointer("/additionalProperties/type");
    member_type == Some(&serde_json::json!("string"))
        || member_type == Some(&serde_json::json!(["string", "null"]))
        || ["anyOf", "oneOf"].into_iter().any(|keyword| {
            schema
                .get(keyword)
                .and_then(serde_json::Value::as_array)
                .is_some_and(|variants| variants.iter().any(schema_contains_open_string_map))
        })
}

fn schema_validates_instance(
    schema: &serde_json::Value,
    instance: &serde_json::Value,
) -> eyre::Result<bool> {
    Ok(jsonschema::validator_for(schema)?.is_valid(instance))
}

#[test]
fn cli_parses_defaults() -> eyre::Result<()> {
    let cli =
        Cli::try_parse_from(["helm-schema", "/tmp/chart"]).map_err(|e| eyre!(e.to_string()))?;

    sim_assert_eq!(have: cli.k8s.k8s_version, want: vec!["v1.35.0".to_string()]);
    assert!(cli.output.output.is_none());
    assert!(!cli.k8s.offline);
    assert!(!cli.k8s.no_k8s_schemas);
    assert!(!cli.chart.exclude_tests);
    assert!(!cli.chart.no_subchart_values);
    sim_assert_eq!(have: cli.chart.values_files, want: [] as [PathBuf; 0]);
    sim_assert_eq!(have: cli.override_schema, want: [] as [PathBuf; 0]);
    assert!(!cli.output.compact);

    Ok(())
}

#[test]
fn override_schema_flag_is_repeatable() -> eyre::Result<()> {
    let cli = Cli::try_parse_from([
        "helm-schema",
        "/tmp/chart",
        "--override-schema",
        "/tmp/shared.json",
        "--override-schema",
        "/tmp/per-chart.json",
    ])
    .map_err(|e| eyre!(e.to_string()))?;

    let paths: Vec<_> = cli
        .override_schema
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    sim_assert_eq!(have: paths, want: vec!["/tmp/shared.json", "/tmp/per-chart.json"]);

    Ok(())
}

fn full_fixture_core_cases() -> Vec<(&'static str, serde_json::Value, bool)> {
    // One fact per rejected document, covering every key, declared type, navigated host, guarded
    // branch, and root closure stated by `full_fixture.disable_k8s.schema.json`.
    vec![
        ("defaults", serde_json::json!({}), true),
        (
            "configChecksum renders through quote",
            serde_json::json!({ "configChecksum": 7 }),
            true,
        ),
        (
            "affinity accepts open mapping",
            serde_json::json!({ "affinity": { "nodeAffinity": {} } }),
            true,
        ),
        (
            "declared replicaCount integer",
            serde_json::json!({ "replicaCount": "three" }),
            false,
        ),
        (
            "declared containerPort integer",
            serde_json::json!({ "containerPort": "8080" }),
            false,
        ),
        (
            "declared service.port integer",
            serde_json::json!({ "service": { "port": "80" } }),
            false,
        ),
        (
            "declared service.type string",
            serde_json::json!({ "service": { "type": 7 } }),
            false,
        ),
        (
            "navigated service host rejects null",
            serde_json::json!({ "service": null }),
            false,
        ),
        (
            "navigated service host rejects scalar",
            serde_json::json!({ "service": "bad" }),
            false,
        ),
        (
            "declared image.pullPolicy string",
            serde_json::json!({ "image": { "pullPolicy": 7 } }),
            false,
        ),
        (
            "image.repository rejects token-initial list",
            serde_json::json!({ "image": { "repository": ["a"] } }),
            false,
        ),
        (
            "navigated image host rejects null",
            serde_json::json!({ "image": null }),
            false,
        ),
        (
            "declared podSecurityContext.runAsNonRoot boolean",
            serde_json::json!({ "podSecurityContext": { "runAsNonRoot": "yes" } }),
            false,
        ),
        (
            "navigated podSecurityContext host rejects null",
            serde_json::json!({ "podSecurityContext": null }),
            false,
        ),
        (
            "declared securityContext.allowPrivilegeEscalation boolean",
            serde_json::json!({ "securityContext": { "allowPrivilegeEscalation": "no" } }),
            false,
        ),
        (
            "declared securityContext.readOnlyRootFilesystem boolean",
            serde_json::json!({ "securityContext": { "readOnlyRootFilesystem": "yes" } }),
            false,
        ),
        (
            "navigated securityContext host rejects null",
            serde_json::json!({ "securityContext": null }),
            false,
        ),
    ]
}

fn full_fixture_env_and_ingress_cases() -> Vec<(&'static str, serde_json::Value, bool)> {
    vec![
        (
            "declared extraEnv item name string",
            serde_json::json!({ "extraEnv": [{ "name": 7, "value": "bar" }] }),
            false,
        ),
        (
            "extraEnv rejects non-iterable string",
            serde_json::json!({ "extraEnv": "bad" }),
            false,
        ),
        (
            "extraEnv rejects non-object member",
            serde_json::json!({ "extraEnv": [7] }),
            false,
        ),
        (
            "extraEnv accepts null",
            serde_json::json!({ "extraEnv": null }),
            true,
        ),
        (
            "truthy non-Boolean ingress flag renders",
            serde_json::json!({ "ingress": { "enabled": "yes", "hosts": [] } }),
            true,
        ),
        (
            "live ingress host members must support member access",
            serde_json::json!({ "ingress": { "enabled": true, "hosts": [7] } }),
            false,
        ),
        (
            "dormant ingress host members stay unconstrained",
            serde_json::json!({ "ingress": { "enabled": false, "hosts": [7] } }),
            true,
        ),
        (
            "live ingress host paths must be iterable",
            serde_json::json!({ "ingress": { "enabled": true, "hosts": [{ "host": "x", "paths": "bad" }] } }),
            false,
        ),
        (
            "live ingress annotations stay string map",
            serde_json::json!({ "ingress": { "enabled": true, "annotations": { "a": 7 } } }),
            false,
        ),
        (
            "dormant ingress annotations stay unconstrained",
            serde_json::json!({ "ingress": { "enabled": false, "annotations": { "a": 7 } } }),
            true,
        ),
        (
            "declared ingress.tls array",
            serde_json::json!({ "ingress": { "tls": "bad" } }),
            false,
        ),
        (
            "navigated ingress host rejects null",
            serde_json::json!({ "ingress": null }),
            false,
        ),
        (
            "closed root rejects unknown key",
            serde_json::json!({ "unknownRootKey": 1 }),
            false,
        ),
    ]
}

/// Red (declared-types / loop-item): R3b does not enforce declared-default types under
/// `--declared-types=assert` when Kubernetes schemas are unavailable.
#[test]
fn generates_schema_for_fixture_chart_without_k8s_provider() -> eyre::Result<()> {
    let chart_dir = test_util::workspace_testdata().join("fixture-charts/full-fixture");
    let chart_dir_str = chart_dir.to_string_lossy().to_string();
    let chart_dir = VfsPath::new(vfs::PhysicalFS::new(&chart_dir_str));

    let opts = GenerateOptions {
        chart_source: chart_dir.into(),
        include_tests: false,
        include_subchart_values: true,
        values_files: Vec::new(),
        infer_required: false,
        emission: SchemaProfile::default().into(),
        authoring: helm_schema::generation::AuthoringPolicy {
            declared_types: helm_schema::generation::DeclaredTypes::Assert,
            ..Default::default()
        },
        provider: ProviderOptions {
            k8s_versions: vec!["v1.35.0".to_string()],
            k8s_schema_cache_dir: Some(test_util::cold_provider_cache_root("k8s")?),
            allow_net: false,
            crd_catalog_cache_dir: Some(test_util::cold_provider_cache_root("crd")?),
            disable_k8s_schemas: false,
            crd_override_dir: None,
            ..Default::default()
        },
    };

    let actual = generate_values_schema_for_chart(&opts)
        .map_err(into_eyre)
        .wrap_err("generate schema")?;
    let defaults_yaml = test_util::read_testdata("fixture-charts/full-fixture/values.yaml")?;
    let defaults: serde_json::Value =
        serde_yaml::from_str(&defaults_yaml).wrap_err("parse fixture defaults")?;
    let validator = jsonschema::validator_for(&actual)?;

    let with_patch = |patch: serde_json::Value| -> eyre::Result<serde_json::Value> {
        let mut instance = defaults.clone();
        let root = instance
            .as_object_mut()
            .ok_or_eyre("fixture defaults object")?;
        for (key, value) in patch.as_object().ok_or_eyre("patch must be an object")? {
            if let (Some(existing), Some(subpatch)) = (
                root.get_mut(key).and_then(serde_json::Value::as_object_mut),
                value.as_object(),
            ) {
                for (subkey, subval) in subpatch {
                    existing.insert(subkey.clone(), subval.clone());
                }
            } else {
                root.insert(key.clone(), value.clone());
            }
        }
        Ok(instance)
    };

    let mut have = Vec::new();
    let mut want = Vec::new();
    for (label, patch, expected) in full_fixture_core_cases()
        .into_iter()
        .chain(full_fixture_env_and_ingress_cases())
    {
        let instance = with_patch(patch)?;
        have.push((label, validator.is_valid(&instance)));
        want.push((label, expected));
    }
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

fn helper_set_default_base_cases() -> Vec<(&'static str, serde_json::Value, bool)> {
    vec![
        (
            "defaults",
            serde_json::json!({ "serviceAccount": { "name": null } }),
            true,
        ),
        (
            "name string",
            serde_json::json!({ "serviceAccount": { "name": "a" } }),
            true,
        ),
        (
            "name int",
            serde_json::json!({ "serviceAccount": { "name": 7 } }),
            true,
        ),
        (
            "serviceAccount null",
            serde_json::json!({ "serviceAccount": null }),
            false,
        ),
        (
            "serviceAccount string",
            serde_json::json!({ "serviceAccount": "a" }),
            false,
        ),
        (
            "serviceAccount array",
            serde_json::json!({ "serviceAccount": [] }),
            false,
        ),
        (
            "unknown root key",
            serde_json::json!({ "serviceAccount": {}, "extra": 1 }),
            false,
        ),
    ]
}

/// Covers `disable_k8s_schemas: true` behavior for helper `set` default mutations (paired with
/// `a_helper_that_writes_a_default_leaves_the_value_free` in `template_behavior.rs`).
#[test]
fn helper_set_default_mutation_keeps_unconstrained_paths_without_k8s_schemas() -> eyre::Result<()> {
    for (helper_body, extra_cases) in [
        (
            indoc! {r#"
                {{- define "synth.defaultValues" }}
                {{- with .Values }}
                {{- $_ := set .serviceAccount "name" (.serviceAccount.name | default "fallback") }}
                {{- end }}
                {{- end }}
            "#},
            Vec::new(),
        ),
        (
            indoc! {r#"
                {{- define "synth.defaultValues" }}
                {{- with .Values }}
                {{- $_ := set .serviceAccount "name" (printf "%s" (.other | default "fallback")) }}
                {{- end }}
                {{- end }}
            "#},
            vec![
                (
                    "other number",
                    serde_json::json!({ "serviceAccount": {}, "other": 7 }),
                    true,
                ),
                (
                    "other string",
                    serde_json::json!({ "serviceAccount": {}, "other": "x" }),
                    true,
                ),
            ],
        ),
    ] {
        let chart_dir = VfsPath::new(vfs::MemoryFS::new());
        test_util::write(
            &chart_dir.join("Chart.yaml")?,
            indoc! {"
                apiVersion: v2
                name: synth
                version: 0.1.0
            "},
        )?;
        test_util::write(
            &chart_dir.join("values.yaml")?,
            indoc! {"
                serviceAccount:
                  name: null
                other: null
            "},
        )?;
        test_util::write(&chart_dir.join("templates/_helpers.tpl")?, helper_body)?;
        test_util::write(
            &chart_dir.join("templates/sa.yaml")?,
            indoc! {r#"
                {{- include "synth.defaultValues" . }}
                apiVersion: v1
                kind: ServiceAccount
                metadata:
                  name: {{ .Values.serviceAccount.name | quote }}
            "#},
        )?;
        let actual = generate_values_schema_for_chart(&GenerateOptions {
            chart_source: chart_dir.into(),
            include_tests: false,
            include_subchart_values: true,
            values_files: Vec::new(),
            infer_required: false,
            emission: SchemaProfile::default().into(),
            authoring: helm_schema::generation::AuthoringPolicy::default(),
            provider: ProviderOptions {
                k8s_versions: vec!["v1.35.0".to_string()],
                k8s_schema_cache_dir: None,
                allow_net: false,
                crd_catalog_cache_dir: Some(test_util::cold_provider_cache_root("crd")?),
                disable_k8s_schemas: true,
                crd_override_dir: None,
                ..Default::default()
            },
        })
        .map_err(into_eyre)
        .wrap_err("generate schema")?;
        let validator = jsonschema::validator_for(&actual)?;
        let mut cases = helper_set_default_base_cases();
        cases.extend(extra_cases);
        let have: Vec<_> = cases
            .iter()
            .map(|(label, doc, _)| (*label, validator.is_valid(doc)))
            .collect();
        let want: Vec<_> = cases.iter().map(|(label, _, w)| (*label, *w)).collect();
        sim_assert_eq!(have: have, want: want);
    }
    Ok(())
}

#[test]
fn values_yaml_comments_become_descriptions_without_creating_paths() -> eyre::Result<()> {
    let chart_dir = VfsPath::new(vfs::MemoryFS::new());

    test_util::write(
        &chart_dir.join("Chart.yaml")?,
        indoc! {"
            apiVersion: v2
            name: root
            version: 0.1.0
        "},
    )?;
    test_util::write(
        &chart_dir.join("values.yaml")?,
        indoc! {"
            # -- Root enabled docs
            enabled: true
            # -- Comment-only docs
            # commentedOnly: true
        "},
    )?;
    test_util::write(
        &chart_dir.join("templates/cm.yaml")?,
        indoc! {r#"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: root
            data:
              enabled: "{{ .Values.enabled }}"
        "#},
    )?;

    test_util::write(
        &chart_dir.join("charts/child/Chart.yaml")?,
        indoc! {"
            apiVersion: v2
            name: child
            version: 0.1.0
        "},
    )?;
    test_util::write(
        &chart_dir.join("charts/child/values.yaml")?,
        indoc! {r#"
            image:
              # -- Child image tag docs
              tag: "1.0.0"
        "#},
    )?;
    test_util::write(
        &chart_dir.join("charts/child/templates/cm.yaml")?,
        indoc! {r#"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: child
            data:
              tag: "{{ .Values.image.tag }}"
        "#},
    )?;

    let opts = GenerateOptions {
        chart_source: chart_dir.into(),
        include_tests: false,
        include_subchart_values: true,
        values_files: Vec::new(),
        infer_required: false,
        emission: SchemaProfile::default().into(),
        authoring: helm_schema::generation::AuthoringPolicy::default(),
        provider: ProviderOptions {
            k8s_versions: vec!["v1.35.0".to_string()],
            k8s_schema_cache_dir: None,
            allow_net: false,
            crd_catalog_cache_dir: Some(test_util::cold_provider_cache_root("crd")?),
            disable_k8s_schemas: true,
            crd_override_dir: None,
            ..Default::default()
        },
    };

    let actual = generate_values_schema_for_chart(&opts)
        .map_err(into_eyre)
        .wrap_err("generate schema")?;

    sim_assert_eq!(
        have: actual
            .pointer("/properties/enabled/description")
            .and_then(serde_json::Value::as_str),
        want: Some("Root enabled docs")
    );
    sim_assert_eq!(
        have: actual
            .pointer("/properties/child/properties/image/properties/tag/description")
            .and_then(serde_json::Value::as_str),
        want: Some("Child image tag docs")
    );
    assert!(
        actual.pointer("/properties/commentedOnly").is_none(),
        "comment-only values must not create schema paths: {actual}"
    );

    Ok(())
}

#[test]
fn chart_yaml_dependency_activation_paths_become_boolean_schema() -> eyre::Result<()> {
    let chart_dir = VfsPath::new(vfs::MemoryFS::new());

    test_util::write(
        &chart_dir.join("Chart.yaml")?,
        indoc! {"
            apiVersion: v2
            name: root
            version: 0.1.0
            dependencies:
              - name: child
                alias: kid
                version: 0.1.0
                condition: kid.enabled, global.kidEnabled
                tags:
                  - observability
        "},
    )?;
    test_util::write(&chart_dir.join("values.yaml")?, "{}\n")?;
    test_util::write(
        &chart_dir.join("charts/child/Chart.yaml")?,
        indoc! {"
            apiVersion: v2
            name: child
            version: 0.1.0
        "},
    )?;
    test_util::write(&chart_dir.join("charts/child/values.yaml")?, "{}\n")?;

    let opts = GenerateOptions {
        chart_source: chart_dir.into(),
        include_tests: false,
        include_subchart_values: true,
        values_files: Vec::new(),
        infer_required: false,
        emission: SchemaProfile::default().into(),
        authoring: helm_schema::generation::AuthoringPolicy::default(),
        provider: ProviderOptions {
            k8s_versions: vec!["v1.35.0".to_string()],
            k8s_schema_cache_dir: None,
            allow_net: false,
            crd_catalog_cache_dir: Some(test_util::cold_provider_cache_root("crd")?),
            disable_k8s_schemas: true,
            crd_override_dir: None,
            ..Default::default()
        },
    };

    let actual = generate_values_schema_for_chart(&opts)
        .map_err(into_eyre)
        .wrap_err("generate schema")?;

    // Helm 4.2.3 only warns on a non-bool condition or tag and falls through
    // (pkg/chart/v2/util/dependencies.go:50-56, 79-87; transfer/probes/t3-dependency-condition.txt),
    // so every activation path accepts every kind.
    for value in [
        serde_json::json!(true),
        serde_json::json!(false),
        serde_json::json!("yes"),
        serde_json::json!(1),
        serde_json::json!({}),
        serde_json::json!([]),
    ] {
        for instance in [
            serde_json::json!({ "kid": { "enabled": value } }),
            serde_json::json!({ "global": { "kidEnabled": value } }),
            serde_json::json!({ "tags": { "observability": value } }),
        ] {
            assert!(
                schema_validates_instance(&actual, &instance)?,
                "activation path rejects {instance}: {actual}"
            );
        }
    }

    Ok(())
}

#[test]
fn static_chart_crds_type_custom_resource_values() -> eyre::Result<()> {
    let chart_dir = VfsPath::new(vfs::MemoryFS::new());

    test_util::write(
        &chart_dir.join("Chart.yaml")?,
        indoc! {"
            apiVersion: v2
            name: root
            version: 0.1.0
        "},
    )?;
    test_util::write(
        &chart_dir.join("values.yaml")?,
        indoc! {"
            widget:
              spec: {}
        "},
    )?;
    test_util::write(
        &chart_dir.join("crds/widgets.example.com.yaml")?,
        indoc! {"
            apiVersion: apiextensions.k8s.io/v1
            kind: CustomResourceDefinition
            metadata:
              name: widgets.example.com
            spec:
              group: example.com
              names:
                kind: Widget
                plural: widgets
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
                            size:
                              type: integer
        "},
    )?;
    test_util::write(
        &chart_dir.join("templates/widget.yaml")?,
        indoc! {r"
            apiVersion: example.com/v1
            kind: Widget
            metadata:
              name: widget
            spec:
              size: {{ .Values.widget.spec.size }}
        "},
    )?;

    let opts = GenerateOptions {
        chart_source: chart_dir.into(),
        include_tests: false,
        include_subchart_values: true,
        values_files: Vec::new(),
        infer_required: false,
        emission: SchemaProfile::default().into(),
        authoring: helm_schema::generation::AuthoringPolicy::default(),
        provider: ProviderOptions {
            allow_net: false,
            crd_catalog_cache_dir: Some(test_util::cold_provider_cache_root("crd")?),
            disable_k8s_schemas: true,
            ..Default::default()
        },
    };

    let schema = generate_values_schema_for_chart(&opts)
        .map_err(into_eyre)
        .wrap_err("generate schema")?;
    let size = schema
        .pointer("/properties/widget/properties/spec/properties/size")
        .ok_or_eyre(format!("missing widget.spec.size schema: {schema}"))?;

    assert!(
        schema_accepts_type(size, "integer"),
        "chart-local CRD should type widget.spec.size as integer, got {size}"
    );
    assert!(
        schema_accepts_type(size, "string"),
        "an unquoted numeric string reparses to the CRD's integer field, got {size}"
    );

    Ok(())
}

#[test]
fn reachable_helper_default_type_hint_applies_without_k8s_provider() -> eyre::Result<()> {
    let chart_dir = VfsPath::new(vfs::MemoryFS::new());

    test_util::write(
        &chart_dir.join("Chart.yaml")?,
        indoc! {"
            apiVersion: v2
            name: root
            version: 0.1.0
        "},
    )?;
    test_util::write(
        &chart_dir.join("values.yaml")?,
        indoc! {"
            alertmanager:
              enabled: true
              name: alertmanager
              serviceAccount:
                create: true
                name:
        "},
    )?;
    test_util::write(
        &chart_dir.join("templates/_helpers.tpl")?,
        indoc! {r#"
            {{- define "alertmanager.fullname" -}}
            {{- printf "%s-%s" "release" .Values.alertmanager.name | trunc 63 | trimSuffix "-" -}}
            {{- end -}}
            {{- define "alertmanager.serviceAccountName" -}}
            {{- if .Values.alertmanager.serviceAccount.create -}}
                {{ default (include "alertmanager.fullname" .) .Values.alertmanager.serviceAccount.name }}
            {{- else -}}
                {{ default "default" .Values.alertmanager.serviceAccount.name }}
            {{- end -}}
            {{- end -}}
        "#},
    )?;
    test_util::write(
        &chart_dir.join("templates/serviceaccount.yaml")?,
        indoc! {r#"
            {{- if .Values.alertmanager.enabled }}
            apiVersion: v1
            kind: ServiceAccount
            metadata:
              name: {{ include "alertmanager.serviceAccountName" . }}
            {{- end }}
        "#},
    )?;

    let opts = GenerateOptions {
        chart_source: chart_dir.into(),
        include_tests: false,
        include_subchart_values: true,
        values_files: Vec::new(),
        infer_required: false,
        emission: SchemaProfile::default().into(),
        authoring: helm_schema::generation::AuthoringPolicy::default(),
        provider: ProviderOptions {
            allow_net: false,
            crd_catalog_cache_dir: Some(test_util::cold_provider_cache_root("crd")?),
            disable_k8s_schemas: true,
            ..Default::default()
        },
    };

    let schema = generate_values_schema_for_chart(&opts)
        .map_err(into_eyre)
        .wrap_err("generate schema")?;
    assert!(
        schema_validates_instance(
            &schema,
            &serde_json::json!({
                "alertmanager": {
                    "enabled": true,
                    "name": "alertmanager",
                    "serviceAccount": {
                        "create": true,
                        "name": null
                    }
                }
            })
        )?,
        "defaulted helper serviceAccount.name should validate null without provider schemas: {schema}"
    );
    assert!(
        schema_validates_instance(
            &schema,
            &serde_json::json!({
                "alertmanager": {
                    "enabled": true,
                    "name": "alertmanager",
                    "serviceAccount": {
                        "create": false,
                        "name": null
                    }
                }
            })
        )?,
        "helper else-branch default should also validate null without provider schemas: {schema}"
    );

    Ok(())
}

#[test]
fn layered_values_file_comments_override_and_add_descriptions_only() -> eyre::Result<()> {
    let chart_dir = VfsPath::new(vfs::MemoryFS::new());

    test_util::write(
        &chart_dir.join("Chart.yaml")?,
        indoc! {"
            apiVersion: v2
            name: layered
            version: 0.1.0
        "},
    )?;
    test_util::write(
        &chart_dir.join("values.yaml")?,
        indoc! {"
            # -- Chart enabled docs
            enabled: true
            replicas: 1
            image:
              tag: latest
        "},
    )?;
    test_util::write(
        &chart_dir.join("templates/cm.yaml")?,
        indoc! {r#"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: layered
            data:
              enabled: "{{ .Values.enabled }}"
              replicas: "{{ .Values.replicas }}"
              tag: "{{ .Values.image.tag }}"
        "#},
    )?;

    let temp_dir = ScratchDir::new("layered-values-comments")?;
    let layer_one = temp_dir.path().join("layer-one.yaml");
    let layer_two = temp_dir.path().join("layer-two.yaml");
    std::fs::write(
        &layer_one,
        indoc! {"
            # -- Layer one replicas docs
            replicas: 2

            ## @param layerOnly This comment must not create a schema path
            # layerOnly: true
        "},
    )?;
    std::fs::write(
        &layer_two,
        indoc! {"
            # -- Layer two enabled docs
            enabled: false
            image:
              # -- Layer two image tag docs
              tag: stable
        "},
    )?;

    let opts = GenerateOptions {
        chart_source: chart_dir.into(),
        include_tests: false,
        include_subchart_values: true,
        values_files: vec![layer_one, layer_two],
        infer_required: false,
        emission: SchemaProfile::default().into(),
        authoring: helm_schema::generation::AuthoringPolicy::default(),
        provider: ProviderOptions {
            k8s_versions: vec!["v1.35.0".to_string()],
            k8s_schema_cache_dir: None,
            allow_net: false,
            crd_catalog_cache_dir: Some(test_util::cold_provider_cache_root("crd")?),
            disable_k8s_schemas: true,
            crd_override_dir: None,
            ..Default::default()
        },
    };

    let actual = generate_values_schema_for_chart(&opts)
        .map_err(into_eyre)
        .wrap_err("generate schema")?;

    sim_assert_eq!(
        have: actual
            .pointer("/properties/enabled/description")
            .and_then(serde_json::Value::as_str),
        want: Some("Layer two enabled docs")
    );
    sim_assert_eq!(
        have: actual
            .pointer("/properties/replicas/description")
            .and_then(serde_json::Value::as_str),
        want: Some("Layer one replicas docs")
    );
    sim_assert_eq!(
        have: actual
            .pointer("/properties/image/properties/tag/description")
            .and_then(serde_json::Value::as_str),
        want: Some("Layer two image tag docs")
    );
    assert!(
        actual.pointer("/properties/layerOnly").is_none(),
        "values-file comments must not create schema paths: {actual}"
    );

    Ok(())
}

fn whole_global_range_cases() -> Vec<(&'static str, serde_json::Value, bool)> {
    vec![
        (
            "child default renders while parent global is absent",
            serde_json::json!({ "kid": { "global": { "enabled": true } } }),
            true,
        ),
        (
            "non-map root global skips injection (Helm 4.2.3 renders on -f and --set)",
            serde_json::json!({ "global": "a", "kid": { "global": { "enabled": true } } }),
            true,
        ),
        (
            "numeric root global skips injection",
            serde_json::json!({ "global": 7, "kid": { "global": { "enabled": true } } }),
            true,
        ),
        (
            "map root global merges into child",
            serde_json::json!({ "global": { "other": 1 }, "kid": { "global": { "enabled": true } } }),
            true,
        ),
        (
            "array kid.global renders",
            serde_json::json!({ "kid": { "global": ["a"] } }),
            true,
        ),
        (
            "null kid.global renders",
            serde_json::json!({ "kid": { "global": null } }),
            true,
        ),
        (
            "string kid.global aborts range",
            serde_json::json!({ "kid": { "global": "a" } }),
            false,
        ),
        (
            "bool kid.global aborts range",
            serde_json::json!({ "kid": { "global": true } }),
            false,
        ),
        (
            "float kid.global aborts range",
            serde_json::json!({ "kid": { "global": 1.5 } }),
            false,
        ),
        (
            "integer kid.global aborts 2-variable range on both -f and --set",
            serde_json::json!({ "kid": { "global": 2 } }),
            false,
        ),
        (
            "non-object dependency root aborts",
            serde_json::json!({ "kid": "a" }),
            false,
        ),
        (
            "closed root rejects unknown key",
            serde_json::json!({ "kid": { "global": { "enabled": true } }, "extra": 1 }),
            false,
        ),
    ]
}

/// Helm 4.2.3 skips injecting a non-map root `global` into subcharts (so `{"global": "a"}`
/// renders cleanly on `-f` and `--set`), while `kid.global` is directly ranged by the child
/// template (`transfer/helm-receipts/tests-honest/synthetics.tsv`).
/// Red (dependency-global): R3b does not constrain `kid.global` when a dependency ranges over
/// `.Values.global`.
#[test]
fn whole_global_range_accepts_a_child_default_when_the_parent_is_absent() -> eyre::Result<()> {
    let chart_dir = VfsPath::new(vfs::MemoryFS::new());
    test_util::write(
        &chart_dir.join("Chart.yaml")?,
        indoc! {"
            apiVersion: v2
            name: root
            version: 0.1.0
            dependencies:
              - name: child
                alias: kid
                version: 0.1.0
        "},
    )?;
    test_util::write(&chart_dir.join("values.yaml")?, "{}\n")?;
    test_util::write(
        &chart_dir.join("charts/child/Chart.yaml")?,
        indoc! {"
            apiVersion: v2
            name: child
            version: 0.1.0
        "},
    )?;
    test_util::write(
        &chart_dir.join("charts/child/values.yaml")?,
        indoc! {"
            global:
              enabled: true
        "},
    )?;
    test_util::write(
        &chart_dir.join("charts/child/templates/configmap.yaml")?,
        indoc! {r"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: test
            data:
              {{- range $key, $value := .Values.global }}
              global-{{ $key }}: {{ $value | quote }}
              {{- end }}
        "},
    )?;

    let actual = generate_values_schema_for_chart(&GenerateOptions {
        chart_source: chart_dir.into(),
        include_tests: false,
        include_subchart_values: true,
        values_files: Vec::new(),
        infer_required: false,
        emission: SchemaProfile::default().into(),
        authoring: helm_schema::generation::AuthoringPolicy::default(),
        provider: ProviderOptions {
            k8s_versions: vec!["v1.35.0".to_string()],
            k8s_schema_cache_dir: None,
            allow_net: false,
            crd_catalog_cache_dir: Some(test_util::cold_provider_cache_root("crd")?),
            disable_k8s_schemas: true,
            crd_override_dir: None,
            ..Default::default()
        },
    })
    .map_err(into_eyre)
    .wrap_err("generate schema")?;
    let validator = jsonschema::validator_for(&actual)?;
    let cases = whole_global_range_cases();
    let have: Vec<_> = cases
        .iter()
        .map(|(label, doc, _)| (*label, validator.is_valid(doc)))
        .collect();
    let want: Vec<_> = cases.iter().map(|(label, _, w)| (*label, *w)).collect();
    sim_assert_eq!(have: have, want: want);
    Ok(())
}

#[test]
fn subchart_explicit_null_scalar_defaults_stay_nullable_after_string_context() -> eyre::Result<()> {
    let chart_dir = VfsPath::new(vfs::MemoryFS::new());

    test_util::write(
        &chart_dir.join("Chart.yaml")?,
        indoc! {"
            apiVersion: v2
            name: root
            version: 0.1.0
            dependencies:
              - name: child
                alias: kid
                version: 0.1.0
        "},
    )?;
    test_util::write(&chart_dir.join("values.yaml")?, "{}\n")?;

    test_util::write(
        &chart_dir.join("charts/child/Chart.yaml")?,
        indoc! {"
            apiVersion: v2
            name: child
            version: 0.1.0
        "},
    )?;
    test_util::write(
        &chart_dir.join("charts/child/values.yaml")?,
        indoc! {"
            image:
              repository: example/app
              tag: latest
              digest:
        "},
    )?;
    test_util::write(
        &chart_dir.join("charts/child/templates/_helpers.tpl")?,
        indoc! {r#"
            {{- define "child.image" }}
              {{- if .digest }}
              image: {{ printf "%s@%s" .repository .digest | quote }}
              {{- else }}
              image: {{ printf "%s:%s" .repository .tag | quote }}
              {{- end }}
            {{- end }}
        "#},
    )?;
    test_util::write(
        &chart_dir.join("charts/child/templates/configmap.yaml")?,
        indoc! {r#"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: child
            data:
              {{- include "child.image" .Values.image | nindent 2 }}
        "#},
    )?;

    let opts = GenerateOptions {
        chart_source: chart_dir.into(),
        include_tests: false,
        include_subchart_values: true,
        values_files: Vec::new(),
        infer_required: false,
        emission: SchemaProfile::default().into(),
        authoring: helm_schema::generation::AuthoringPolicy::default(),
        provider: ProviderOptions {
            k8s_versions: vec!["v1.35.0".to_string()],
            k8s_schema_cache_dir: None,
            allow_net: false,
            crd_catalog_cache_dir: Some(test_util::cold_provider_cache_root("crd")?),
            disable_k8s_schemas: true,
            crd_override_dir: None,
            ..Default::default()
        },
    };

    let actual = generate_values_schema_for_chart(&opts)
        .map_err(into_eyre)
        .wrap_err("generate schema")?;

    let digest = actual
        .pointer("/properties/kid/properties/image/properties/digest")
        .ok_or_eyre(format!("missing kid.image.digest schema: {actual}"))?;
    // printf renders any argument, so the digest slot must accept the
    // explicit null default, digest strings, and other renderable scalars.
    for probe in [
        serde_json::json!("sha256:abc"),
        serde_json::json!(null),
        serde_json::json!(7),
    ] {
        assert!(
            schema_validates_instance(digest, &probe)?,
            "kid.image.digest renders through printf, so {probe} must validate, got {digest}"
        );
    }

    Ok(())
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "the parent/subchart fixture set and its widening assertions belong to one contiguous scenario"
)]
fn subchart_helper_descendant_access_does_not_widen_parent_objects() -> eyre::Result<()> {
    let chart_dir = VfsPath::new(vfs::MemoryFS::new());

    test_util::write(
        &chart_dir.join("Chart.yaml")?,
        indoc! {"
            apiVersion: v2
            name: root
            version: 0.1.0
            dependencies:
              - name: child
                alias: kid
                version: 0.1.0
        "},
    )?;
    test_util::write(&chart_dir.join("values.yaml")?, "{}\n")?;

    test_util::write(
        &chart_dir.join("charts/child/Chart.yaml")?,
        indoc! {"
            apiVersion: v2
            name: child
            version: 0.1.0
        "},
    )?;
    test_util::write(
        &chart_dir.join("charts/child/values.yaml")?,
        indoc! {r#"
            global:
              defaultStorageClass: ""
            persistence:
              enabled: true
              storageClass: ""
              size: 1Gi
        "#},
    )?;
    test_util::write(
        &chart_dir.join("charts/child/templates/_helpers.tpl")?,
        indoc! {r#"
            {{- define "common.storage.class" -}}
            {{- $storageClass := (.global).storageClass | default .persistence.storageClass | default (.global).defaultStorageClass | default "" -}}
            {{- if $storageClass -}}
            storageClassName: {{ $storageClass }}
            {{- end -}}
            {{- end -}}
        "#},
    )?;
    test_util::write(
        &chart_dir.join("charts/child/templates/pvc.yaml")?,
        indoc! {r#"
            apiVersion: v1
            kind: PersistentVolumeClaim
            spec:
              resources:
                requests:
                  storage: {{ .Values.persistence.size | quote }}
              {{- include "common.storage.class" (dict "persistence" .Values.persistence "global" .Values.global) | nindent 2 }}
        "#},
    )?;

    let opts = GenerateOptions {
        chart_source: chart_dir.into(),
        include_tests: false,
        include_subchart_values: true,
        values_files: Vec::new(),
        infer_required: false,
        emission: SchemaProfile::default().into(),
        authoring: helm_schema::generation::AuthoringPolicy::default(),
        provider: ProviderOptions {
            k8s_versions: vec!["v1.35.0".to_string()],
            k8s_schema_cache_dir: Some(test_util::cold_provider_cache_root("k8s")?),
            allow_net: false,
            crd_catalog_cache_dir: Some(test_util::cold_provider_cache_root("crd")?),
            disable_k8s_schemas: false,
            crd_override_dir: None,
            ..Default::default()
        },
    };

    let actual = generate_values_schema_for_chart(&opts)
        .map_err(into_eyre)
        .wrap_err("generate schema")?;

    let global = actual
        .pointer("/properties/global")
        .ok_or_eyre("missing global schema")?;
    assert!(
        global.get("required").is_none(),
        "global should not inherit required fields from helper output, got {global}"
    );
    assert!(
        global.pointer("/properties/kind").is_none(),
        "global should not gain typed-local-object-reference fields, got {global}"
    );
    assert!(
        global.pointer("/properties/selector").is_none(),
        "global should not gain pvc-spec fields from helper placement, got {global}"
    );

    let persistence = actual
        .pointer("/properties/kid/properties/persistence")
        .ok_or_eyre("missing kid.persistence schema")?;
    assert!(
        persistence.get("required").is_none(),
        "kid.persistence should not inherit required fields from helper output, got {persistence}"
    );
    assert!(
        persistence.pointer("/properties/kind").is_none(),
        "kid.persistence should not gain typed-local-object-reference fields, got {persistence}"
    );
    assert!(
        persistence.pointer("/properties/selector").is_none(),
        "kid.persistence should not gain pvc-spec sibling fields from helper placement, got {persistence}"
    );

    Ok(())
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "the library/subchart fixture set and its widening assertions belong to one contiguous scenario"
)]
fn library_subchart_helper_descendant_access_does_not_widen_parent_objects() -> eyre::Result<()> {
    let chart_dir = VfsPath::new(vfs::MemoryFS::new());

    test_util::write(
        &chart_dir.join("Chart.yaml")?,
        indoc! {"
            apiVersion: v2
            name: root
            version: 0.1.0
            dependencies:
              - name: child
                alias: kid
                version: 0.1.0
        "},
    )?;
    test_util::write(&chart_dir.join("values.yaml")?, "{}\n")?;

    test_util::write(
        &chart_dir.join("charts/child/Chart.yaml")?,
        indoc! {"
            apiVersion: v2
            name: child
            version: 0.1.0
            dependencies:
              - name: common
                version: 0.1.0
        "},
    )?;
    test_util::write(
        &chart_dir.join("charts/child/values.yaml")?,
        indoc! {r#"
            global:
              defaultStorageClass: ""
            persistence:
              enabled: true
              storageClass: ""
              size: 1Gi
        "#},
    )?;
    test_util::write(
        &chart_dir.join("charts/child/templates/pvc.yaml")?,
        indoc! {r#"
            apiVersion: v1
            kind: PersistentVolumeClaim
            spec:
              resources:
                requests:
                  storage: {{ .Values.persistence.size | quote }}
              {{- include "common.storage.class" (dict "persistence" .Values.persistence "global" .Values.global) | nindent 2 }}
        "#},
    )?;
    test_util::write(
        &chart_dir.join("charts/child/charts/common/Chart.yaml")?,
        indoc! {"
            apiVersion: v2
            name: common
            version: 0.1.0
            type: library
        "},
    )?;
    test_util::write(
        &chart_dir.join("charts/child/charts/common/templates/_storage.tpl")?,
        indoc! {r#"
            {{- define "common.storage.class" -}}
            {{- $storageClass := (.global).storageClass | default .persistence.storageClass | default (.global).defaultStorageClass | default "" -}}
            {{- if $storageClass -}}
            storageClassName: {{ $storageClass }}
            {{- end -}}
            {{- end -}}
        "#},
    )?;

    let opts = GenerateOptions {
        chart_source: chart_dir.into(),
        include_tests: false,
        include_subchart_values: true,
        values_files: Vec::new(),
        infer_required: false,
        emission: SchemaProfile::default().into(),
        authoring: helm_schema::generation::AuthoringPolicy::default(),
        provider: ProviderOptions {
            k8s_versions: vec!["v1.35.0".to_string()],
            k8s_schema_cache_dir: None,
            allow_net: false,
            crd_catalog_cache_dir: Some(test_util::cold_provider_cache_root("crd")?),
            disable_k8s_schemas: true,
            crd_override_dir: None,
            ..Default::default()
        },
    };

    let actual = generate_values_schema_for_chart(&opts)
        .map_err(into_eyre)
        .wrap_err("generate schema")?;

    let global = actual
        .pointer("/properties/global")
        .ok_or_eyre("missing global schema")?;
    assert!(
        global.get("required").is_none(),
        "global should not inherit required fields from library helper output, got {global}"
    );
    assert!(
        global.pointer("/properties/kind").is_none(),
        "global should not gain typed-local-object-reference fields, got {global}"
    );
    assert!(
        global.pointer("/properties/selector").is_none(),
        "global should not gain pvc-spec fields from library helper placement, got {global}"
    );

    let persistence = actual
        .pointer("/properties/kid/properties/persistence")
        .ok_or_eyre("missing kid.persistence schema")?;
    assert!(
        persistence.get("required").is_none(),
        "kid.persistence should not inherit required fields from library helper output, got {persistence}"
    );
    assert!(
        persistence.pointer("/properties/kind").is_none(),
        "kid.persistence should not gain typed-local-object-reference fields, got {persistence}"
    );
    assert!(
        persistence.pointer("/properties/selector").is_none(),
        "kid.persistence should not gain pvc-spec sibling fields from library helper placement, got {persistence}"
    );

    Ok(())
}

#[test]
fn deployment_annotations_fragment_stays_annotations_map() -> eyre::Result<()> {
    let chart_dir = VfsPath::new(vfs::MemoryFS::new());

    test_util::write(
        &chart_dir.join("Chart.yaml")?,
        indoc! {"
            apiVersion: v2
            name: root
            version: 0.1.0
        "},
    )?;
    test_util::write(&chart_dir.join("values.yaml")?, "podAnnotations: {}\n")?;
    test_util::write(
        &chart_dir.join("templates/deployment.yaml")?,
        indoc! {r#"
            apiVersion: apps/v1
            kind: Deployment
            spec:
              selector:
                matchLabels:
                  app: demo
              template:
                metadata:
                  annotations:
                    checksum/secret: {{ "abc" | quote }}
                {{- if .Values.podAnnotations }}
            {{ toYaml .Values.podAnnotations | indent 8 }}
                {{- end }}
                spec:
                  containers:
                    - name: demo
                      image: nginx
        "#},
    )?;

    let opts = GenerateOptions {
        chart_source: chart_dir.into(),
        include_tests: false,
        include_subchart_values: true,
        values_files: Vec::new(),
        infer_required: false,
        emission: SchemaProfile::default().into(),
        authoring: helm_schema::generation::AuthoringPolicy::default(),
        provider: ProviderOptions {
            k8s_versions: vec!["v1.35.0".to_string()],
            k8s_schema_cache_dir: Some(test_util::cold_provider_cache_root("k8s")?),
            allow_net: false,
            crd_catalog_cache_dir: Some(test_util::cold_provider_cache_root("crd")?),
            disable_k8s_schemas: false,
            crd_override_dir: None,
            ..Default::default()
        },
    };

    let actual = generate_values_schema_for_chart(&opts)
        .map_err(into_eyre)
        .wrap_err("generate schema")?;

    let pod_annotations = actual
        .pointer("/properties/podAnnotations")
        .ok_or_eyre("missing podAnnotations schema")?;
    assert!(
        pod_annotations.get("required").is_none(),
        "podAnnotations should not inherit deployment required fields, got {pod_annotations}"
    );
    assert!(
        schema_contains_open_string_map(pod_annotations),
        "podAnnotations should be an open annotations string map, got {pod_annotations}"
    );
    // Verdicts adjudicated with Helm 4.2.3 and strict Kubernetes v1.29
    // (transfer/helm-receipts/testfix/deployment_annotations_fragment_stays_annotations_map/).
    // A null member survives coalescing (no chart default declares `audit`) and renders
    // `audit: null`; a `<no value>` member renders as an empty YAML value, also null.
    // The annotations destination types its values as string-or-null, so both validate
    // (c02.txt, c03.txt).
    let validator = jsonschema::validator_for(&actual)?;
    for (value, accepted) in [
        (serde_json::json!({"audit": "ok"}), true),
        (serde_json::json!({"audit": 7}), false),
        (serde_json::json!({"audit": null}), true),
        (serde_json::json!({"audit": "<no value>"}), true),
        (serde_json::json!(null), true),
        (serde_json::json!(false), true),
        (serde_json::json!(0), true),
        (serde_json::json!(""), true),
        (serde_json::json!([]), true),
        (serde_json::json!({}), true),
        (serde_json::json!(true), false),
        (serde_json::json!("text"), false),
    ] {
        sim_assert_eq!(have: validator.is_valid(&serde_json::json!({"podAnnotations": value})), want: accepted);
    }

    Ok(())
}

#[test]
fn defaulted_global_image_pull_secrets_do_not_widen_global_parent() -> eyre::Result<()> {
    let chart_dir = VfsPath::new(vfs::MemoryFS::new());

    test_util::write(
        &chart_dir.join("Chart.yaml")?,
        indoc! {"
            apiVersion: v2
            name: root
            version: 0.1.0
        "},
    )?;
    test_util::write(
        &chart_dir.join("values.yaml")?,
        indoc! {"
            global: {}
            imagePullSecrets: []
        "},
    )?;
    test_util::write(
        &chart_dir.join("templates/pod.yaml")?,
        indoc! {r"
            apiVersion: v1
            kind: Pod
            spec:
              {{- with (.Values.imagePullSecrets | default .Values.global.imagePullSecrets) }}
              imagePullSecrets:
                {{- toYaml . | nindent 4 }}
              {{- end }}
              containers:
                - name: demo
                  image: nginx
        "},
    )?;

    let opts = GenerateOptions {
        chart_source: chart_dir.into(),
        include_tests: false,
        include_subchart_values: true,
        values_files: Vec::new(),
        infer_required: false,
        emission: SchemaProfile::default().into(),
        authoring: helm_schema::generation::AuthoringPolicy::default(),
        provider: ProviderOptions {
            k8s_versions: vec!["v1.35.0".to_string()],
            k8s_schema_cache_dir: Some(test_util::cold_provider_cache_root("k8s")?),
            allow_net: false,
            crd_catalog_cache_dir: Some(test_util::cold_provider_cache_root("crd")?),
            disable_k8s_schemas: false,
            crd_override_dir: None,
            ..Default::default()
        },
    };

    let actual = generate_values_schema_for_chart(&opts)
        .map_err(into_eyre)
        .wrap_err("generate schema")?;

    let global = actual
        .pointer("/properties/global")
        .ok_or_eyre("missing global schema")?;
    assert!(
        global.get("required").is_none(),
        "global should not inherit local-object-reference requirements, got {global}"
    );
    assert!(
        global.pointer("/properties/name").is_none(),
        "global should not inherit local-object-reference fields, got {global}"
    );

    Ok(())
}

#[test]
fn parens_around_values_prefix_propagate_full_path_into_schema() -> eyre::Result<()> {
    // Regression: charts use `(.Values.image).tag` so a nil
    // `.Values.image` returns nil instead of erroring on the `.tag`
    // access (Helm idiom, see chart_template_guide). Pre-fix, the IR
    // saw the parens-wrapped prefix as opaque and never recognised
    // `.tag` as a Values path — `image.tag` was missing from the
    // generated schema, which caused luup3's `helm lint --strict` to
    // reject every chart whose values.yaml ships `image.tag`.
    let chart_dir = VfsPath::new(vfs::MemoryFS::new());

    test_util::write(
        &chart_dir.join("Chart.yaml")?,
        indoc! {"
            apiVersion: v2
            name: root
            version: 0.1.0
        "},
    )?;
    test_util::write(
        &chart_dir.join("values.yaml")?,
        indoc! {"
            image:
              repository: example/app
              tag: latest
        "},
    )?;
    // Two parens forms: the common Helm idiom plus a double-paren
    // variant. Both should produce identical Field paths.
    test_util::write(
        &chart_dir.join("templates/deployment.yaml")?,
        indoc! {r#"
            apiVersion: apps/v1
            kind: Deployment
            metadata:
              name: test
            spec:
              template:
                spec:
                  containers:
                    - name: app
                      image: "{{ .Values.image.repository }}:{{ (.Values.image).tag }}"
                      env:
                        - name: VARIANT
                          value: {{ ((.Values.image)).tag | quote }}
        "#},
    )?;

    let opts = GenerateOptions {
        chart_source: chart_dir.into(),
        include_tests: false,
        include_subchart_values: true,
        values_files: Vec::new(),
        infer_required: false,
        emission: SchemaProfile::default().into(),
        authoring: helm_schema::generation::AuthoringPolicy::default(),
        provider: ProviderOptions {
            k8s_versions: vec!["v1.35.0".to_string()],
            k8s_schema_cache_dir: None,
            allow_net: false,
            crd_catalog_cache_dir: Some(test_util::cold_provider_cache_root("crd")?),
            disable_k8s_schemas: true,
            crd_override_dir: None,
            ..Default::default()
        },
    };

    let actual = generate_values_schema_for_chart(&opts)
        .map_err(into_eyre)
        .wrap_err("generate schema")?;

    let image = actual
        .pointer("/properties/image")
        .ok_or_eyre("missing image schema")?;
    assert!(
        image.pointer("/properties/tag").is_some(),
        "image.tag should be inferred even when the template uses `(.Values.image).tag` parens form; got {image}",
    );
    assert!(
        image.pointer("/properties/repository").is_some(),
        "image.repository should still be inferred alongside the parens-form access; got {image}",
    );

    Ok(())
}

#[test]
fn parens_form_does_not_lose_default_driven_nullability_on_inner_field() -> eyre::Result<()> {
    // Charts pair the parens idiom with `| default` so a nil
    // `.Values.image.tag` falls back to `$appVersion`. The default
    // pattern makes the inner path nullable in the contract projection.
    // Parentheses on the prefix must still preserve the `image.tag`
    // source path and its matching Default guard.
    let chart_dir = VfsPath::new(vfs::MemoryFS::new());

    test_util::write(
        &chart_dir.join("Chart.yaml")?,
        indoc! {"
            apiVersion: v2
            name: root
            version: 0.1.0
        "},
    )?;
    // values.yaml ships `tag` as an empty string so helm-schema has a type
    // signal to anchor the schema. An explicit null supplied by a user still
    // selects the downstream default and must remain valid.
    test_util::write(
        &chart_dir.join("values.yaml")?,
        indoc! {r#"
            image:
              repository: example/app
              tag: ""
        "#},
    )?;
    test_util::write(
        &chart_dir.join("templates/deployment.yaml")?,
        indoc! {r#"
            apiVersion: apps/v1
            kind: Deployment
            metadata:
              name: test
            spec:
              template:
                spec:
                  containers:
                    - name: app
                      image: "{{ .Values.image.repository }}:{{ (.Values.image).tag | default .Chart.AppVersion }}"
        "#},
    )?;

    let opts = GenerateOptions {
        chart_source: chart_dir.into(),
        include_tests: false,
        include_subchart_values: true,
        values_files: Vec::new(),
        infer_required: false,
        emission: SchemaProfile::default().into(),
        authoring: helm_schema::generation::AuthoringPolicy::default(),
        provider: ProviderOptions {
            k8s_versions: vec!["v1.35.0".to_string()],
            k8s_schema_cache_dir: None,
            allow_net: false,
            crd_catalog_cache_dir: Some(test_util::cold_provider_cache_root("crd")?),
            disable_k8s_schemas: true,
            crd_override_dir: None,
            ..Default::default()
        },
    };

    let actual = generate_values_schema_for_chart(&opts)
        .map_err(into_eyre)
        .wrap_err("generate schema")?;

    assert!(
        schema_validates_instance(
            &actual,
            &serde_json::json!({
                "image": {
                    "repository": "example/app",
                    "tag": null
                }
            })
        )?,
        "image.tag should accept null when guarded by `| default` even through the parens-form prefix; got {actual}",
    );

    Ok(())
}

#[test]
fn helper_set_default_mutation_in_branch_does_not_leak_to_later_reads() -> eyre::Result<()> {
    let chart_dir = VfsPath::new(vfs::MemoryFS::new());

    test_util::write(
        &chart_dir.join("Chart.yaml")?,
        indoc! {"
            apiVersion: v2
            name: synth-branch-default
            version: 0.1.0
        "},
    )?;
    test_util::write(
        &chart_dir.join("values.yaml")?,
        indoc! {"
            enabled: false
            serviceAccount:
              name:
        "},
    )?;
    test_util::write(
        &chart_dir.join("templates/_helpers.tpl")?,
        indoc! {r#"
            {{- define "synth.defaultValues" }}
            {{- with .Values }}
            {{- $_ := set .serviceAccount "name" (.serviceAccount.name | default "synth") }}
            {{- end }}
            {{- end }}
        "#},
    )?;
    test_util::write(
        &chart_dir.join("templates/sa.yaml")?,
        indoc! {r#"
            {{- if .Values.enabled }}
            {{- include "synth.defaultValues" . }}
            {{- end }}
            apiVersion: v1
            kind: ServiceAccount
            metadata:
              name: {{ .Values.serviceAccount.name | quote }}
        "#},
    )?;

    let opts = GenerateOptions {
        chart_source: chart_dir.into(),
        include_tests: false,
        include_subchart_values: true,
        values_files: Vec::new(),
        infer_required: false,
        emission: SchemaProfile::default().into(),
        authoring: helm_schema::generation::AuthoringPolicy::default(),
        provider: ProviderOptions {
            k8s_versions: vec!["v1.35.0".to_string()],
            k8s_schema_cache_dir: Some(test_util::cold_provider_cache_root("k8s")?),
            allow_net: false,
            crd_catalog_cache_dir: Some(test_util::cold_provider_cache_root("crd")?),
            disable_k8s_schemas: false,
            crd_override_dir: None,
            ..Default::default()
        },
    };

    let actual = generate_values_schema_for_chart(&opts)
        .map_err(into_eyre)
        .wrap_err("generate schema")?;

    let name = actual
        .pointer("/properties/serviceAccount/properties/name")
        .ok_or_eyre(format!("missing serviceAccount.name schema: {actual}"))?;

    assert!(
        !schema_accepts_type(name, "null"),
        "branch-local default mutation must not make later unconditional reads nullable: {name}"
    );

    Ok(())
}

/// Focused guardrail for a nested helper consumption shape that shows up in
/// real charts: `common.names.fullname` is not rendered directly, but wrapped
/// in a larger scalar expression (`printf "%s-sfx" (...)`). The helper itself
/// carries the default-driven nullability for both `fullnameOverride` and
/// `nameOverride`; the surrounding `printf` must not erase that signal.
#[test]
fn nested_printf_around_common_fullname_keeps_name_overrides_nullable() -> eyre::Result<()> {
    let chart_dir = VfsPath::new(vfs::MemoryFS::new());

    test_util::write(
        &chart_dir.join("Chart.yaml")?,
        indoc! {"
            apiVersion: v2
            name: hs-nested
            version: 0.1.0
        "},
    )?;
    test_util::write(
        &chart_dir.join("values.yaml")?,
        indoc! {"
            nameOverride:
            fullnameOverride:
        "},
    )?;
    test_util::write(
        &chart_dir.join("templates/_helpers.tpl")?,
        indoc! {r#"
            {{- define "common.names.fullname" -}}
            {{- if .Values.fullnameOverride -}}
            {{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" -}}
            {{- else -}}
            {{- $name := default .Chart.Name .Values.nameOverride -}}
            {{- if contains $name .Release.Name -}}
            {{- .Release.Name | trunc 63 | trimSuffix "-" -}}
            {{- else -}}
            {{- printf "%s-%s" .Release.Name $name | trunc 63 | trimSuffix "-" -}}
            {{- end -}}
            {{- end -}}
            {{- end -}}
        "#},
    )?;
    test_util::write(
        &chart_dir.join("templates/cm.yaml")?,
        indoc! {r#"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: {{ printf "%s-sfx" (include "common.names.fullname" .) }}
        "#},
    )?;

    let opts = GenerateOptions {
        chart_source: chart_dir.into(),
        include_tests: false,
        include_subchart_values: true,
        values_files: Vec::new(),
        infer_required: false,
        emission: SchemaProfile::default().into(),
        authoring: helm_schema::generation::AuthoringPolicy::default(),
        provider: ProviderOptions {
            k8s_versions: vec!["v1.35.0".to_string()],
            k8s_schema_cache_dir: None,
            allow_net: false,
            crd_catalog_cache_dir: Some(test_util::cold_provider_cache_root("crd")?),
            disable_k8s_schemas: true,
            crd_override_dir: None,
            ..Default::default()
        },
    };

    let actual = generate_values_schema_for_chart(&opts)
        .map_err(into_eyre)
        .wrap_err("generate schema")?;

    // Falsy fullnameOverride values skip its strict trunc consumer, while a
    // truthy value must be a string. When that override is inactive,
    // nameOverride is selected by default and reaches the strict `contains`
    // call only when truthy. The bases therefore stay open and the two live
    // consumer domains remain conditional.
    let expected: serde_json::Value = serde_json::from_str(include_str!(
        "fixtures/testport1/nested_printf_around_common_fullname_keeps_name_overrides_nullable.schema.json"
    ))?;

    sim_assert_eq!(have: actual, want: expected);
    Ok(())
}
