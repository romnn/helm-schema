//! The documents `helm lint` validates are further must-accept documents.
//!
//! `helm template` validates the coalesced values document, but `helm lint`
//! validates the root chart's `values.yaml` coalesced with the user's
//! override files only, never with dependency defaults (Helm v4.2.3
//! `pkg/chart/v2/lint/rules/values.go:62-68`). A constraint derived from a
//! key only a dependency declares therefore rejects a lint document while
//! the coalesced defaults satisfy it, and it is withdrawn.
//!
//! Every verdict below is adjudicated against Helm v4.2.3 with
//! `--kube-version 1.29.0`.

use color_eyre::eyre::{self, WrapErr as _};
use helm_schema::AnalysisSession;
use helm_schema::generation::{LintDocument, LintOutcome, LintWithdrawal, ValuesPath};
use helm_schema_cli::{GenerateOptions, ProviderOptions, SchemaProfile};
use indoc::indoc;
use test_util::prelude::sim_assert_eq;
use vfs::VfsPath;

fn generate(chart_dir: VfsPath) -> eyre::Result<(serde_json::Value, Vec<LintWithdrawal>)> {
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
    AnalysisSession::new(opts)
        .generated_schema()
        .map(|generated| (generated.schema, generated.emission_report.lint_withdrawals))
        .map_err(eyre::Report::from)
        .wrap_err("generate schema")
}

/// The subchart's template dereferences `grp`, which only its own defaults
/// supply, under the `flag` gate.
const GATED_GRP_TEMPLATE: &str = indoc! {r"
    {{- if .Values.flag }}
    apiVersion: v1
    kind: ConfigMap
    metadata:
      name: kid-cm
    data:
      v: {{ .Values.grp.enabled | quote }}
    {{- end }}
"};

/// A root chart with one dependency `kid`.
fn write_lint_root_chart(
    chart_dir: &VfsPath,
    root_values: &str,
    kid_values: &str,
    kid_template: &str,
) -> eyre::Result<()> {
    for (path, contents) in [
        (
            "Chart.yaml",
            indoc! {"
                apiVersion: v2
                name: lintroot
                version: 0.1.0
                dependencies:
                  - name: kid
                    version: 0.1.0
            "},
        ),
        ("values.yaml", root_values),
        (
            "charts/kid/Chart.yaml",
            indoc! {"
                apiVersion: v2
                name: kid
                version: 0.1.0
            "},
        ),
        ("charts/kid/values.yaml", kid_values),
        ("charts/kid/templates/cm.yaml", kid_template),
    ] {
        test_util::write(&chart_dir.join(path)?, contents)?;
    }
    Ok(())
}

const KID_FLAG_ON_VALUES: &str = indoc! {"
    flag: true
    grp:
      enabled: true
"};

/// The schema both root `kid.flag` defaults produce.
fn expected_lint_root_schema() -> serde_json::Value {
    serde_json::json!({
        "definitions": {
            "t": {
                "anyOf": [
                    { "const": true },
                    { "not": { "const": 0 }, "type": "number" },
                    { "minLength": 1, "type": "string" },
                    { "minItems": 1, "type": "array" },
                    { "minProperties": 1, "type": "object" },
                ],
            },
        },
        "$schema": "http://json-schema.org/draft-07/schema#",
        "additionalProperties": false,
        "allOf": [
            {
                "if": {
                    "properties": {
                        "kid": {
                            "properties": { "flag": { "$ref": "#/definitions/t" } },
                            "required": ["flag"],
                            "type": "object",
                        },
                    },
                    "required": ["kid"],
                    "type": "object",
                },
                // The arm that made a missing `grp` abort under the gate is
                // withdrawn; only the present-`grp` typing remains.
                "then": {
                    "if": {
                        "properties": { "kid": { "not": { "enum": [null] } } },
                        "required": ["kid"],
                        "type": "object",
                    },
                    "then": {
                        "additionalProperties": {},
                        "properties": {
                            "kid": {
                                "additionalProperties": {},
                                "properties": { "grp": { "type": "object" } },
                            },
                        },
                    },
                },
            },
        ],
        "properties": {
            "global": {},
            "kid": {
                "additionalProperties": {},
                "properties": {
                    "flag": {},
                    "global": {},
                    "grp": {
                        "additionalProperties": {},
                        "properties": { "enabled": {} },
                    },
                },
                "type": "object",
            },
        },
        "type": "object",
    })
}

#[test]
fn a_dependency_default_missing_from_the_root_values_stays_accepted() -> eyre::Result<()> {
    let chart_dir = VfsPath::new(vfs::MemoryFS::new());
    write_lint_root_chart(
        &chart_dir,
        indoc! {"
            kid:
              flag: true
        "},
        KID_FLAG_ON_VALUES,
        GATED_GRP_TEMPLATE,
    )?;
    let (schema, withdrawals) = generate(chart_dir)?;
    sim_assert_eq!(have: withdrawals, want: vec![
        LintWithdrawal {
            anchor: ValuesPath::default(),
            document: LintDocument::Floor,
            deciding_paths: vec![ValuesPath::parse("kid")],
            outcome: LintOutcome::Conditioned,
        },
        LintWithdrawal {
            anchor: ValuesPath::parse("kid"),
            document: LintDocument::Root,
            deciding_paths: vec![ValuesPath::parse("kid.grp")],
            outcome: LintOutcome::Withdrawn,
        },
    ]);

    sim_assert_eq!(have: schema, want: expected_lint_root_schema());

    let validator = jsonschema::validator_for(&schema)?;
    assert!(
        validator.is_valid(&serde_json::json!({ "kid": { "flag": true } })),
        "`helm lint` validates the root values.yaml as written and passes"
    );
    assert!(
        validator.is_valid(&serde_json::json!({
            "kid": { "flag": true, "global": {}, "grp": { "enabled": true } },
        })),
        "`helm template` renders the coalesced defaults"
    );
    assert!(validator.is_valid(&serde_json::json!({
        "kid": { "flag": "enabled", "global": {}, "grp": { "enabled": true } },
    })));
    // The recorded precision cost: `--set kid.grp=null` aborts in Helm with
    // `{"kid":{"flag":true,"global":{}}}`, a document a schema cannot tell
    // apart from the lint document by the `grp` key alone.
    assert!(
        validator.is_valid(&serde_json::json!({ "kid": { "flag": true, "global": {} } })),
        "the withdrawn arm no longer rejects a deleted `grp`"
    );
    Ok(())
}

/// `helm lint -f` validates the root values.yaml coalesced with the user's
/// file, never with dependency defaults (Helm v4.2.3
/// `pkg/chart/v2/lint/rules/values.go:62-68`). Enabling `kid.flag` by
/// override therefore lints a document without `kid.grp`, which
/// `helm template` renders because the subchart default supplies `grp`.
#[test]
fn an_override_that_activates_a_dependency_guard_still_lints() -> eyre::Result<()> {
    let chart_dir = VfsPath::new(vfs::MemoryFS::new());
    write_lint_root_chart(
        &chart_dir,
        indoc! {"
            kid:
              flag: false
        "},
        KID_FLAG_ON_VALUES,
        GATED_GRP_TEMPLATE,
    )?;
    let (schema, _) = generate(chart_dir)?;
    sim_assert_eq!(have: schema, want: expected_lint_root_schema());

    let validator = jsonschema::validator_for(&schema)?;
    assert!(
        validator.is_valid(&serde_json::json!({ "kid": { "flag": true } })),
        "`helm lint -f` with `kid.flag: true` validates this document and passes"
    );
    assert!(
        validator.is_valid(&serde_json::json!({
            "kid": { "flag": true, "global": {}, "grp": { "enabled": true } },
        })),
        "`helm template` renders the coalesced document"
    );
    Ok(())
}

/// The switch itself can be one only the dependency declares: the root sets
/// nothing under `kid`, so `helm lint -f` with `kid.flag: true` validates
/// `{kid: {flag: true}}`, still without `kid.grp`, and passes.
#[test]
fn an_override_that_activates_a_dependency_only_guard_still_lints() -> eyre::Result<()> {
    let chart_dir = VfsPath::new(vfs::MemoryFS::new());
    write_lint_root_chart(
        &chart_dir,
        "kid: {}\n",
        indoc! {"
            flag: false
            grp:
              enabled: true
        "},
        GATED_GRP_TEMPLATE,
    )?;
    let (schema, withdrawals) = generate(chart_dir)?;
    sim_assert_eq!(have: schema, want: expected_lint_root_schema());
    sim_assert_eq!(have: withdrawals, want: vec![
        LintWithdrawal {
            anchor: ValuesPath::default(),
            document: LintDocument::Floor,
            deciding_paths: vec![ValuesPath::parse("kid")],
            outcome: LintOutcome::Conditioned,
        },
        LintWithdrawal {
            anchor: ValuesPath::parse("kid"),
            document: LintDocument::Floor,
            deciding_paths: vec![ValuesPath::parse("kid.grp")],
            outcome: LintOutcome::Withdrawn,
        },
    ]);

    let validator = jsonschema::validator_for(&schema)?;
    assert!(
        validator.is_valid(&serde_json::json!({ "kid": { "flag": true } })),
        "`helm lint -f` with `kid.flag: true` validates this document and passes"
    );
    assert!(
        validator.is_valid(&serde_json::json!({
            "kid": { "flag": true, "global": {}, "grp": { "enabled": true } },
        })),
        "`helm template` renders the coalesced document"
    );
    Ok(())
}

/// An empty root `values.yaml` is an empty table to Helm, not a missing
/// document: `helm lint` validates `{}` against the schema, while
/// `helm template` renders the subchart's own `grp`.
#[test]
fn an_empty_root_values_file_is_still_a_lint_document() -> eyre::Result<()> {
    let chart_dir = VfsPath::new(vfs::MemoryFS::new());
    write_lint_root_chart(
        &chart_dir,
        "# every value comes from the dependency\n",
        indoc! {"
            grp:
              enabled: true
        "},
        indoc! {r"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: kid-cm
            data:
              v: {{ .Values.grp.enabled | quote }}
        "},
    )?;
    let (schema, withdrawals) = generate(chart_dir)?;
    let expected_withdrawal = LintWithdrawal {
        anchor: ValuesPath::parse("kid"),
        document: LintDocument::Floor,
        deciding_paths: vec![ValuesPath::parse("kid.grp")],
        outcome: LintOutcome::Withdrawn,
    };
    assert!(
        withdrawals.contains(&expected_withdrawal),
        "expected Floor withdrawal of kid.grp at anchor kid; got {withdrawals:#?}"
    );
    assert!(
        withdrawals.iter().all(|withdrawal| {
            withdrawal.document == LintDocument::Floor
                && withdrawal.deciding_paths == vec![ValuesPath::parse("kid.grp")]
                && withdrawal.outcome == LintOutcome::Withdrawn
        }),
        "every withdrawal must be a Floor withdrawal of kid.grp; got {withdrawals:#?}"
    );
    let validator = jsonschema::validator_for(&schema)?;
    assert!(
        validator.is_valid(&serde_json::json!({})),
        "`helm lint` validates the empty root values and passes"
    );
    assert!(
        validator.is_valid(&serde_json::json!({ "global": 1 })),
        "untyped root `global` stays open"
    );
    assert!(
        validator.is_valid(&serde_json::json!({ "kid": {} })),
        "`helm lint -f` with an empty `kid` table validates it without `grp` and passes"
    );
    assert!(
        validator.is_valid(&serde_json::json!({ "kid": { "extra": 1 } })),
        "dependency `kid` mapping allows additional keys"
    );
    assert!(
        validator.is_valid(&serde_json::json!({
            "kid": { "global": {}, "grp": { "enabled": true, "extra": 1 } },
        })),
        "`helm template` renders the coalesced defaults with open `grp` members"
    );
    assert!(
        !validator.is_valid(&serde_json::json!({
            "kid": { "global": {}, "grp": "a" },
        })),
        "`helm template` aborts on a member of a text"
    );
    assert!(
        !validator.is_valid(&serde_json::json!({
            "kid": "a",
        })),
        "non-object dependency root aborts dependency coalescing"
    );
    assert!(
        !validator.is_valid(&serde_json::json!({
            "unknownRootKey": 1,
        })),
        "closed root rejects unknown keys"
    );
    Ok(())
}

/// The subchart aborts unless `mode` is `auto` or `all`; only its own
/// defaults supply `mode`, so `helm lint` validates `kid` without it and the
/// clause is conditioned on `mode` being present instead of withdrawn.
const MODE_TEMPLATE: &str = indoc! {r#"
    {{- if and (ne .Values.mode "auto") (ne .Values.mode "all") }}
    {{- fail "mode must be auto or all" }}
    {{- end }}
    apiVersion: v1
    kind: ConfigMap
    metadata:
      name: kid-cm
    data:
      mode: {{ .Values.mode | quote }}
"#};

/// `helm lint` passes the root values and `helm template` renders the
/// defaults, while `--set kid.mode=bogus` aborts: the value check must
/// survive the lint gate (Helm v4.2.3).
#[test]
fn a_dependency_value_check_survives_the_lint_gate() -> eyre::Result<()> {
    use serde_json::json;

    let chart_dir = VfsPath::new(vfs::MemoryFS::new());
    write_lint_root_chart(&chart_dir, "kid: {}\n", "mode: auto\n", MODE_TEMPLATE)?;
    let (schema, withdrawals) = generate(chart_dir)?;
    sim_assert_eq!(have: withdrawals, want: vec![
        LintWithdrawal {
            anchor: ValuesPath::parse("kid"),
            document: LintDocument::Root,
            deciding_paths: vec![ValuesPath::parse("kid.mode")],
            outcome: LintOutcome::Conditioned,
        },
        LintWithdrawal {
            anchor: ValuesPath::parse(""),
            document: LintDocument::Floor,
            deciding_paths: vec![ValuesPath::parse("kid")],
            outcome: LintOutcome::Withdrawn,
        },
        LintWithdrawal {
            anchor: ValuesPath::parse(""),
            document: LintDocument::Floor,
            deciding_paths: vec![ValuesPath::parse("kid.mode")],
            outcome: LintOutcome::Conditioned,
        },
    ]);

    let validator = jsonschema::validator_for(&schema)?;
    assert!(
        validator.is_valid(&json!({"kid": {}})),
        "`helm lint` passes"
    );
    assert!(
        validator.is_valid(&json!({"kid": {"mode": null}})),
        "`helm lint` also validates an explicit null mode"
    );
    for (mode, accepted) in [
        (json!("auto"), true),
        (json!("all"), true),
        (json!("bogus"), false),
        (json!(""), false),
        (json!(1), false),
    ] {
        let values = json!({"kid": {"global": {}, "mode": mode}});
        sim_assert_eq!(have: validator.is_valid(&values), want: accepted, "{values}");
    }
    Ok(())
}

/// A direct provider hole types the value after coalescing, while lint also sees
/// the parent's partial override without the dependency's defaults. A null-deleted
/// value renders an empty field, which the Pod destination accepts.
#[test]
fn unconditional_dependency_defaults_do_not_require_raw_parent_members() -> eyre::Result<()> {
    let chart_dir = VfsPath::new(vfs::MemoryFS::new());
    write_lint_root_chart(
        &chart_dir,
        indoc! {"
            kid:
              flag: true
        "},
        indoc! {"
            flag: true
            enableServiceLinks: false
        "},
        indoc! {"
            apiVersion: v1
            kind: Pod
            metadata:
              name: kid
            spec:
              enableServiceLinks: {{ .Values.enableServiceLinks }}
              containers:
                - name: kid
                  image: busybox:1.37
        "},
    )?;
    let schema = generate_provider_schema(chart_dir)?;
    let validator = jsonschema::validator_for(&schema)?;
    assert!(validator.is_valid(&serde_json::json!({"kid": {"flag": true}})));
    assert!(validator.is_valid(&serde_json::json!({
        "kid": {"flag": true, "enableServiceLinks": false, "global": {}}
    })));
    // Helm 4.2.3 with strict Kubernetes v1.29: a null child value null-deletes the default and
    // an empty string overrides it; both render an empty `enableServiceLinks:` (null), which the
    // Pod schema accepts
    // (transfer/helm-receipts/testfix/unconditional_dependency_defaults_do_not_require_raw_parent_members/raw0.txt, raw4.txt).
    for (value, accepted) in [
        (serde_json::json!(null), true),
        (serde_json::json!(true), true),
        (serde_json::json!(false), true),
        (serde_json::json!(0), false),
        (serde_json::json!(""), true),
        (serde_json::json!("false"), true),
        (serde_json::json!("invalid"), false),
        (serde_json::json!([]), false),
        (serde_json::json!({}), false),
    ] {
        let instance = serde_json::json!({
            "kid": {"flag": true, "enableServiceLinks": value}
        });
        sim_assert_eq!(
            have: validator.is_valid(&instance),
            want: accepted,
            "raw values {instance}"
        );
    }
    assert_dependency_render_verdicts(&validator);
    Ok(())
}

fn assert_dependency_render_verdicts(validator: &jsonschema::Validator) {
    let verdicts = [
        (
            indoc! {r"
                true
                  hostNetwork: true"},
            true,
        ),
        (
            indoc! {r"
                true
                # c"},
            true,
        ),
        (
            indoc! {r"
                yes
                  hostIPC: true"},
            true,
        ),
        (
            indoc! {r"
                Yes
                  hostPID: false"},
            true,
        ),
        (
            indoc! {r"
                true
                  x: y"},
            false,
        ),
        (
            indoc! {r"

                true"},
            false,
        ),
        // Helm 4.2.3 renders a Pod repeating `enableServiceLinks`, which `kubeconform -strict` and
        // Kubernetes API server strict field validation reject as a duplicate key on both `-f` and
        // `--set` (transfer/helm-receipts/tests-honest/synthetics.tsv).
        (
            indoc! {r"
                false
                  enableServiceLinks: true"},
            false,
        ),
        (
            indoc! {r#"
                true
                  hostNetwork: "x""#},
            false,
        ),
    ]
    // Red: the schema accepts any text with a line break at `enableServiceLinks`, so also the three
    // that Helm or Kubernetes rejects here. It does not judge the lines such a text adds.
    .map(|(value, accepted)| {
        let instance = serde_json::json!({
            "global": {},
            "kid": {"flag": true, "enableServiceLinks": value, "global": {}}
        });
        (value, accepted, validator.is_valid(&instance))
    });
    sim_assert_eq!(
        have: verdicts.map(|(value, _, actual)| (value, actual)),
        want: verdicts.map(|(value, expected, _)| (value, expected)),
        "Helm 4.2.3 and strict Kubernetes verdicts for the coalesced child values"
    );
}

fn generate_provider_schema(chart_dir: VfsPath) -> eyre::Result<serde_json::Value> {
    Ok(AnalysisSession::new(GenerateOptions {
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
            k8s_schema_cache_dir: Some(
                test_util::workspace_testdata()
                    .join("provider-bundle/kubernetes-json-schema-cache"),
            ),
            crd_catalog_cache_dir: Some(test_util::cold_provider_cache_root("crd")?),
            ..Default::default()
        },
    })
    .generated_schema()?
    .schema)
}

fn missing_webhook_condition() -> serde_json::Value {
    serde_json::json!({
        "allOf": [
            {"type": "object"},
            {"anyOf": [
                {"not": {
                    "properties": {"webhook": {}},
                    "required": ["webhook"],
                    "type": "object"
                }},
                {
                    "properties": {"webhook": {"enum": [null]}},
                    "required": ["webhook"],
                    "type": "object"
                }
            ]}
        ]
    })
}

/// The root declares the dependency's member host `kid.webhook`; only the dependency supplies
/// the member the template dereferences. `--set kid.webhook=null` deletes the host and aborts
/// with a nil pointer, while `helm lint --with-subcharts` passes the defaults and `kid: null`
/// renders, because Helm recreates the dependency root (Helm 4.2.3,
/// `transfer/abortfa-receipts/d2-minimal`). The clause is anchored at the dependency root,
/// where it is judged only on a supplied table, so it needs no root-presence condition.
#[test]
fn a_root_declared_dependency_host_keeps_its_nil_host_abort() -> eyre::Result<()> {
    let chart_dir = VfsPath::new(vfs::MemoryFS::new());
    write_lint_root_chart(
        &chart_dir,
        indoc! {"
            kid:
              webhook:
                flag: true
        "},
        indoc! {"
            webhook:
              flag: true
              enableServiceLinks: false
        "},
        indoc! {"
            apiVersion: v1
            kind: ConfigMap
            metadata:
              name: kid
            data:
              a: {{ .Values.webhook.enableServiceLinks | quote }}
        "},
    )?;
    let (schema, withdrawals) = generate(chart_dir)?;
    sim_assert_eq!(
        have: schema.clone(),
        want: serde_json::json!({
            "$schema": "http://json-schema.org/draft-07/schema#",
            "additionalProperties": false,
            "properties": {
                "global": {},
                "kid": {
                    "additionalProperties": {},
                    "allOf": [{"if": missing_webhook_condition(), "then": false}],
                    "properties": {
                        "global": {},
                        // No template reads `flag`, so Helm takes any value there.
                        "webhook": {
                            "properties": {
                                "enableServiceLinks": {},
                                "flag": {}
                            },
                            "type": "object"
                        }
                    },
                    "type": "object"
                }
            },
            "type": "object"
        })
    );
    // Only the root companion for a missing `kid` is withdrawn: Helm recreates a missing or
    // null dependency root from its defaults, so `kid: null` renders.
    sim_assert_eq!(have: withdrawals, want: vec![LintWithdrawal {
        anchor: ValuesPath::parse(""),
        document: LintDocument::Floor,
        deciding_paths: vec![ValuesPath::parse("kid")],
        outcome: LintOutcome::Withdrawn,
    }]);
    let validator = jsonschema::validator_for(&schema)?;
    for (values, helm_accepts) in [
        // `helm lint --with-subcharts` validates the root values as written.
        (
            serde_json::json!({"kid": {"webhook": {"flag": true}}}),
            true,
        ),
        (
            serde_json::json!({"kid": {"webhook": {"flag": "text"}}}),
            true,
        ),
        // The coalesced defaults, also what `kid: null` renders with.
        (
            serde_json::json!({"kid": {"global": {}, "webhook": {"enableServiceLinks": false, "flag": true}}}),
            true,
        ),
        (
            serde_json::json!({"kid": {"global": {}, "webhook": {}}}),
            true,
        ),
        (
            serde_json::json!({"kid": {"global": {}, "webhook": {"enableServiceLinks": "x", "flag": true}}}),
            true,
        ),
        // `--set kid.webhook=null`: nil pointer evaluating interface {}.enableServiceLinks.
        (serde_json::json!({"kid": {"global": {}}}), false),
        (
            serde_json::json!({"kid": {"global": {}, "webhook": "x"}}),
            false,
        ),
        (
            serde_json::json!({"kid": {"global": {}, "webhook": [1]}}),
            false,
        ),
        (
            serde_json::json!({"kid": {"global": {}, "webhook": true}}),
            false,
        ),
    ] {
        sim_assert_eq!(have: validator.is_valid(&values), want: helm_accepts, "{values}");
    }
    Ok(())
}

/// Independent main and webhook defaults must each survive a partial umbrella override;
/// each field is typed by its own Pod, which also accepts a null-deleted (empty) value.
#[test]
fn webhook_defaults_keep_independent_lint_presence_guards() -> eyre::Result<()> {
    let chart_dir = VfsPath::new(vfs::MemoryFS::new());
    write_lint_root_chart(
        &chart_dir,
        indoc! {"
            kid:
              flag: true
              webhook:
                flag: true
        "},
        indoc! {"
            flag: true
            enableServiceLinks: false
            webhook:
              flag: true
              enableServiceLinks: false
        "},
        indoc! {"
            apiVersion: v1
            kind: Pod
            metadata:
              name: kid
            spec:
              enableServiceLinks: {{ .Values.enableServiceLinks }}
              containers:
                - name: kid
                  image: busybox:1.37
            ---
            apiVersion: v1
            kind: Pod
            metadata:
              name: kid-webhook
            spec:
              enableServiceLinks: {{ .Values.webhook.enableServiceLinks }}
              containers:
                - name: kid
                  image: busybox:1.37
        "},
    )?;
    let schema = generate_provider_schema(chart_dir)?;
    let validator = jsonschema::validator_for(&schema)?;
    // A deleted `kid.webhook` host leaves the webhook Pod's read on nil, and Helm 4.2.3 aborts
    // with a nil pointer (transfer/helm-receipts/testfix/webhook_defaults_keep_independent_lint_presence_guards/webhook-deleted.txt).
    sim_assert_eq!(
        have: validator.is_valid(&serde_json::json!({"kid": {"flag": true}})),
        want: false,
        "a coalesced document without the webhook host aborts rendering"
    );
    // Helm 4.2.3 with strict Kubernetes v1.29: a null child value null-deletes the default and
    // renders `enableServiceLinks:` (null), which the Pod schema accepts on either Pod
    // (transfer/helm-receipts/testfix/webhook_defaults_keep_independent_lint_presence_guards/main3.txt,
    // webhook3.txt, both-null.txt).
    let states = [
        (None, true),
        (Some(serde_json::json!(false)), true),
        (Some(serde_json::json!(true)), true),
        (Some(serde_json::json!(null)), true),
        (Some(serde_json::json!(0)), false),
        (Some(serde_json::json!("invalid")), false),
        (Some(serde_json::json!([])), false),
        (Some(serde_json::json!({})), false),
    ];
    for (main, main_valid) in &states {
        for (webhook, webhook_valid) in &states {
            let mut values = serde_json::json!({"kid": {"flag": true, "webhook": {"flag": true}}});
            if let Some(main) = main {
                values["kid"]["enableServiceLinks"] = main.clone();
            }
            if let Some(webhook) = webhook {
                values["kid"]["webhook"]["enableServiceLinks"] = webhook.clone();
            }
            sim_assert_eq!(
                have: validator.is_valid(&values),
                want: *main_valid && *webhook_valid,
                "{values}"
            );
        }
    }
    Ok(())
}

/// The subchart aborts unless its piped `int` reading of `cpuCount` is at
/// least 1 (openebs's mayastor `gt 1 (.Values.io_engine.cpuCount | int)`),
/// and only its own defaults supply `cpuCount`. A missing key reads nil and
/// coerces to 0, inside the abort region, so the lint document `{kid: {}}` holds
/// the guard and the clause is conditioned on `kid.cpuCount` being present
/// instead of rejecting the root values `helm lint` validates.
const CPU_COUNT_TEMPLATE: &str = indoc! {r#"
    {{- if gt 1 (.Values.cpuCount | int) }}
    {{- fail "cpuCount must be at least 1" }}
    {{- end }}
    apiVersion: v1
    kind: ConfigMap
    metadata:
      name: kid-cm
    data:
      cpus: {{ .Values.cpuCount | quote }}
"#};

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "the full expected schema and its Helm-adjudicated lint and render verdicts read as one fixture"
)]
fn a_dependency_numeric_abort_guard_reads_an_absent_value_as_zero() -> eyre::Result<()> {
    let chart_dir = VfsPath::new(vfs::MemoryFS::new());
    write_lint_root_chart(
        &chart_dir,
        "# every value comes from the dependency\n",
        "cpuCount: \"2\"\n",
        CPU_COUNT_TEMPLATE,
    )?;
    let (schema, _) = generate(chart_dir)?;
    sim_assert_eq!(
        have: schema.clone(),
        want: serde_json::json!({
            "$schema": "http://json-schema.org/draft-07/schema#",
            "additionalProperties": false,
            "definitions": {
                "helm-condition-1": {
                    "else": false,
                    "if": {
                        "properties": {
                            "cpuCount": {
                                "$ref": "#/definitions/helm-value-pattern-0"
                            }
                        },
                        "required": [
                            "cpuCount"
                        ],
                        "type": "object"
                    },
                    "then": true
                },
                "helm-condition-2": {
                    "else": {
                        "$ref": "#/definitions/helm-condition-1"
                    },
                    "if": {
                        "properties": {
                            "cpuCount": {
                                "type": "object"
                            }
                        },
                        "required": [
                            "cpuCount"
                        ],
                        "type": "object"
                    },
                    "then": true
                },
                "helm-value-pattern-0": {
                    "maximum": 0,
                    "minimum": -9_007_199_254_740_991_i64,
                    "type": "integer"
                },
                "helm-condition-3": {
                    "else": {
                        "$ref": "#/definitions/helm-condition-2"
                    },
                    "if": {
                        "properties": {
                            "cpuCount": {
                                "type": "array"
                            }
                        },
                        "required": [
                            "cpuCount"
                        ],
                        "type": "object"
                    },
                    "then": true
                },
                "helm-condition-4": {
                    "else": {
                        "$ref": "#/definitions/helm-condition-3"
                    },
                    "if": {
                        "properties": {
                            "cpuCount": {
                                "enum": [
                                    true
                                ]
                            }
                        },
                        "required": [
                            "cpuCount"
                        ],
                        "type": "object"
                    },
                    "then": {
                        "$ref": "#/definitions/helm-condition-1"
                    }
                },
                "helm-condition-5": {
                    "else": {
                        "$ref": "#/definitions/helm-condition-4"
                    },
                    "if": {
                        "properties": {
                            "cpuCount": {
                                "enum": [
                                    false
                                ]
                            }
                        },
                        "required": [
                            "cpuCount"
                        ],
                        "type": "object"
                    },
                    "then": true
                },
                "helm-condition-6": {
                    "anyOf": [
                        {
                            "properties": {
                                "cpuCount": {
                                    "enum": [
                                        false
                                    ]
                                }
                            },
                            "required": [
                                "cpuCount"
                            ],
                            "type": "object"
                        },
                        {
                            "properties": {
                                "cpuCount": {
                                    "type": "array"
                                }
                            },
                            "required": [
                                "cpuCount"
                            ],
                            "type": "object"
                        },
                        {
                            "properties": {
                                "cpuCount": {
                                    "type": "object"
                                }
                            },
                            "required": [
                                "cpuCount"
                            ],
                            "type": "object"
                        },
                        {
                            "properties": {
                                "cpuCount": {
                                    "$ref": "#/definitions/helm-value-pattern-0"
                                }
                            },
                            "required": [
                                "cpuCount"
                            ],
                            "type": "object"
                        },
                        {
                            "anyOf": [
                                {
                                    "not": {
                                        "properties": {
                                            "cpuCount": {}
                                        },
                                        "required": [
                                            "cpuCount"
                                        ],
                                        "type": "object"
                                    }
                                },
                                {
                                    "properties": {
                                        "cpuCount": {
                                            "anyOf": [
                                                {
                                                    "exclusiveMaximum": 1,
                                                    "type": "integer"
                                                },
                                                {
                                                    "not": {
                                                        "pattern": "^\\+?([1-9][0-9]{1,17}|[1-9]|0[xX]0*[1-9a-fA-F][0-9a-fA-F]{1,14}|0[xX]0*[1-9a-fA-F]|0[bB]0*1[0-1]{1,61}|0[bB]0*1|0[oO]?0*[1-7][0-7]{1,19}|0[oO]?0*[1-7]|[0-9_]*[1-9][0-9_]*_[0-9_]*|[0-9_]*_[0-9_]*[1-9][0-9_]*|0[xX][0-9a-fA-F_]*[1-9a-fA-F][0-9a-fA-F_]*_[0-9a-fA-F_]*|0[xX][0-9a-fA-F_]*_[0-9a-fA-F_]*[1-9a-fA-F][0-9a-fA-F_]*|0[bB][01_]*1[01_]*_[01_]*|0[bB][01_]*_[01_]*1[01_]*|0[oO]?[0-7_]*[1-7][0-7_]*_[0-7_]*|0[oO]?[0-7_]*_[0-7_]*[1-7][0-7_]*|[1-9][0-9]{18}|0[xX]0*[1-9a-fA-F][0-9a-fA-F]{15}|0[bB]0*1[01]{62}|0[oO]?0*[1-7][0-7]{20})(\\.0+\\.*)?$"
                                                    },
                                                    "type": "string"
                                                }
                                            ]
                                        }
                                    },
                                    "required": [
                                        "cpuCount"
                                    ],
                                    "type": "object"
                                }
                            ]
                        }
                    ]
                }
            },
            "properties": {
                "global": {},
                "kid": {
                    "allOf": [
                        {
                            "if": {
                                "anyOf": [
                                    {
                                        "$ref": "#/definitions/helm-condition-5"
                                    },
                                    {
                                        "properties": {
                                            "cpuCount": {
                                                "enum": [
                                                    false
                                                ]
                                            }
                                        },
                                        "required": [
                                            "cpuCount"
                                        ],
                                        "type": "object"
                                    },
                                    {
                                        "properties": {
                                            "cpuCount": {
                                                "type": "array"
                                            }
                                        },
                                        "required": [
                                            "cpuCount"
                                        ],
                                        "type": "object"
                                    },
                                    {
                                        "properties": {
                                            "cpuCount": {
                                                "type": "object"
                                            }
                                        },
                                        "required": [
                                            "cpuCount"
                                        ],
                                        "type": "object"
                                    },
                                    {
                                        "properties": {
                                            "cpuCount": {
                                                "$ref": "#/definitions/helm-value-pattern-0"
                                            }
                                        },
                                        "required": [
                                            "cpuCount"
                                        ],
                                        "type": "object"
                                    }
                                ]
                            },
                            "then": false
                        },
                        {
                            "if": {
                                "$ref": "#/definitions/helm-condition-6"
                            },
                            "then": {
                                "if": {
                                    "properties": {
                                        "cpuCount": {
                                            "not": {
                                                "enum": [
                                                    null
                                                ]
                                            }
                                        }
                                    },
                                    "required": [
                                        "cpuCount"
                                    ],
                                    "type": "object"
                                },
                                "then": false
                            }
                        }
                    ],
                    "properties": {
                        "cpuCount": {},
                        "global": {}
                    },
                    "type": "object"
                }
            },
            "type": "object"
        }),
    );

    let validator = jsonschema::validator_for(&schema)?;
    for (document, accepted, reason) in [
        (
            serde_json::json!({}),
            true,
            "`helm lint` validates the empty root values and passes",
        ),
        (
            serde_json::json!({ "kid": {} }),
            true,
            "`helm lint -f` with an empty `kid` table validates it without `cpuCount` and passes",
        ),
        (
            serde_json::json!({ "kid": { "cpuCount": null } }),
            true,
            "`--set kid.cpuCount=null` deletes the key and the default renders",
        ),
        (
            serde_json::json!({ "kid": { "cpuCount": "2", "global": {} } }),
            true,
            "`helm template` renders the coalesced defaults",
        ),
        (
            serde_json::json!({ "kid": { "cpuCount": 0 } }),
            false,
            "`helm template --set kid.cpuCount=0` aborts",
        ),
        (
            serde_json::json!({ "kid": { "cpuCount": -9_007_199_254_740_992_i64 } }),
            false,
            "an integer below the exact safe range still coerces into the abort region",
        ),
        (
            serde_json::json!({ "kid": { "cpuCount": "0" } }),
            false,
            "a zero string coerces into the abort region",
        ),
        (
            serde_json::json!({ "kid": { "cpuCount": "2.0." } }),
            true,
            "a positive cast with a trailing decimal dot stays above zero",
        ),
        (
            serde_json::json!({ "kid": { "cpuCount": [2] } }),
            false,
            "Sprig drops the cast error of a list and counts it as zero",
        ),
        (
            serde_json::json!({ "kid": { "cpuCount": { "a": 2 } } }),
            false,
            "a map counts as zero too",
        ),
        (
            serde_json::json!({ "kid": { "cpuCount": false } }),
            false,
            "`false` counts as zero",
        ),
        (
            serde_json::json!({ "kid": { "cpuCount": true } }),
            true,
            "`true` counts as one",
        ),
        (
            serde_json::json!({ "kid": { "cpuCount": "0o1000000000000000000000" } }),
            false,
            "an overflowing octal value coerces to zero",
        ),
    ] {
        sim_assert_eq!(have: validator.is_valid(&document), want: accepted, "{reason}: {document}");
    }
    Ok(())
}

#[test]
fn deleting_a_dependency_refills_the_guard_on_a_root_value() -> eyre::Result<()> {
    let chart = VfsPath::new(vfs::MemoryFS::new());
    write_lint_root_chart(
        &chart,
        indoc! {"
            kid: {skip: true}
            global: {payload: []}
        "},
        "skip: true",
        "",
    )?;
    test_util::write(
        &chart.join("templates/cm.yaml")?,
        indoc! {"
            {{ if not .Values.kid.skip }}{{ $_ := .Values.global.payload.key }}{{ end }}
            apiVersion: v1
            kind: ConfigMap
            metadata: {name: law}
        "},
    )?;
    let (schema, _) = generate(chart)?;
    let validator = jsonschema::validator_for(&schema)?;
    // Raw lint deletes the dependency key, and rendering restores the child's skip flag.
    for (document, expected) in [
        (serde_json::json!({"global": {"payload": []}}), true),
        (
            serde_json::json!({"kid": {"skip": false}, "global": {"payload": []}}),
            false,
        ),
        (
            serde_json::json!({"kid": {"skip": false}, "global": {"payload": {"key": "ok"}}}),
            true,
        ),
    ] {
        sim_assert_eq!(have: validator.is_valid(&document), want: expected);
    }
    Ok(())
}
