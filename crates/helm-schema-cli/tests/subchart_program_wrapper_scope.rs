//! A dependency installs its rewritten values before rendering its `ConfigMap`.
//! Its parent keeps its own values and authoring policy.

use color_eyre::eyre::{self, WrapErr as _};
use helm_schema::AnalysisSession;
use helm_schema_cli::{GenerateOptions, ProviderOptions, SchemaProfile};
use indoc::indoc;
use test_util::prelude::sim_assert_eq;
use test_util::scratch::ScratchDir;
use vfs::VfsPath;

const ROOT_CHART_YAML: &str = indoc! {"
    apiVersion: v2
    name: app
    version: 0.1.0
    dependencies:
      - name: sub
        version: 0.1.0
"};

const ROOT_VALUES_YAML: &str = indoc! {r#"
    port: "4222"
"#};

const ROOT_TEMPLATE: &str = indoc! {"
    apiVersion: v1
    kind: ConfigMap
    metadata:
      name: app
    data:
      port: {{ tpl .Values.port . | quote }}
      {{- with .Values.overlayOnly }}
      overlay: {{ . | quote }}
      {{- end }}
"};

const SUB_CHART_YAML: &str = indoc! {"
    apiVersion: v2
    name: sub
    version: 0.1.0
"};

const SUB_VALUES_YAML: &str = indoc! {r#"
    port: "4222"
"#};

const SUB_ENGINE_HELPERS: &str = indoc! {r#"
    {{- define "sub.tplValues" -}}
    {{- $doc := .doc -}}
    {{- if and (eq (kindOf $doc) "map") (eq (len $doc) 1) (hasKey $doc "$tplYaml") -}}
    {{- tpl (get $doc "$tplYaml") .ctx -}}
    {{- else -}}
    {{- tpl $doc .ctx -}}
    {{- end -}}
    {{- end -}}
"#};

const SUB_TEMPLATE: &str = indoc! {r#"
    {{- $port := include "sub.tplValues" (dict "doc" .Values.port "ctx" $) }}
    {{- $_ := set . "Values" (dict "port" $port) }}
    apiVersion: v1
    kind: ConfigMap
    metadata:
      name: sub
    data:
      port: {{ tpl .Values.port . | quote }}
"#};

#[test]
fn subchart_wrapper_engine_scopes_to_its_values_prefix() -> eyre::Result<()> {
    let _guard = test_util::builder().with_tracing(false).build()?;

    let chart_dir = VfsPath::new(vfs::MemoryFS::new());
    test_util::write(&chart_dir.join("Chart.yaml")?, ROOT_CHART_YAML)?;
    test_util::write(&chart_dir.join("values.yaml")?, ROOT_VALUES_YAML)?;
    test_util::write(&chart_dir.join("templates/cm.yaml")?, ROOT_TEMPLATE)?;
    test_util::write(&chart_dir.join("charts/sub/Chart.yaml")?, SUB_CHART_YAML)?;
    test_util::write(&chart_dir.join("charts/sub/values.yaml")?, SUB_VALUES_YAML)?;
    test_util::write(
        &chart_dir.join("charts/sub/templates/_helpers.tpl")?,
        SUB_ENGINE_HELPERS,
    )?;
    test_util::write(
        &chart_dir.join("charts/sub/templates/cm.yaml")?,
        SUB_TEMPLATE,
    )?;

    let scratch = ScratchDir::new("parent-values-overlay")?;
    let overlay = scratch.path().join("overlay.yaml");
    std::fs::write(&overlay, "overlayOnly: present")?;
    let opts = GenerateOptions {
        chart_source: chart_dir.into(),
        include_tests: false,
        include_subchart_values: true,
        values_files: vec![overlay],
        infer_required: false,
        emission: SchemaProfile::default().into(),
        authoring: helm_schema::generation::AuthoringPolicy {
            root: helm_schema::generation::RootPolicy::Closed,
            ..Default::default()
        },
        provider: ProviderOptions {
            k8s_versions: vec!["v1.29.0".to_string()],
            k8s_schema_cache_dir: None,
            allow_net: false,
            crd_catalog_cache_dir: Some(test_util::cold_provider_cache_root("crd")?),
            disable_k8s_schemas: true,
            crd_override_dir: None,
            ..Default::default()
        },
    };

    let schema = AnalysisSession::new(opts)
        .generated_schema()
        .map(|generated| generated.schema)
        .map_err(eyre::Report::from)
        .wrap_err("generate schema")?;

    let validator = jsonschema::validator_for(&schema)
        .map_err(|error| eyre::eyre!("compile composed schema: {error}"))?;
    for (instance, want) in [
        (
            serde_json::json!({ "port": "1", "sub": { "port": { "$tplYaml": "{{ add 1 2 }}" } } }),
            true,
        ),
        (
            serde_json::json!({ "port": { "$tplYaml": "{{ add 1 2 }}" }, "sub": { "port": "1" } }),
            false,
        ),
        (
            serde_json::json!({ "port": "1", "sub": { "port": { "$tplYaml": true } } }),
            false,
        ),
        (
            serde_json::json!({ "port": "1", "sub": { "port": "1" } }),
            true,
        ),
        (serde_json::json!({ "$tplYaml": "port: '1'" }), false),
        (
            serde_json::json!({ "port": "1", "sub": { "port": "1" }, "overlayOnly": "present" }),
            true,
        ),
        (
            serde_json::json!({ "port": "4222", "sub": { "port": "4222" }, "$tplYaml": "port: '1'" }),
            false,
        ),
    ] {
        sim_assert_eq!(have: validator.is_valid(&instance), want: want, "values={instance}");
    }

    Ok(())
}
