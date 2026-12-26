//! The caller authoring policy flows from `GenerateOptions` into generation
//! and into the policy annotation of both session emit paths.

use color_eyre::eyre;
use indoc::indoc;
use serde_json::json;
use vfs::VfsPath;

use test_util::prelude::sim_assert_eq;

use crate::generation::{AuthoringPolicy, DeclaredTypes, RootPolicy};
use crate::output::{
    EmitRequest, FetchPolicy, LoadBudget, OutputPipelineOptions, PolicyInputOptions,
    ReferencePolicy,
};

/// A custom kind with no resource schema: only the declared default types `replicas`.
const WIDGET: &str = indoc! {"
    apiVersion: example.com/v1
    kind: Widget
    metadata:
      name: lone
    spec:
      replicas: {{ .Values.replicas }}
"};

fn session(authoring: AuthoringPolicy) -> eyre::Result<crate::AnalysisSession> {
    session_over(
        &[
            ("Chart.yaml", "{apiVersion: v2, name: lone, version: 0.1.0}"),
            ("values.yaml", "replicas: 1\n"),
            ("templates/widget.yaml", WIDGET),
        ],
        authoring,
    )
}

fn session_over(
    files: &[(&str, &str)],
    authoring: AuthoringPolicy,
) -> eyre::Result<crate::AnalysisSession> {
    let chart_dir = VfsPath::new(vfs::MemoryFS::new());
    for (path, contents) in files {
        test_util::write(&chart_dir.join(path)?, contents)?;
    }
    Ok(crate::AnalysisSession::new(crate::GenerateOptions {
        chart_source: chart_dir.into(),
        include_tests: false,
        include_subchart_values: true,
        values_files: Vec::new(),
        infer_required: false,
        emission: crate::generation::SchemaProfile::default().into(),
        authoring,
        provider: crate::provider::ProviderOptions {
            disable_k8s_schemas: true,
            allow_net: false,
            ..Default::default()
        },
    }))
}

const REQUEST: EmitRequest = EmitRequest {
    reference_policy: ReferencePolicy::SelfContained,
    output: OutputPipelineOptions {
        strip_descriptions: false,
        minimize: false,
        definition_names: crate::output::DefinitionNames::Source,
    },
};

/// Red (declared-types): R3b does not enforce `--declared-types=assert` on `replicas` for an
/// unknown kind through either session emit path.
#[test]
fn both_emit_paths_record_the_policy_generation_used() -> eyre::Result<()> {
    let mut observed = Vec::new();
    for authoring in [
        AuthoringPolicy::default(),
        AuthoringPolicy {
            root: RootPolicy::Open,
            declared_types: DeclaredTypes::Annotate,
        },
    ] {
        let session = session(authoring)?;
        let emitted = session.emit(REQUEST)?;
        let with_paths = session.emit_with_policy_paths(
            &[],
            PolicyInputOptions {
                fetch_policy: FetchPolicy::input_assembly(false),
                load_budget: LoadBudget::default(),
            },
            REQUEST,
        )?;
        sim_assert_eq!(have: &emitted, want: &with_paths);
        let validator = jsonschema::validator_for(&emitted)?;
        observed.push((
            emitted["x-helm-schema-policy"]["authoring"].clone(),
            emitted.get("additionalProperties").cloned(),
            validator.is_valid(&json!({ "replicas": "three" })),
            validator.is_valid(&json!({ "unknown": true })),
        ));
    }
    sim_assert_eq!(
        have: observed,
        want: vec![
            (
                json!({"declared-types": "assert", "root": "closed"}),
                Some(json!(false)),
                false,
                false,
            ),
            (
                json!({"declared-types": "annotate", "root": "open"}),
                None,
                true,
                true,
            ),
        ]
    );
    Ok(())
}

/// Helm hands a dependency every key of its section, read or not, so nothing says what an unread
/// one may hold. The type of a default counts where the value is printed.
#[test]
fn a_default_types_no_key_of_a_dependency_that_nobody_reads() -> eyre::Result<()> {
    let session = session_over(
        &[
            ("Chart.yaml", "{apiVersion: v2, name: lone, version: 0.1.0}"),
            ("values.yaml", "child: {parents: a}\n"),
            (
                "charts/child/Chart.yaml",
                "{apiVersion: v2, name: child, version: 0.1.0}",
            ),
            (
                "charts/child/values.yaml",
                "{replicas: 1, unread: 1, table: {entry: 1}}\n",
            ),
            (
                "charts/child/templates/text.yaml",
                indoc! {"
                    apiVersion: v1
                    kind: ConfigMap
                    metadata:
                      name: lone
                    data:
                      text: |
                        replicas={{ .Values.replicas }}
                "},
            ),
        ],
        AuthoringPolicy::default(),
    )?;
    let validator = jsonschema::validator_for(&session.emit(REQUEST)?)?;
    let verdicts = [
        json!({"parents": 1}),
        json!({"unread": "a"}),
        json!({"table": 1}),
        json!({"table": {"entry": "a"}}),
        json!({"replicas": "a"}),
    ]
    .map(|child| validator.is_valid(&json!({ "child": child })));
    sim_assert_eq!(have: verdicts, want: [true, true, true, true, false]);
    Ok(())
}
