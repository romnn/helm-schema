//! Values constraints projected from known Kubernetes object boundaries.

use color_eyre::eyre::{self, WrapErr as _};
use helm_schema::AnalysisSession;
use helm_schema::generation::{AuthoringPolicy, DeclaredTypes, GenerateOptions, SchemaProfile};
use helm_schema::provider::ProviderOptions;
use indoc::{formatdoc, indoc};
use serde_json::{Value, json};
use test_util::prelude::sim_assert_eq;
use vfs::{MemoryFS, VfsPath};

const POD: &str = indoc! {"
    apiVersion: v1
    kind: Pod
    metadata:
      name: closed-object
    spec:
      containers:
        - name: test
          image: example.invalid/test
"};

const POD_METADATA: &str = indoc! {"
    metadata:
      name: closed-object
"};

fn schema(template: &str, defaults: &Value) -> eyre::Result<Value> {
    let chart_dir = VfsPath::new(MemoryFS::new());
    test_util::write(
        &chart_dir.join("Chart.yaml")?,
        indoc! {"
            apiVersion: v2
            name: closed-object
            version: 0.1.0
        "},
    )?;
    test_util::write(&chart_dir.join("values.yaml")?, defaults.to_string())?;
    test_util::write(&chart_dir.join("templates/object.yaml")?, template)?;
    let bundle = test_util::workspace_testdata().join("provider-bundle");
    let session = AnalysisSession::new(GenerateOptions {
        chart_source: chart_dir.into(),
        include_tests: false,
        include_subchart_values: false,
        values_files: Vec::new(),
        infer_required: false,
        emission: SchemaProfile::Full.into(),
        authoring: AuthoringPolicy {
            declared_types: DeclaredTypes::Annotate,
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

fn verdicts(template: &str, defaults: &Value, cases: &[(Value, bool)]) -> eyre::Result<Vec<bool>> {
    let schema = schema(template, defaults)?;
    let validator = jsonschema::validator_for(&schema).wrap_err("compile generated schema")?;
    Ok(cases
        .iter()
        .map(|(values, _)| validator.is_valid(values))
        .collect())
}

#[test]
fn literal_unknown_member_rejects_only_the_active_branch() -> eyre::Result<()> {
    let template = formatdoc! {"
        {POD}{{{{- if .Values.emit }}}}
          dnsConfig:
            runAsUser: {{{{ .Values.v | quote }}}}
        {{{{- end }}}}
    "};
    let defaults = json!({"emit": false, "v": "x"});
    let cases = [
        (defaults.clone(), true),
        (json!({"emit": true, "v": "x"}), false),
    ];
    sim_assert_eq!(
        have: verdicts(&template, &defaults, &cases)?,
        want: cases.map(|(_, valid)| valid),
    );
    Ok(())
}

#[test]
fn yaml_map_splice_in_a_closed_object_rejects_extra_members() -> eyre::Result<()> {
    let template = formatdoc! {"
        {POD}{{{{- with .Values.dns }}}}
          dnsConfig: {{{{- toYaml . | nindent 4 }}}}
        {{{{- end }}}}
    "};
    let defaults = json!({"dns": {}});
    let cases = [
        (defaults.clone(), true),
        (json!({"dns": {"nameservers": ["1.1.1.1"]}}), true),
        (
            json!({"dns": {"nameservers": ["1.1.1.1"], "runAsUser": 1}}),
            false,
        ),
    ];
    sim_assert_eq!(
        have: verdicts(&template, &defaults, &cases)?,
        want: cases.map(|(_, valid)| valid),
    );
    Ok(())
}

#[test]
fn bare_key_rejects_undeclared_names_and_admits_other_yaml_spellings() -> eyre::Result<()> {
    let template = POD.replace(
        POD_METADATA,
        indoc! {"
            metadata:
              name: closed-object
              {{ .Values.k }}: x
        "},
    );
    let defaults = json!({"k": "namespace"});
    let cases = [
        (defaults.clone(), true),
        (json!({"k": "runAsUser"}), false),
        (json!({"k": "\"namespace\""}), true),
        (json!({"k": "namespace: x #"}), true),
    ];
    sim_assert_eq!(
        have: verdicts(&template, &defaults, &cases)?,
        want: cases.map(|(_, valid)| valid),
    );
    Ok(())
}

#[test]
fn quoted_key_rejects_undeclared_names() -> eyre::Result<()> {
    let template = POD.replace(
        POD_METADATA,
        indoc! {"
            metadata:
              name: closed-object
              {{ .Values.k | quote }}: x
        "},
    );
    let defaults = json!({"k": "namespace"});
    let cases = [
        (defaults.clone(), true),
        (json!({"k": "runAsUser"}), false),
        (json!({"k": "namespace: x #"}), false),
        (json!({"k": "namespace<no value>"}), true),
    ];
    sim_assert_eq!(
        have: verdicts(&template, &defaults, &cases)?,
        want: cases.map(|(_, valid)| valid),
    );
    Ok(())
}

#[test]
fn string_map_keys_remain_open() -> eyre::Result<()> {
    let template = POD.replace(
        POD_METADATA,
        indoc! {"
            metadata:
              name: closed-object
              labels:
                {{ .Values.k }}: {{ .Values.v | quote }}
              annotations:
                {{ .Values.k }}: {{ .Values.v | quote }}
        "},
    );
    let defaults = json!({"k": "first", "v": "x"});
    let cases = [
        (defaults.clone(), true),
        (json!({"k": "another-key", "v": "y"}), true),
    ];
    sim_assert_eq!(
        have: verdicts(&template, &defaults, &cases)?,
        want: cases.map(|(_, valid)| valid),
    );
    Ok(())
}

#[test]
fn resource_identity_from_values_is_judged_and_a_missing_crd_schema_abstains() -> eyre::Result<()> {
    let template = formatdoc! {"
        {POD}  dnsConfig:
            runAsUser: {{{{ .Values.v | quote }}}}
    "};
    let defaults = json!({"kind": "Pod", "apiVersion": "v1", "v": "x"});
    let unnamed = json!({"v": "y"});
    // Helm 4.3.3 renders all six files. Strict validation refuses the Pod that the defaults name and
    // has no schema for the others.
    for (template, defaults_are_valid) in [
        (
            template.replace("kind: Pod", "kind: {{ .Values.kind }}"),
            false,
        ),
        (
            template.replace("apiVersion: v1", "apiVersion: {{ .Values.apiVersion }}"),
            false,
        ),
        (
            template.replace(
                indoc! {"
                apiVersion: v1
                kind: Pod
            "},
                indoc! {"
                apiVersion: example.invalid/v1
                kind: MissingExample
            "},
            ),
            true,
        ),
    ] {
        let cases = [
            (defaults.clone(), defaults_are_valid),
            (unnamed.clone(), true),
        ];
        sim_assert_eq!(
            have: verdicts(&template, &defaults, &cases)?,
            want: cases.map(|(_, valid)| valid),
        );
    }
    Ok(())
}
