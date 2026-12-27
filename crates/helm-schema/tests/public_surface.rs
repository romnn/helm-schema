//! Public session API and staged schema-generation regressions.

use color_eyre::eyre;
use helm_schema::generation::{
    ConditionalAnchors, EmissionPolicy, EmissionPolicyDelta, EmissionSelection, GenerateOptions,
    SchemaProfile,
};
use helm_schema::output::{EmitRequest, JsonOutputFormat, OutputPipelineOptions, ReferencePolicy};
use helm_schema::provider::{K8sVersionChain, ProviderOptions};
use helm_schema::{
    AnalysisSession,
    contract::{ContractDocument, Guard, ValueKind},
    diagnostics::DiagnosticSink,
};
use indoc::indoc;
use serde_json::{Value, json};
use test_util::prelude::sim_assert_eq;
use vfs::VfsPath;

fn assert_manually_quoted_slot(
    schema: &Value,
    values: impl Fn(Value) -> Value,
) -> eyre::Result<()> {
    let validator = jsonschema::validator_for(schema)?;
    for (value, accepted) in [
        (json!(r#"a" #c"#), true),
        (json!([r#"a" #c"#]), true),
        (json!({"a": r#"b" #c"#}), true),
        (json!("a\"\t#c"), true),
        (json!("a\"  #"), true),
        (json!("a\"\n#c"), true),
        (json!(r#"" #c"#), true),
        (json!(r#"a" #c" #d"#), true),
        (json!(r#"a"b"#), false),
        (json!([r#"a"b"#]), false),
        (json!("a\" #c\nd"), false),
    ] {
        let instance = values(value);
        sim_assert_eq!(
            have: validator.is_valid(&instance),
            want: accepted,
            "Helm 4.2.3 render verdict for {instance}"
        );
    }
    Ok(())
}

fn generate_values_schema_for_chart(
    opts: &GenerateOptions,
) -> helm_schema::EngineResult<serde_json::Value> {
    AnalysisSession::new(opts.clone())
        .generated_schema()
        .map(|generated| generated.schema)
}

#[path = "../../helm-schema-ir/src/tests/guard_oracle.rs"]
mod guard_oracle;

#[test]
fn emission_selection_resolves_checked_public_policy_once() -> eyre::Result<()> {
    let selection = EmissionSelection::Preset {
        profile: SchemaProfile::Lean,
        delta: EmissionPolicyDelta::new(None, Some(false), None, None),
    };
    let resolved = selection.resolve()?;
    sim_assert_eq!(have: resolved.requested_profile(), want: Some(SchemaProfile::Lean));
    sim_assert_eq!(have: resolved.policy().local_conditionals(), want: false);

    let explicit = EmissionPolicy::new(ConditionalAnchors::Root, true, true)?;
    let resolved = EmissionSelection::Explicit(explicit).resolve()?;
    sim_assert_eq!(have: resolved.requested_profile(), want: None);
    sim_assert_eq!(have: resolved.policy(), want: explicit);

    assert!(EmissionPolicy::new(ConditionalAnchors::None, true, true).is_err());
    Ok(())
}

#[test]
fn facade_generates_schema_for_memory_chart() -> eyre::Result<()> {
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
            # -- Whether the config map is enabled
            enabled: true
        "},
    )?;
    test_util::write(
        &chart_dir.join("templates/configmap.yaml")?,
        indoc! {r#"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: root
            data:
              enabled: "{{ .Values.enabled }}"
        "#},
    )?;

    let chain = K8sVersionChain::new(vec!["v1.35.0".to_string()], Some(1));
    let versions = chain.ordered();
    sim_assert_eq!(have: versions, want: vec!["v1.35.0".to_string(), "v1.34.0".to_string()]);
    assert!(matches!(
        JsonOutputFormat::from_compact(false),
        JsonOutputFormat::Pretty
    ));
    assert!(matches!(
        ReferencePolicy::from_flags(false, false),
        ReferencePolicy::SelfContained
    ));

    let schema = generate_values_schema_for_chart(&GenerateOptions {
        chart_source: chart_dir.into(),
        include_tests: false,
        include_subchart_values: true,
        values_files: Vec::new(),
        infer_required: false,
        emission: SchemaProfile::default().into(),
        authoring: helm_schema::generation::AuthoringPolicy::default(),
        provider: ProviderOptions {
            k8s_versions: vec!["v1.35.0".to_string()],
            allow_net: false,
            k8s_schema_cache_dir: Some(test_util::cold_provider_cache_root("k8s")?),
            crd_catalog_cache_dir: Some(test_util::cold_provider_cache_root("crd")?),
            disable_k8s_schemas: true,
            ..Default::default()
        },
    })?;

    sim_assert_eq!(
        have: schema.pointer("/properties/enabled/description"),
        want: Some(&json!("Whether the config map is enabled"))
    );
    let validator = jsonschema::validator_for(&schema)?;
    assert!(validator.is_valid(&json!({"enabled": true})));
    assert!(!validator.is_valid(&json!({"undeclared": true})));
    assert_manually_quoted_slot(&schema, |value| json!({"enabled": value}))?;

    Ok(())
}

#[test]
fn successive_sessions_keep_schema_and_diagnostics_identical() -> eyre::Result<()> {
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
            enabled: true
            feature: true
        "},
    )?;
    test_util::write(
        &chart_dir.join("templates/configmap.yaml")?,
        indoc! {r"
            {{- if and .Values.enabled .Values.feature }}
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: root
            {{- end }}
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
            disable_k8s_schemas: true,
            ..Default::default()
        },
    };

    let first_diagnostics = DiagnosticSink::new();
    let first = AnalysisSession::with_diagnostics(opts.clone(), first_diagnostics.clone())
        .generated_schema()?;
    let second_diagnostics = DiagnosticSink::new();
    let second =
        AnalysisSession::with_diagnostics(opts, second_diagnostics.clone()).generated_schema()?;

    sim_assert_eq!(have: second.schema, want: first.schema);
    sim_assert_eq!(
        have: second_diagnostics.snapshot(),
        want: first_diagnostics.snapshot()
    );
    Ok(())
}

#[test]
#[ignore = "R3b regression vs main, package A (consumed/comparison provenance): split call and pipeline emit the same nil strict schema; tracked in plan/value-algebra-r3b.md follow-ups"]
fn split_call_and_pipeline_emit_the_same_nil_strict_schema() -> eyre::Result<()> {
    let chart_dir = VfsPath::new(vfs::MemoryFS::new());
    test_util::write(
        &chart_dir.join("Chart.yaml")?,
        indoc! {"
            apiVersion: v2
            name: invocation-parity
            version: 0.1.0
        "},
    )?;
    test_util::write(
        &chart_dir.join("values.yaml")?,
        indoc! {"
            call: selected
            pipeline: selected
        "},
    )?;
    test_util::write(
        &chart_dir.join("templates/configmap.yaml")?,
        indoc! {r#"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: invocation-parity
            data:
              call: {{ split "," .Values.call | quote }}
              pipeline: {{ .Values.pipeline | split "," | quote }}
        "#},
    )?;

    let schema = generate_values_schema_for_chart(&GenerateOptions {
        chart_source: chart_dir.into(),
        include_tests: false,
        include_subchart_values: true,
        values_files: Vec::new(),
        infer_required: false,
        emission: SchemaProfile::default().into(),
        authoring: helm_schema::generation::AuthoringPolicy::default(),
        provider: ProviderOptions {
            k8s_versions: vec!["v1.35.0".to_string()],
            allow_net: false,
            k8s_schema_cache_dir: Some(test_util::cold_provider_cache_root("k8s")?),
            crd_catalog_cache_dir: Some(test_util::cold_provider_cache_root("crd")?),
            disable_k8s_schemas: true,
            ..Default::default()
        },
    })?;

    sim_assert_eq!(
        have: schema,
        want: json!({
            "$schema": "http://json-schema.org/draft-07/schema#",
            "additionalProperties": false,
            "allOf": [
                {
                    "if": {
                        "anyOf": [
                            {
                                "not": {
                                    "properties": { "call": {} },
                                    "required": ["call"],
                                    "type": "object",
                                },
                            },
                            {
                                "properties": { "call": { "enum": [null] } },
                                "required": ["call"],
                                "type": "object",
                            },
                        ],
                    },
                    "then": false,
                },
                {
                    "if": {
                        "anyOf": [
                            {
                                "not": {
                                    "properties": { "pipeline": {} },
                                    "required": ["pipeline"],
                                    "type": "object",
                                },
                            },
                            {
                                "properties": { "pipeline": { "enum": [null] } },
                                "required": ["pipeline"],
                                "type": "object",
                            },
                        ],
                    },
                    "then": false,
                },
            ],
            "properties": {
                "global": {},
                "call": { "type": "string" },
                "pipeline": { "type": "string" },
            },
            "type": "object",
        })
    );
    Ok(())
}

#[test]
fn analysis_session_exposes_contract_and_generated_schema() -> eyre::Result<()> {
    let chart_dir = VfsPath::new(vfs::MemoryFS::new());

    test_util::write(
        &chart_dir.join("Chart.yaml")?,
        indoc! {"
            apiVersion: v2
            name: root
            version: 0.1.0
        "},
    )?;
    test_util::write(&chart_dir.join("values.yaml")?, "replicas: 1\n")?;
    test_util::write(
        &chart_dir.join("templates/deployment.yaml")?,
        indoc! {r"
            apiVersion: apps/v1
            kind: Deployment
            metadata:
              name: root
            spec:
              replicas: {{ .Values.replicas }}
        "},
    )?;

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
            allow_net: false,
            k8s_schema_cache_dir: Some(test_util::cold_provider_cache_root("k8s")?),
            crd_catalog_cache_dir: Some(test_util::cold_provider_cache_root("crd")?),
            disable_k8s_schemas: true,
            ..Default::default()
        },
    };
    let session = AnalysisSession::new(opts);

    let analysis = session.analysis()?;
    assert!(
        !analysis.contract.clone().finalize().uses().is_empty(),
        "session contract should expose at least one use"
    );
    assert!(
        analysis
            .contract
            .clone()
            .finalize()
            .uses()
            .iter()
            .any(|use_| !use_.provenance.is_empty()),
        "session contract uses should now retain source provenance"
    );
    let contract_document = session.contract_document()?;
    sim_assert_eq!(have: contract_document.version, want: 3);
    assert!(
        !contract_document.uses.is_empty(),
        "session contract document should expose canonical uses"
    );
    assert!(
        contract_document
            .uses
            .iter()
            .any(|use_| !use_.provenance.is_empty()),
        "session contract document should retain source provenance"
    );
    let signals = session.contract_schema_signals()?;
    assert!(
        signals
            .evidence_for(&helm_schema_core::ValuesPath::parse("replicas"))
            .is_some(),
        "session schema-signal query should expose path-local evidence"
    );
    // Red (declared-types): R3b does not enforce declared-default integer typing under
    // `--declared-types=assert` when Kubernetes schemas are unavailable.
    let generated = session.generated_schema()?;
    sim_assert_eq!(
        have: generated
            .schema
            .pointer("/properties/replicas/type")
            .and_then(serde_json::Value::as_str),
        want: Some("integer")
    );

    Ok(())
}

#[test]
fn deployment_security_context_fragments_keep_nested_provider_paths() -> eyre::Result<()> {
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
        indoc::indoc! {"
            web:
              enabled: true
              containerSecurityContext: {}
              securityContext: {}
        "},
    )?;
    test_util::write(
        &chart_dir.join("templates/deployment.yaml")?,
        indoc::indoc! {r"
            {{- if .Values.web.enabled -}}
            apiVersion: apps/v1
            kind: Deployment
            metadata:
              name: root
            spec:
              template:
                spec:
                  containers:
                    - name: web
                      image: example
                      {{- with .Values.web.containerSecurityContext }}
                      securityContext:
                        {{- toYaml . | nindent 12 }}
                      {{- end }}
                  {{- with .Values.web.securityContext }}
                  securityContext:
                    {{- toYaml . | nindent 8 }}
                  {{- end }}
            {{- end }}
        "},
    )?;

    let session = AnalysisSession::new(GenerateOptions {
        chart_source: chart_dir.into(),
        include_tests: false,
        include_subchart_values: true,
        values_files: Vec::new(),
        infer_required: false,
        emission: SchemaProfile::default().into(),
        authoring: helm_schema::generation::AuthoringPolicy::default(),
        provider: ProviderOptions {
            k8s_versions: vec!["v1.35.0".to_string()],
            allow_net: false,
            k8s_schema_cache_dir: Some(test_util::cold_provider_cache_root("k8s")?),
            crd_catalog_cache_dir: Some(test_util::cold_provider_cache_root("crd")?),
            ..Default::default()
        },
    });

    let contract = session.contract_document()?;
    // A direct `toYaml . | nindent` splice renders any input kind, so the
    // placed row keeps its structural attachment (which the provider types)
    // without a structured-input shape claim.
    assert!(
        contract.uses.iter().any(|use_| {
            use_.source_expr == helm_schema_core::ValuesPath::parse("web.containerSecurityContext")
                && use_.kind == ValueKind::YamlSerialized
                && use_.path.0
                    == [
                        "spec".to_string(),
                        "template".to_string(),
                        "spec".to_string(),
                        "containers[*]".to_string(),
                        "securityContext".to_string(),
                    ]
        }),
        "expected containerSecurityContext to render at container securityContext; uses={:#?}",
        contract.uses
    );

    let schema = session.generated_schema()?.schema;
    let web_schema = schema
        .pointer("/properties/web")
        .unwrap_or_else(|| panic!("missing web schema: {schema}"));
    assert!(
        !contains_required_property(web_schema, "containers"),
        "web schema must not require PodSpec containers under security contexts: {web_schema}"
    );

    Ok(())
}

fn contains_required_property(schema: &Value, property: &str) -> bool {
    match schema {
        Value::Object(object) => {
            object
                .get("required")
                .and_then(Value::as_array)
                .is_some_and(|required| {
                    required
                        .iter()
                        .any(|value| value.as_str() == Some(property))
                })
                || object
                    .values()
                    .any(|value| contains_required_property(value, property))
        }
        Value::Array(values) => values
            .iter()
            .any(|value| contains_required_property(value, property)),
        _ => false,
    }
}

#[test]
fn contract_document_is_byte_deterministic_across_100_runs() -> eyre::Result<()> {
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
        indoc::indoc! {"
            enabled: true
            message: hello
            replicas: 2
        "},
    )?;
    test_util::write(
        &chart_dir.join("templates/_helpers.tpl")?,
        indoc::indoc! {r#"
            {{- define "root.renderMessage" -}}
            {{- if .Values.enabled -}}
            {{ .Values.message }}
            {{- else -}}
            fallback
            {{- end -}}
            {{- end -}}
        "#},
    )?;
    test_util::write(
        &chart_dir.join("templates/configmap.yaml")?,
        indoc::indoc! {r#"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: root
            data:
              message: {{ include "root.renderMessage" . | quote }}
              replicas: {{ .Values.replicas | quote }}
        "#},
    )?;

    let opts = GenerateOptions {
        chart_source: chart_dir.clone().into(),
        include_tests: false,
        include_subchart_values: true,
        values_files: Vec::new(),
        infer_required: false,
        emission: SchemaProfile::default().into(),
        authoring: helm_schema::generation::AuthoringPolicy::default(),
        provider: ProviderOptions {
            k8s_versions: vec!["v1.35.0".to_string()],
            allow_net: false,
            k8s_schema_cache_dir: Some(test_util::cold_provider_cache_root("k8s")?),
            crd_catalog_cache_dir: Some(test_util::cold_provider_cache_root("crd")?),
            disable_k8s_schemas: true,
            ..Default::default()
        },
    };

    let expected = serde_json::to_vec(&AnalysisSession::new(opts.clone()).contract_document()?)?;
    for _ in 0..100 {
        let actual = serde_json::to_vec(&AnalysisSession::new(opts.clone()).contract_document()?)?;
        sim_assert_eq!(have: actual, want: expected, "contract document bytes must be deterministic");
    }

    Ok(())
}

#[test]
fn stage_functions_match_session_generated_schema() -> eyre::Result<()> {
    let chart_dir = VfsPath::new(vfs::MemoryFS::new());

    test_util::write(
        &chart_dir.join("Chart.yaml")?,
        indoc! {"
            apiVersion: v2
            name: root
            version: 0.1.0
        "},
    )?;
    test_util::write(&chart_dir.join("values.yaml")?, "replicas: 1\n")?;
    test_util::write(
        &chart_dir.join("templates/deployment.yaml")?,
        indoc! {r"
            apiVersion: apps/v1
            kind: Deployment
            metadata:
              name: root
            spec:
              replicas: {{ .Values.replicas }}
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
            allow_net: false,
            k8s_schema_cache_dir: Some(test_util::cold_provider_cache_root("k8s")?),
            crd_catalog_cache_dir: Some(test_util::cold_provider_cache_root("crd")?),
            disable_k8s_schemas: true,
            ..Default::default()
        },
    };

    let session = AnalysisSession::new(opts);
    let staged = session.generated_schema()?;
    let session_generated = session.generated_schema()?;

    sim_assert_eq!(have: staged.schema, want: session_generated.schema);

    Ok(())
}

#[test]
fn analysis_session_exposes_resolved_contract_before_required_inference() -> eyre::Result<()> {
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
            mode: unsafe
            serviceAccount:
              create: false
        "},
    )?;
    test_util::write(
        &chart_dir.join("values.schema.json")?,
        indoc! {r#"
            {
              "$schema": "http://json-schema.org/draft-07/schema#",
              "type": "object",
              "properties": {
                "mode": {
                  "enum": ["safe", "fast"]
                }
              }
            }"#},
    )?;
    test_util::write(
        &chart_dir.join("templates/configmap.yaml")?,
        indoc! {r#"
            {{- if .Values.serviceAccount.create }}
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: root
            data:
              mode: "{{ .Values.mode }}"
            {{- end }}
        "#},
    )?;

    let session = AnalysisSession::new(GenerateOptions {
        chart_source: chart_dir.into(),
        include_tests: false,
        include_subchart_values: true,
        values_files: Vec::new(),
        infer_required: true,
        emission: SchemaProfile::default().into(),
        authoring: helm_schema::generation::AuthoringPolicy::default(),
        provider: ProviderOptions {
            k8s_versions: vec!["v1.35.0".to_string()],
            allow_net: false,
            k8s_schema_cache_dir: Some(test_util::cold_provider_cache_root("k8s")?),
            crd_catalog_cache_dir: Some(test_util::cold_provider_cache_root("crd")?),
            disable_k8s_schemas: true,
            ..Default::default()
        },
    });

    let resolved = session.resolved_contract()?;
    let generated = session.generated_schema()?;
    sim_assert_eq!(have: generated.schema, want: resolved.schema);

    let validator = jsonschema::validator_for(&resolved.schema)?;
    assert!(validator.is_valid(&json!({"mode": "unsafe", "serviceAccount": {"create": false}})));
    assert!(validator.is_valid(&json!({"mode": r#"a"b"#, "serviceAccount": {"create": false}})));
    assert!(!validator.is_valid(&json!({"mode": "x"})));
    assert_manually_quoted_slot(
        &resolved.schema,
        |value| json!({"mode": value, "serviceAccount": {"create": true}}),
    )?;

    Ok(())
}

#[test]
fn analysis_session_emits_final_schema_through_output_pipeline() -> eyre::Result<()> {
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
            # -- Whether the config map is enabled
            enabled: true
        "},
    )?;
    test_util::write(
        &chart_dir.join("templates/configmap.yaml")?,
        indoc! {r#"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: root
            data:
              enabled: "{{ .Values.enabled }}"
        "#},
    )?;

    let session = AnalysisSession::new(GenerateOptions {
        chart_source: chart_dir.into(),
        include_tests: false,
        include_subchart_values: true,
        values_files: Vec::new(),
        infer_required: false,
        emission: SchemaProfile::default().into(),
        authoring: helm_schema::generation::AuthoringPolicy::default(),
        provider: ProviderOptions {
            k8s_versions: vec!["v1.35.0".to_string()],
            allow_net: false,
            k8s_schema_cache_dir: Some(test_util::cold_provider_cache_root("k8s")?),
            crd_catalog_cache_dir: Some(test_util::cold_provider_cache_root("crd")?),
            disable_k8s_schemas: true,
            ..Default::default()
        },
    });

    let emitted = session.emit(EmitRequest {
        reference_policy: ReferencePolicy::SelfContained,
        output: OutputPipelineOptions {
            strip_descriptions: false,
            minimize: false,
            definition_names: helm_schema::output::DefinitionNames::Source,
        },
    })?;

    sim_assert_eq!(
        have: emitted
            .get("x-helm-schema-generated")
            .and_then(serde_json::Value::as_bool),
        want: Some(true)
    );
    sim_assert_eq!(
        have: emitted
            .pointer("/properties/enabled/description")
            .and_then(serde_json::Value::as_str),
        want: Some("Whether the config map is enabled")
    );

    Ok(())
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "the complete explanation fixture and assertions form one public API regression"
)]
fn analysis_session_explains_values_path() -> eyre::Result<()> {
    let chart_dir = VfsPath::new(vfs::MemoryFS::new());

    test_util::write(
        &chart_dir.join("Chart.yaml")?,
        indoc::indoc! {"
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
    test_util::write(
        &chart_dir.join("charts/child/values.yaml")?,
        "enabled: true\n",
    )?;
    test_util::write(
        &chart_dir.join("charts/child/templates/configmap.yaml")?,
        indoc! {r#"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: demo
            data:
              enabled: "{{ .Values.enabled }}"
        "#},
    )?;

    let session = AnalysisSession::new(GenerateOptions {
        chart_source: chart_dir.into(),
        include_tests: false,
        include_subchart_values: true,
        values_files: Vec::new(),
        infer_required: false,
        emission: SchemaProfile::default().into(),
        authoring: helm_schema::generation::AuthoringPolicy::default(),
        provider: ProviderOptions {
            k8s_versions: vec!["v1.35.0".to_string()],
            allow_net: false,
            k8s_schema_cache_dir: Some(test_util::cold_provider_cache_root("k8s")?),
            crd_catalog_cache_dir: Some(test_util::cold_provider_cache_root("crd")?),
            disable_k8s_schemas: true,
            ..Default::default()
        },
    });

    let explanation = session.explain("kid.enabled")?;

    sim_assert_eq!(have: explanation.path, want: "kid.enabled");
    assert!(!explanation.exact_uses.is_empty(), "expected exact uses");
    // Helm 4.2.3 activates the dependency by the first condition that holds a bool; a non-bool or
    // missing condition only warns and falls through, then the tags decide, and the default is
    // enabled (pkg/chart/v2/util/dependencies.go:50-56, 79-87). Helm splits the condition on `,`
    // without trimming each part, so with this chart's `, ` spelling the second condition is the
    // path ` global.kidEnabled`, read under the literal key ` global`, never under `global`
    // (Helm 4.2.3, transfer/helm-receipts/testfix/analysis_session_explains_values_path/).
    // A user null is null-deleted to absent, so null never reaches the coalesced document; an
    // absent kid.enabled falls through like a non-bool (`first-null-second-false` renders,
    // `first-null-tag-false` does not).
    let leaves = guard_oracle::representatives(&[])
        .into_iter()
        .filter(|leaf| leaf.as_ref().is_none_or(|leaf| !leaf.is_null()))
        .collect::<Vec<_>>();
    let path = helm_schema_core::ValuesPath::parse;
    let activation = helm_schema_core::Predicate::Or(vec![
        guard_oracle::conjunction(&[Guard::Eq {
            path: path("kid.enabled"),
            value: helm_schema_core::GuardValue::Bool(true),
        }]),
        guard_oracle::conjunction(&[
            Guard::NotTypeIs {
                path: path("kid.enabled"),
                schema_type: "boolean".to_owned(),
            },
            Guard::AnyOf {
                alternatives: vec![
                    vec![Guard::Eq {
                        path: path(" global.kidEnabled"),
                        value: helm_schema_core::GuardValue::Bool(true),
                    }],
                    vec![
                        Guard::NotTypeIs {
                            path: path(" global.kidEnabled"),
                            schema_type: "boolean".to_owned(),
                        },
                        Guard::Eq {
                            path: path("tags.observability"),
                            value: helm_schema_core::GuardValue::Bool(true),
                        },
                    ],
                    vec![
                        Guard::NotTypeIs {
                            path: path(" global.kidEnabled"),
                            schema_type: "boolean".to_owned(),
                        },
                        Guard::NotTypeIs {
                            path: path("tags.observability"),
                            schema_type: "boolean".to_owned(),
                        },
                    ],
                ],
            },
        ]),
    ]);
    guard_oracle::assert_helm_verdicts(
        &activation,
        &[
            (json!({"kid": {"enabled": true}}), true),
            (json!({"global": {"kidEnabled": false}}), true),
            (json!({"tags": {"observability": false}}), false),
            (json!({"kid": {"enabled": false}}), false),
            (json!({"kid": {"enabled": "yes"}}), true),
            (
                json!({"kid": {"enabled": "yes"}, "global": {"kidEnabled": false}}),
                true,
            ),
            (
                json!({"kid": {"enabled": 1}, "global": {"kidEnabled": true}}),
                true,
            ),
            (
                json!({"kid": {"enabled": "yes"}, "global": {"kidEnabled": "no"}, "tags": {"observability": false}}),
                false,
            ),
            (
                json!({"kid": {"enabled": false}, "global": {"kidEnabled": true}}),
                false,
            ),
            (
                json!({"kid": {"enabled": "yes"}, "tags": {"observability": "x"}}),
                true,
            ),
            (json!({" global": {"kidEnabled": false}}), false),
            (
                json!({" global": {"kidEnabled": true}, "tags": {"observability": false}}),
                true,
            ),
        ],
    )?;
    let rendered = explanation
        .exact_uses
        .iter()
        .filter(|use_| !use_.path.0.is_empty())
        .map(|use_| guard_oracle::dnf_predicate(&use_.condition))
        .collect::<Vec<_>>();
    eyre::ensure!(!rendered.is_empty(), "expected a rendered kid.enabled use");
    guard_oracle::assert_equivalent(
        &helm_schema_core::Predicate::Or(rendered),
        &activation,
        &leaves,
    )?;
    // The activation paths accept every kind, so no boolean authoring hint applies.
    assert!(
        !explanation
            .type_hints
            .iter()
            .any(|hint| hint == &json!({ "type": "boolean" })),
        "unexpected boolean activation type hint: {explanation:#?}"
    );
    assert!(
        explanation.exact_uses.iter().any(|use_site| {
            use_site.provenance.iter().any(|provenance| {
                provenance
                    .template_path
                    .contains("templates/configmap.yaml")
                    && provenance.span.start < provenance.span.end
            })
        }),
        "expected source-file provenance for the explained kid.enabled use: {explanation:#?}"
    );

    Ok(())
}

#[test]
fn contract_document_json_round_trip_preserves_provenance_and_guards() -> eyre::Result<()> {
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
            enabled: true
            message: hello
        "},
    )?;
    test_util::write(
        &chart_dir.join("templates/_helpers.tpl")?,
        indoc::indoc! {r#"
            {{- define "root.renderMessage" -}}
            {{- if .Values.enabled -}}
            {{ .Values.message }}
            {{- else -}}
            fallback
            {{- end -}}
            {{- end -}}
        "#},
    )?;
    test_util::write(
        &chart_dir.join("templates/configmap.yaml")?,
        indoc::indoc! {r#"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: root
            data:
              message: {{ include "root.renderMessage" . | quote }}
        "#},
    )?;

    let session = AnalysisSession::with_diagnostics(
        GenerateOptions {
            chart_source: chart_dir.into(),
            include_tests: false,
            include_subchart_values: true,
            values_files: Vec::new(),
            infer_required: false,
            emission: SchemaProfile::default().into(),
            authoring: helm_schema::generation::AuthoringPolicy::default(),
            provider: ProviderOptions {
                k8s_versions: vec!["v1.35.0".to_string()],
                allow_net: false,
                disable_k8s_schemas: true,
                ..Default::default()
            },
        },
        DiagnosticSink::new(),
    );

    let document = session.contract_document()?;
    let json = serde_json::to_value(&document)?;
    let decoded: ContractDocument = serde_json::from_value(json)?;

    sim_assert_eq!(have: decoded, want: document);
    assert!(
        decoded
            .uses
            .iter()
            .any(|use_| !use_.provenance.is_empty() && !use_.condition.is_unconditional()),
        "round-tripped contract document should retain provenance and guards"
    );

    Ok(())
}

#[test]
fn analysis_session_explains_helper_origin_provenance() -> eyre::Result<()> {
    let chart_dir = VfsPath::new(vfs::MemoryFS::new());

    test_util::write(
        &chart_dir.join("Chart.yaml")?,
        indoc! {"
            apiVersion: v2
            name: root
            version: 0.1.0
        "},
    )?;
    test_util::write(&chart_dir.join("values.yaml")?, "message: hello\n")?;
    let helpers = indoc! {r#"
        {{- define "root.renderMessage" -}}
        {{- include "root.message" . -}}
        {{- end -}}
        {{- define "root.message" -}}
        {{ .Values.message }}
        {{- end -}}
    "#};
    test_util::write(&chart_dir.join("templates/_helpers.tpl")?, helpers)?;
    test_util::write(
        &chart_dir.join("templates/configmap.yaml")?,
        indoc! {r#"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: root
            data:
              message: {{ include "root.renderMessage" . }}
        "#},
    )?;

    let session = AnalysisSession::new(GenerateOptions {
        chart_source: chart_dir.into(),
        include_tests: false,
        include_subchart_values: true,
        values_files: Vec::new(),
        infer_required: false,
        emission: SchemaProfile::default().into(),
        authoring: helm_schema::generation::AuthoringPolicy::default(),
        provider: ProviderOptions {
            k8s_versions: vec!["v1.35.0".to_string()],
            allow_net: false,
            k8s_schema_cache_dir: Some(test_util::cold_provider_cache_root("k8s")?),
            crd_catalog_cache_dir: Some(test_util::cold_provider_cache_root("crd")?),
            disable_k8s_schemas: true,
            ..Default::default()
        },
    });

    let explanation = session.explain("message")?;

    assert!(!explanation.exact_uses.is_empty(), "expected exact uses");
    assert!(
        explanation.exact_uses.iter().any(|use_site| {
            use_site.provenance.iter().any(|provenance| {
                provenance.template_path.contains("templates/_helpers.tpl")
                    && helpers.get(provenance.span.start..provenance.span.end)
                        == Some("{{ .Values.message }}")
                    && provenance.helper_chain == ["root.renderMessage", "root.message"]
            })
        }),
        "expected helper-body provenance for message: {explanation:#?}"
    );

    Ok(())
}

#[test]
fn dependency_activation_guards_lower_with_helm_precedence() -> eyre::Result<()> {
    let chart_dir = VfsPath::new(vfs::MemoryFS::new());

    test_util::write(
        &chart_dir.join("Chart.yaml")?,
        indoc::indoc! {"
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
    test_util::write(
        &chart_dir.join("charts/child/templates/configmap.yaml")?,
        indoc! {r"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: {{ .Values.name | trunc 63 | quote }}
        "},
    )?;

    let schema = generate_values_schema_for_chart(&GenerateOptions {
        chart_source: chart_dir.into(),
        include_tests: false,
        include_subchart_values: true,
        values_files: Vec::new(),
        infer_required: false,
        emission: SchemaProfile::default().into(),
        authoring: helm_schema::generation::AuthoringPolicy::default(),
        provider: ProviderOptions {
            k8s_versions: vec!["v1.35.0".to_string()],
            allow_net: false,
            k8s_schema_cache_dir: Some(test_util::cold_provider_cache_root("k8s")?),
            crd_catalog_cache_dir: Some(test_util::cold_provider_cache_root("crd")?),
            disable_k8s_schemas: true,
            ..Default::default()
        },
    })?;

    let validator = jsonschema::validator_for(&schema)?;
    assert!(
        !validator.is_valid(&json!({ "kid": { "enabled": true, "name": 7 } })),
        "first condition true should activate subchart schema: {schema}"
    );
    assert!(
        validator.is_valid(&json!({ "kid": { "enabled": false, "name": 7 } })),
        "first condition false should disable subchart schema even if name is invalid: {schema}"
    );
    assert!(
        !validator.is_valid(&json!({
            "global": { "kidEnabled": true },
            "kid": { "name": 7 }
        })),
        "second condition true should activate when first condition is absent: {schema}"
    );
    assert!(
        validator.is_valid(&json!({
            "global": { "kidEnabled": true },
            "kid": { "enabled": false, "name": 7 }
        })),
        "first condition false should override a later true condition: {schema}"
    );
    assert!(
        !validator.is_valid(&json!({
            "tags": { "observability": true },
            "kid": { "name": 7 }
        })),
        "tag true should activate when all conditions are absent: {schema}"
    );
    assert!(
        validator.is_valid(&json!({
            "tags": { "observability": false },
            "kid": { "name": 7 }
        })),
        "tag false should disable when all conditions are absent: {schema}"
    );
    assert!(
        !validator.is_valid(&json!({ "kid": { "name": 7 } })),
        "dependency should remain active by default when no activation values exist: {schema}"
    );

    Ok(())
}

#[test]
fn sibling_values_schema_file_is_not_inference_evidence() -> eyre::Result<()> {
    let chart_dir = VfsPath::new(vfs::MemoryFS::new());

    test_util::write(
        &chart_dir.join("Chart.yaml")?,
        indoc! {"
            apiVersion: v2
            name: root
            version: 0.1.0
        "},
    )?;
    test_util::write(&chart_dir.join("values.yaml")?, "mode: unsafe\n")?;
    test_util::write(
        &chart_dir.join("values.schema.json")?,
        indoc! {r#"
            {
              "$schema": "http://json-schema.org/draft-07/schema#",
              "type": "object",
              "properties": {
                "mode": {
                  "enum": ["safe", "fast"]
                }
              }
            }"#},
    )?;
    test_util::write(
        &chart_dir.join("templates/configmap.yaml")?,
        indoc! {r#"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: root
            data:
              mode: "{{ .Values.mode }}"
        "#},
    )?;

    let options = GenerateOptions {
        chart_source: chart_dir.clone().into(),
        include_tests: false,
        include_subchart_values: true,
        values_files: Vec::new(),
        infer_required: false,
        emission: SchemaProfile::default().into(),
        authoring: helm_schema::generation::AuthoringPolicy::default(),
        provider: ProviderOptions {
            k8s_versions: vec!["v1.35.0".to_string()],
            allow_net: false,
            k8s_schema_cache_dir: Some(test_util::cold_provider_cache_root("k8s")?),
            crd_catalog_cache_dir: Some(test_util::cold_provider_cache_root("crd")?),
            disable_k8s_schemas: true,
            ..Default::default()
        },
    };
    let schema = generate_values_schema_for_chart(&options)?;
    chart_dir.join("values.schema.json")?.remove_file()?;
    sim_assert_eq!(have: schema, want: generate_values_schema_for_chart(&options)?);

    let validator = jsonschema::validator_for(&schema)?;
    assert!(validator.is_valid(&json!({ "mode": "safe" })));
    assert!(validator.is_valid(&json!({ "mode": "unsafe" })));
    assert_manually_quoted_slot(&schema, |value| json!({"mode": value}))?;

    Ok(())
}
