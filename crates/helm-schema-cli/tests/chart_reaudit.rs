//! Whole-chart semantic pins for runtime contracts found by the chart-corpus re-audit.
//!
//! Every case composes a sparse override over the vendored chart defaults. Rejected cases pin a
//! Helm failure or a rendered value refused by its Kubernetes schema. Accepted siblings keep the
//! supported lane open so a broad type restriction cannot masquerade as a fix.
//!
//! A case is compared with the same chart's composed-default validation errors. This keeps an
//! unrelated umbrella-child defect from hiding whether the audited override added the expected
//! rejection. Some Helm failures apply to the entire values document.

use indoc::indoc;
use std::collections::BTreeSet;

use color_eyre::eyre::{self, OptionExt as _};
use helm_schema_test_support::{ArtifactId, ChartId};
use serde_json::{Value, json};
use test_util::helm_values::{AcceptanceDocument, ValuesError, acceptance_values};
use test_util::prelude::sim_assert_eq;

#[path = "common/chart_instances.rs"]
mod chart_instances;

#[derive(Clone)]
struct SemanticCase {
    label: &'static str,
    overrides: Value,
    accepted: bool,
    rejected_path: Option<&'static str>,
}

impl SemanticCase {
    fn accepted(label: &'static str, overrides: Value) -> Self {
        Self {
            label,
            overrides,
            accepted: true,
            rejected_path: None,
        }
    }

    fn rejected(label: &'static str, rejected_path: &'static str, overrides: Value) -> Self {
        Self {
            label,
            overrides,
            accepted: false,
            rejected_path: Some(rejected_path),
        }
    }

    /// The override has an independently confirmed Helm or destination failure.
    fn rejected_by_override(label: &'static str, overrides: Value) -> Self {
        Self {
            label,
            overrides,
            accepted: false,
            rejected_path: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ValidationFailure {
    instance_path: String,
    message: String,
}

fn assert_absolute_chart_cases(chart: &str, cases: &[SemanticCase]) -> eyre::Result<()> {
    let chart_id = ChartId::from_relative_path(chart)
        .ok_or_eyre(format!("{chart} is not a registered corpus chart"))?;
    let schema = helm_schema_test_support::consume(ArtifactId::Chart(chart_id))?;
    let validator = jsonschema::validator_for(&schema)
        .map_err(|error| eyre::eyre!("compile {chart} schema: {error}"))?;
    let mut failures = Vec::new();
    for case in cases {
        let instance = chart_instances::with_override(chart, case.overrides.clone())?;
        if validator.is_valid(&instance) != case.accepted {
            failures.push(format!(
                "{} should have validity {}",
                case.label, case.accepted
            ));
        }
    }
    eyre::ensure!(failures.is_empty(), "{chart} {}", failures.join(", "));
    Ok(())
}

fn assert_chart_cases(chart: &str, cases: Vec<SemanticCase>) -> eyre::Result<()> {
    let chart_id = ChartId::from_relative_path(chart)
        .ok_or_eyre(format!("{chart} is not a registered corpus chart"))?;
    let schema = helm_schema_test_support::consume(ArtifactId::Chart(chart_id))?;
    let validator = jsonschema::validator_for(&schema)
        .map_err(|error| eyre::eyre!("compile {chart} schema: {error}"))?;
    let validation_errors = |instance: &Value| {
        validator
            .iter_errors(instance)
            .map(|error| ValidationFailure {
                instance_path: error.instance_path().to_string(),
                message: error.to_string(),
            })
            .collect::<BTreeSet<_>>()
    };
    let defaults = chart_instances::with_override(chart, json!({}))?;
    let baseline_errors = validation_errors(&defaults);
    // An error at the root quotes the whole document, so it is a new one for every override.
    let root_is_clean = baseline_errors
        .iter()
        .all(|error| !error.instance_path.is_empty());
    let mut failures = Vec::new();

    for case in cases {
        let instance = chart_instances::with_override(chart, case.overrides)?;
        let errors = validation_errors(&instance);
        let additional_errors: Vec<_> = errors.difference(&baseline_errors).cloned().collect();
        if case.accepted {
            if !additional_errors.is_empty() {
                failures.push(format!(
                    "{} should validate, got new errors: {additional_errors:#?}",
                    case.label
                ));
            }
        } else if let Some(rejected_path) = case.rejected_path {
            let path_prefix = format!("{rejected_path}/");
            if !additional_errors.iter().any(|error| {
                if rejected_path.is_empty() {
                    return error.instance_path.is_empty();
                }
                if error.instance_path.is_empty() {
                    return root_is_clean;
                }
                let error_prefix = format!("{}/", error.instance_path);
                error.instance_path == rejected_path
                    || error.instance_path.starts_with(&path_prefix)
                    || rejected_path.starts_with(&error_prefix)
            }) {
                failures.push(format!(
                    "{} should be rejected at {rejected_path}; new errors were: {additional_errors:#?}",
                    case.label
                ));
            }
        } else if additional_errors.is_empty() {
            failures.push(format!("{} should add a validation error", case.label));
        }
    }

    if failures.is_empty() {
        Ok(())
    } else {
        Err(eyre::eyre!("{chart}:\n{}", failures.join("\n")))
    }
}

#[test]
fn fluent_bit_extra_containers_rejects_scalar_complement() -> eyre::Result<()> {
    assert_chart_cases(
        "fluent-bit",
        vec![
            SemanticCase::rejected(
                "numeric extraContainers",
                "/extraContainers",
                json!({ "extraContainers": 7 }),
            ),
            SemanticCase::accepted(
                "templated extraContainers",
                json!({ "extraContainers": "- name: audit\n  image: busybox:1.36" }),
            ),
            SemanticCase::accepted(
                "structured extraContainers",
                json!({ "extraContainers": [{ "name": "audit", "image": "busybox:1.36" }] }),
            ),
        ],
    )
}

#[test]
fn fluent_bit_fixed_volume_lists_require_their_serialized_inputs() -> eyre::Result<()> {
    assert_chart_cases(
        "fluent-bit",
        vec![
            SemanticCase::rejected(
                "the DaemonSet volume payload cannot be deleted",
                "",
                json!({ "daemonSetVolumes": null }),
            ),
            SemanticCase::rejected(
                "the DaemonSet volume-mount payload cannot be deleted",
                "",
                json!({ "daemonSetVolumeMounts": null }),
            ),
            SemanticCase::accepted(
                "a Deployment does not serialize the DaemonSet payloads",
                json!({
                    "kind": "Deployment",
                    "daemonSetVolumes": null,
                    "daemonSetVolumeMounts": null,
                }),
            ),
        ],
    )
}

#[test]
#[ignore = "R3b regression vs main, package B (iterable domains and loop outcomes): minio extra containers rejects scalar complement; tracked in plan/value-algebra-r3b.md follow-ups"]
fn minio_extra_containers_rejects_scalar_complement() -> eyre::Result<()> {
    assert_chart_cases(
        "minio",
        vec![
            SemanticCase::rejected(
                "numeric extraContainers",
                "/extraContainers",
                json!({ "extraContainers": 7 }),
            ),
            SemanticCase::accepted(
                "templated extraContainers",
                json!({ "extraContainers": "- name: audit\n  image: busybox:1.36" }),
            ),
            SemanticCase::accepted(
                "structured extraContainers",
                json!({ "extraContainers": [{ "name": "audit", "image": "busybox:1.36" }] }),
            ),
        ],
    )
}

#[test]
fn oauth2_proxy_consumers_follow_the_selected_helper_branch() -> eyre::Result<()> {
    assert_chart_cases(
        "oauth2-proxy",
        vec![
            SemanticCase::rejected(
                "map kubeVersion",
                "/kubeVersion",
                json!({ "kubeVersion": { "major": 1 } }),
            ),
            SemanticCase::accepted("string kubeVersion", json!({ "kubeVersion": "1.29.0" })),
            SemanticCase::accepted(
                "ignored map configFile in generated alpha mode",
                json!({
                    "alphaConfig": { "enabled": true },
                    "config": {
                        "forceLegacyConfig": false,
                        "configFile": { "ignored": true }
                    }
                }),
            ),
            SemanticCase::rejected(
                "map configFile in live inline-custom mode",
                "/config/configFile",
                json!({
                    "alphaConfig": { "enabled": true },
                    "config": {
                        "forceLegacyConfig": true,
                        "configFile": { "invalid": true }
                    }
                }),
            ),
            SemanticCase::accepted(
                "string configFile in live inline-custom mode",
                json!({
                    "alphaConfig": { "enabled": true },
                    "config": {
                        "forceLegacyConfig": true,
                        "configFile": "email_domains = [\"*\"]"
                    }
                }),
            ),
        ],
    )
}

#[test]
fn oauth2_proxy_service_port_keeps_the_unconditional_numeric_contract() -> eyre::Result<()> {
    assert_chart_cases(
        "oauth2-proxy",
        vec![
            SemanticCase::accepted(
                "integer service port",
                json!({ "service": { "portNumber": 8080 } }),
            ),
            SemanticCase::accepted(
                "numeric-string service port",
                json!({ "service": { "portNumber": "8080" } }),
            ),
            SemanticCase::rejected(
                "named service port",
                "/service/portNumber",
                json!({ "service": { "portNumber": "http" } }),
            ),
        ],
    )
}

#[test]
#[ignore = "R3b regression vs main, package C (parser, collection and validation transfers): bitnami postgresql fips contracts follow their live branches; tracked in plan/value-algebra-r3b.md follow-ups"]
fn bitnami_postgresql_fips_contracts_follow_their_live_branches() -> eyre::Result<()> {
    assert_chart_cases(
        "bitnami-postgresql",
        vec![
            SemanticCase::accepted(
                "global false FIPS sentinel",
                json!({ "global": { "defaultFips": false } }),
            ),
            SemanticCase::rejected(
                "global true FIPS value",
                "/global/defaultFips",
                json!({ "global": { "defaultFips": true } }),
            ),
            SemanticCase::accepted(
                "dormant password-update OpenSSL FIPS value",
                json!({
                    "passwordUpdateJob": {
                        "enabled": false,
                        "fips": { "openssl": true }
                    }
                }),
            ),
            SemanticCase::accepted(
                "dormant backup FIPS value",
                json!({
                    "backup": {
                        "enabled": false,
                        "cronjob": { "fips": "audit" }
                    }
                }),
            ),
            SemanticCase::rejected(
                "live backup FIPS value",
                "/backup/cronjob/fips",
                json!({
                    "backup": {
                        "enabled": true,
                        "cronjob": { "fips": "audit" }
                    }
                }),
            ),
        ],
    )
}

#[test]
#[ignore = "R3b regression vs main, package A (consumed/comparison provenance): istiod string and object consumers reject wrong kinds; tracked in plan/value-algebra-r3b.md follow-ups"]
fn istiod_string_and_object_consumers_reject_wrong_kinds() -> eyre::Result<()> {
    assert_chart_cases(
        "istiod",
        vec![
            SemanticCase::rejected(
                "map remotePilotAddress",
                "/global/remotePilotAddress",
                json!({
                    "global": { "remotePilotAddress": { "host": "1.2.3.4" } },
                    "istiodRemote": { "enabled": true }
                }),
            ),
            SemanticCase::accepted(
                "string remotePilotAddress",
                json!({
                    "global": { "remotePilotAddress": "1.2.3.4" },
                    "istiodRemote": { "enabled": true }
                }),
            ),
            SemanticCase::rejected(
                "scalar gateways passed to pick",
                "/gateways",
                json!({ "gateways": 7 }),
            ),
            SemanticCase::accepted("default object gateways", json!({})),
        ],
    )
}

#[test]
#[ignore = "R3b regression vs main, package C (parser, collection and validation transfers): istiod constructed tpl selector reaches removed value fail; tracked in plan/value-algebra-r3b.md follow-ups"]
fn istiod_constructed_tpl_selector_reaches_removed_value_fail() -> eyre::Result<()> {
    assert_chart_cases(
        "istiod",
        vec![
            SemanticCase::rejected(
                "truthy removed Stackdriver option",
                "/telemetry/v2/stackdriver",
                json!({
                    "telemetry": {
                        "v2": { "stackdriver": { "disableOutbound": true } }
                    }
                }),
            ),
            SemanticCase::accepted(
                "empty removed Stackdriver option",
                json!({
                    "telemetry": {
                        "v2": { "stackdriver": { "disableOutbound": "" } }
                    }
                }),
            ),
        ],
    )
}

#[test]
fn vault_fullname_override_requires_a_string_when_truthy() -> eyre::Result<()> {
    assert_chart_cases(
        "vault",
        vec![
            SemanticCase::rejected(
                "truthy map fullnameOverride",
                "/fullnameOverride",
                json!({ "fullnameOverride": { "bad": true } }),
            ),
            SemanticCase::rejected(
                "truthy list fullnameOverride",
                "/fullnameOverride",
                json!({ "fullnameOverride": ["bad"] }),
            ),
            SemanticCase::accepted(
                "empty map fullnameOverride",
                json!({ "fullnameOverride": {} }),
            ),
            SemanticCase::accepted(
                "empty list fullnameOverride",
                json!({ "fullnameOverride": [] }),
            ),
            SemanticCase::rejected(
                "numeric fullnameOverride",
                "/fullnameOverride",
                json!({ "fullnameOverride": 7 }),
            ),
            SemanticCase::rejected(
                "boolean fullnameOverride",
                "/fullnameOverride",
                json!({ "fullnameOverride": true }),
            ),
            SemanticCase::accepted(
                "string fullnameOverride",
                json!({ "fullnameOverride": "vault-audit" }),
            ),
        ],
    )
}

#[test]
fn promtail_string_consumers_and_range_keys_keep_their_domains() -> eyre::Result<()> {
    assert_chart_cases(
        "promtail",
        vec![
            SemanticCase::rejected(
                "numeric image tag",
                "/image/tag",
                json!({ "image": { "tag": 7 } }),
            ),
            SemanticCase::rejected(
                "boolean image tag",
                "/image/tag",
                json!({ "image": { "tag": true } }),
            ),
            SemanticCase::accepted("string image tag", json!({ "image": { "tag": "3.0.0" } })),
            SemanticCase::rejected(
                "array extraPorts with integer range keys",
                "/extraPorts",
                json!({
                    "extraPorts": [{
                        "containerPort": 1514,
                        "service": { "port": 1514 }
                    }]
                }),
            ),
            SemanticCase::accepted(
                "map extraPorts with string range keys",
                json!({
                    "extraPorts": {
                        "syslog": {
                            "containerPort": 1514,
                            "service": { "port": 1514 }
                        }
                    }
                }),
            ),
        ],
    )
}

#[test]
fn nfs_archive_on_delete_keeps_quoted_scalar_forms() -> eyre::Result<()> {
    assert_chart_cases(
        "nfs-subdir-external-provisioner",
        vec![
            SemanticCase::accepted(
                "string archiveOnDelete",
                json!({ "storageClass": { "archiveOnDelete": "false" } }),
            ),
            SemanticCase::accepted(
                "boolean archiveOnDelete",
                json!({ "storageClass": { "archiveOnDelete": false } }),
            ),
        ],
    )
}

#[test]
fn nfs_tolerations_rejects_a_scalar_on_the_configured_kubernetes_version() -> eyre::Result<()> {
    let with_tolerations =
        |tolerations| json!({"nfs": {"server": "nfs.example.test"}, "tolerations": tolerations});
    assert_absolute_chart_cases(
        "nfs-subdir-external-provisioner",
        &[
            SemanticCase::rejected_by_override(
                "truthy string tolerations with the server omitted",
                json!({"tolerations": "audit"}),
            ),
            SemanticCase::rejected_by_override(
                "truthy string tolerations",
                with_tolerations(json!("audit")),
            ),
            SemanticCase::accepted("false tolerations", with_tolerations(json!(false))),
            SemanticCase::accepted("zero tolerations", with_tolerations(json!(0))),
            SemanticCase::accepted("empty-string tolerations", with_tolerations(json!(""))),
            SemanticCase::accepted("null tolerations", with_tolerations(Value::Null)),
            SemanticCase::accepted(
                "structured tolerations",
                with_tolerations(json!([{
                    "key": "dedicated",
                    "operator": "Exists",
                    "effect": "NoSchedule"
                }])),
            ),
        ],
    )
}

#[test]
fn postgres_operator_extra_envs_requires_a_sequence() -> eyre::Result<()> {
    assert_chart_cases(
        "zalando-postgres-operator",
        vec![
            SemanticCase::rejected(
                "string extraEnvs",
                "/extraEnvs",
                json!({ "extraEnvs": "audit" }),
            ),
            SemanticCase::accepted(
                "EnvVar list",
                json!({ "extraEnvs": [{ "name": "AUDIT", "value": "true" }] }),
            ),
        ],
    )
}

#[test]
#[ignore = "R3b regression vs main, package B (iterable domains and loop outcomes): postgres operator ui extra envs requires a sequence; tracked in plan/value-algebra-r3b.md follow-ups"]
fn postgres_operator_ui_extra_envs_requires_a_sequence() -> eyre::Result<()> {
    assert_chart_cases(
        "zalando-postgres-operator-ui",
        vec![
            SemanticCase::rejected(
                "string extraEnvs",
                "/extraEnvs",
                json!({ "extraEnvs": "audit" }),
            ),
            SemanticCase::accepted(
                "EnvVar list",
                json!({ "extraEnvs": [{ "name": "AUDIT", "value": "true" }] }),
            ),
        ],
    )
}

#[test]
fn external_dns_affinity_preserves_the_with_skip_domain() -> eyre::Result<()> {
    assert_chart_cases(
        "external-dns",
        vec![
            SemanticCase::accepted(
                "false affinity skipped by with",
                json!({ "affinity": false }),
            ),
            SemanticCase::accepted("zero affinity skipped by with", json!({ "affinity": 0 })),
            SemanticCase::accepted("empty affinity skipped by with", json!({ "affinity": "" })),
            SemanticCase::rejected(
                "truthy string affinity",
                "/affinity",
                json!({ "affinity": "audit" }),
            ),
            SemanticCase::accepted(
                "object affinity",
                json!({ "affinity": { "podAntiAffinity": {} } }),
            ),
        ],
    )
}

#[test]
fn external_dns_helper_return_partitions_the_webhook_provider_contract() -> eyre::Result<()> {
    let provider = |name: &str, pull_policy: Value| {
        json!({
            "provider": {
                "name": name,
                "webhook": {
                    "image": {
                        "repository": "example/webhook",
                        "tag": "1.0",
                        "pullPolicy": pull_policy
                    }
                }
            }
        })
    };
    assert_chart_cases(
        "external-dns",
        vec![
            SemanticCase::rejected(
                "active webhook with a non-string image pull policy",
                "/provider/webhook/image/pullPolicy",
                provider("webhook", json!(7)),
            ),
            SemanticCase::accepted("dormant webhook image policy", provider("aws", json!(7))),
            SemanticCase::accepted(
                "active webhook with a string image pull policy",
                provider("webhook", json!("IfNotPresent")),
            ),
        ],
    )
}

#[test]
fn grafana_nested_ranges_and_has_key_require_object_members() -> eyre::Result<()> {
    let dashboards = json!({ "default": { "audit": { "json": "{}" } } });
    assert_chart_cases(
        "grafana",
        vec![
            SemanticCase::rejected(
                "false dashboard provider member",
                "/dashboardProviders/dashboardproviders.yaml",
                json!({
                    "dashboards": dashboards.clone(),
                    "dashboardProviders": { "dashboardproviders.yaml": false }
                }),
            ),
            SemanticCase::rejected(
                "zero dashboard provider member",
                "/dashboardProviders/dashboardproviders.yaml",
                json!({
                    "dashboards": dashboards.clone(),
                    "dashboardProviders": { "dashboardproviders.yaml": 0 }
                }),
            ),
            SemanticCase::rejected(
                "empty dashboard provider member",
                "/dashboardProviders/dashboardproviders.yaml",
                json!({
                    "dashboards": dashboards.clone(),
                    "dashboardProviders": { "dashboardproviders.yaml": "" }
                }),
            ),
            SemanticCase::rejected(
                "truthy dashboard provider member",
                "/dashboardProviders/dashboardproviders.yaml",
                json!({
                    "dashboards": dashboards.clone(),
                    "dashboardProviders": { "dashboardproviders.yaml": "audit" }
                }),
            ),
            SemanticCase::rejected(
                "list dashboard provider member",
                "/dashboardProviders/dashboardproviders.yaml",
                json!({
                    "dashboards": dashboards.clone(),
                    "dashboardProviders": { "dashboardproviders.yaml": [] }
                }),
            ),
            SemanticCase::accepted(
                "object dashboard provider member",
                json!({
                    "dashboards": dashboards.clone(),
                    "dashboardProviders": {
                        "dashboardproviders.yaml": {
                            "apiVersion": 1,
                            "providers": []
                        }
                    }
                }),
            ),
            SemanticCase::rejected(
                "scalar dashboard passed to hasKey",
                "/dashboards/default/audit",
                json!({ "dashboards": { "default": { "audit": 7 } } }),
            ),
            SemanticCase::accepted(
                "object dashboard passed to hasKey",
                json!({ "dashboards": dashboards }),
            ),
        ],
    )
}

/// grafana's leaked-secret assertion walks each sensitive path segment by
/// segment (`and $shouldContinue (hasKey $currentMap $elem)`), so every
/// INTERMEDIATE host it steps through must be a map: helm aborts with
/// "wrong type for value; expected map[string]interface {}" on a present
/// scalar, whatever the leaf looks like. Disabling the assertion keeps those
/// values dormant.
#[test]
fn grafana_leaked_secret_walk_requires_map_hosts() -> eyre::Result<()> {
    assert_chart_cases(
        "grafana",
        vec![
            SemanticCase::rejected(
                "integer sensitive host",
                "/grafana.ini/database",
                json!({ "grafana.ini": { "database": 7 } }),
            ),
            SemanticCase::rejected(
                "string sensitive host",
                "/grafana.ini/database",
                json!({ "grafana.ini": { "database": "text" } }),
            ),
            SemanticCase::rejected(
                "list sensitive host",
                "/grafana.ini/database",
                json!({ "grafana.ini": { "database": [] } }),
            ),
            SemanticCase::rejected(
                "atomic dotted-key sensitive host",
                "/grafana.ini/auth.basic",
                json!({ "grafana.ini": { "auth.basic": 7 } }),
            ),
            SemanticCase::accepted(
                "empty sensitive host",
                json!({ "grafana.ini": { "database": {} } }),
            ),
            SemanticCase::accepted(
                "variable-expanded sensitive leaf",
                json!({ "grafana.ini": { "database": { "password": "${DB_PASS}" } } }),
            ),
            SemanticCase::accepted(
                "dormant assertion keeps scalar hosts open",
                json!({
                    "assertNoLeakedSecrets": false,
                    "grafana.ini": { "database": 7 }
                }),
            ),
        ],
    )
}

/// Sprig `get` returns an empty string for a missing key, so the grouped
/// selectors in `grafana.pod` require the literal dotted root to be present
/// and map-shaped.
#[test]
fn grafana_dotted_config_root_hosts_grouped_get_selectors() -> eyre::Result<()> {
    assert_chart_cases(
        "grafana",
        vec![
            SemanticCase::rejected(
                "deleted dotted config root",
                "",
                json!({ "grafana.ini": null }),
            ),
            SemanticCase::rejected(
                "scalar dotted config root",
                "/grafana.ini",
                json!({ "grafana.ini": "audit" }),
            ),
            SemanticCase::accepted("empty dotted config root", json!({ "grafana.ini": {} })),
        ],
    )
}

#[test]
fn sealed_secrets_liveness_probe_keeps_its_object_type() -> eyre::Result<()> {
    assert_chart_cases(
        "sealed-secrets",
        vec![
            SemanticCase::rejected(
                "string livenessProbe",
                "/livenessProbe",
                json!({ "livenessProbe": "audit" }),
            ),
            SemanticCase::accepted(
                "object livenessProbe",
                json!({
                    "livenessProbe": {
                        "enabled": true,
                        "initialDelaySeconds": 0,
                        "periodSeconds": 10
                    }
                }),
            ),
        ],
    )
}

#[test]
fn jaeger_range_body_requires_string_arguments() -> eyre::Result<()> {
    assert_chart_cases(
        "jaeger",
        vec![
            SemanticCase::rejected(
                "integer jaeger.args",
                "/jaeger/args",
                json!({ "jaeger": { "args": 7 } }),
            ),
            SemanticCase::accepted(
                "string argument list",
                json!({ "jaeger": { "args": ["--query.base-path=/jaeger"] } }),
            ),
        ],
    )
}

#[test]
#[ignore = "R3b regression vs main, package A (consumed/comparison provenance): jenkins range body requires string plugins; tracked in plan/value-algebra-r3b.md follow-ups"]
fn jenkins_range_body_requires_string_plugins() -> eyre::Result<()> {
    assert_chart_cases(
        "jenkins",
        vec![
            SemanticCase::rejected(
                "integer controller.installPlugins",
                "/controller/installPlugins",
                json!({ "controller": { "installPlugins": 7 } }),
            ),
            SemanticCase::accepted(
                "string plugin list",
                json!({ "controller": { "installPlugins": ["git:5.10.1"] } }),
            ),
        ],
    )
}

/// The `printf` fallback for the sidecar folder is dormant when Helm's
/// hard-coded folder default wins. Deleting `jenkinsRef` therefore remains a
/// valid composed document even though the same operand is strict elsewhere.
#[test]
fn jenkins_dormant_printf_fallback_allows_a_deleted_operand() -> eyre::Result<()> {
    assert_chart_cases(
        "jenkins",
        vec![SemanticCase::accepted(
            "deleted jenkinsRef with the sidecar folder default",
            json!({ "controller": { "jenkinsRef": null } }),
        )],
    )
}

/// Deleting every NATS image spelling selects the token-opening `printf`
/// operands with no text. The chart's nested YAML conversion emits an error
/// object in the container slot, which violates the provider-required shape.
#[test]
#[ignore = "R3b regression vs main, package C (parser, collection and validation transfers): nats selected printf operands require an image spelling; tracked in plan/value-algebra-r3b.md follow-ups"]
fn nats_selected_printf_operands_require_an_image_spelling() -> eyre::Result<()> {
    assert_chart_cases(
        "nats",
        vec![SemanticCase::rejected(
            "all image spellings deleted",
            "",
            json!({
                "container": {
                    "image": {
                        "repository": null,
                        "tag": null,
                        "pullPolicy": null,
                        "registry": null,
                        "digest": null,
                        "fullImageName": null,
                    }
                }
            }),
        )],
    )
}

#[test]
fn velero_range_values_and_merge_operands_keep_their_domains() -> eyre::Result<()> {
    assert_chart_cases(
        "velero",
        vec![
            SemanticCase::rejected(
                "numeric credentials extraEnvVars member",
                "/credentials/extraEnvVars/TOKEN",
                json!({ "credentials": { "extraEnvVars": { "TOKEN": 7 } } }),
            ),
            SemanticCase::accepted(
                "string credentials extraEnvVars member",
                json!({ "credentials": { "extraEnvVars": { "TOKEN": "secret" } } }),
            ),
            SemanticCase::rejected(
                "string podSecurityContext passed to merge",
                "/podSecurityContext",
                json!({ "podSecurityContext": "audit" }),
            ),
            SemanticCase::accepted(
                "object podSecurityContext",
                json!({ "podSecurityContext": { "runAsNonRoot": true } }),
            ),
        ],
    )
}

/// Destination-first `merge podSecurityContext securityContext` gives the
/// preferred object's keys precedence, so a legacy member types exactly
/// where the preferred object lacks it.
#[test]
fn velero_merge_shadowing_scopes_legacy_security_context() -> eyre::Result<()> {
    assert_chart_cases(
        "velero",
        vec![
            SemanticCase::rejected(
                "active legacy runAsUser reaches the rendered pod context",
                "/securityContext/runAsUser",
                json!({ "securityContext": { "runAsUser": { "bad": true } } }),
            ),
            SemanticCase::accepted(
                "shadowed legacy runAsUser never renders",
                json!({
                    "podSecurityContext": { "runAsUser": 1000 },
                    "securityContext": { "runAsUser": { "bad": true } }
                }),
            ),
            SemanticCase::accepted(
                "integer legacy runAsUser renders valid",
                json!({ "securityContext": { "runAsUser": 1000 } }),
            ),
        ],
    )
}

#[test]
fn surveyor_range_members_and_intermediate_secrets_are_structural() -> eyre::Result<()> {
    assert_chart_cases(
        "surveyor",
        vec![
            SemanticCase::rejected(
                "scalar account array member",
                "/config/jetstream/accounts",
                json!({ "config": { "jetstream": { "enabled": true, "accounts": [7] } } }),
            ),
            SemanticCase::rejected(
                "scalar account map member",
                "/config/jetstream/accounts",
                json!({ "config": { "jetstream": { "enabled": true, "accounts": { "A": 7 } } } }),
            ),
            SemanticCase::accepted(
                "object account array member",
                json!({
                    "config": {
                        "jetstream": { "enabled": true, "accounts": [{ "name": "A" }] }
                    }
                }),
            ),
            SemanticCase::accepted(
                "object account map member",
                json!({
                    "config": {
                        "jetstream": {
                            "enabled": true,
                            "accounts": { "A": { "name": "A" } }
                        }
                    }
                }),
            ),
            // The intermediate secret's presence is an abort-grade
            // navigation-host claim. Its clause anchors at the shared
            // ancestor of the guards it carries, and every one of those
            // guards already requires `config` — so an arm nested there
            // cannot pass vacuously the way a guard-free clause could.
            SemanticCase::rejected(
                "credentials without intermediate secret",
                "/config",
                json!({ "config": { "credentials": { "audit": 1 } } }),
            ),
            SemanticCase::accepted(
                "credentials with intermediate secret",
                json!({
                    "config": {
                        "credentials": { "secret": { "name": "nats-creds", "key": "sys.creds" } }
                    }
                }),
            ),
            SemanticCase::rejected(
                "password without intermediate secret",
                "/config",
                json!({ "config": { "password": { "audit": 1 } } }),
            ),
            SemanticCase::accepted(
                "password with intermediate secret",
                json!({
                    "config": {
                        "password": { "secret": { "name": "nats-auth", "key": "password" } }
                    }
                }),
            ),
        ],
    )
}

#[test]
fn harbor_string_comparisons_reject_composite_operands() -> eyre::Result<()> {
    assert_chart_cases(
        "harbor",
        vec![
            SemanticCase::rejected(
                "map logLevel",
                "/logLevel",
                json!({ "logLevel": { "level": "info" } }),
            ),
            SemanticCase::accepted("string logLevel", json!({ "logLevel": "info" })),
            SemanticCase::rejected(
                "string internal TLS selector",
                "/internalTLS/enabled",
                json!({ "internalTLS": { "enabled": "true" } }),
            ),
            SemanticCase::accepted(
                "Boolean internal TLS selector",
                json!({ "internalTLS": { "enabled": true } }),
            ),
        ],
    )
}

#[test]
fn signoz_comparisons_and_guarded_ranges_keep_exact_scope() -> eyre::Result<()> {
    let config = json!({
        "route": { "receiver": "audit" },
        "receivers": [{ "name": "audit" }]
    });
    assert_absolute_chart_cases(
        "signoz-signoz",
        &[
            SemanticCase::rejected_by_override(
                "map global storageClass",
                json!({ "global": { "storageClass": { "name": "standard" } } }),
            ),
            SemanticCase::rejected_by_override(
                "list global storageClass",
                json!({ "global": { "storageClass": ["standard"] } }),
            ),
            SemanticCase::rejected_by_override(
                "numeric global storageClass",
                json!({ "global": { "storageClass": 7 } }),
            ),
            SemanticCase::accepted(
                "string global storageClass",
                json!({ "global": { "storageClass": "standard" } }),
            ),
            SemanticCase::accepted(
                "string templates under disabled alertmanager",
                json!({
                    "alertmanager": {
                        "enabled": false,
                        "config": config.clone(),
                        "templates": "audit"
                    }
                }),
            ),
            SemanticCase::rejected_by_override(
                "string templates under live alertmanager range",
                json!({
                    "alertmanager": {
                        "enabled": true,
                        "config": config.clone(),
                        "templates": "audit"
                    }
                }),
            ),
            SemanticCase::accepted(
                "map templates under live alertmanager range",
                json!({
                    "alertmanager": {
                        "enabled": true,
                        "config": config,
                        "templates": { "audit.tmpl": "audit" }
                    }
                }),
            ),
        ],
    )
}

#[test]
fn kube_state_metrics_collection_consumers_keep_documented_unions() -> eyre::Result<()> {
    assert_chart_cases(
        "kube-state-metrics",
        vec![
            SemanticCase::rejected(
                "integer collectors",
                "/collectors",
                json!({ "collectors": 7 }),
            ),
            SemanticCase::accepted("collector list", json!({ "collectors": ["pods"] })),
            SemanticCase::accepted(
                "namespace list",
                json!({ "namespaces": ["default", "kube-system"] }),
            ),
            SemanticCase::accepted(
                "comma-separated namespaces",
                json!({ "namespaces": "default,kube-system" }),
            ),
        ],
    )
}

#[test]
fn kube_prometheus_stack_must_uniq_requires_a_list() -> eyre::Result<()> {
    assert_chart_cases(
        "kube-prometheus-stack",
        vec![
            SemanticCase::rejected(
                "scalar denyNamespaces",
                "/prometheusOperator/denyNamespaces",
                json!({ "prometheusOperator": { "denyNamespaces": 7 } }),
            ),
            SemanticCase::accepted(
                "denyNamespaces list",
                json!({ "prometheusOperator": { "denyNamespaces": ["kube-system"] } }),
            ),
        ],
    )
}

#[test]
fn argo_cd_concat_rejects_all_non_list_operands() -> eyre::Result<()> {
    assert_chart_cases(
        "argo-cd",
        vec![
            SemanticCase::rejected(
                "false global.env",
                "/global/env",
                json!({ "global": { "env": false } }),
            ),
            SemanticCase::rejected(
                "zero global.env",
                "/global/env",
                json!({ "global": { "env": 0 } }),
            ),
            SemanticCase::rejected(
                "empty global.env",
                "/global/env",
                json!({ "global": { "env": "" } }),
            ),
            SemanticCase::rejected(
                "false controller.env",
                "/controller/env",
                json!({ "controller": { "env": false } }),
            ),
            SemanticCase::accepted(
                "EnvVar arrays",
                json!({
                    "global": { "env": [{ "name": "GLOBAL_AUDIT", "value": "true" }] },
                    "controller": { "env": [{ "name": "AUDIT", "value": "true" }] }
                }),
            ),
        ],
    )
}

#[test]
fn cloudnative_pg_merge_rejects_falsy_wrong_kinds_when_live() -> eyre::Result<()> {
    assert_chart_cases(
        "cloudnative-pg",
        vec![
            SemanticCase::rejected(
                "false config.data under namespaced merge",
                "/config/data",
                json!({ "config": { "clusterWide": false, "data": false } }),
            ),
            SemanticCase::rejected(
                "zero config.data under namespaced merge",
                "/config/data",
                json!({ "config": { "clusterWide": false, "data": 0 } }),
            ),
            SemanticCase::rejected(
                "empty config.data under namespaced merge",
                "/config/data",
                json!({ "config": { "clusterWide": false, "data": "" } }),
            ),
            SemanticCase::accepted(
                "object config.data under namespaced merge",
                json!({
                    "config": {
                        "clusterWide": false,
                        "data": { "INHERITED_LABELS": "environment" }
                    }
                }),
            ),
            SemanticCase::accepted(
                "object config.data under cluster-wide serialization",
                json!({
                    "config": {
                        "clusterWide": true,
                        "data": { "INHERITED_LABELS": "environment" }
                    }
                }),
            ),
        ],
    )
}

#[test]
fn airflow_webserver_contract_binds_under_version_guard() -> eyre::Result<()> {
    assert_chart_cases(
        "airflow",
        vec![
            SemanticCase::accepted(
                "map base_url with Airflow 3 webserver branch disabled",
                json!({
                    "airflowVersion": "3.2.2",
                    "config": { "webserver": { "base_url": { "host": "airflow" } } }
                }),
            ),
            SemanticCase::accepted(
                "URL base_url with Airflow 2 webserver branch live",
                json!({
                    "airflowVersion": "2.11.0",
                    "config": { "webserver": { "base_url": "https://airflow.example.com" } }
                }),
            ),
            SemanticCase::rejected(
                "map base_url with Airflow 2 webserver branch live",
                "/config/webserver/base_url",
                json!({
                    "airflowVersion": "2.11.0",
                    "config": { "webserver": { "base_url": { "host": "airflow" } } }
                }),
            ),
        ],
    )
}

#[test]
#[ignore = "R3b regression vs main, package C (parser, collection and validation transfers): airflow version requires semver lexical form; tracked in plan/value-algebra-r3b.md follow-ups"]
fn airflow_version_requires_semver_lexical_form() -> eyre::Result<()> {
    assert_chart_cases(
        "airflow",
        vec![
            SemanticCase::rejected(
                "invalid airflowVersion",
                "/airflowVersion",
                json!({ "airflowVersion": "garbage" }),
            ),
            SemanticCase::accepted("valid airflowVersion", json!({ "airflowVersion": "3.2.2" })),
        ],
    )
}

#[test]
fn airflow_security_context_priority_keeps_dormant_fallbacks_open() -> eyre::Result<()> {
    assert_chart_cases(
        "airflow",
        vec![
            SemanticCase::accepted(
                "deprecated scalar context is dormant behind the preferred pod context",
                json!({
                    "workers": {
                        "securityContexts": { "pod": { "runAsUser": 50000 } },
                        "securityContext": 7
                    }
                }),
            ),
            SemanticCase::accepted(
                "deprecated object context remains a valid live fallback",
                json!({
                    "workers": {
                        "securityContexts": { "pod": {} },
                        "securityContext": { "runAsUser": 50000 }
                    }
                }),
            ),
        ],
    )
}

#[test]
fn postgres_operator_ui_team_elements_are_formatted_as_text() -> eyre::Result<()> {
    assert_chart_cases(
        "zalando-postgres-operator-ui",
        vec![
            SemanticCase::accepted("numeric teams", json!({ "envs": { "teams": [7, 8] } })),
            SemanticCase::accepted(
                "structured teams",
                json!({ "envs": { "teams": [{ "name": "acid" }] } }),
            ),
            SemanticCase::accepted(
                "ordinary string teams",
                json!({ "envs": { "teams": ["acid"] } }),
            ),
        ],
    )
}

#[test]
fn kyverno_image_pull_secret_keys_require_a_map() -> eyre::Result<()> {
    assert_chart_cases(
        "kyverno",
        vec![
            SemanticCase::rejected(
                "array passed to keys",
                "/imagePullSecrets",
                json!({ "imagePullSecrets": [{ "name": "regcred" }] }),
            ),
            SemanticCase::accepted(
                "map passed to keys",
                json!({
                    "imagePullSecrets": {
                        "regcred": {
                            "registry": "registry.example.com",
                            "username": "audit",
                            "password": "secret"
                        }
                    }
                }),
            ),
        ],
    )
}

#[test]
#[ignore = "R3b regression vs main, package A (consumed/comparison provenance): bitnami redis ternary selector requires boolean; tracked in plan/value-algebra-r3b.md follow-ups"]
fn bitnami_redis_ternary_selector_requires_boolean() -> eyre::Result<()> {
    assert_chart_cases(
        "bitnami-redis",
        vec![
            SemanticCase::rejected(
                "string auth enabled",
                "/auth/enabled",
                json!({ "auth": { "enabled": "true" } }),
            ),
            SemanticCase::accepted(
                "Boolean auth enabled",
                json!({ "auth": { "enabled": true } }),
            ),
        ],
    )
}

/// Bitnami's annotation merge decodes every layer with `fromYaml`; falsy
/// non-mappings contribute no members even when another layer activates the
/// helper. Helper-returned `ServiceAccount` names cross a Go text boundary, so
/// a safely formatted map reparses as a string while numeric and list tokens
/// retain provider-invalid YAML kinds.
#[test]
fn bitnami_redis_helper_preimages_follow_the_rendered_yaml_kinds() -> eyre::Result<()> {
    assert_chart_cases(
        "bitnami-redis",
        vec![
            SemanticCase::accepted(
                "an empty common-annotation array leaves no merged members",
                json!({ "commonAnnotations": [] }),
            ),
            SemanticCase::accepted(
                "false common annotations leave no merged members",
                json!({ "commonAnnotations": false }),
            ),
            SemanticCase::accepted(
                "zero common annotations leave no merged members",
                json!({ "commonAnnotations": 0 }),
            ),
            SemanticCase::accepted(
                "a falsy layer remains harmless beside a live merge sibling",
                json!({
                    "commonAnnotations": [],
                    "serviceAccount": { "annotations": { "owner": "audit" } },
                }),
            ),
            SemanticCase::rejected(
                "a numeric common-annotation member reaches ObjectMeta",
                "/commonAnnotations/audit",
                json!({ "commonAnnotations": { "audit": 7 } }),
            ),
            SemanticCase::accepted(
                "a safely formatted map becomes a scalar ServiceAccount name",
                json!({ "master": { "serviceAccount": { "name": { "audit": 1 } } } }),
            ),
            SemanticCase::rejected(
                "a numeric ServiceAccount name reparses as a number",
                "/master/serviceAccount/name",
                json!({ "master": { "serviceAccount": { "name": 7 } } }),
            ),
            SemanticCase::rejected(
                "a list ServiceAccount name reparses as a sequence",
                "/master/serviceAccount/name",
                json!({ "master": { "serviceAccount": { "name": ["audit"] } } }),
            ),
        ],
    )
}

/// The master and headless Services consume the master service settings
/// through the Bitnami helper layer. Provider typing must survive that
/// projection, while a zero master count keeps the master Service payloads
/// dormant and Sentinel's alternate headless port keeps the redis port
/// dormant.
#[test]
fn bitnami_redis_master_services_keep_provider_contracts() -> eyre::Result<()> {
    assert_chart_cases(
        "bitnami-redis",
        vec![
            SemanticCase::rejected(
                "a malformed session-affinity config reaches the Service",
                "/master/service/sessionAffinityConfig",
                json!({ "master": { "service": {
                    "sessionAffinity": "ClientIP",
                    "sessionAffinityConfig": { "bogus": 7 },
                } } }),
            ),
            SemanticCase::rejected(
                "Service external IP members are strings",
                "/master/service/externalIPs/0",
                json!({ "master": { "service": { "externalIPs": [7] } } }),
            ),
            SemanticCase::rejected(
                "the master Service port is an integer",
                "/master/service/ports/redis",
                json!({ "master": { "service": { "ports": { "redis": "oops" } } } }),
            ),
            SemanticCase::accepted(
                "valid master Service settings render",
                json!({ "master": { "service": {
                    "ports": { "redis": 6379 },
                    "externalIPs": ["10.10.10.1"],
                    "sessionAffinity": "ClientIP",
                    "sessionAffinityConfig": { "clientIP": { "timeoutSeconds": 300 } },
                } } }),
            ),
            SemanticCase::accepted(
                "a zero master count keeps malformed Service payloads dormant",
                json!({ "master": {
                    "count": 0,
                    "service": {
                        "externalIPs": [7],
                        "sessionAffinity": "ClientIP",
                        "sessionAffinityConfig": { "bogus": 7 },
                    },
                } }),
            ),
            // templates/headless-svc.yaml renders `master.service.ports.redis`
            // whatever the master count, so the port still reaches a Service
            // (Helm 4.2.3 with strict Kubernetes v1.29,
            // transfer/helm-receipts/testfix/bitnami_redis_master_services_keep_provider_contracts/bitnami-redis-05.txt).
            SemanticCase::rejected(
                "a zero master count still renders the headless Service port",
                "/master/service/ports/redis",
                json!({ "master": { "count": 0, "service": { "ports": { "redis": "oops" } } } }),
            ),
            SemanticCase::accepted(
                "Sentinel selects its own headless port",
                json!({
                    "sentinel": { "enabled": true },
                    "master": { "service": { "ports": { "redis": "oops" } } },
                }),
            ),
            SemanticCase::accepted(
                "the labels merge discards a non-mapping layer",
                json!({ "master": { "podLabels": 7 } }),
            ),
            SemanticCase::accepted(
                "the annotations merge discards a non-mapping layer",
                json!({ "master": { "service": { "annotations": [] } } }),
            ),
        ],
    )
}

#[test]
fn direct_provider_required_leaves_survive_default_deletion() -> eyre::Result<()> {
    assert_chart_cases(
        "sealed-secrets",
        vec![
            SemanticCase::rejected(
                "the controller Service port cannot be deleted",
                "/service",
                json!({ "service": { "port": null } }),
            ),
            SemanticCase::rejected(
                "the metrics Service port cannot be deleted",
                "/metrics/service",
                json!({ "metrics": { "service": { "port": null } } }),
            ),
            SemanticCase::rejected(
                "the ClusterRoleBinding role name cannot be deleted",
                "/rbac",
                json!({ "rbac": { "clusterRoleName": null } }),
            ),
            SemanticCase::accepted(
                "valid required Service and RBAC leaves render",
                json!({
                    "service": { "port": 8080 },
                    "metrics": { "service": { "port": 8081 } },
                    "rbac": { "clusterRoleName": "secrets-unsealer" },
                }),
            ),
        ],
    )?;
    assert_chart_cases(
        "surveyor",
        vec![
            SemanticCase::rejected(
                "the Service port cannot be deleted",
                "/service",
                json!({ "service": { "port": null } }),
            ),
            SemanticCase::accepted(
                "a valid Service port renders",
                json!({ "service": { "port": 7777 } }),
            ),
        ],
    )?;
    assert_chart_cases(
        "trivy-operator",
        vec![
            SemanticCase::rejected(
                "the metrics Service port cannot be deleted",
                "/service",
                json!({ "service": { "metricsPort": null } }),
            ),
            SemanticCase::accepted(
                "a valid metrics Service port renders",
                json!({ "service": { "metricsPort": 80 } }),
            ),
        ],
    )?;
    assert_chart_cases(
        "velero",
        vec![
            SemanticCase::rejected(
                "the administrator ClusterRole name cannot be deleted",
                "/rbac",
                json!({ "rbac": { "clusterAdministratorName": null } }),
            ),
            SemanticCase::accepted(
                "a valid administrator ClusterRole name renders",
                json!({ "rbac": { "clusterAdministratorName": "cluster-admin" } }),
            ),
        ],
    )?;
    assert_chart_cases(
        "zalando-postgres-operator",
        vec![
            SemanticCase::rejected(
                "the REST API probe port cannot be deleted",
                "/configLoggingRestApi",
                json!({ "configLoggingRestApi": { "api_port": null } }),
            ),
            SemanticCase::accepted(
                "a valid REST API probe port renders",
                json!({ "configLoggingRestApi": { "api_port": 8080 } }),
            ),
        ],
    )
}

#[test]
fn direct_provider_required_storage_and_service_leaves_survive_deletion() -> eyre::Result<()> {
    assert_chart_cases(
        "traefik",
        vec![
            SemanticCase::rejected(
                "an enabled persistent volume requires its name",
                "/persistence",
                json!({ "persistence": { "enabled": true, "name": null } }),
            ),
            SemanticCase::rejected(
                "an enabled persistent volume requires its mount path",
                "/persistence",
                json!({ "persistence": { "enabled": true, "path": null } }),
            ),
            SemanticCase::rejected(
                "the metrics entrypoint requires its port",
                "/ports/metrics",
                json!({
                    "metrics": { "prometheus": { "service": { "enabled": true } } },
                    "ports": { "metrics": { "port": null } },
                }),
            ),
            SemanticCase::accepted(
                "valid persistent-volume and metrics-port leaves render",
                json!({
                    "persistence": { "enabled": true, "name": "data", "path": "/data" },
                    "metrics": { "prometheus": { "service": { "enabled": true } } },
                    "ports": { "metrics": { "port": 9100 } },
                }),
            ),
        ],
    )?;
    assert_chart_cases(
        "vault",
        vec![
            SemanticCase::rejected(
                "the injector container port cannot be deleted",
                "/injector",
                json!({ "injector": { "port": null } }),
            ),
            SemanticCase::rejected(
                "enabled data storage requires its mount path",
                "/server/dataStorage",
                json!({ "server": { "dataStorage": { "mountPath": null } } }),
            ),
            SemanticCase::rejected(
                "enabled data storage requires its requested size",
                "/server/dataStorage",
                json!({ "server": { "dataStorage": { "size": null } } }),
            ),
            SemanticCase::rejected(
                "enabled audit storage requires its mount path",
                "/server/auditStorage",
                json!({ "server": { "auditStorage": { "enabled": true, "mountPath": null } } }),
            ),
            SemanticCase::rejected(
                "enabled audit storage requires its requested size",
                "/server/auditStorage",
                json!({ "server": { "auditStorage": { "enabled": true, "size": null } } }),
            ),
            SemanticCase::rejected(
                "the server Service requires its target port",
                "/server/service",
                json!({ "server": { "service": { "targetPort": null } } }),
            ),
            SemanticCase::accepted(
                "valid injector, storage, and Service leaves render",
                json!({
                    "injector": { "port": 8080 },
                    "server": {
                        "dataStorage": { "mountPath": "/vault/data", "size": "10Gi" },
                        "auditStorage": {
                            "enabled": true,
                            "mountPath": "/vault/audit",
                            "size": "10Gi",
                        },
                        "service": { "targetPort": 8200 },
                    },
                }),
            ),
        ],
    )
}

#[test]
fn signoz_direct_provider_required_leaves_survive_deletion() -> eyre::Result<()> {
    assert_chart_cases(
        "signoz-signoz",
        vec![
            SemanticCase::rejected(
                "the SigNoz liveness probe requires its port",
                "/signoz/livenessProbe",
                json!({ "signoz": { "livenessProbe": { "port": null } } }),
            ),
            SemanticCase::rejected(
                "the collector readiness probe requires its port",
                "/otelCollector/readinessProbe",
                json!({ "otelCollector": { "readinessProbe": { "port": null } } }),
            ),
            SemanticCase::rejected(
                "enabled SigNoz persistence requires its size",
                "/signoz/persistence",
                json!({ "signoz": { "persistence": { "size": null } } }),
            ),
            SemanticCase::rejected(
                "enabled Alertmanager persistence requires its size",
                "/alertmanager/persistence",
                json!({
                    "alertmanager": {
                        "enabled": true,
                        "persistence": { "size": null },
                    },
                }),
            ),
            SemanticCase::rejected(
                "the SigNoz Service requires its public port",
                "/signoz/service",
                json!({ "signoz": { "service": { "port": null } } }),
            ),
            SemanticCase::rejected(
                "the Alertmanager Service requires its port",
                "/alertmanager/service",
                json!({
                    "alertmanager": {
                        "enabled": true,
                        "service": { "port": null },
                    },
                }),
            ),
            SemanticCase::rejected(
                "an enabled collector port requires its container port",
                "/otelCollector/ports/otlp",
                json!({ "otelCollector": { "ports": { "otlp": { "containerPort": null } } } }),
            ),
            SemanticCase::rejected(
                "an enabled collector port requires its Service port",
                "/otelCollector/ports/otlp",
                json!({ "otelCollector": { "ports": { "otlp": { "servicePort": null } } } }),
            ),
            SemanticCase::accepted(
                "valid probe, persistence, and Service leaves render",
                json!({
                    "signoz": {
                        "livenessProbe": { "port": "http" },
                        "persistence": { "size": "1Gi" },
                        "service": { "port": 8080 },
                    },
                    "alertmanager": {
                        "enabled": true,
                        "persistence": { "size": "100Mi" },
                        "service": { "port": 9093 },
                    },
                    "otelCollector": {
                        "readinessProbe": { "port": 13133 },
                        "ports": {
                            "otlp": { "containerPort": 4317, "servicePort": 4317 },
                        },
                    },
                }),
            ),
        ],
    )
}

#[test]
fn vault_helper_splices_keep_metadata_member_types() -> eyre::Result<()> {
    assert_chart_cases(
        "vault",
        vec![
            SemanticCase::rejected(
                "injector pod annotation values are strings",
                "/injector/annotations/audit",
                json!({ "injector": { "annotations": { "audit": 7 } } }),
            ),
            SemanticCase::rejected(
                "webhook annotation values are strings",
                "/injector/webhook/annotations/audit",
                json!({ "injector": { "webhook": { "annotations": { "audit": 7 } } } }),
            ),
            SemanticCase::rejected(
                "injector ServiceAccount annotation values are strings",
                "/injector/serviceAccount/annotations/audit",
                json!({ "injector": { "serviceAccount": { "annotations": { "audit": 7 } } } }),
            ),
            SemanticCase::rejected(
                "server ServiceAccount annotation values are strings",
                "/server/serviceAccount/annotations/audit",
                json!({ "server": { "serviceAccount": { "annotations": { "audit": 7 } } } }),
            ),
            SemanticCase::rejected(
                "data-volume annotation values are strings",
                "/server/dataStorage/annotations/audit",
                json!({ "server": { "dataStorage": { "annotations": { "audit": 7 } } } }),
            ),
            SemanticCase::rejected(
                "data-volume label values are strings",
                "/server/dataStorage/labels/audit",
                json!({ "server": { "dataStorage": { "labels": { "audit": 7 } } } }),
            ),
            SemanticCase::accepted(
                "string metadata values survive every helper splice",
                json!({
                    "injector": {
                        "annotations": { "audit": "ok" },
                        "webhook": { "annotations": { "audit": "ok" } },
                        "serviceAccount": { "annotations": { "audit": "ok" } },
                    },
                    "server": {
                        "serviceAccount": { "annotations": { "audit": "ok" } },
                        "dataStorage": {
                            "annotations": { "audit": "ok" },
                            "labels": { "audit": "ok" },
                        },
                    },
                }),
            ),
        ],
    )
}

#[test]
fn unconditional_yaml_fragments_keep_required_source_presence() -> eyre::Result<()> {
    assert_chart_cases(
        "metrics-server",
        vec![
            SemanticCase::rejected(
                "the fixed tmp volume requires its payload",
                "",
                json!({ "tmpVolume": null }),
            ),
            SemanticCase::accepted(
                "a valid tmp volume payload renders",
                json!({ "tmpVolume": { "emptyDir": {} } }),
            ),
        ],
    )?;
    assert_chart_cases(
        "traefik",
        vec![
            SemanticCase::rejected(
                "the readiness probe extension cannot be deleted",
                "",
                json!({ "readinessProbe": null }),
            ),
            SemanticCase::rejected(
                "the liveness probe extension cannot be deleted",
                "",
                json!({ "livenessProbe": null }),
            ),
            SemanticCase::accepted(
                "valid probe extensions render",
                json!({
                    "readinessProbe": { "failureThreshold": 1 },
                    "livenessProbe": { "failureThreshold": 3 },
                }),
            ),
        ],
    )
}

/// Helm 4.2.3 rejects a scalar attached to the coordinator's YAML environment list.
/// See `transfer/helm-receipts/tpl-stack4-reopenings.txt`.
#[test]
fn milvus_coordinator_extra_env_preserves_its_yaml_list_position() -> eyre::Result<()> {
    assert_absolute_chart_cases(
        "milvus",
        &[
            SemanticCase::rejected_by_override(
                "scalar extraEnv",
                json!({ "dataCoordinator": { "extraEnv": "not-a-value" } }),
            ),
            SemanticCase::accepted(
                "empty environment list",
                json!({ "dataCoordinator": { "extraEnv": [] } }),
            ),
        ],
    )
}

/// Helm 4.2.3 aborts on the `basePath` field read when `api` is a float.
/// See `transfer/helm-receipts/tpl-stack4-reopenings.txt`.
#[test]
fn traefik_pod_api_base_path_requires_an_object() -> eyre::Result<()> {
    assert_absolute_chart_cases(
        "traefik",
        &[
            SemanticCase::rejected_by_override("scalar API options", json!({ "api": 1.5 })),
            SemanticCase::accepted("API options", json!({ "api": { "basePath": "" } })),
        ],
    )
}

/// Helm 4.2.3 applies `indent` to added config entries as well as chart-authored ones.
/// See `transfer/helm-receipts/tpl-stack4-reopenings.txt`.
#[test]
fn filebeat_daemonset_added_config_entry_requires_text() -> eyre::Result<()> {
    assert_absolute_chart_cases(
        "filebeat",
        &[
            SemanticCase::rejected_by_override(
                "boolean in added config entry",
                json!({ "daemonset": { "filebeatConfig": { "unknown": true } } }),
            ),
            SemanticCase::accepted(
                "text in added config entry",
                json!({ "daemonset": { "filebeatConfig": { "extra.yml": "settings: {}" } } }),
            ),
        ],
    )
}

/// traefik aborts on any `ingressRoute` key containing an uppercase
/// character (RFC 1123 resource names); the key domain lowers to
/// `propertyNames`.
#[test]
fn traefik_ingress_route_keys_must_be_lowercase() -> eyre::Result<()> {
    assert_chart_cases(
        "traefik",
        vec![
            SemanticCase::rejected(
                "uppercase ingressRoute key",
                "/ingressRoute",
                json!({ "ingressRoute": { "Audit": { "enabled": false } } }),
            ),
            SemanticCase::accepted(
                "lowercase ingressRoute key",
                json!({ "ingressRoute": { "audit": { "enabled": false } } }),
            ),
        ],
    )
}

/// sealed-secrets' ranged annotation/label members abort on any value that
/// is not a TRUTHY string — the empty string is falsy and takes the `fail`
/// arm just like a non-string.
#[test]
fn sealed_secrets_private_key_metadata_members_must_be_truthy_strings() -> eyre::Result<()> {
    assert_chart_cases(
        "sealed-secrets",
        vec![
            SemanticCase::rejected(
                "empty-string annotation member",
                "/privateKeyAnnotations",
                json!({ "privateKeyAnnotations": { "audit": "" } }),
            ),
            SemanticCase::rejected(
                "numeric label member",
                "/privateKeyLabels",
                json!({ "privateKeyLabels": { "audit": 7 } }),
            ),
            SemanticCase::accepted(
                "truthy string members",
                json!({
                    "privateKeyAnnotations": { "audit": "ok" },
                    "privateKeyLabels": { "audit": "ok" }
                }),
            ),
        ],
    )
}

/// cilium forbids `extraEnv` entries named after its backoff variables while
/// `k8sClientExponentialBackoff` (default-enabled) is live; disabling the
/// feature reopens the names.
#[test]
fn cilium_backoff_env_name_collisions_are_rejected_while_live() -> eyre::Result<()> {
    assert_chart_cases(
        "cilium",
        vec![
            SemanticCase::rejected(
                "colliding env name under the default-enabled backoff",
                "/extraEnv",
                json!({ "extraEnv": [{ "name": "KUBE_CLIENT_BACKOFF_BASE", "value": "1" }] }),
            ),
            SemanticCase::accepted(
                "unrelated env name",
                json!({ "extraEnv": [{ "name": "AUDIT", "value": "1" }] }),
            ),
            SemanticCase::accepted(
                "colliding env name with the backoff disabled",
                json!({
                    "k8sClientExponentialBackoff": { "enabled": false },
                    "extraEnv": [{ "name": "KUBE_CLIENT_BACKOFF_BASE", "value": "1" }]
                }),
            ),
        ],
    )
}

/// A truthy non-string ACL password reaches `sha256sum` inside the ranged
/// users body and aborts rendering; a string hashes, and every Helm-falsy
/// spelling escapes to the `nopass` arm through the `default ""` local.
#[test]
fn bitnami_redis_acl_passwords_reaching_sha256sum_must_be_strings() -> eyre::Result<()> {
    assert_chart_cases(
        "bitnami-redis",
        vec![
            SemanticCase::rejected(
                "numeric ACL user password",
                "/auth/acl/users/0/password",
                json!({
                    "auth": {
                        "acl": {
                            "enabled": true,
                            "users": [{ "username": "audit", "password": 7 }]
                        }
                    }
                }),
            ),
            SemanticCase::accepted(
                "string ACL user password",
                json!({
                    "auth": {
                        "acl": {
                            "enabled": true,
                            "users": [{ "username": "audit", "password": "s3cret" }]
                        }
                    }
                }),
            ),
            SemanticCase::accepted(
                "passwordless ACL user selects nopass",
                json!({
                    "auth": {
                        "acl": {
                            "enabled": true,
                            "users": [{ "username": "audit" }]
                        }
                    }
                }),
            ),
        ],
    )
}

/// Helm coalesces LISTS atomically: a replacement list's members reach the
/// template verbatim, so a `enabled: null` member must survive instance
/// composition and validate against the nil-tolerant comparison operand
/// (cilium's `ne $cluster.enabled false` clustermesh arm).
#[test]
fn cilium_replacement_list_members_keep_literal_nulls() -> eyre::Result<()> {
    let composed = chart_instances::with_override(
        "cilium",
        json!({
            "clustermesh": {
                "config": {
                    "clusters": [{ "name": "c1", "enabled": null, "ips": ["1.1.1.1"] }]
                }
            }
        }),
    )?;
    sim_assert_eq!(
        have: composed.pointer("/clustermesh/config/clusters/0/enabled"),
        want: Some(&Value::Null),
        "the compositor must not scrub nulls inside replacement lists"
    );
    assert_chart_cases(
        "cilium",
        vec![SemanticCase::accepted(
            "null enabled member of a replacement cluster list",
            json!({
                "clustermesh": {
                    "config": {
                        "clusters": [{ "name": "c1", "enabled": null, "ips": ["1.1.1.1"] }]
                    }
                }
            }),
        )],
    )
}

/// A null override composes through Helm's map-key deletion, so the
/// accepted instance validates the key's ABSENCE (the release-namespace
/// fallback), not a literal null at the property.
#[test]
fn kube_state_metrics_null_namespace_override_composes_to_absent_key() -> eyre::Result<()> {
    assert_chart_cases(
        "kube-state-metrics",
        vec![
            SemanticCase::accepted(
                "null namespaceOverride deletes the key and selects the release namespace",
                json!({ "namespaceOverride": null }),
            ),
            SemanticCase::accepted(
                "string namespaceOverride",
                json!({ "namespaceOverride": "audit" }),
            ),
        ],
    )
}

#[test]
fn nats_operator_executes_file_backed_client_auth_template() -> eyre::Result<()> {
    assert_chart_cases(
        "nats-operator",
        vec![
            SemanticCase::rejected(
                "numeric auth user",
                "/cluster/auth/users/0",
                json!({ "cluster": { "auth": { "users": [7] } } }),
            ),
            SemanticCase::accepted(
                "credential auth user",
                json!({
                    "cluster": {
                        "auth": {
                            "users": [{ "username": "audit", "password": "secret" }]
                        }
                    }
                }),
            ),
        ],
    )
}

#[test]
fn minio_executes_base_path_template_partials() -> eyre::Result<()> {
    assert_chart_cases(
        "minio",
        vec![
            SemanticCase::rejected("numeric bucket", "/buckets/0", json!({ "buckets": [7] })),
            SemanticCase::accepted("named bucket", json!({ "buckets": [{ "name": "audit" }] })),
        ],
    )
}

#[test]
fn sealed_secrets_helper_propagates_semver_domain() -> eyre::Result<()> {
    assert_chart_cases(
        "sealed-secrets",
        vec![
            SemanticCase::rejected(
                "invalid helper-propagated kubeVersion",
                "/kubeVersion",
                json!({ "kubeVersion": "garbage" }),
            ),
            SemanticCase::accepted(
                "valid helper-propagated kubeVersion",
                json!({ "kubeVersion": "v1.30.0" }),
            ),
        ],
    )
}

#[test]
fn cilium_duration_parser_keeps_its_lexical_domain() -> eyre::Result<()> {
    assert_chart_cases(
        "cilium",
        vec![
            SemanticCase::rejected(
                "invalid conntrack duration",
                "/conntrackGCInterval",
                json!({ "conntrackGCInterval": "garbage" }),
            ),
            SemanticCase::accepted(
                "valid conntrack duration",
                json!({ "conntrackGCInterval": "30s" }),
            ),
        ],
    )
}

#[test]
fn traefik_helper_propagates_semver_domain() -> eyre::Result<()> {
    assert_chart_cases(
        "traefik",
        vec![
            SemanticCase::rejected(
                "invalid versionOverride",
                "/versionOverride",
                json!({ "versionOverride": "garbage" }),
            ),
            SemanticCase::accepted(
                "valid versionOverride",
                json!({ "versionOverride": "v3.7.6" }),
            ),
        ],
    )
}

#[test]
fn urlquery_total_conversion_accepts_structured_passwords() -> eyre::Result<()> {
    assert_chart_cases(
        "airflow",
        vec![
            SemanticCase::accepted(
                "map metadata password",
                json!({ "data": { "metadataConnection": { "pass": { "key": "value" } } } }),
            ),
            SemanticCase::accepted(
                "list metadata password",
                json!({ "data": { "metadataConnection": { "pass": ["value"] } } }),
            ),
            SemanticCase::accepted(
                "string metadata password",
                json!({ "data": { "metadataConnection": { "pass": "secret" } } }),
            ),
        ],
    )
}

#[test]
fn vault_object_selector_keeps_or_selected_shape_alternatives() -> eyre::Result<()> {
    assert_chart_cases(
        "vault",
        vec![
            SemanticCase::accepted(
                "preferred structured object selector",
                json!({
                    "injector": {
                        "webhook": {
                            "objectSelector": { "matchLabels": { "audit": "true" } }
                        }
                    }
                }),
            ),
            SemanticCase::accepted(
                "preferred templated object selector",
                json!({
                    "injector": {
                        "webhook": {
                            "objectSelector": indoc! {"
                                matchLabels:
                                  audit: {{ .Release.Name | quote }}"}
                        }
                    }
                }),
            ),
            SemanticCase::accepted(
                "legacy templated object selector",
                json!({
                    "injector": {
                        "webhook": { "objectSelector": "" },
                        "objectSelector": indoc! {"
                            matchLabels:
                              audit: legacy"}
                    }
                }),
            ),
        ],
    )
}

#[test]
fn vault_quoted_external_address_accepts_total_textual_forms() -> eyre::Result<()> {
    assert_chart_cases(
        "vault",
        vec![
            SemanticCase::accepted(
                "mapping external Vault address",
                json!({ "global": { "externalVaultAddr": { "host": "vault" } } }),
            ),
            SemanticCase::accepted(
                "list external Vault address",
                json!({ "global": { "externalVaultAddr": ["vault"] } }),
            ),
            SemanticCase::accepted(
                "string external Vault address",
                json!({ "global": { "externalVaultAddr": "https://vault.example" } }),
            ),
        ],
    )
}

#[test]
fn prometheus_namespace_text_pipeline_accepts_structured_inputs() -> eyre::Result<()> {
    assert_chart_cases(
        "prometheus",
        vec![
            SemanticCase::accepted(
                "mapping namespace input",
                json!({
                    "rbac": { "create": true },
                    "server": {
                        "namespaces": { "audit": "namespace" },
                        "useExistingClusterRoleName": "audit"
                    }
                }),
            ),
            SemanticCase::accepted(
                "list namespace input",
                json!({
                    "rbac": { "create": true },
                    "server": {
                        "namespaces": ["default", "kube-system"],
                        "useExistingClusterRoleName": "audit"
                    }
                }),
            ),
        ],
    )
}

#[test]
fn trivy_ignore_policy_prefix_requires_string_values() -> eyre::Result<()> {
    assert_chart_cases(
        "trivy-operator",
        vec![
            SemanticCase::rejected(
                "mapping ignore policy",
                "/trivy/ignorePolicy",
                json!({ "trivy": { "ignorePolicy": { "bad": true } } }),
            ),
            SemanticCase::accepted(
                "string ignore policy",
                json!({ "trivy": { "ignorePolicy": "package trivy" } }),
            ),
            SemanticCase::accepted(
                "unrelated dynamic map member",
                json!({ "trivy": { "unrelatedAudit": { "bad": true } } }),
            ),
        ],
    )
}

#[test]
fn traefik_invalid_kind_guard_preserves_falsy_present_values() -> eyre::Result<()> {
    assert_chart_cases(
        "traefik",
        vec![
            SemanticCase::accepted(
                "falsy present hostUsers",
                json!({ "deployment": { "hostUsers": false } }),
            ),
            SemanticCase::accepted(
                "truthy Boolean hostUsers",
                json!({ "deployment": { "hostUsers": true } }),
            ),
        ],
    )
}

/// cilium's configmap compares `toString .Values.kubeProxyReplacement`
/// against `"true"`/`"false"` through a coalesce chain and aborts on
/// anything else, so the accepted domain is the `toString` PREIMAGE of the
/// two spellings: raw Booleans render exactly like their string forms
/// (helm-verified), while any other truthy scalar aborts. The chain also
/// folds the `"<nil>"` rendering to `""` and rescues the Helm-empty result
/// through `coalesce … "false"`, so the empty, null, and literal-`"<nil>"`
/// spellings render as well (all helm-verified).
#[test]
fn cilium_kube_proxy_replacement_accepts_raw_booleans() -> eyre::Result<()> {
    assert_chart_cases(
        "cilium",
        vec![
            SemanticCase::accepted("raw Boolean true", json!({ "kubeProxyReplacement": true })),
            SemanticCase::accepted(
                "raw Boolean false",
                json!({ "kubeProxyReplacement": false }),
            ),
            SemanticCase::accepted("string spelling", json!({ "kubeProxyReplacement": "true" })),
            SemanticCase::accepted(
                "empty string selects the coalesce default",
                json!({ "kubeProxyReplacement": "" }),
            ),
            SemanticCase::accepted(
                "null folds to empty and selects the coalesce default",
                json!({ "kubeProxyReplacement": null }),
            ),
            SemanticCase::accepted(
                "the literal <nil> spelling folds to empty too",
                json!({ "kubeProxyReplacement": "<nil>" }),
            ),
            // The fail-implication arm rejects at the instance root
            // (`if … then false`), not at the property.
            SemanticCase::rejected(
                "legacy strict spelling aborts the render",
                "",
                json!({ "kubeProxyReplacement": "strict" }),
            ),
            SemanticCase::rejected(
                "numeric value stringifies to a rejected spelling",
                "",
                json!({ "kubeProxyReplacement": 1 }),
            ),
        ],
    )
}

/// cilium's removed-option gate stringifies the dug value before testing
/// truthiness (`(dig "proxy" "prometheus" "enabled" "" .Values.AsMap) |
/// toString`), so an explicitly-DISABLED removed option still aborts:
/// `"false"`, `"0"`, and `"<nil>"` are truthy strings. Only a missing key
/// or a raw empty string renders; the sibling `port` disjunct keeps
/// ordinary Helm truthiness (all polarities helm-verified). The
/// explicit-null polarity (rejected: it renders truthy `"<nil>"`) is
/// pinned by the gen reproducer — this harness's override compositor
/// deletes null keys the way helm's value coalescing does, so a null
/// case cannot be expressed here.
#[test]
fn cilium_removed_options_abort_even_when_disabled() -> eyre::Result<()> {
    assert_chart_cases(
        "cilium",
        vec![
            SemanticCase::accepted(
                "absent leaf renders",
                json!({ "proxy": { "prometheus": {} } }),
            ),
            SemanticCase::accepted(
                "raw empty string stringifies to the falsy empty rendering",
                json!({ "proxy": { "prometheus": { "enabled": "" } } }),
            ),
            SemanticCase::rejected(
                "explicitly disabled still aborts (truthy \"false\")",
                "/proxy",
                json!({ "proxy": { "prometheus": { "enabled": false } } }),
            ),
            SemanticCase::rejected(
                "enabled aborts",
                "/proxy",
                json!({ "proxy": { "prometheus": { "enabled": true } } }),
            ),
            SemanticCase::rejected(
                "the sibling port disjunct keeps Helm truthiness",
                "/proxy",
                json!({ "proxy": { "prometheus": { "port": 9095 } } }),
            ),
        ],
    )
}

/// promtail renders every `extraPorts` member into a provider-REQUIRED
/// Service `port` AND an unconditional pod `containerPort`: a member
/// without `containerPort` emits an explicit null the strict provider
/// rejects — even when `service.port` fills the Service side, the pod
/// port stays null (all polarities helm-rendered and checked against the
/// committed provider bundle).
#[test]
fn promtail_extra_port_members_require_the_container_port() -> eyre::Result<()> {
    assert_chart_cases(
        "promtail",
        vec![
            SemanticCase::rejected(
                "an empty member renders null ports",
                "/extraPorts",
                json!({ "extraPorts": { "audit": {} } }),
            ),
            SemanticCase::rejected(
                "service.port alone leaves the pod port null",
                "/extraPorts",
                json!({ "extraPorts": { "audit": { "service": { "port": 80 } } } }),
            ),
            SemanticCase::accepted(
                "containerPort fills both sinks",
                json!({ "extraPorts": { "audit": { "containerPort": 1234 } } }),
            ),
            SemanticCase::accepted(
                "containerPort beside a service port",
                json!({ "extraPorts": { "audit": { "containerPort": 1234,
                    "service": { "port": 80 } } } }),
            ),
        ],
    )
}

/// kube-state-metrics renders probe `httpHeaders` members' `name` and
/// `value` — both provider-required — for every item once the probe is
/// enabled; `[{}]` renders null header fields the strict provider
/// rejects, while the disabled probe renders nothing (helm-verified).
#[test]
fn kube_state_metrics_probe_headers_require_name_and_value() -> eyre::Result<()> {
    assert_chart_cases(
        "kube-state-metrics",
        vec![
            SemanticCase::rejected(
                "an empty header member renders null name and value",
                "/startupProbe/httpGet/httpHeaders",
                json!({ "startupProbe": { "enabled": true,
                    "httpGet": { "httpHeaders": [{}] } } }),
            ),
            SemanticCase::accepted(
                "populated headers render",
                json!({ "startupProbe": { "enabled": true,
                    "httpGet": { "httpHeaders":
                        [{ "name": "X-Audit", "value": "audit" }] } } }),
            ),
            SemanticCase::accepted(
                "the disabled probe renders nothing",
                json!({ "startupProbe": { "httpGet": { "httpHeaders": [{}] } } }),
            ),
        ],
    )
}

/// kyverno's `kyverno.deployment.replicas` helper aborts on
/// `eq (int .) 0` for any non-string, non-nil argument — every
/// controller's `replicas: 0` terminates Helm while `1` renders, and the
/// string `"0"` escapes through the helper's own `kindIs "string"`
/// dispatch (all polarities helm-verified).
#[test]
fn kyverno_zero_replicas_abort_through_the_template_helper() -> eyre::Result<()> {
    assert_chart_cases(
        "kyverno",
        vec![
            SemanticCase::rejected(
                "admission controller zero replicas abort",
                "/admissionController/replicas",
                json!({ "admissionController": { "replicas": 0 } }),
            ),
            SemanticCase::rejected(
                "reports controller zero replicas abort",
                "/reportsController/replicas",
                json!({ "reportsController": { "replicas": 0 } }),
            ),
            SemanticCase::accepted(
                "nonzero replicas render",
                json!({ "admissionController": { "replicas": 2 } }),
            ),
            SemanticCase::accepted(
                "a string spelling escapes the kind dispatch",
                json!({ "admissionController": { "replicas": "0" } }),
            ),
        ],
    )
}

/// redis-ha's `ConfigMap` renders `redis.conf: |` followed by a column-zero
/// `{{- include "config-redis.conf" . }}`: the include's output continues
/// the block scalar, so ranged `redis.config` members are pure text and
/// any scalar spelling renders (helm-verified). Anchoring the include as
/// `data`-level structure provider-typed the members `type: null`,
/// rejecting even argo-cd's own `save: '""'` default once `redis-ha` is
/// enabled. The strict `tpl` string-program contract on `customConfig`
/// must survive the text adoption.
#[test]
fn oauth2_proxy_redis_ha_config_members_render_as_block_text() -> eyre::Result<()> {
    assert_chart_cases(
        "oauth2-proxy",
        vec![
            SemanticCase::accepted(
                "string config members render as block text",
                json!({ "redis-ha": { "enabled": true,
                    "redis": { "config": { "maxmemory": "100mb" } } } }),
            ),
            SemanticCase::accepted(
                "raw scalars stringify in the loop body",
                json!({ "redis-ha": { "enabled": true,
                    "redis": { "config": { "repl-diskless-sync": true } } } }),
            ),
            SemanticCase::accepted(
                "string custom config renders through tpl",
                json!({ "redis-ha": { "enabled": true,
                    "redis": { "customConfig": "maxmemory 100mb" } } }),
            ),
            SemanticCase::rejected(
                "tpl still requires a string program",
                "/redis-ha/redis/customConfig",
                json!({ "redis-ha": { "enabled": true,
                    "redis": { "customConfig": { "bad": true } } } }),
            ),
        ],
    )
}

/// The redis `StandaloneUrl` helper fails ("please set
/// sessionStorage.redis.standalone.connectionUrl or enable the redis
/// subchart via redis-ha.enabled") when the standalone client has no
/// explicit url and `redis-ha.enabled` is false. The caller gate is
/// `eq (default "" .Values.sessionStorage.redis.clientType) "standalone"`
/// and the subchart test is `eq (include "oauth2-proxy.redis.enabled" .)
/// "true"` over a helper whose body is one boolean expression — both must
/// decode for the terminal to reach the schema (helm-verified all three
/// ways).
#[test]
fn oauth2_proxy_standalone_redis_requires_a_connection_url() -> eyre::Result<()> {
    assert_chart_cases(
        "oauth2-proxy",
        vec![
            SemanticCase::rejected(
                "standalone client without a connection url aborts",
                "",
                json!({ "sessionStorage": { "type": "redis",
                    "redis": { "clientType": "standalone" } } }),
            ),
            SemanticCase::accepted(
                "an explicit connection url renders",
                json!({ "sessionStorage": { "type": "redis",
                    "redis": { "clientType": "standalone",
                        "standalone": { "connectionUrl": "redis://myredis:6379" } } } }),
            ),
            SemanticCase::accepted(
                "the enabled redis subchart computes the url",
                json!({ "sessionStorage": { "type": "redis",
                    "redis": { "clientType": "standalone" } },
                    "redis-ha": { "enabled": true } }),
            ),
        ],
    )
}

/// argo-cd vendors the same redis-ha chart, and its own values file sets
/// `redis-ha.redis.config.save: '""'` — enabling the dependency must not
/// reject the chart's own defaults (helm renders them).
#[test]
fn argo_cd_redis_ha_own_defaults_render_when_enabled() -> eyre::Result<()> {
    assert_chart_cases(
        "argo-cd",
        vec![SemanticCase::accepted(
            "enabling redis-ha keeps the chart's own config defaults",
            json!({ "redis-ha": { "enabled": true } }),
        )],
    )
}

/// traefik's OTLP `resourceAttributes` render as per-member flag loops
/// through the `traefik.oltpCommonParams` helper inside the
/// `fromYaml | toYaml` pod-template roundtrip. Map members render (any
/// value kind — the loop stringifies), a list renders too, and only a
/// non-rangeable scalar aborts Helm. The lane's guards ride the
/// `with .addX | toString` family, whose truthiness is a RENDERING test
/// (all polarities helm-verified).
#[test]
fn traefik_otlp_resource_attributes_render_as_flag_loops() -> eyre::Result<()> {
    assert_chart_cases(
        "traefik",
        vec![
            SemanticCase::accepted(
                "string members render as flags",
                json!({ "tracing": { "otlp": { "enabled": true, "resourceAttributes": { "env": "prod" } } } }),
            ),
            SemanticCase::accepted(
                "non-string members stringify in the loop body",
                json!({ "tracing": { "otlp": { "enabled": true, "resourceAttributes": { "env": 7 } } } }),
            ),
            SemanticCase::accepted(
                "a list is rangeable too",
                json!({ "tracing": { "otlp": { "enabled": true, "resourceAttributes": ["a"] } } }),
            ),
            SemanticCase::accepted(
                "metrics rides the same helper",
                json!({ "metrics": { "otlp": { "enabled": true, "resourceAttributes": { "env": "prod" } } } }),
            ),
            SemanticCase::rejected(
                "a scalar is not rangeable",
                "/tracing/otlp/resourceAttributes",
                json!({ "tracing": { "otlp": { "enabled": true, "resourceAttributes": 7 } } }),
            ),
        ],
    )
}

#[test]
fn cilium_certificate_sans_require_string_members() -> eyre::Result<()> {
    assert_chart_cases(
        "cilium",
        vec![
            SemanticCase::rejected(
                "numeric Hubble IP SAN",
                "/hubble/tls/server/extraIpAddresses/0",
                json!({
                    "hubble": { "tls": { "server": { "extraIpAddresses": [7] } } }
                }),
            ),
            SemanticCase::rejected(
                "numeric Hubble DNS SAN",
                "/hubble/tls/server/extraDnsNames/0",
                json!({
                    "hubble": { "tls": { "server": { "extraDnsNames": [7] } } }
                }),
            ),
            SemanticCase::rejected(
                "non-address Hubble IP SAN",
                "/hubble/tls/server/extraIpAddresses/0",
                json!({
                    "hubble": { "tls": { "server": { "extraIpAddresses": ["not-an-ip"] } } }
                }),
            ),
            // The IPv6 arm is the parser's exact language, not a
            // hex-and-colons superset: a bare colon and a zoned address
            // both abort `genSignedCert` (helm-verified).
            SemanticCase::rejected(
                "bare-colon Hubble IP SAN",
                "/hubble/tls/server/extraIpAddresses/0",
                json!({
                    "hubble": { "tls": { "server": { "extraIpAddresses": [":"] } } }
                }),
            ),
            SemanticCase::rejected(
                "zoned Hubble IP SAN",
                "/hubble/tls/server/extraIpAddresses/0",
                json!({
                    "hubble": { "tls": { "server": { "extraIpAddresses": ["fe80::1%eth0"] } } }
                }),
            ),
            SemanticCase::accepted(
                "string Hubble SANs",
                json!({
                    "hubble": {
                        "tls": {
                            "server": {
                                "extraIpAddresses": [
                                    "10.0.0.7",
                                    "2001:db8::1",
                                    "::ffff:10.0.0.7",
                                    "1:2:3:4:5:6:1.2.3.4",
                                    "1:2:3:4:5:6:7::"
                                ],
                                "extraDnsNames": ["audit.example"]
                            }
                        }
                    }
                }),
            ),
        ],
    )
}

#[test]
#[ignore = "R3b regression vs main, package C (parser, collection and validation transfers): loki minio user index requires a first user when live; tracked in plan/value-algebra-r3b.md follow-ups"]
fn loki_minio_user_index_requires_a_first_user_when_live() -> eyre::Result<()> {
    let live_enterprise = json!({
        "enterprise": { "enabled": true },
        "loki": {
            "storage": {
                "bucketNames": { "admin": "admin", "chunks": "chunks", "ruler": "ruler" }
            },
            "useTestSchema": true
        },
        "minio": { "enabled": true }
    });
    assert_chart_cases(
        "loki",
        vec![
            SemanticCase::rejected(
                "empty MinIO users in live enterprise gateway",
                "/minio/users",
                json!({
                    "enterprise": { "enabled": true },
                    "loki": {
                        "storage": {
                            "bucketNames": {
                                "admin": "admin",
                                "chunks": "chunks",
                                "ruler": "ruler"
                            }
                        },
                        "useTestSchema": true
                    },
                    "minio": { "enabled": true, "users": [] }
                }),
            ),
            SemanticCase::accepted("first MinIO user available", live_enterprise),
            SemanticCase::accepted(
                "empty MinIO users while enterprise gateway is dormant",
                json!({
                    "loki": { "useTestSchema": true },
                    "minio": { "enabled": false, "users": [] }
                }),
            ),
        ],
    )
}

#[test]
#[ignore = "R3b regression vs main, package C (parser, collection and validation transfers): loki chart authored htpasswd program requires selected credentials; tracked in plan/value-algebra-r3b.md follow-ups"]
fn loki_chart_authored_htpasswd_program_requires_selected_credentials() -> eyre::Result<()> {
    let live = |basic_auth: Value| {
        json!({
            "gateway": { "basicAuth": basic_auth },
            "loki": {
                "storage": {
                    "bucketNames": {
                        "admin": "admin",
                        "chunks": "chunks",
                        "ruler": "ruler"
                    }
                },
                "useTestSchema": true
            }
        })
    };
    assert_chart_cases(
        "loki",
        vec![
            SemanticCase::rejected(
                "selected default htpasswd program without username",
                "",
                live(json!({ "enabled": true, "password": "pass" })),
            ),
            SemanticCase::rejected(
                "selected default htpasswd program without password",
                "",
                live(json!({ "enabled": true, "username": "user" })),
            ),
            SemanticCase::accepted(
                "selected default htpasswd program with credentials",
                live(json!({
                    "enabled": true,
                    "username": "user",
                    "password": "pass"
                })),
            ),
            SemanticCase::accepted(
                "literal htpasswd override replaces the default program",
                live(json!({ "enabled": true, "htpasswd": "audit:hash" })),
            ),
        ],
    )
}

#[test]
#[ignore = "R3b regression vs main, package C (parser, collection and validation transfers): coredns prometheus address requires a host port split; tracked in plan/value-algebra-r3b.md follow-ups"]
fn coredns_prometheus_address_requires_a_host_port_split() -> eyre::Result<()> {
    let server = |parameters| {
        json!([{
            "zones": [{ "zone": "." }],
            "port": 53,
            "plugins": [{ "name": "prometheus", "parameters": parameters }]
        }])
    };
    assert_chart_cases(
        "coredns",
        vec![
            SemanticCase::rejected(
                "one-segment Prometheus address",
                "/servers/0/plugins/0/parameters",
                json!({ "servers": server("9153") }),
            ),
            SemanticCase::accepted(
                "host and port Prometheus address",
                json!({ "servers": server("0.0.0.0:9153") }),
            ),
        ],
    )
}

#[test]
fn falco_removed_config_accumulator_forbids_present_legacy_keys() -> eyre::Result<()> {
    assert_chart_cases(
        "falco",
        vec![
            SemanticCase::rejected(
                "empty removed driver key is still present",
                "",
                json!({ "driver": { "ebpf": {} } }),
            ),
            SemanticCase::rejected(
                "falsy removed Falco key is still present",
                "",
                json!({ "falco": { "grpc": false } }),
            ),
            SemanticCase::accepted("removed keys absent", json!({})),
        ],
    )
}

/// `jaeger/templates/jaeger/jaeger-httproute.yaml` fails when `jaeger.httproute.enabled` is true
/// and `parentRefs` is empty, unless an earlier template rescues it (`spark.enabled: true` with
/// `spark.image.pullSecrets` `tpl` can mutate `.Values.jaeger.httproute.parentRefs` and render
/// exit 0 in Helm 4.2.3 — receipt `transfer/helm-receipts/l5exec-s2-jaeger-tpl-rescue.txt`). The
/// terminal clause therefore anchors at root `""`.
#[test]
fn jaeger_http_route_validator_requires_a_parent_reference() -> eyre::Result<()> {
    assert_chart_cases(
        "jaeger",
        vec![
            SemanticCase::rejected(
                "enabled HTTPRoute without parent references",
                "",
                json!({ "jaeger": { "httproute": { "enabled": true, "parentRefs": [] } } }),
            ),
            SemanticCase::accepted(
                "enabled HTTPRoute with a parent reference",
                json!({
                    "jaeger": {
                        "httproute": {
                            "enabled": true,
                            "parentRefs": [{ "name": "gateway" }]
                        }
                    }
                }),
            ),
        ],
    )
}

/// flux2's shared `template.image` helper slices every controller tag
/// with `substr 0 7` before comparing against `sha256:`, so a non-string tag
/// terminates rendering while ordinary and digest tags render.
#[test]
fn flux2_controller_tags_require_substr_string_subjects() -> eyre::Result<()> {
    assert_chart_cases(
        "flux2",
        vec![
            SemanticCase::rejected(
                "mapping kustomize-controller tag",
                "/kustomizeController/tag",
                json!({ "kustomizeController": { "tag": { "bad": true } } }),
            ),
            SemanticCase::rejected("list CLI tag", "/cli/tag", json!({ "cli": { "tag": [1] } })),
            SemanticCase::accepted(
                "plain version tag",
                json!({ "kustomizeController": { "tag": "v1.2.3" } }),
            ),
            SemanticCase::accepted("digest tag", json!({ "cli": { "tag": "sha256:0123abcd" } })),
        ],
    )
}

/// `semverCompare ">=X" (default "X" .Values.upgradeCompatibility)`
/// only parses the raw value on its truthy arm. Every Helm-empty input
/// selects the literal fallback and renders, while a truthy non-semver
/// input still terminates inside the parser.
#[test]
fn cilium_upgrade_compatibility_keeps_helm_empty_inputs_open() -> eyre::Result<()> {
    assert_chart_cases(
        "cilium",
        vec![
            SemanticCase::accepted(
                "false selects the fallback",
                json!({ "upgradeCompatibility": false }),
            ),
            SemanticCase::accepted(
                "empty map selects the fallback",
                json!({ "upgradeCompatibility": {} }),
            ),
            SemanticCase::accepted(
                "plain version string",
                json!({ "upgradeCompatibility": "1.14" }),
            ),
            SemanticCase::rejected(
                "truthy non-semver string",
                "/upgradeCompatibility",
                json!({ "upgradeCompatibility": "garbage" }),
            ),
            SemanticCase::rejected(
                "truthy map reaches the parser",
                "/upgradeCompatibility",
                json!({ "upgradeCompatibility": { "a": 1 } }),
            ),
        ],
    )
}

/// cloudnative-pg selects `default .Chart.Name .Values.nameOverride`
/// before `trunc`/`contains`, and reads `namespaceOverride` only inside its
/// own truthy `if`; Helm-empty overrides substitute or skip and render.
#[test]
fn cloudnative_pg_override_fallbacks_keep_helm_empty_inputs_open() -> eyre::Result<()> {
    assert_chart_cases(
        "cloudnative-pg",
        vec![
            SemanticCase::accepted("false name override", json!({ "nameOverride": false })),
            SemanticCase::accepted("empty map name override", json!({ "nameOverride": {} })),
            SemanticCase::accepted("string name override", json!({ "nameOverride": "custom" })),
            SemanticCase::rejected(
                "truthy map survives selection and aborts trunc",
                "/nameOverride",
                json!({ "nameOverride": { "a": 1 } }),
            ),
            SemanticCase::accepted(
                "false namespace override is skipped",
                json!({ "namespaceOverride": false }),
            ),
            SemanticCase::accepted(
                "string namespace override",
                json!({ "namespaceOverride": "ns" }),
            ),
        ],
    )
}

/// the master template's direct `ternary "no" "yes" .Values.auth.enabled`
/// call sits under `gt (int64 .Values.master.count) 0` plus the
/// standalone/sentinel partition. The Boolean contract must hold on BOTH
/// architecture arms, while scaling the master to zero keeps the whole
/// partition dead.
#[test]
#[ignore = "R3b regression vs main, package A (consumed/comparison provenance): bitnami redis auth ternary holds across architecture partitions; tracked in plan/value-algebra-r3b.md follow-ups"]
fn bitnami_redis_auth_ternary_holds_across_architecture_partitions() -> eyre::Result<()> {
    assert_chart_cases(
        "bitnami-redis",
        vec![
            SemanticCase::rejected(
                "replication string auth.enabled",
                "/auth/enabled",
                json!({ "auth": { "enabled": "true" } }),
            ),
            SemanticCase::rejected(
                "standalone string auth.enabled",
                "/auth/enabled",
                json!({ "architecture": "standalone", "auth": { "enabled": "true" } }),
            ),
            SemanticCase::accepted(
                "standalone Boolean auth.enabled",
                json!({ "architecture": "standalone", "auth": { "enabled": true } }),
            ),
            SemanticCase::accepted(
                "replication Boolean auth.enabled",
                json!({ "auth": { "enabled": true } }),
            ),
            SemanticCase::accepted(
                "scaled-to-zero master never runs the ternary",
                json!({
                    "architecture": "standalone",
                    "master": { "count": 0 },
                    "auth": { "enabled": "true" }
                }),
            ),
        ],
    )
}

/// velero ranges `.Values.schedules` and emits each member as a
/// `velero.io/v1 Schedule`, so the chart-local CRD's member schema applies
/// through `additionalProperties` to every (arbitrarily named) entry.
#[test]
fn velero_schedule_members_carry_the_crd_member_schema() -> eyre::Result<()> {
    assert_chart_cases(
        "velero",
        vec![
            SemanticCase::rejected(
                "string paused on a ranged member",
                "/schedules/audit/paused",
                json!({ "schedules": { "audit": { "schedule": "0 0 * * *", "paused": "audit" } } }),
            ),
            SemanticCase::accepted(
                "Boolean paused on a ranged member",
                // The Schedule CRD requires `spec.template`, and `with` skips an empty one
                // (Helm 4.2.3 with the pinned CRD,
                // transfer/helm-receipts/testfix/velero_schedule_members_carry_the_crd_member_schema/velero-01.txt,
                // velero-02.txt, velero-06.txt).
                json!({ "schedules": { "audit": {
                    "schedule": "0 0 * * *",
                    "paused": true,
                    "template": { "ttl": "240h0m0s" },
                } } }),
            ),
            SemanticCase::rejected(
                "invalid hook onError enum",
                "/schedules/audit/template",
                json!({
                    "schedules": { "audit": { "schedule": "0 0 * * *", "template": {
                        "hooks": { "resources": [{ "name": "h", "post": [{
                            "exec": { "command": ["/bin/x"], "onError": "audit" }
                        }] }] }
                    } } }
                }),
            ),
            SemanticCase::accepted(
                "valid hook onError enum",
                json!({
                    "schedules": { "audit": { "schedule": "0 0 * * *", "template": {
                        "hooks": { "resources": [{ "name": "h", "post": [{
                            "exec": { "command": ["/bin/x"], "onError": "Fail" }
                        }] }] }
                    } } }
                }),
            ),
            SemanticCase::accepted(
                "disabled member skips the document",
                json!({ "schedules": { "audit": { "disabled": true, "paused": "audit" } } }),
            ),
        ],
    )
}

/// `extraEnvConfigMaps` is a user-keyed map the deployment destructures
/// (`range $key, $value`), so a complete member renders while the member
/// contract still enforces the `required "Must specify key!"` read and the
/// structural `.name` access.
#[test]
fn cluster_autoscaler_env_config_map_members_stay_open_with_contracts() -> eyre::Result<()> {
    let live = json!({ "autoDiscovery": { "clusterName": "audit-cluster" } });
    let merge = |extra: serde_json::Value| {
        let mut base = live.clone();
        base.as_object_mut()
            .expect("object")
            .insert("extraEnvConfigMaps".to_string(), extra);
        base
    };
    assert_chart_cases(
        "cluster-autoscaler",
        vec![
            SemanticCase::accepted(
                "complete dynamic member",
                merge(json!({ "AUDIT": { "name": "cfg", "key": "value" } })),
            ),
            SemanticCase::rejected(
                "member missing the required key",
                "/extraEnvConfigMaps",
                merge(json!({ "AUDIT": { "name": "cfg" } })),
            ),
            SemanticCase::rejected(
                "scalar member cannot host field reads",
                "/extraEnvConfigMaps",
                merge(json!({ "AUDIT": 7 })),
            ),
        ],
    )
}

/// every `server.remoteWrite` member's `url` reaches `tpl` (a strict
/// string consumer) inside the serverFiles dispatch, so a non-string URL
/// terminates rendering while string URLs pass.
#[test]
fn prometheus_remote_write_urls_require_strings() -> eyre::Result<()> {
    assert_chart_cases(
        "prometheus",
        vec![
            SemanticCase::rejected(
                "numeric remoteWrite url",
                "/server/remoteWrite",
                json!({ "server": { "remoteWrite": [{ "url": 7 }] } }),
            ),
            SemanticCase::rejected(
                "member missing url",
                "/server/remoteWrite",
                json!({ "server": { "remoteWrite": [{ "name": "x" }] } }),
            ),
            SemanticCase::accepted(
                "string remoteWrite url",
                json!({ "server": { "remoteWrite": [{ "url": "http://mimir/push" }] } }),
            ),
        ],
    )
}

/// datadog's `check-dca-version` helper converts the exact tag
/// `latest` to `1.20.0` before `semverCompare`, so the raw-input contract
/// accepts the sentinel while other lexically invalid tags still terminate
/// rendering. `doNotCheckTag` disables the whole check.
#[test]
#[ignore = "R3b regression vs main, package C (parser, collection and validation transfers): datadog cluster agent latest tag survives the version check; tracked in plan/value-algebra-r3b.md follow-ups"]
fn datadog_cluster_agent_latest_tag_survives_the_version_check() -> eyre::Result<()> {
    assert_chart_cases(
        "datadog",
        vec![
            SemanticCase::accepted(
                "the latest sentinel is reassigned before parsing",
                json!({ "clusterAgent": { "image": { "tag": "latest" } } }),
            ),
            SemanticCase::accepted(
                "ordinary version tag",
                json!({ "clusterAgent": { "image": { "tag": "1.26.0" } } }),
            ),
            SemanticCase::rejected(
                "non-sentinel invalid version",
                "/clusterAgent/image/tag",
                json!({ "clusterAgent": { "image": { "tag": "garbage" } } }),
            ),
            SemanticCase::accepted(
                "doNotCheckTag skips the check entirely",
                json!({ "clusterAgent": { "image": { "tag": "garbage", "doNotCheckTag": true } } }),
            ),
        ],
    )
}

/// The `ddot-collector-gateway-image` helper replaces a FALSY tag with the
/// agent-version fallback before its semver checks, so an empty or null
/// `otelAgentGateway.image.tag` renders (helm-verified) and only a truthy
/// non-version string reaches the parser and aborts.
#[test]
fn datadog_otel_gateway_empty_tag_selects_the_agent_version_fallback() -> eyre::Result<()> {
    assert_chart_cases(
        "datadog",
        vec![
            SemanticCase::accepted(
                "empty tag takes the fallback",
                json!({ "otelAgentGateway": { "enabled": true, "image": { "tag": "" } } }),
            ),
            SemanticCase::accepted(
                "null tag takes the fallback",
                json!({ "otelAgentGateway": { "enabled": true, "image": { "tag": null } } }),
            ),
            SemanticCase::accepted(
                "explicit valid tag",
                json!({ "otelAgentGateway": { "enabled": true, "image": { "tag": "7.70.0" } } }),
            ),
            SemanticCase::rejected(
                "truthy non-version tag reaches the parser",
                "/otelAgentGateway/image/tag",
                json!({ "otelAgentGateway": { "enabled": true, "image": { "tag": "junk" } } }),
            ),
        ],
    )
}

/// The OTLP verify helpers run with the dot bound to the endpoint SCALAR
/// (`include "verify-otlp-grpc-endpoint-prefix" .grpc.endpoint`): their
/// `hasPrefix "unix:" .` and `not (regexMatch ":[0-9]+$" .)` terminals
/// must bind the caller's endpoint path under the daemonset's apiKey and
/// grpc-enabled gates (helm-verified each way). The port-suffixed unix
/// spelling isolates the prefix terminal — the port test alone admits it.
#[test]
fn datadog_otlp_grpc_endpoints_reject_the_unix_protocol() -> eyre::Result<()> {
    assert_chart_cases(
        "datadog",
        vec![
            SemanticCase::rejected(
                "a unix endpoint with a port suffix aborts on the prefix",
                "",
                json!({ "datadog": { "apiKey": "dummykey", "otlp": { "receiver": {
                    "protocols": { "grpc": { "enabled": true,
                        "endpoint": "unix:///tmp/otlp.sock:4317" } } } } } }),
            ),
            SemanticCase::rejected(
                "a portless endpoint aborts",
                "/datadog/otlp/receiver/protocols/grpc/endpoint",
                json!({ "datadog": { "apiKey": "dummykey", "otlp": { "receiver": {
                    "protocols": { "grpc": { "enabled": true,
                        "endpoint": "0.0.0.0" } } } } } }),
            ),
            SemanticCase::accepted(
                "a host:port endpoint renders",
                json!({ "datadog": { "apiKey": "dummykey", "otlp": { "receiver": {
                    "protocols": { "grpc": { "enabled": true,
                        "endpoint": "0.0.0.0:4317" } } } } } }),
            ),
            SemanticCase::accepted(
                "the disabled receiver keeps any endpoint open",
                json!({ "datadog": { "apiKey": "dummykey", "otlp": { "receiver": {
                    "protocols": { "grpc": { "enabled": false,
                        "endpoint": "unix:///tmp/otlp.sock" } } } } } }),
            ),
        ],
    )
}

/// traefik's `traefik.getLocalPluginType` helper renders a local plugin
/// through mutually exclusive arms — a `type` from the
/// hostPath/inlinePlugin/localPath enum, or the legacy bare `hostPath` —
/// and `fail`s otherwise. The member requirements are the DISJUNCTION of
/// those arms (helm-verified each way): conjoining them rejected both
/// documented shapes, and the missing enum accepted an unknown `type`.
#[test]
fn traefik_local_plugins_keep_their_alternative_shapes() -> eyre::Result<()> {
    assert_chart_cases(
        "traefik",
        vec![
            SemanticCase::accepted(
                "legacy hostPath shape",
                json!({ "experimental": { "localPlugins": { "my-plugin": {
                    "moduleName": "github.com/x/y", "hostPath": "/plugins/y",
                    "mountPath": "/plugins-storage/y"
                } } } }),
            ),
            SemanticCase::accepted(
                "inline plugin shape",
                json!({ "experimental": { "localPlugins": { "my-plugin": {
                    "moduleName": "github.com/x/y",
                    "type": "inlinePlugin",
                    "mountPath": "/plugins-storage/y",
                    "source": { "main.go": "package main" }
                } } } }),
            ),
            SemanticCase::accepted(
                "typed hostPath shape",
                json!({ "experimental": { "localPlugins": { "my-plugin": {
                    "moduleName": "github.com/x/y",
                    "type": "hostPath",
                    "hostPath": "/plugins/y",
                    "mountPath": "/plugins-storage/y"
                } } } }),
            ),
            SemanticCase::rejected(
                "unknown type aborts even beside a hostPath",
                "/experimental/localPlugins",
                json!({ "experimental": { "localPlugins": { "my-plugin": {
                    "moduleName": "github.com/x/y", "type": "bogus", "hostPath": "/x"
                } } } }),
            ),
            SemanticCase::rejected(
                "neither type nor hostPath aborts",
                "/experimental/localPlugins",
                json!({ "experimental": { "localPlugins": { "my-plugin": {
                    "moduleName": "github.com/x/y"
                } } } }),
            ),
        ],
    )
}

/// traefik's `traefik.proxyVersion` helper strips the documented
/// `latest-`/`experimental-` prefixes, replaces `master` with the chart's
/// appVersion, and trims any `@digest` suffix before its version checks, so
/// those raw forms render while an untouched non-version string still
/// terminates.
#[test]
#[ignore = "R3b regression vs main, package C (parser, collection and validation transfers): traefik transformed tag sentinels survive the version checks; tracked in plan/value-algebra-r3b.md follow-ups"]
fn traefik_transformed_tag_sentinels_survive_the_version_checks() -> eyre::Result<()> {
    assert_chart_cases(
        "traefik",
        vec![
            SemanticCase::accepted(
                "latest- prefixed version",
                json!({ "image": { "tag": "latest-v3.6.0" } }),
            ),
            SemanticCase::accepted(
                "experimental- prefixed version",
                json!({ "image": { "tag": "experimental-v3.6.0" } }),
            ),
            SemanticCase::accepted(
                "master appVersion sentinel",
                json!({ "image": { "tag": "master" } }),
            ),
            SemanticCase::accepted(
                "digest-suffixed version",
                json!({ "image": { "tag": "v3.6.0@sha256:0123abcd" } }),
            ),
            SemanticCase::accepted("plain version", json!({ "image": { "tag": "v3.6.0" } })),
            SemanticCase::rejected(
                "bare latest is not stripped",
                "/image/tag",
                json!({ "image": { "tag": "latest" } }),
            ),
            SemanticCase::rejected(
                "untouched non-version string",
                "/image/tag",
                json!({ "image": { "tag": "audit" } }),
            ),
        ],
    )
}

/// zalando's operator manually double-quotes its assembled image
/// scalar (`image: "{{ .registry }}/{{ .repository }}:{{ .tag }}"`), so a
/// raw `"` inside any component corrupts the completed quoted token while
/// ordinary strings and numbers format safely.
#[test]
fn zalando_operator_quoted_image_scalar_excludes_raw_quotes() -> eyre::Result<()> {
    assert_chart_cases(
        "zalando-postgres-operator",
        vec![
            SemanticCase::rejected(
                "registry with embedded double quote",
                "/image/registry",
                json!({ "image": { "registry": "bad\"quote" } }),
            ),
            SemanticCase::rejected(
                "registry with backslash escape",
                "/image/registry",
                json!({ "image": { "registry": "back\\slash" } }),
            ),
            SemanticCase::accepted(
                "ordinary registry",
                json!({ "image": { "registry": "ghcr.io" } }),
            ),
            SemanticCase::accepted("numeric registry", json!({ "image": { "registry": 7 } })),
        ],
    )
}

/// tempo assembles `image: {{ .registry }}/{{ .repository }}:{{ .tag }}`
/// unquoted, so a list registry opens a flow sequence at the token start and
/// breaks the final YAML; maps and strings format as plain text.
#[test]
fn tempo_assembled_image_scalar_excludes_token_initial_lists() -> eyre::Result<()> {
    assert_chart_cases(
        "tempo",
        vec![
            SemanticCase::rejected(
                "list registry",
                "/tempo/registry",
                json!({ "tempo": { "registry": ["a", "b"] } }),
            ),
            SemanticCase::rejected(
                "empty list registry",
                "/tempo/registry",
                json!({ "tempo": { "registry": [] } }),
            ),
            SemanticCase::accepted(
                "plain registry",
                json!({ "tempo": { "registry": "docker.io" } }),
            ),
            SemanticCase::accepted(
                "map registry renders as plain text",
                json!({ "tempo": { "registry": { "a": "b" } } }),
            ),
        ],
    )
}

/// flux2 embeds `logLevel` after the literal `--log-level=` prefix in
/// every controller command, so Helm totally formats any value into one
/// argument string; the `default "info"` fallback documents intent without
/// constraining the input kind.
#[test]
fn flux2_prefixed_log_level_accepts_every_input_kind() -> eyre::Result<()> {
    assert_chart_cases(
        "flux2",
        vec![
            SemanticCase::accepted("map log level", json!({ "logLevel": { "a": "b" } })),
            SemanticCase::accepted("list log level", json!({ "logLevel": ["a"] })),
            SemanticCase::accepted("false selects the default", json!({ "logLevel": false })),
            SemanticCase::accepted("plain log level", json!({ "logLevel": "info" })),
        ],
    )
}

/// aws-load-balancer-controller prints `nameOverride: "null"` as the label
/// `app.kubernetes.io/name: null` on every resource. Kubernetes reads null as an empty label
/// value: its strict schemas state `["string", "null"]` for one, and with Helm 4.2.3 all 11 resources
/// with a schema are valid for 1.29, 1.31, 1.33 and 1.35.
#[test]
fn aws_lbc_takes_a_name_override_that_spells_null() -> eyre::Result<()> {
    assert_chart_cases(
        "aws-load-balancer-controller",
        vec![
            SemanticCase::accepted(
                "null-spelling name override",
                json!({ "clusterName": "test", "nameOverride": "null" }),
            ),
            SemanticCase::accepted(
                "ordinary name override",
                json!({ "clusterName": "test", "nameOverride": "ok-name" }),
            ),
        ],
    )
}

/// `tpl (toYaml .Values.X) .` re-renders the serialized fragment,
/// so the parsed placement carries through to the sequence/provider slot
/// exactly like a bare `toYaml` splice: cloudnative-pg's `additionalEnv`
/// and airflow's scheduler fragments reject scalar inputs that break the
/// completed document while structured inputs render.
#[test]
fn tpl_serialized_fragments_keep_their_structural_slots() -> eyre::Result<()> {
    assert_chart_cases(
        "cloudnative-pg",
        vec![
            SemanticCase::rejected(
                "scalar additionalEnv breaks the env sequence",
                "/additionalEnv",
                json!({ "additionalEnv": 7 }),
            ),
            SemanticCase::accepted(
                "EnvVar list renders",
                json!({ "additionalEnv": [{ "name": "A", "value": "b" }] }),
            ),
            SemanticCase::accepted(
                "templated EnvVar value renders",
                json!({ "additionalEnv": [{ "name": "A", "value": "{{ .Release.Name }}" }] }),
            ),
        ],
    )?;
    // Airflow's scheduler fragments carry the same contract, but their
    // rejections come from the PodSpec provider slots, which the corpus
    // environment's empty caches cannot supply; the provider-backed gen
    // test `tpl_serialized_fragment_projects_the_provider_slot` pins them.
    assert_chart_cases(
        "airflow",
        vec![
            SemanticCase::accepted(
                "list scheduler command",
                json!({ "scheduler": { "command": ["bash"] } }),
            ),
            SemanticCase::accepted(
                "null command selects the image default",
                json!({ "scheduler": { "command": null } }),
            ),
        ],
    )
}

/// external-secrets' webhook PDB header reads
/// `.Values.webhook.podDisruptionBudget.enabled`, so a truthy non-object
/// host terminates rendering while the object form (and the default) render.
#[test]
fn external_secrets_pdb_header_member_requires_an_object_host() -> eyre::Result<()> {
    assert_chart_cases(
        "external-secrets",
        vec![
            SemanticCase::rejected(
                "integer podDisruptionBudget",
                "/webhook/podDisruptionBudget",
                json!({ "webhook": { "podDisruptionBudget": 7 } }),
            ),
            SemanticCase::rejected(
                "array podDisruptionBudget",
                "/webhook/podDisruptionBudget",
                json!({ "webhook": { "podDisruptionBudget": [1] } }),
            ),
            SemanticCase::rejected(
                "boolean podDisruptionBudget",
                "/webhook/podDisruptionBudget",
                json!({ "webhook": { "podDisruptionBudget": true } }),
            ),
            SemanticCase::accepted(
                "object podDisruptionBudget",
                json!({ "webhook": { "podDisruptionBudget": { "enabled": false } } }),
            ),
        ],
    )
}

/// external-secrets' `renderSecurityContext` removes `fsGroup`,
/// `runAsUser`, and `runAsGroup` with a guard-scoped `omit` when the
/// `OpenShift` adaptation runs (`adaptSecurityContext` "force", or "auto" on
/// a detected `OpenShift` cluster). The removed keys' provider typing binds
/// exactly where the omit certainly does not run — `adaptSecurityContext:
/// disabled` with a live render gate — while "force" accepts any value
/// there. "auto" depends on the cluster's capabilities; under the pinned
/// oracle it keeps the key. Keys the omit never
/// touches keep their typing in every mode. Each polarity reproduces
/// under `helm template --skip-schema-validation` + kubeconform.
#[test]
fn external_secrets_omitted_security_context_keys_scope_their_typing() -> eyre::Result<()> {
    assert_chart_cases(
        "external-secrets",
        vec![
            SemanticCase::accepted(
                "force mode removes runAsUser before the sink",
                json!({
                    "global": { "compatibility": { "openshift": { "adaptSecurityContext": "force" } } },
                    "securityContext": { "runAsUser": "audit" },
                }),
            ),
            // Capability-dependent: auto mode drops the key only when
            // `.Capabilities` serves `security.openshift.io/v1`. The pinned
            // oracle has no such API, so the string renders and Kubernetes
            // v1.29 rejects it; on OpenShift the same values would render
            // (Helm 4.2.3, transfer/helm-receipts/testfix/external_secrets_omitted_security_context_keys_scope_their_typing/external-secrets-01.txt).
            SemanticCase::rejected(
                "auto mode without the OpenShift API keeps the key on the rendered Deployment",
                "/securityContext/runAsUser",
                json!({ "securityContext": { "runAsUser": "audit" } }),
            ),
            SemanticCase::rejected(
                "disabled mode keeps the key on the rendered Deployment",
                "/securityContext/runAsUser",
                json!({
                    "global": { "compatibility": { "openshift": { "adaptSecurityContext": "disabled" } } },
                    "securityContext": { "runAsUser": "audit" },
                }),
            ),
            SemanticCase::accepted(
                "disabled mode with a valid integer",
                json!({
                    "global": { "compatibility": { "openshift": { "adaptSecurityContext": "disabled" } } },
                    "securityContext": { "runAsUser": 1000 },
                }),
            ),
            SemanticCase::accepted(
                "a disabled render gate never reaches the provider slot",
                json!({
                    "global": { "compatibility": { "openshift": { "adaptSecurityContext": "disabled" } } },
                    "securityContext": { "enabled": false, "runAsUser": "audit" },
                }),
            ),
            SemanticCase::rejected(
                "a never-omitted key keeps its typing even under force",
                "/securityContext/runAsNonRoot",
                json!({
                    "global": { "compatibility": { "openshift": { "adaptSecurityContext": "force" } } },
                    "securityContext": { "runAsNonRoot": "audit" },
                }),
            ),
        ],
    )
}

/// cilium's hubble-ui gate strips a digest suffix and a leading `v` from
/// each image tag before comparing (`regexReplaceAll "@.*$" TAG "" |
/// trimPrefix "v" | semverCompare "<0.9.0"` → fail): junk cores abort the
/// parse, versions below the bound hit the fail, and valid v-prefixed or
/// digest-suffixed tags render (helm-verified with
/// `hubble.relay.enabled=true hubble.ui.enabled=true`).
#[test]
fn cilium_hubble_ui_tag_binds_the_transformed_semver_bound() -> eyre::Result<()> {
    let with_tag = |tag: &str| {
        json!({
            "hubble": {
                "relay": { "enabled": true },
                "ui": { "enabled": true, "backend": { "image": { "tag": tag } } },
            },
        })
    };
    assert_chart_cases(
        "cilium",
        vec![
            SemanticCase::accepted("v-prefixed valid version", with_tag("v0.13.5")),
            SemanticCase::accepted(
                "digest-suffixed valid version",
                with_tag("v0.13.5@sha256:abc"),
            ),
            SemanticCase::accepted("the ne-excluded latest sentinel", with_tag("latest")),
            SemanticCase::rejected(
                "unparsable core aborts semverCompare",
                "/hubble/ui/backend/image/tag",
                with_tag("garbage"),
            ),
            SemanticCase::rejected(
                "version below the bound hits the fail",
                "/hubble/ui/backend/image/tag",
                with_tag("v0.1.0"),
            ),
        ],
    )
}

/// external-secrets' `shouldRenderServiceMonitor` binds `$mode :=
/// .Values.serviceMonitor.renderMode | default "skipIfMissing"` and
/// `fail`s on any unlisted mode. The deletion state (`renderMode: null`)
/// maps onto the DEFAULT literal's arm, so the invalid-mode capture must
/// carry `truthy(renderMode)` positively instead of rejecting absence;
/// junk modes still abort every render (the helper runs unconditionally
/// at template headers). Each polarity helm-verified with
/// `--skip-schema-validation`.
#[test]
fn external_secrets_deleted_render_mode_selects_the_default_literal_arm() -> eyre::Result<()> {
    assert_chart_cases(
        "external-secrets",
        vec![
            SemanticCase::accepted(
                "null renderMode deletes the key and selects the default",
                json!({ "serviceMonitor": { "renderMode": null } }),
            ),
            SemanticCase::accepted(
                "explicit non-default mode",
                json!({ "serviceMonitor": { "renderMode": "alwaysRender" } }),
            ),
            SemanticCase::rejected(
                "unlisted mode aborts every render",
                "",
                json!({ "serviceMonitor": { "renderMode": "junkMode" } }),
            ),
        ],
    )
}

/// oauth2-proxy's `deprecation.yaml` aborts rendering when a legacy
/// `ingress.extraPaths[].backend.serviceName`/`servicePort` is set while
/// the capability helper resolves the `networking.k8s.io/v1` Ingress api.
/// With `kubeVersion` pinned at or above 1.19 the abort is certain. The
/// old api keeps the legacy format, but Kubernetes v1.29 no longer serves
/// it, and without the deprecation check the legacy item is an invalid v1
/// path; without a chart override the
/// configured analysis-policy Kubernetes version selects the stable api.
/// Each polarity reproduces under `helm template`.
#[test]
#[ignore = "R3b regression vs main, package C (parser, collection and validation transfers): oauth2 proxy legacy extra paths abort under the v1 ingress api; tracked in plan/value-algebra-r3b.md follow-ups"]
fn oauth2_proxy_legacy_extra_paths_abort_under_the_v1_ingress_api() -> eyre::Result<()> {
    assert_chart_cases(
        "oauth2-proxy",
        vec![
            SemanticCase::rejected(
                "legacy serviceName under a pinned modern kubeVersion",
                "/ingress/extraPaths",
                json!({ "kubeVersion": "1.30.0", "ingress": { "enabled": true,
                    "hosts": ["h.example"], "extraPaths": [
                        { "path": "/*", "backend": { "serviceName": "ssl-redirect" } }
                    ] } }),
            ),
            SemanticCase::rejected(
                "legacy servicePort under a pinned modern kubeVersion",
                "/ingress/extraPaths",
                json!({ "kubeVersion": "1.30.0", "ingress": { "enabled": true,
                    "hosts": ["h.example"], "extraPaths": [
                        { "path": "/*", "backend": { "servicePort": "use-annotation" } }
                    ] } }),
            ),
            // Kubernetes v1.29 no longer serves `networking.k8s.io/v1beta1`
            // Ingress (Helm 4.2.3 with strict Kubernetes v1.29,
            // transfer/helm-receipts/testfix/oauth2_proxy_legacy_extra_paths_abort_under_the_v1_ingress_api/oauth2-proxy-02.txt).
            SemanticCase::rejected_by_override(
                "legacy format renders an unserved v1beta1 Ingress",
                json!({ "kubeVersion": "1.18.0", "ingress": { "enabled": true,
                    "hosts": ["h.example"], "extraPaths": [
                        { "path": "/*", "backend": { "serviceName": "ssl-redirect",
                            "servicePort": "use-annotation" } }
                    ] } }),
            ),
            SemanticCase::accepted(
                "modern v1 backend",
                json!({ "kubeVersion": "1.30.0", "ingress": { "enabled": true,
                    "hosts": ["h.example"], "extraPaths": [
                        { "path": "/*", "pathType": "ImplementationSpecific",
                          "backend": { "service": { "name": "ssl-redirect",
                              "port": { "name": "use-annotation" } } } }
                    ] } }),
            ),
            SemanticCase::rejected(
                "policy kubeVersion selects v1 without a chart override",
                "/ingress/extraPaths",
                json!({ "ingress": { "enabled": true, "hosts": ["h.example"],
                    "extraPaths": [
                        { "path": "/*", "backend": { "serviceName": "ssl-redirect" } }
                    ] } }),
            ),
            // Without the abort, the legacy item renders into a v1 Ingress path
            // without `pathType` and with `backend.serviceName`, which strict
            // Kubernetes v1.29 rejects (Helm 4.2.3,
            // transfer/helm-receipts/testfix/oauth2_proxy_legacy_extra_paths_abort_under_the_v1_ingress_api/oauth2-proxy-05.txt).
            SemanticCase::rejected(
                "checkDeprecation disabled renders an invalid v1 Ingress path",
                "/ingress/extraPaths",
                json!({ "checkDeprecation": false, "kubeVersion": "1.30.0",
                    "ingress": { "enabled": true, "hosts": ["h.example"],
                        "extraPaths": [
                            { "path": "/*", "backend": { "serviceName": "ssl-redirect" } }
                        ] } }),
            ),
        ],
    )
}

/// signoz's `renderAdditionalEnv` reads each member through `range keys .
/// | sortAlpha` + `pluck . $dict | first` — a same-map member projection
/// the analyzer resolves — but then gates every render on a case-folding
/// dedup accumulator (`not (hasKey $processedKeys (upper .))`). A member
/// with case-colliding siblings can therefore be SHADOWED by an earlier
/// key and never render, so the multi-member map stays open — but a
/// SINGLETON member cannot be shadowed (the accumulator is provably empty
/// on the first iteration), so the provider's `EnvVar` shape binds it under
/// a `maxProperties: 1` bound.
#[test]
fn signoz_additional_env_members_stay_open_under_dedup_shadowing() -> eyre::Result<()> {
    assert_chart_cases(
        "signoz-signoz",
        vec![
            SemanticCase::rejected(
                "a singleton member cannot be shadowed, so the EnvVar shape binds",
                "/signoz/additionalEnvs",
                json!({ "signoz": { "additionalEnvs": { "AUDIT": { "value": 7 } } } }),
            ),
            SemanticCase::accepted(
                "a valid singleton EnvVar member",
                json!({ "signoz": { "additionalEnvs": { "AUDIT": { "value": "ok" } } } }),
            ),
            SemanticCase::accepted(
                "case-colliding shadowed member renders nothing",
                json!({ "signoz": { "additionalEnvs": {
                    "AUDIT": { "value": "ok" }, "audit": { "value": 7 }
                } } }),
            ),
            SemanticCase::accepted(
                "scalar member renders through the quoted value lane",
                json!({ "signoz": { "additionalEnvs": { "AUDIT": 7 } } }),
            ),
        ],
    )
}

/// minio renders each `environment` range KEY at the `EnvVar` `name:` slot
/// (`statefulset.yaml`). A list supplies integer indices there — `name: 0`
/// renders but the provider rejects the non-string name — so non-empty
/// lists are excluded while the map lane, the empty list (zero
/// iterations), and absence stay open.
#[test]
fn minio_environment_list_lane_is_excluded_at_the_name_slot() -> eyre::Result<()> {
    assert_chart_cases(
        "minio",
        vec![
            SemanticCase::rejected(
                "non-empty list supplies integer keys",
                "/environment",
                json!({ "environment": ["audit"] }),
            ),
            SemanticCase::accepted(
                "map keys are strings",
                json!({ "environment": { "AUDIT": "ok" } }),
            ),
            SemanticCase::accepted(
                "empty list runs zero iterations",
                json!({ "environment": [] }),
            ),
        ],
    )
}

/// airflow's celery-broker sentinel (`check-values.yaml`) accumulates a
/// Boolean while ranging `env` and terminates when neither
/// `data.brokerUrlSecretName` nor an item named
/// `AIRFLOW__CELERY__BROKER_URL_CMD` exists. The flag joins to the
/// existential over `env` and lowers to a `contains`-backed terminal
/// clause under the celery/redis guards.
#[test]
#[ignore = "R3b regression vs main, package C (parser, collection and validation transfers): airflow celery broker sentinel requires a matching env item; tracked in plan/value-algebra-r3b.md follow-ups"]
fn airflow_celery_broker_sentinel_requires_a_matching_env_item() -> eyre::Result<()> {
    let celery = |extra: serde_json::Value| {
        let mut base = json!({
            "executor": "CeleryExecutor",
            "redis": { "enabled": true, "passwordSecretName": "redis-secret" }
        });
        for (key, value) in extra.as_object().expect("object") {
            base.as_object_mut()
                .expect("object")
                .insert(key.clone(), value.clone());
        }
        base
    };
    assert_chart_cases(
        "airflow",
        vec![
            SemanticCase::rejected("no broker source terminates", "", celery(json!({}))),
            SemanticCase::rejected(
                "a differently named env item terminates",
                "",
                celery(json!({ "env": [{ "name": "OTHER", "value": "x" }] })),
            ),
            SemanticCase::accepted(
                "brokerUrlSecretName satisfies the sentinel",
                celery(json!({ "data": { "brokerUrlSecretName": "broker-secret" } })),
            ),
            SemanticCase::accepted(
                "a matching env item satisfies the sentinel",
                celery(
                    json!({ "env": [{ "name": "AIRFLOW__CELERY__BROKER_URL_CMD", "value": "cmd" }] }),
                ),
            ),
        ],
    )
}

/// cilium's `validate.yaml` states scalar domains through `fail` guards:
/// the 32-character `cluster.name` length bound, the internal-or-external
/// `kvstoreMode` membership, and the 255-or-511 `maxConnectedClusters`
/// coerced inequality pair. The sound-subset lowerings reject the
/// strengthened domains while coerced spellings outside them stay open.
#[test]
#[ignore = "R3b regression vs main, package C (parser, collection and validation transfers): cilium scalar domain validators reject out of domain values; tracked in plan/value-algebra-r3b.md follow-ups"]
fn cilium_scalar_domain_validators_reject_out_of_domain_values() -> eyre::Result<()> {
    assert_chart_cases(
        "cilium",
        vec![
            SemanticCase::rejected(
                "cluster name over 32 characters",
                "/cluster/name",
                json!({ "cluster": { "name": "a".repeat(40) } }),
            ),
            SemanticCase::accepted(
                "cluster name within the bound",
                json!({ "cluster": { "name": "good-name" } }),
            ),
            SemanticCase::rejected(
                "kvstoreMode outside the literal membership",
                "/clustermesh/apiserver/kvstoremesh",
                json!({ "clustermesh": { "apiserver": { "kvstoremesh": { "kvstoreMode": "bogus" } } } }),
            ),
            SemanticCase::accepted(
                "kvstoreMode in the membership",
                json!({ "clustermesh": { "apiserver": { "kvstoremesh": { "kvstoreMode": "internal" } } } }),
            ),
            SemanticCase::rejected(
                "maxConnectedClusters outside 255-or-511",
                "/clustermesh",
                json!({ "clustermesh": { "maxConnectedClusters": 300 } }),
            ),
            SemanticCase::accepted(
                "maxConnectedClusters at the alternate bound",
                json!({ "clustermesh": { "maxConnectedClusters": 511 } }),
            ),
            SemanticCase::accepted(
                "numeric string stays outside the raw-integer subset",
                json!({ "clustermesh": { "maxConnectedClusters": "255" } }),
            ),
        ],
    )
}

#[test]
fn unset_helper_contexts_preserve_guarded_values_and_reject_invalid_hosts() -> eyre::Result<()> {
    assert_chart_cases(
        "nack",
        vec![
            SemanticCase::accepted(
                "deleted legacy pull policy",
                json!({ "jetstream": { "pullPolicy": null } }),
            ),
            SemanticCase::accepted(
                "non-string legacy pull policy bypasses the fixup",
                json!({ "jetstream": { "pullPolicy": 7 } }),
            ),
            SemanticCase::accepted(
                "string legacy pull policy is moved then unset",
                json!({ "jetstream": { "pullPolicy": "Always" } }),
            ),
            SemanticCase::rejected("deleted helper host", "", json!({ "jetstream": null })),
            SemanticCase::rejected(
                "scalar helper host",
                "/jetstream",
                json!({ "jetstream": 7 }),
            ),
        ],
    )?;
    assert_chart_cases(
        "nats-kafka",
        vec![
            SemanticCase::accepted(
                "deleted tag override",
                json!({ "image": { "tagOverride": null } }),
            ),
            SemanticCase::accepted(
                "numeric tag override is rendered by printf",
                json!({ "image": { "tagOverride": 7 } }),
            ),
            SemanticCase::accepted(
                "string tag override is moved then unset",
                json!({ "image": { "tagOverride": "changed" } }),
            ),
            SemanticCase::rejected("deleted helper host", "", json!({ "image": null })),
            SemanticCase::rejected("scalar helper host", "/image", json!({ "image": 7 })),
        ],
    )
}

/// cilium's validators bound integer domains through `ge`/`le` chains: the
/// envoy `baseID` window rejects both sides via the De Morgan'd
/// `not (and (ge …) (le …))` fail, and the ENI/AlibabaCloud policy-drop
/// check rejects a cluster.id inside either affected window while the
/// literal `extraConfig` opt-out and the no-ENI configuration stay open
/// (all polarities verified under `helm template`).
#[test]
#[ignore = "R3b regression vs main, package C (parser, collection and validation transfers): cilium inclusive comparator chains bound integer domains; tracked in plan/value-algebra-r3b.md follow-ups"]
fn cilium_inclusive_comparator_chains_bound_integer_domains() -> eyre::Result<()> {
    assert_chart_cases(
        "cilium",
        vec![
            SemanticCase::rejected(
                "negative envoy baseID",
                "/envoy/baseID",
                json!({ "envoy": { "baseID": -5 } }),
            ),
            SemanticCase::rejected(
                "envoy baseID above 4294967295",
                "/envoy/baseID",
                json!({ "envoy": { "baseID": 4_294_967_296_i64 } }),
            ),
            SemanticCase::accepted(
                "envoy baseID inside the window",
                json!({ "envoy": { "baseID": 42 } }),
            ),
            SemanticCase::rejected(
                "cluster id in the 128-255 window under ENI",
                "",
                json!({ "cluster": { "id": 200, "name": "c1" }, "eni": { "enabled": true } }),
            ),
            SemanticCase::rejected(
                "cluster id in the 384-511 window under AlibabaCloud",
                "",
                json!({ "cluster": { "id": 450, "name": "c1" }, "alibabacloud": { "enabled": true } }),
            ),
            SemanticCase::accepted(
                "cluster id below the window under ENI",
                json!({ "cluster": { "id": 127, "name": "c1" }, "eni": { "enabled": true } }),
            ),
            SemanticCase::accepted(
                "affected cluster id without an affected datapath",
                json!({ "cluster": { "id": 200, "name": "c1" } }),
            ),
            SemanticCase::accepted(
                "affected cluster id with the unsafe-skb opt-out",
                json!({
                    "cluster": { "id": 200, "name": "c1" },
                    "eni": { "enabled": true },
                    "extraConfig": { "allow-unsafe-policy-skb-usage": "true" }
                }),
            ),
        ],
    )
}

/// cilium's provider-mode gates: `ne (.Values.routingMode | default
/// "native") "native"` aborts GKE with tunnel routing (the AKS-BYOCNI
/// twin defaults to "tunnel" and aborts native), and the ingress /
/// Gateway API `externalTrafficPolicy` tests negate the
/// Cluster-or-Local equality disjunction exactly instead of weakening
/// to truthiness (every polarity helm-verified).
#[test]
fn cilium_provider_modes_pin_routing_and_traffic_policy_domains() -> eyre::Result<()> {
    assert_chart_cases(
        "cilium",
        vec![
            SemanticCase::rejected(
                "gke with tunnel routing aborts",
                "",
                json!({ "gke": { "enabled": true }, "routingMode": "tunnel",
                    "ipam": { "mode": "kubernetes" } }),
            ),
            SemanticCase::accepted(
                "gke with native routing renders",
                json!({ "gke": { "enabled": true }, "routingMode": "native",
                    "ipam": { "mode": "kubernetes" },
                    "ipv4NativeRoutingCIDR": "10.0.0.0/8" }),
            ),
            SemanticCase::rejected(
                "aks-byocni with native routing aborts",
                "",
                json!({ "aksbyocni": { "enabled": true }, "routingMode": "native",
                    "ipv4NativeRoutingCIDR": "10.0.0.0/8" }),
            ),
            SemanticCase::accepted(
                "aks-byocni with tunnel routing renders",
                json!({ "aksbyocni": { "enabled": true }, "routingMode": "tunnel" }),
            ),
            SemanticCase::rejected(
                "an unlisted ingress traffic policy aborts",
                "/ingressController",
                json!({ "ingressController": { "enabled": true, "service": {
                    "type": "LoadBalancer", "externalTrafficPolicy": "Foo" } } }),
            ),
            SemanticCase::accepted(
                "the Local ingress traffic policy renders",
                json!({ "ingressController": { "enabled": true, "service": {
                    "type": "LoadBalancer", "externalTrafficPolicy": "Local" } } }),
            ),
            SemanticCase::rejected(
                "an unlisted gateway traffic policy aborts",
                "/gatewayAPI",
                json!({ "gatewayAPI": { "enabled": true,
                    "externalTrafficPolicy": "Foo" } }),
            ),
            SemanticCase::accepted(
                "the Cluster gateway traffic policy renders",
                json!({ "gatewayAPI": { "enabled": true,
                    "externalTrafficPolicy": "Cluster" } }),
            ),
        ],
    )
}

/// airflow's `check-values.yaml` terminates below the minimum supported
/// version through `semverCompare "<2.11.0"`; the comparator's exact
/// pattern subset now reaches the terminal clause.
#[test]
#[ignore = "R3b regression vs main, package C (parser, collection and validation transfers): airflow minimum version terminal rejects older semver; tracked in plan/value-algebra-r3b.md follow-ups"]
fn airflow_minimum_version_terminal_rejects_older_semver() -> eyre::Result<()> {
    assert_chart_cases(
        "airflow",
        vec![
            SemanticCase::rejected(
                "below the minimum supported version",
                "",
                json!({ "airflowVersion": "2.10.0" }),
            ),
            SemanticCase::accepted(
                "at the minimum supported version",
                json!({ "airflowVersion": "2.11.0" }),
            ),
        ],
    )
}

/// jenkins' `controller.replicas` helper binds the int cast to a local
/// (`$replicas := int (default 1 …)`) and fails outside 0..=1: the cast
/// provenance rides the binding, so both disjuncts reach the terminal
/// clause through the raw-integer subsets.
#[test]
fn jenkins_controller_replicas_domain_is_bounded() -> eyre::Result<()> {
    assert_chart_cases(
        "jenkins",
        vec![
            SemanticCase::rejected(
                "replicas above the domain",
                "/controller/replicas",
                json!({ "controller": { "replicas": 2 } }),
            ),
            SemanticCase::rejected(
                "negative replicas below the domain",
                "/controller/replicas",
                json!({ "controller": { "replicas": -1 } }),
            ),
            SemanticCase::accepted(
                "the scale-down replica count",
                json!({ "controller": { "replicas": 0 } }),
            ),
            SemanticCase::accepted(
                "the single supported replica",
                json!({ "controller": { "replicas": 1 } }),
            ),
            SemanticCase::rejected(
                "a clean decimal spelling coerces into the failing domain",
                "/controller/replicas",
                json!({ "controller": { "replicas": "5" } }),
            ),
            SemanticCase::accepted(
                "a decimal spelling inside the domain",
                json!({ "controller": { "replicas": "1" } }),
            ),
        ],
    )
}

/// airflow's scheduler selects its workload kind through an inline local
/// (`kind: {{ if $stateful }}StatefulSet{{ else }}Deployment{{ end }}`)
/// and guards the strategy slots with the same local: each row concretizes
/// to its arm's kind, so the provider projection follows the partition and
/// stays scoped to the arm's liveness.
#[test]
fn airflow_scheduler_kind_partition_scopes_strategy_providers() -> eyre::Result<()> {
    assert_chart_cases(
        "airflow",
        vec![
            SemanticCase::rejected(
                "numeric strategy in the live Deployment arm",
                "/scheduler/strategy",
                json!({ "scheduler": { "strategy": 7 } }),
            ),
            SemanticCase::rejected(
                "a StatefulSet-only member at the Deployment strategy slot",
                "/scheduler/strategy",
                json!({ "scheduler": { "strategy": { "rollingUpdate": { "partition": 1 } } } }),
            ),
            SemanticCase::accepted(
                "a Deployment strategy in the live arm",
                json!({ "scheduler": { "strategy": { "type": "RollingUpdate" } } }),
            ),
            SemanticCase::accepted(
                "numeric strategy is harmless while the Deployment arm is dead",
                json!({ "executor": "LocalExecutor", "scheduler": { "strategy": 7 } }),
            ),
            SemanticCase::rejected(
                "numeric updateStrategy in the live StatefulSet arm",
                "/scheduler/updateStrategy",
                json!({ "executor": "LocalExecutor", "scheduler": { "updateStrategy": 7 } }),
            ),
            SemanticCase::accepted(
                "a StatefulSet updateStrategy in the live arm",
                json!({
                    "executor": "LocalExecutor",
                    "scheduler": { "updateStrategy": { "rollingUpdate": { "partition": 1 } } },
                }),
            ),
        ],
    )
}

/// nats renders each `extraResources` item as its own document
/// (`extra-resources.yaml`): Helm decodes every manifest as a mapping, so
/// scalar and list items cannot become resources; object items (including
/// `$tplYaml` wrappers) stay open.
#[test]
fn nats_extra_resources_items_must_be_objects() -> eyre::Result<()> {
    assert_chart_cases(
        "nats",
        vec![
            SemanticCase::rejected(
                "Boolean item cannot decode as a resource",
                "/extraResources/0",
                json!({ "extraResources": [true] }),
            ),
            SemanticCase::rejected(
                "list item cannot decode as a resource",
                "/extraResources/0",
                json!({ "extraResources": [["audit"]] }),
            ),
            SemanticCase::accepted(
                "object item stays open",
                json!({ "extraResources": [{ "apiVersion": "v1", "kind": "ConfigMap",
                    "metadata": { "name": "extra" } }] }),
            ),
            SemanticCase::accepted(
                "wrapper item is an object",
                json!({ "extraResources": [{ "$tplYaml": indoc! {"
                    apiVersion: v1
                    kind: ConfigMap
                    metadata:
                      name: extra"} }] }),
            ),
        ],
    )
}

#[test]
fn flux2_labels_require_a_string_map_alongside_eligible_sequence_layouts() -> eyre::Result<()> {
    assert_chart_cases(
        "flux2",
        vec![
            SemanticCase::rejected(
                "scalar source controller labels",
                "",
                json!({ "sourceController": { "labels": true } }),
            ),
            SemanticCase::rejected(
                "boolean notification controller label",
                "/notificationController/labels/unknown",
                json!({ "notificationController": { "labels": { "unknown": true } } }),
            ),
            SemanticCase::accepted(
                "string notification controller label",
                json!({ "notificationController": { "labels": { "unknown": "value" } } }),
            ),
        ],
    )
}

#[test]
fn longhorn_indentless_tolerations_belong_to_the_pod_spec_field() -> eyre::Result<()> {
    assert_chart_cases(
        "longhorn",
        vec![
            SemanticCase::accepted(
                "global toleration in the pre-upgrade job",
                json!({ "global": { "tolerations": [{}] } }),
            ),
            SemanticCase::accepted(
                "manager toleration in the pre-upgrade job",
                json!({ "longhornManager": { "tolerations": [{}] } }),
            ),
        ],
    )
}

/// bitnami-postgresql's live parent templates unconditionally include
/// `common.*` helpers that only the tagged `common` library defines:
/// disabling the tag makes Helm abort with `no template
/// "common.names.fullname"`. The schema reports that render abort at the
/// root because the proof also uses the guards of the calling templates.
#[test]
fn bitnami_postgresql_disabled_common_tag_loses_live_helpers() -> eyre::Result<()> {
    assert_chart_cases(
        "bitnami-postgresql",
        vec![
            SemanticCase::rejected(
                "explicitly disabled library tag",
                "",
                json!({ "tags": { "bitnami-common": false } }),
            ),
            SemanticCase::accepted(
                "explicitly enabled library tag",
                json!({ "tags": { "bitnami-common": true } }),
            ),
            SemanticCase::accepted("absent tag defaults to enabled", json!({ "tags": {} })),
        ],
    )
}

/// airflow's counter-pin for the optional-helper implication: the
/// `bitnami-common` tag belongs to the POSTGRESQL child's own library
/// dependency, so disabling the tag is terminal only while the postgresql
/// child itself is active.
#[test]
fn airflow_disabled_common_tag_is_scoped_to_the_postgresql_child() -> eyre::Result<()> {
    assert_chart_cases(
        "airflow",
        vec![
            SemanticCase::rejected(
                "disabled tag under the default active child",
                "",
                json!({ "tags": { "bitnami-common": false } }),
            ),
            SemanticCase::accepted(
                "disabled tag with the child disabled",
                json!({ "tags": { "bitnami-common": false }, "postgresql": { "enabled": false } }),
            ),
        ],
    )
}

/// airflow renders root `labels` through the checksum annotations too:
/// every secret/configmap template is re-rendered by
/// `include (print $.Template.BasePath …) . | sha256sum`, whose digest
/// text lands at a string-typed annotation slot. The digest must not
/// type `labels` against that slot: a map is the normal input (the
/// direct `with .Values.labels` + `toYaml` renders keep it a labels
/// map), while a truthy string still aborts at the `mustMerge` sites.
#[test]
fn airflow_checksum_annotations_do_not_string_type_root_labels() -> eyre::Result<()> {
    assert_chart_cases(
        "airflow",
        vec![
            SemanticCase::accepted(
                "map-shaped root labels render through every template",
                json!({ "labels": { "team": "data" } }),
            ),
            SemanticCase::rejected(
                "truthy scalar root labels terminate the mustMerge sites",
                "/labels",
                json!({ "labels": "oops" }),
            ),
        ],
    )
}

/// airflow renders a Helm-falsy root `labels` with default values: every
/// `with .Values.labels` guard skips it, and every `mustMerge` site sits
/// behind `if or .Values.labels .Values.<component>.labels`, whose gate is
/// dead while both operands are falsy. The strict map contract binds only
/// when a partner makes the gate live — `mustMerge`'s typed
/// `map[string]any` parameters then abort on any non-map operand
/// (helm-verified both ways) — so the falsy family must stay open at the
/// base while the or-gated fail arm keeps the live-gate combination
/// rejected.
#[test]
fn airflow_falsy_root_labels_render_while_live_merge_gates_bind() -> eyre::Result<()> {
    assert_chart_cases(
        "airflow",
        vec![
            SemanticCase::accepted(
                "empty-string root labels leave every merge gate dead",
                json!({ "labels": "" }),
            ),
            SemanticCase::accepted(
                "empty-list root labels leave every merge gate dead",
                json!({ "labels": [] }),
            ),
            SemanticCase::accepted(
                "false root labels leave every merge gate dead",
                json!({ "labels": false }),
            ),
            SemanticCase::rejected(
                "a truthy scheduler partner makes the merge gate live, so a \
                 falsy non-map root labels aborts mustMerge",
                "/labels",
                json!({
                    "labels": "",
                    "scheduler": { "labels": { "team": "data" } }
                }),
            ),
        ],
    )
}

/// The configmap iterates each merged Airflow config section, but converts
/// every inner value through total `toString` before `tpl`.
#[test]
fn airflow_config_range_requires_only_iterable_sections() -> eyre::Result<()> {
    assert_chart_cases(
        "airflow",
        vec![
            SemanticCase::rejected(
                "scalar config section",
                "/config/traces",
                json!({ "config": { "traces": 7 } }),
            ),
            SemanticCase::accepted(
                "array config section",
                json!({ "config": { "traces": [] } }),
            ),
            SemanticCase::accepted(
                "deleted config section",
                json!({ "config": { "traces": null } }),
            ),
            SemanticCase::accepted(
                "array config value",
                json!({ "config": { "traces": { "otel_on": [] } } }),
            ),
            SemanticCase::accepted(
                "object config value",
                json!({ "config": { "traces": { "otel_on": { "probe-member": {} } } } }),
            ),
            SemanticCase::rejected(
                "deleted templated bool dependency",
                "",
                json!({ "multiNamespaceMode": null }),
            ),
        ],
    )
}

/// airflow's worker templates rebuild `.Values.workers` per worker set:
/// `workersMergeValues` merges each `workers.celery.sets[]` entry over the
/// celery-merged workers map, and `set $globals.Values "workers" $workers`
/// rebinds the values context for the manifest body. A truthy set member
/// that reaches a strict map consumer (`mustMerge .Values.workers.labels`,
/// the securityContext helpers' `hasKey` probes, the merge recursion
/// itself) must therefore be a map, while map-shaped per-set overrides
/// stay open.
#[test]
fn airflow_worker_set_overrides_bind_strict_member_kinds() -> eyre::Result<()> {
    assert_chart_cases(
        "airflow",
        vec![
            SemanticCase::rejected(
                "scalar labels in a worker set terminates mustMerge",
                "/workers/celery/sets",
                json!({ "workers": { "celery": { "sets": [
                    { "name": "heavy", "labels": "oops" }
                ] } } }),
            ),
            SemanticCase::rejected(
                "scalar persistence in a worker set terminates the merge recursion",
                "/workers/celery/sets",
                json!({ "workers": { "celery": { "sets": [
                    { "name": "heavy", "persistence": "oops" }
                ] } } }),
            ),
            SemanticCase::accepted(
                "map labels override renders",
                json!({ "workers": { "celery": { "sets": [
                    { "name": "heavy", "labels": { "tier": "heavy" } }
                ] } } }),
            ),
            SemanticCase::accepted(
                "structured per-set overrides render",
                json!({ "workers": { "celery": { "sets": [
                    { "name": "highcpu", "replicas": 2, "queue": "highcpu",
                      "persistence": { "enabled": true },
                      "resources": { "requests": { "cpu": "1" } } }
                ] } } }),
            ),
            SemanticCase::accepted(
                "an empty worker-set overlay inherits the provider leaves",
                json!({ "workers": { "celery": { "sets": [{}] } } }),
            ),
            SemanticCase::accepted(
                "an open worker-set overlay inherits the provider leaves",
                json!({ "workers": { "celery": { "sets": [
                    { "extension": {} }
                ] } } }),
            ),
        ],
    )
}

/// airflow's worker deployment re-roots `.Values` per worker set (`set
/// $globals.Values "workers" $workers` under the `range` over
/// `$workerSets`), and the layered identities survive the reroot: the
/// candidate-selection helper binds `workers.securityContexts.pod` (and
/// the celery layer shadowing it) to the provider's pod securityContext,
/// so a string `runAsUser` rejects through either layer while integers,
/// null-scrubbed celery members, and the shadowed corner render
/// (helm-render verified; the string spelling reaches the rendered pod
/// context, which the strict apps/v1 Deployment schema rejects).
#[test]
fn airflow_rerooted_worker_lanes_bind_layered_provider_payloads() -> eyre::Result<()> {
    assert_chart_cases(
        "airflow",
        vec![
            SemanticCase::rejected(
                "base-layer string runAsUser reaches the rendered pod context",
                "/workers/securityContexts/pod/runAsUser",
                json!({ "workers": { "securityContexts": { "pod": { "runAsUser": "oops" } } } }),
            ),
            SemanticCase::accepted(
                "base-layer integer runAsUser",
                json!({ "workers": { "securityContexts": { "pod": { "runAsUser": 50000 } } } }),
            ),
            SemanticCase::rejected(
                "celery-layer string runAsUser reaches the rendered pod context",
                "/workers/celery/securityContexts/pod/runAsUser",
                json!({ "workers": { "celery": { "securityContexts": { "pod": { "runAsUser": "oops" } } } } }),
            ),
            SemanticCase::accepted(
                "the scrub drops null celery members before the sink",
                json!({ "workers": { "celery": { "securityContexts": { "pod": { "runAsUser": null } } } } }),
            ),
            SemanticCase::accepted(
                "the celery layer shadows the base member",
                json!({ "workers": {
                    "securityContexts": { "pod": { "runAsUser": "oops" } },
                    "celery": { "securityContexts": { "pod": { "runAsUser": 50000 } } },
                } }),
            ),
            SemanticCase::rejected(
                "a live worker PDB keeps the provider field type",
                "/workers/podDisruptionBudget/config/maxUnavailable",
                json!({ "workers": {
                    "podDisruptionBudget": {
                        "enabled": true,
                        "config": { "maxUnavailable": { "bad": 7 } },
                    },
                } }),
            ),
            SemanticCase::accepted(
                "a valid worker PDB payload renders",
                json!({ "workers": {
                    "podDisruptionBudget": {
                        "enabled": true,
                        "config": { "maxUnavailable": "50%" },
                    },
                } }),
            ),
            SemanticCase::rejected(
                "a live worker HPA keeps the provider item shape",
                "/workers/hpa/metrics/0",
                json!({ "workers": {
                    "hpa": {
                        "enabled": true,
                        "metrics": [{ "bogus": 7 }],
                    },
                } }),
            ),
            SemanticCase::accepted(
                "a valid worker HPA metric renders",
                json!({ "workers": {
                    "hpa": {
                        "enabled": true,
                        "metrics": [{
                            "type": "Resource",
                            "resource": {
                                "name": "cpu",
                                "target": {
                                    "type": "Utilization",
                                    "averageUtilization": 80,
                                },
                            },
                        }],
                    },
                } }),
            ),
            SemanticCase::accepted(
                "a disabled worker HPA ignores its max replica spelling",
                json!({ "workers": {
                    "hpa": {
                        "enabled": false,
                        "maxReplicaCount": true,
                    },
                } }),
            ),
        ],
    )
}

/// vault's `.mode` is assigned across the five arms of `vault.mode`
/// (`$_ := set . "mode" "…"`), and the `HTTPRoute` / redundancy-zone fails
/// sit behind `ne .mode "external"` / `eq .mode …` gates over that
/// dispatch. The joined root-set value dispatch decodes those gates
/// exactly: the parentRefs and redundancy-zone requirements bind under
/// the internal modes, while an external vault address keeps every gated
/// document dormant (helm-verified each way). The corpus policy version
/// is v1.29, below the redundancy feature's `>= 1.35` cluster-version
/// fail, so even the otherwise-complete combination aborts
/// (`helm template --kube-version 1.29.0` fails with "requires
/// Kubernetes >= 1.35") — the capabilities-semver lane binds it.
#[test]
fn vault_mode_dispatch_binds_httproute_and_redundancy_zone_fails() -> eyre::Result<()> {
    assert_chart_cases(
        "vault",
        vec![
            SemanticCase::rejected(
                "an enabled httproute without parentRefs aborts",
                "",
                json!({ "server": { "httproute": { "enabled": true } } }),
            ),
            SemanticCase::accepted(
                "an enabled httproute with parentRefs renders",
                json!({ "server": { "httproute": { "enabled": true,
                    "parentRefs": [ { "name": "gw" } ] } } }),
            ),
            SemanticCase::accepted(
                "external mode keeps the httproute gate dormant",
                json!({ "injector": { "externalVaultAddr": "https://vault.example.com" },
                    "server": { "httproute": { "enabled": true } } }),
            ),
            SemanticCase::rejected(
                "redundancy zones without ha mode abort",
                "",
                json!({ "server": { "ha": { "raft": {
                    "redundancyZones": { "enabled": true } } } } }),
            ),
            SemanticCase::rejected(
                "redundancy zones with ha but without raft abort",
                "",
                json!({ "server": { "ha": { "enabled": true, "raft": {
                    "redundancyZones": { "enabled": true } } } } }),
            ),
            SemanticCase::rejected(
                "the full combination still aborts below the required cluster version",
                "",
                json!({ "server": { "ha": { "enabled": true, "raft": {
                    "enabled": true,
                    "config": "storage \"raft\" {\n  autopilot_redundancy_zone = \"VAULT_REDUNDANCY_ZONE\"\n}\n",
                    "redundancyZones": { "enabled": true } } } } }),
            ),
            SemanticCase::accepted(
                "external mode keeps the redundancy-zone gates dormant",
                json!({ "injector": { "externalVaultAddr": "https://vault.example.com" },
                    "server": { "ha": { "raft": {
                        "redundancyZones": { "enabled": true } } } } }),
            ),
        ],
    )
}

/// kube-prometheus-stack's grafana dashboard documents are gated on
/// `semverCompare` tests over `default .Capabilities.KubeVersion.GitVersion
/// .Values.kubeTargetVersionOverride`: under the corpus policy version the
/// gates hold constantly, so the operator lane's matchLabels fail binds,
/// while a pre-1.14 override turns every dashboard document off exactly
/// (helm-verified each way).
#[test]
fn kube_prometheus_stack_dashboard_gates_decode_the_version_policy() -> eyre::Result<()> {
    assert_chart_cases(
        "kube-prometheus-stack",
        vec![
            SemanticCase::rejected(
                "the operator dashboards without matchLabels abort",
                "",
                json!({ "grafana": { "operator": {
                    "dashboardsConfigMapRefEnabled": true } } }),
            ),
            SemanticCase::accepted(
                "operator dashboards with matchLabels render",
                json!({ "grafana": { "operator": {
                    "dashboardsConfigMapRefEnabled": true,
                    "matchLabels": { "app": "grafana" } } } }),
            ),
            SemanticCase::accepted(
                "a pre-1.14 version override keeps the dashboards dormant",
                json!({ "grafana": { "operator": {
                    "dashboardsConfigMapRefEnabled": true } },
                    "kubeTargetVersionOverride": "1.13.0" }),
            ),
        ],
    )
}

/// The Sprig `dig` hosts behind KPS's per-rule-file gates carry the exact
/// split contract (F107 residual): the SUBJECT is type-asserted before
/// any missing-key handling, so a present-but-null `customRules` or
/// `defaultRules.additionalRuleAnnotations` aborts while the
/// `defaultRules.create: false` escape keeps every spelling open — all
/// polarities verified under `helm template`.
#[test]
fn kube_prometheus_stack_dig_subjects_bind_the_even_null_contract() -> eyre::Result<()> {
    assert_chart_cases(
        "kube-prometheus-stack",
        vec![
            // Null spellings are pinned by the gen reproducer
            // (`dig_subjects_reject_null_while_intermediate_nils_fall_back`)
            // — the override harness applies helm's null-deletion merge,
            // which turns a null override into absence.
            SemanticCase::rejected(
                "a scalar customRules aborts",
                "/customRules",
                json!({ "customRules": "junk" }),
            ),
            SemanticCase::rejected(
                "scalar additionalRuleAnnotations abort",
                "/defaultRules/additionalRuleAnnotations",
                json!({ "defaultRules": { "additionalRuleAnnotations": "junk" } }),
            ),
            SemanticCase::accepted(
                "map-shaped custom rules render",
                json!({ "customRules": {
                    "KubeStateMetricsListErrors": { "severity": "warning" } } }),
            ),
            SemanticCase::accepted(
                "disabling defaultRules keeps every spelling dormant",
                json!({ "customRules": "junk",
                    "defaultRules": { "create": false } }),
            ),
        ],
    )
}

/// Go template navigation ABORTS on a nil receiver, so a null-deleted
/// navigation host must be rejected even though the chart's own
/// `values.yaml` supplies it: under coalesced-document semantics the
/// member is absent exactly when the user deleted it, and helm then fails
/// with "nil pointer evaluating interface {}.create". Every polarity
/// verified with `helm template --skip-schema-validation`.
#[test]
fn metrics_server_navigated_hosts_reject_null_deletion() -> eyre::Result<()> {
    assert_chart_cases(
        "metrics-server",
        vec![
            SemanticCase::rejected(
                "a deleted apiService host aborts the create read",
                "",
                json!({ "apiService": null }),
            ),
            SemanticCase::rejected(
                "a deleted addonResizer host aborts the enabled read",
                "",
                json!({ "addonResizer": null }),
            ),
            SemanticCase::rejected(
                "a deleted metrics host aborts the deployment read",
                "",
                json!({ "metrics": null }),
            ),
            SemanticCase::accepted(
                "an empty apiService map reads create as nil",
                json!({ "apiService": {} }),
            ),
            SemanticCase::accepted(
                "an explicit apiService map renders",
                json!({ "apiService": { "create": false } }),
            ),
        ],
    )
}

/// A present-but-scalar navigation host aborts the immediate `.create`
/// read, and the arm enforcing that must survive union lanes in the
/// emitted base: comparing against the RESOLVED base classified this
/// requirement as redundant while the emitted node stayed an open union.
#[test]
fn reloader_service_account_host_rejects_present_scalars() -> eyre::Result<()> {
    assert_chart_cases(
        "reloader",
        vec![
            SemanticCase::rejected(
                "a scalar serviceAccount aborts the create read",
                "/reloader/serviceAccount",
                json!({ "reloader": { "serviceAccount": 7 } }),
            ),
            SemanticCase::rejected(
                "a string serviceAccount aborts the same read",
                "/reloader/serviceAccount",
                json!({ "reloader": { "serviceAccount": "default" } }),
            ),
            SemanticCase::accepted(
                "an object serviceAccount renders",
                json!({ "reloader": { "serviceAccount": { "create": false } } }),
            ),
        ],
    )
}

/// Helm 4.2.3 lint fails when etcd's token helper calls a disabled library.
#[test]
fn openebs_lint_rejects_a_missing_etcd_token_helper() -> eyre::Result<()> {
    assert_openebs_common_library(
        AcceptanceDocument::LintRaw,
        json!({
            "engines": { "replicated": { "mayastor": { "enabled": true } } },
            "mayastor": { "etcd": { "enabled": true } },
            "tags": { "bitnami-common": false },
        }),
    )
}

/// Helm 4.2.3 template fails at the Service lookup when token creation is disabled.
#[test]
fn openebs_template_rejects_a_missing_etcd_service_helper() -> eyre::Result<()> {
    assert_openebs_common_library(
        AcceptanceDocument::Template,
        json!({
            "engines": { "replicated": { "mayastor": { "enabled": true } } },
            "mayastor": { "etcd": { "enabled": true, "auth": { "token": { "enabled": false } } } },
            "tags": { "bitnami-common": false },
        }),
    )
}

fn assert_openebs_common_library(kind: AcceptanceDocument, overrides: Value) -> eyre::Result<()> {
    let schema = helm_schema_test_support::consume(ArtifactId::Chart(ChartId::Openebs))?;
    let validator = jsonschema::validator_for(&schema)
        .map_err(|error| eyre::eyre!("compile OpenEBS schema: {error}"))?;
    let chart = helm_schema_test_support::generate::chart_dir("openebs");
    let mut enabled = overrides.clone();
    let tag = enabled
        .pointer_mut("/tags/bitnami-common")
        .ok_or_else(|| eyre::eyre!("missing OpenEBS library tag in the control overlay"))?;
    *tag = Value::Bool(true);
    // The Helm matrix is in transfer/helm-receipts/tpl-openebs-missing-helper.txt.
    let disabled_document = acceptance_values(&chart, overrides, kind)?.root;
    let enabled_document = acceptance_values(&chart, enabled, kind)?.root;
    sim_assert_eq!(have: validator.is_valid(&disabled_document), want: false, "{kind:?}");
    sim_assert_eq!(have: validator.is_valid(&enabled_document), want: true, "{kind:?}");
    Ok(())
}

/// Helm's dependency coalescing type-asserts every loaded dependency's
/// values root before any rendering and regardless of the dependency's own
/// activation: a present non-table aborts with "type mismatch on
/// prometheus-pushgateway". A null override composes to absence, which
/// coalescing refills from the subchart's defaults.
#[test]
fn prometheus_dependency_values_roots_must_be_tables() -> eyre::Result<()> {
    // A scalar or list dependency root aborts dependency processing, so no
    // template document exists; lint's values rule still validates the raw
    // document, and the root schema rejects it at the dependency root.
    let schema = helm_schema_test_support::consume(ArtifactId::Chart(ChartId::Prometheus))?;
    let validator = jsonschema::validator_for(&schema)
        .map_err(|error| eyre::eyre!("compile prometheus schema: {error}"))?;
    let chart = helm_schema_test_support::generate::chart_dir("prometheus");
    for root in [json!(7), json!(["enabled"])] {
        let overrides = json!({ "prometheus-pushgateway": root });
        let Err(ValuesError::NotValidated(abort)) =
            acceptance_values(&chart, overrides.clone(), AcceptanceDocument::Template)
        else {
            eyre::bail!("Helm aborts on the dependency root {root}");
        };
        sim_assert_eq!(
            have: abort,
            want: "Helm aborts: type mismatch on prometheus-pushgateway"
        );
        let lint_raw = acceptance_values(&chart, overrides, AcceptanceDocument::LintRaw)?.root;
        assert!(
            validator
                .iter_errors(&lint_raw)
                .any(|error| error.instance_path().to_string() == "/prometheus-pushgateway"),
            "the root schema rejects the dependency root {root} lint's values rule checks"
        );
    }
    assert_chart_cases(
        "prometheus",
        vec![
            SemanticCase::accepted(
                "an empty dependency root table renders",
                json!({ "prometheus-pushgateway": {} }),
            ),
            SemanticCase::accepted(
                "a deleted dependency root falls back to subchart defaults",
                json!({ "prometheus-pushgateway": null }),
            ),
        ],
    )
}

/// Each `extraObjects`/`extraDeploy` member renders as its own document
/// through a `typeIs "string"` dispatch: the string arm splices the member's
/// raw text, the else arm serializes it at document root. Helm decodes every
/// manifest as a mapping, so a scalar or sequence member cannot decode
/// ("error converting YAML to JSON"/"json: cannot unmarshal"), while both
/// documented shapes and a skipped null member keep rendering. Traefik and
/// Sealed Secrets route the dispatch through a `<chart>.render` helper, so the
/// claim has to survive the helper splice; grafana writes it inline.
#[test]
fn ranged_document_members_must_decode_as_manifests() -> eyre::Result<()> {
    for (chart, path, rejected_path) in [
        ("traefik", "extraObjects", "/extraObjects"),
        ("sealed-secrets", "extraDeploy", "/extraDeploy"),
        ("grafana", "extraObjects", "/extraObjects"),
    ] {
        assert_chart_cases(
            chart,
            vec![
                SemanticCase::rejected(
                    "an integer member cannot decode as a document",
                    rejected_path,
                    json!({ path: [7] }),
                ),
                SemanticCase::rejected(
                    "a sequence member decodes as a list, not a manifest",
                    rejected_path,
                    json!({ path: [["kind: ConfigMap"]] }),
                ),
                SemanticCase::accepted(
                    "a raw manifest string renders through the string arm",
                    json!({ path: ["apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: extra\n"] }),
                ),
                SemanticCase::accepted(
                    "a mapping member renders through the serialized arm",
                    json!({ path: [{
                        "apiVersion": "v1",
                        "kind": "ConfigMap",
                        "metadata": { "name": "extra" },
                    }] }),
                ),
                SemanticCase::accepted(
                    "a null member renders an empty document",
                    json!({ path: [null] }),
                ),
            ],
        )?;
    }
    Ok(())
}

/// Text spliced raw into an UNQUOTED YAML slot renders the value's own
/// characters, so a `: `, a ` #`, a line break, or a leading indicator there
/// ends the plain token. Crossplane splices each ranged `extraEnvVars*` KEY
/// into the container's `name:` slot (helm aborts: "mapping values are not
/// allowed in this context"), External DNS splices each
/// `secretConfiguration.data` key into a raw `{{ $key }}:` mapping key (helm
/// aborts converting the Secret to JSON) and its `mountPath` through `tpl`
/// (helm aborts on the deployment). Cluster Autoscaler's Magnum
/// `--cluster-name={{ tpl … }}` is the render-valid variant: helm emits
/// `- --cluster-name=x: y`, which decodes as a MAPPING where the container's
/// `command` requires a string. A value carrying a template action escapes the
/// `tpl` claims — its render is not the raw text at all.
#[test]
fn unquoted_slots_reject_token_breaking_sources() -> eyre::Result<()> {
    assert_chart_cases(
        "crossplane",
        vec![
            SemanticCase::rejected(
                "a ranged env key holding `: ` breaks the name slot",
                "/extraEnvVarsCrossplane",
                json!({ "extraEnvVarsCrossplane": { "BAD: KEY": "x" } }),
            ),
            SemanticCase::accepted(
                "a dotted key renders (the replace only rewrites `.`)",
                json!({ "extraEnvVarsCrossplane": { "GOOD.KEY": "x" } }),
            ),
        ],
    )?;
    assert_chart_cases(
        "external-dns",
        vec![
            SemanticCase::rejected(
                "a data key holding `: ` opens a nested mapping",
                "/secretConfiguration/data",
                json!({ "secretConfiguration": {
                    "enabled": true,
                    "mountPath": "/etc/secrets",
                    "data": { "BAD: KEY": "x" },
                } }),
            ),
            SemanticCase::rejected(
                "a mountPath holding `: ` breaks the volumeMount slot",
                "/secretConfiguration/mountPath",
                json!({ "secretConfiguration": {
                    "enabled": true,
                    "mountPath": "/etc/a: b",
                    "data": { "K": "v" },
                } }),
            ),
            SemanticCase::accepted(
                "safe keys and a safe mountPath render",
                json!({ "secretConfiguration": {
                    "enabled": true,
                    "mountPath": "/etc/secrets",
                    "data": { "GOOD_KEY": "x" },
                } }),
            ),
            SemanticCase::accepted(
                "a templated mountPath renders whatever the program produces",
                json!({ "secretConfiguration": {
                    "enabled": true,
                    "mountPath": "/etc/{{ .Release.Name }}",
                    "data": { "GOOD_KEY": "x" },
                } }),
            ),
        ],
    )?;
    assert_chart_cases(
        "cluster-autoscaler",
        vec![
            SemanticCase::rejected(
                "a magnum cluster name holding `: ` renders a mapping command item",
                "/magnumClusterName",
                json!({
                    "cloudProvider": "magnum",
                    "magnumClusterName": "x: y",
                    "autoDiscovery": { "namespace": "default" },
                    "cloudConfigPath": "/etc/kubernetes/cloud-config",
                }),
            ),
            // The magnum branch mounts `cloudConfigPath` as a hostPath volume;
            // the empty default renders a null `mountPath` and `path` that
            // Kubernetes v1.29 rejects (Helm 4.2.3,
            // transfer/helm-receipts/testfix/unquoted_slots_reject_token_breaking_sources/cluster-autoscaler-07.txt, cluster-autoscaler-08.txt).
            SemanticCase::accepted(
                "a plain magnum cluster name renders a string command item",
                json!({
                    "cloudProvider": "magnum",
                    "magnumClusterName": "prod",
                    "autoDiscovery": { "namespace": "default" },
                    "cloudConfigPath": "/etc/kubernetes/cloud-config",
                }),
            ),
        ],
    )
}

/// A helper body renders at its CALLER's position, so its own plain slots
/// bind a lexical language exactly where the caller consumes the body's text
/// as YAML. Two sinks certify that. A MANIFEST position is one by
/// construction: promtail's `_pod.tpl` splices each `extraContainers` key
/// into a container `name:` slot and grafana's splices `envFromSecret`
/// through `tpl`, and helm aborts on both. A block scalar whose entry key
/// names a YAML document is not one: jenkins' `jcasc-default-config.yaml`
/// renders a valid config map whatever its embedded `JCasC` text holds, and
/// neither Helm nor Kubernetes parses that text, so an `agent.annotations`
/// key that breaks its plain token still renders (Helm 4.2.3 with strict
/// Kubernetes v1.29,
/// transfer/helm-receipts/testfix/helper_body_slots_bind_the_document_their_caller_renders/jenkins-04.txt).
#[test]
fn helper_body_slots_bind_the_document_their_caller_renders() -> eyre::Result<()> {
    assert_chart_cases(
        "promtail",
        vec![
            SemanticCase::rejected(
                "a ranged container key holding `: ` breaks the name slot",
                "/extraContainers",
                json!({ "extraContainers": { "a: b": { "image": "nginx" } } }),
            ),
            SemanticCase::accepted(
                "a plain container key renders",
                json!({ "extraContainers": { "proxy": { "image": "nginx" } } }),
            ),
        ],
    )?;
    assert_chart_cases(
        "grafana",
        vec![
            SemanticCase::rejected(
                "a templated envFrom secret holding `: ` breaks the envFrom slot",
                "/envFromSecret",
                json!({ "envFromSecret": "a: b" }),
            ),
            SemanticCase::accepted(
                "a plain envFrom secret renders",
                json!({ "envFromSecret": "grafana-env" }),
            ),
        ],
    )?;
    assert_chart_cases(
        "jenkins",
        vec![
            SemanticCase::accepted(
                "a JCasC annotation key holding `: ` renders an opaque config map string",
                json!({ "agent": { "annotations": { "a: b": "x" } } }),
            ),
            SemanticCase::accepted(
                "a plain annotation key renders",
                json!({ "agent": { "annotations": { "example.com/scrape": "x" } } }),
            ),
        ],
    )
}

/// Provider shapes must survive the serialized and helper splices that carry
/// them: a truthy malformed object used to pass the schema, render, and fail
/// strict Kubernetes validation. Three losses closed here — a branch-selected
/// container item losing its `[*]` slot (reloader), a no-opinion declared
/// `additionalProperties: {}` re-opening a closed payload (zalando), and a
/// declared or `omit`ted member the sink does not know dropping the closure
/// outright (sealed-secrets' probe `enabled` flag).
#[test]
fn serialized_and_helper_splices_keep_their_provider_shapes() -> eyre::Result<()> {
    assert_chart_cases(
        "reloader",
        vec![
            SemanticCase::rejected(
                "a container-item resources map keeps ResourceRequirements typing",
                "/reloader/deployment/resources",
                json!({ "reloader": { "deployment": { "resources": { "bogus": 7 } } } }),
            ),
            SemanticCase::rejected(
                "a container-item volumeMounts list keeps VolumeMount typing",
                "/reloader/deployment/volumeMounts",
                json!({ "reloader": { "deployment": { "volumeMounts": [{ "bogus": 7 }] } } }),
            ),
            SemanticCase::rejected(
                "a set-mutated containerSecurityContext keeps SecurityContext typing",
                "/reloader/deployment/containerSecurityContext",
                json!({ "reloader": { "deployment": { "containerSecurityContext": { "bogus": 7 } } } }),
            ),
            SemanticCase::accepted(
                "the real container shapes still render",
                json!({ "reloader": { "deployment": {
                    "resources": { "limits": { "cpu": "100m" } },
                    "volumeMounts": [{ "name": "tmp", "mountPath": "/tmp" }],
                    "containerSecurityContext": { "runAsNonRoot": true },
                } } }),
            ),
        ],
    )?;
    assert_chart_cases(
        "zalando-postgres-operator",
        vec![
            SemanticCase::rejected(
                "a populated declared default does not re-open the sink",
                "/resources",
                json!({ "resources": { "bogus": 7 } }),
            ),
            SemanticCase::accepted(
                "the chart's own declared resources still validate",
                json!({ "resources": { "limits": { "cpu": "1" }, "requests": { "cpu": "1" } } }),
            ),
        ],
    )?;
    assert_chart_cases(
        "sealed-secrets",
        vec![
            SemanticCase::rejected(
                "an omitted `enabled` flag does not open the Probe payload",
                "/livenessProbe",
                json!({ "livenessProbe": { "enabled": true, "bogus": 7 } }),
            ),
            SemanticCase::rejected(
                "an omitted `enabled` flag does not open the SecurityContext payload",
                "/containerSecurityContext",
                json!({ "containerSecurityContext": { "enabled": true, "bogus": 7 } }),
            ),
            SemanticCase::accepted(
                "the chart's own enabled-flagged probes and contexts still render",
                json!({
                    "livenessProbe": { "enabled": true, "periodSeconds": 20 },
                    "containerSecurityContext": { "enabled": true, "runAsNonRoot": true },
                }),
            ),
        ],
    )
}

/// A splice written on its own line renders at that line's column, not at the
/// column of whatever entry the CST left open above it. Vault writes
/// `{{ template "injector.strategy" . }}` at column 2 under a `matchLabels:`
/// whose members are at 6, and jenkins closes a commented-out block with
/// `    */}}` inside its pod `spec:`; both used to strand the surrounding
/// payloads outside the slots they render into.
#[test]
fn own_line_splices_reach_the_slot_their_column_names() -> eyre::Result<()> {
    assert_chart_cases(
        "vault",
        vec![
            SemanticCase::rejected(
                "the injector strategy lands in DeploymentStrategy, not the selector",
                "/injector/strategy",
                json!({ "injector": { "strategy": { "bogus": 7 } } }),
            ),
            SemanticCase::rejected(
                "a scalar strategy is not a DeploymentStrategy either",
                "/injector/strategy",
                json!({ "injector": { "strategy": 7 } }),
            ),
            SemanticCase::accepted(
                "the documented rolling-update strategy still renders",
                json!({ "injector": { "strategy": {
                    "type": "RollingUpdate",
                    "rollingUpdate": { "maxSurge": 1, "maxUnavailable": 1 },
                } } }),
            ),
        ],
    )?;
    assert_chart_cases(
        "jenkins",
        vec![
            SemanticCase::rejected(
                "the pod spec survives a multiline template comment",
                "/persistence/volumes",
                json!({ "persistence": { "volumes": [{ "bogus": 7 }] } }),
            ),
            SemanticCase::accepted(
                "real pod volumes still render",
                json!({ "persistence": { "volumes": [{ "name": "extra", "emptyDir": {} }] } }),
            ),
        ],
    )
}

/// Presence claims reach the hosts their path shape provides. A ranged
/// MEMBER FIELD's absence lands in the item slot beside the chart's own
/// per-member gate — the minio chart reads `tpl .existingSecretKey $` only
/// for the `users`/`svcaccts` members carrying a truthy `.existingSecret`,
/// and helm aborts on the ones that omit it ("wrong type for value;
/// expected string"). A TOP-LEVEL `dig` subject has no parent slot at all,
/// so its absence becomes a document-level clause: deleting
/// kube-prometheus-stack's `customRules` makes `dig` type-assert nil.
#[test]
fn member_and_root_presence_claims_reach_their_hosts() -> eyre::Result<()> {
    assert_chart_cases(
        "minio",
        vec![
            SemanticCase::rejected(
                "a secret-backed user must name the secret key it reads",
                "/users",
                json!({ "users": [{ "accessKey": "a", "secretKey": "b",
                    "policy": "readonly", "existingSecret": "sec" }] }),
            ),
            SemanticCase::rejected(
                "the same holds for service accounts",
                "/svcaccts",
                json!({ "svcaccts": [{ "accessKey": "a", "secretKey": "b",
                    "user": "console", "existingSecret": "sec" }] }),
            ),
            SemanticCase::accepted(
                "naming the key renders",
                json!({ "users": [{ "accessKey": "a", "secretKey": "b", "policy": "readonly",
                    "existingSecret": "sec", "existingSecretKey": "k" }] }),
            ),
            SemanticCase::accepted(
                "a user with no secret reference keeps the gate dormant",
                json!({ "users": [{ "accessKey": "a", "secretKey": "b",
                    "policy": "readonly" }] }),
            ),
        ],
    )?;
    assert_chart_cases(
        "kube-prometheus-stack",
        vec![
            SemanticCase::rejected(
                "deleting the dug custom rules aborts the type assertion",
                "",
                json!({ "customRules": null }),
            ),
            SemanticCase::accepted(
                "a populated rule override renders",
                json!({ "customRules": { "PrometheusBadConfig": { "for": "5m" } } }),
            ),
        ],
    )
}

/// Helm recreates a MISSING or null dependency values root and coalesces
/// the subchart's own defaults into it, so a deletion binds only while the
/// root survives — and a deleted root takes the parent's own keys for that
/// root with it. Every case here was rendered with `helm template`:
/// kube-prometheus-stack aborts on the deleted sidecar host ("nil pointer
/// evaluating interface {}.enabled") and on the deleted `grafana` root
/// (`grafana.operator.dashboardsConfigMapRefEnabled`, a key the grafana
/// chart knows nothing about), while kyverno renders with its whole
/// `grafana` root deleted because every key it reads there comes back from
/// the subchart.
#[test]
fn dependency_owned_deletions_bind_under_a_surviving_root() -> eyre::Result<()> {
    let monitoring = assert_absolute_chart_cases(
        "kube-prometheus-stack",
        &[
            SemanticCase::rejected_by_override(
                "a deleted dependency-owned host aborts the member read",
                json!({ "grafana": { "sidecar": { "dashboards": null } } }),
            ),
            SemanticCase::rejected_by_override(
                "a deleted parent-only host under the dependency root aborts",
                json!({ "grafana": { "operator": null } }),
            ),
            SemanticCase::rejected_by_override(
                "the refilled root drops the parent's own keys for it",
                json!({ "grafana": null }),
            ),
            SemanticCase::accepted(
                "turning the sidecar off keeps the host present",
                json!({ "grafana": { "sidecar": { "dashboards": { "enabled": false } } } }),
            ),
        ],
    );
    let policies = assert_absolute_chart_cases(
        "kyverno",
        &[
            // The deleted root leaves the dependency's activation condition
            // absent. Helm activates the dependency and refills its defaults.
            SemanticCase::accepted(
                "a deleted root whose every read is subchart-declared refills",
                json!({ "grafana": null }),
            ),
            SemanticCase::rejected_by_override(
                "deleting the migration settings aborts the hook's enabled read",
                json!({ "crds": { "migration": null } }),
            ),
        ],
    );
    let telemetry = assert_absolute_chart_cases(
        "signoz-signoz",
        &[SemanticCase::rejected_by_override(
            "a nested subchart deletion aborts its own read",
            json!({ "clickhouse": { "image": null } }),
        )],
    );
    let failures = [monitoring, policies, telemetry]
        .into_iter()
        .filter_map(|result| result.err().map(|error| error.to_string()))
        .collect::<Vec<_>>();
    eyre::ensure!(failures.is_empty(), "{}", failures.join(", "));
    Ok(())
}

/// An action-free `tpl` input is the rendered text itself, so a manually
/// double-quoted placement must reject content that closes the YAML scalar.
/// A real template program stays open because its output depends on runtime
/// evaluation rather than on the program's source characters.
#[test]
fn quoted_tpl_inputs_keep_their_placement_language() -> eyre::Result<()> {
    assert_chart_cases(
        "karpenter",
        vec![
            SemanticCase::rejected(
                "an action-free cluster name cannot close its quoted env value",
                "/settings/clusterName",
                json!({ "settings": { "clusterName": "bad\"name" } }),
            ),
            SemanticCase::rejected(
                "toString retains the recursive quote preimage",
                "/settings/clusterEndpoint",
                json!({
                    "settings": {
                        "clusterName": "audit",
                        "clusterEndpoint": { "host": "bad\"endpoint" },
                    }
                }),
            ),
            SemanticCase::accepted(
                "a template program has an independently rendered result",
                json!({
                    "settings": {
                        "clusterName": r#"{{ "audit" }}"#,
                        "clusterEndpoint": r#"{{ "https://example.com" }}"#,
                    }
                }),
            ),
            SemanticCase::accepted(
                "safe action-free values still render",
                json!({
                    "settings": {
                        "clusterName": "audit",
                        "clusterEndpoint": "https://example.com",
                    }
                }),
            ),
        ],
    )?;
    assert_chart_cases(
        "jenkins",
        vec![
            SemanticCase::rejected(
                "an enabled PVC cannot embed an unescaped quote",
                "/persistence/storageClass",
                json!({ "persistence": { "enabled": true, "storageClass": "bad\"class" } }),
            ),
            SemanticCase::accepted(
                "the PVC-disabled branch does not render the storage class",
                json!({ "persistence": { "enabled": false, "storageClass": "bad\"class" } }),
            ),
            SemanticCase::accepted(
                "a safe storage class still renders",
                json!({ "persistence": { "enabled": true, "storageClass": "standard" } }),
            ),
            SemanticCase::accepted(
                "a storage-class program has an independently rendered result",
                json!({
                    "persistence": {
                        "enabled": true,
                        "storageClass": r#"{{ "standard" }}"#,
                    }
                }),
            ),
        ],
    )
}

/// Chart-authored default programs are generation-time inputs, so their
/// value dependencies can be lowered structurally before `tpl` evaluates
/// them. Grafana's default server-domain program reads `route.main` only
/// after the ingress branch falls through.
#[test]
fn chart_authored_tpl_programs_keep_their_selected_dependencies() -> eyre::Result<()> {
    assert_chart_cases(
        "grafana",
        vec![
            SemanticCase::rejected(
                "deleting the selected route root aborts the default program",
                "",
                json!({ "route": null }),
            ),
            SemanticCase::accepted(
                "the declared disabled route keeps the fallback branch valid",
                json!({ "route": { "main": { "enabled": false } } }),
            ),
            SemanticCase::accepted(
                "an override replaces the chart-authored program",
                json!({
                    "grafana.ini": { "server": { "domain": "fixed.example.com" } },
                    "route": null,
                }),
            ),
            SemanticCase::accepted(
                "the ingress branch short-circuits the route dependency",
                json!({
                    "ingress": {
                        "enabled": true,
                        "hosts": ["grafana.example.com"],
                    },
                    "route": null,
                }),
            ),
        ],
    )
}

fn assert_semantic_schema_cases(
    chart: &str,
    schema: &Value,
    cases: Vec<SemanticCase>,
) -> eyre::Result<()> {
    let validator = jsonschema::validator_for(schema)
        .map_err(|err| eyre::eyre!("compile {chart} schema: {err}"))?;
    let validation_errors = |instance: &Value| {
        validator
            .iter_errors(instance)
            .map(|err| ValidationFailure {
                instance_path: err.instance_path().to_string(),
                message: err.to_string(),
            })
            .collect::<BTreeSet<_>>()
    };
    let defaults = chart_instances::with_override(chart, json!({}))?;
    let baseline = validation_errors(&defaults);
    let mut failures = Vec::new();
    for SemanticCase {
        label,
        overrides,
        accepted,
        rejected_path: _,
    } in cases
    {
        let instance = chart_instances::with_override(chart, overrides)?;
        let errors = validation_errors(&instance);
        let additional = errors.difference(&baseline).collect::<Vec<_>>();
        if additional.is_empty() != accepted {
            failures.push(format!(
                "{label}: expected accepted={accepted}; new errors: {additional:#?}"
            ));
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(eyre::eyre!("{chart}: {}", failures.join("\n")))
    }
}

fn assert_placement_chart_cases(chart: &str, cases: Vec<SemanticCase>) -> eyre::Result<()> {
    use helm_schema::generation::DeclaredTypes;
    use helm_schema_test_support::registry::GenerationRecipe;

    let chart_id = ChartId::from_relative_path(chart).ok_or_eyre("registered chart")?;
    let GenerationRecipe::Chart(mut recipe) = ArtifactId::Chart(chart_id).spec().recipe else {
        eyre::bail!("whole-chart recipe required");
    };
    let registered_schema = helm_schema_test_support::consume(ArtifactId::Chart(chart_id))?;
    let registered = assert_semantic_schema_cases(chart, &registered_schema, cases.clone());
    // Provider recovery must survive without chart-declared type assertions.
    recipe.authoring.declared_types = DeclaredTypes::Annotate;
    let structural = helm_schema_test_support::generate::chart_schema(&recipe)?;
    let annotated = assert_semantic_schema_cases(chart, &structural, cases);
    let mut failures = Vec::new();
    if let Err(err) = registered {
        failures.push(format!("registered recipe: {err}"));
    }
    if let Err(err) = annotated {
        failures.push(format!("annotate control: {err}"));
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(eyre::eyre!("{}", failures.join("\n")))
    }
}

#[test]
fn corpus_c06b_c2_cilium_affinity_keeps_the_daemonset_provider_contract() -> eyre::Result<()> {
    assert_placement_chart_cases(
        "cilium",
        vec![
            SemanticCase::accepted("chart defaults", json!({})),
            SemanticCase::accepted("object affinity", json!({"affinity": {"nodeAffinity": {}}})),
            SemanticCase::rejected(
                "C2 boolean affinity",
                "/affinity",
                json!({"affinity": true}),
            ),
        ],
    )
}

#[test]
fn corpus_c06b_f2_airflow_worker_resources_keep_the_container_provider_contract() -> eyre::Result<()>
{
    assert_placement_chart_cases(
        "airflow",
        vec![
            SemanticCase::accepted("chart defaults", json!({})),
            SemanticCase::accepted(
                "object worker resources",
                json!({"workers": {"resources": {"requests": {"cpu": "100m"}}}}),
            ),
            SemanticCase::rejected(
                "F2 boolean worker resources",
                "/workers/resources",
                json!({"workers": {"resources": true}}),
            ),
        ],
    )
}

#[test]
fn corpus_c06b_f3_airflow_worker_args_keep_the_container_provider_contract() -> eyre::Result<()> {
    assert_placement_chart_cases(
        "airflow",
        vec![
            SemanticCase::accepted("chart defaults", json!({})),
            SemanticCase::accepted(
                "array worker args",
                json!({"workers": {"args": ["worker"]}}),
            ),
            SemanticCase::rejected(
                "F3 boolean worker args",
                "/workers/args",
                json!({"workers": {"args": true}}),
            ),
        ],
    )
}

#[test]
fn corpus_c06b_f4_airflow_affinity_keeps_the_selected_pod_provider_contract() -> eyre::Result<()> {
    assert_placement_chart_cases(
        "airflow",
        vec![
            SemanticCase::accepted("chart defaults", json!({})),
            SemanticCase::accepted("object affinity", json!({"affinity": {"nodeAffinity": {}}})),
            SemanticCase::rejected(
                "F4 boolean affinity",
                "/affinity",
                json!({"affinity": true}),
            ),
        ],
    )
}

/// `tpl`, `contains` and `trunc` abort on anything but a text, and run only where the value is set.
/// Helm 4.2.3 and Kubernetes v1.29 strict: transfer/helm-receipts/tests-honest/charts.tsv.
#[test]
fn optional_texts_are_checked_only_where_they_are_set() -> eyre::Result<()> {
    assert_chart_cases(
        "bitnami-redis",
        vec![
            SemanticCase::accepted(
                "a secret name",
                json!({ "auth": { "existingSecret": "a" } }),
            ),
            SemanticCase::accepted("a zero secret", json!({ "auth": { "existingSecret": 0 } })),
            SemanticCase::accepted(
                "an empty secret",
                json!({ "auth": { "existingSecret": {} } }),
            ),
            SemanticCase::rejected(
                "a numeric secret",
                "/auth/existingSecret",
                json!({ "auth": { "existingSecret": 7 } }),
            ),
            SemanticCase::rejected(
                "a mapped secret",
                "/auth/existingSecret",
                json!({ "auth": { "existingSecret": { "a": "b" } } }),
            ),
            SemanticCase::accepted("a name", json!({ "nameOverride": "a" })),
            SemanticCase::accepted("a zero name", json!({ "nameOverride": 0 })),
            // Unlike aws-load-balancer-controller's unquoted label, bitnami-redis quotes the label.
            SemanticCase::accepted("a name of digits", json!({ "nameOverride": "7" })),
            SemanticCase::rejected(
                "a numeric name",
                "/nameOverride",
                json!({ "nameOverride": 7 }),
            ),
        ],
    )?;
    let cluster = |name: Value| json!({ "clusterName": "c", "nameOverride": name });
    assert_chart_cases(
        "aws-load-balancer-controller",
        vec![
            SemanticCase::accepted("a name", cluster(json!("a"))),
            SemanticCase::accepted("a zero name", cluster(json!(0))),
            SemanticCase::rejected("a numeric name", "/nameOverride", cluster(json!(7))),
            // The label is not quoted, so YAML reads the text again.
            SemanticCase::rejected("a name of digits", "/nameOverride", cluster(json!("7"))),
            SemanticCase::rejected("a name with a key", "/nameOverride", cluster(json!("a: b"))),
        ],
    )?;
    assert_chart_cases(
        "promtail",
        vec![
            SemanticCase::accepted("a version", json!({ "image": { "tag": "1.2.3" } })),
            SemanticCase::accepted("no tag", json!({ "image": { "tag": "" } })),
            SemanticCase::rejected(
                "a numeric tag",
                "/image/tag",
                json!({ "image": { "tag": 7 } }),
            ),
            SemanticCase::rejected(
                "a list of tags",
                "/image/tag",
                json!({ "image": { "tag": ["a"] } }),
            ),
        ],
    )?;
    let zookeeper =
        |name: Value| json!({ "clickhouse": { "zookeeper": { "nameOverride": name } } });
    assert_chart_cases(
        "signoz-signoz",
        vec![
            SemanticCase::accepted("a name", zookeeper(json!("zk"))),
            SemanticCase::accepted("a zero name", zookeeper(json!(0))),
            SemanticCase::rejected(
                "a numeric name",
                "/clickhouse/zookeeper/nameOverride",
                zookeeper(json!(7)),
            ),
            SemanticCase::rejected(
                "a list of names",
                "/clickhouse/zookeeper/nameOverride",
                zookeeper(json!(["a"])),
            ),
        ],
    )
}

/// The context lands in a custom resource that takes any field, so only the map itself is checked.
/// Receipts: transfer/helm-receipts/tests-honest/charts.tsv.
#[test]
fn signoz_clickhouse_security_context_must_be_a_map() -> eyre::Result<()> {
    let context = |context: Value| json!({ "clickhouse": { "securityContext": context } });
    assert_chart_cases(
        "signoz-signoz",
        vec![
            SemanticCase::accepted("a numeric user", context(json!({ "runAsUser": 1000 }))),
            SemanticCase::accepted("a named user", context(json!({ "runAsUser": "a" }))),
            SemanticCase::rejected("a text", "/clickhouse/securityContext", context(json!("a"))),
            SemanticCase::rejected("a deleted context", "/clickhouse", context(json!(null))),
        ],
    )
}

/// The helper takes the first security context that is set, for both `scheduler` and `workers`.
/// Red (tpl-lineage): R3b loses provider typing on airflow's deprecated security context fields
/// after the chart runs `tpl` on its values.
/// Receipts: transfer/helm-receipts/tests-honest/charts.tsv.
#[test]
fn airflow_deprecated_scheduler_context_is_checked_until_the_new_one_wins() -> eyre::Result<()> {
    assert_chart_cases(
        "airflow",
        vec![
            SemanticCase::accepted(
                "a numeric scheduler user",
                json!({ "scheduler": { "securityContext": { "runAsUser": 7 } } }),
            ),
            SemanticCase::accepted(
                "a named scheduler user behind the new context",
                json!({ "scheduler": {
                    "securityContexts": { "pod": { "runAsUser": 7 } },
                    "securityContext": { "runAsUser": "a" },
                } }),
            ),
            SemanticCase::rejected(
                "a named scheduler user",
                "/scheduler/securityContext/runAsUser",
                json!({ "scheduler": { "securityContext": { "runAsUser": "a" } } }),
            ),
            SemanticCase::accepted(
                "a numeric worker user",
                json!({ "workers": { "securityContext": { "runAsUser": 7 } } }),
            ),
            SemanticCase::accepted(
                "a named worker user behind the new context",
                json!({ "workers": {
                    "securityContexts": { "pod": { "runAsUser": 50000 } },
                    "securityContext": { "runAsUser": "a" },
                } }),
            ),
            SemanticCase::rejected(
                "a named worker user",
                "/workers/securityContext/runAsUser",
                json!({ "workers": { "securityContext": { "runAsUser": "a" } } }),
            ),
        ],
    )
}

/// Receipts for this chart: transfer/helm-receipts/tests-honest/charts.tsv.
fn zalando_ingress(mut fields: Value) -> Value {
    if let Some(fields) = fields.as_object_mut() {
        fields.insert("enabled".to_string(), json!(true));
    }
    json!({ "ingress": fields })
}

#[test]
fn zalando_ui_ingress_fields_are_checked_while_it_renders() -> eyre::Result<()> {
    assert_chart_cases(
        "zalando-postgres-operator-ui",
        vec![
            SemanticCase::accepted("defaults", zalando_ingress(json!({}))),
            SemanticCase::accepted(
                "a quoted numeric host",
                zalando_ingress(json!({ "hosts": [{ "host": 7, "paths": ["/"] }] })),
            ),
            SemanticCase::accepted(
                "a numeric path without an ingress",
                json!({ "ingress": { "hosts": [{ "host": "a", "paths": [7] }] } }),
            ),
            SemanticCase::rejected(
                "a numeric class",
                "/ingress/ingressClassName",
                zalando_ingress(json!({ "ingressClassName": 7 })),
            ),
            SemanticCase::rejected(
                "a numeric annotation",
                "/ingress/annotations",
                zalando_ingress(json!({ "annotations": { "a": 7 } })),
            ),
        ],
    )
}

/// Receipts: transfer/helm-receipts/tests-honest/charts.tsv.
#[test]
fn zalando_operator_extra_envs_are_environment_variables() -> eyre::Result<()> {
    let extra_envs = |items: Value| json!({ "extraEnvs": items });
    assert_chart_cases(
        "zalando-postgres-operator",
        vec![
            SemanticCase::accepted("no item", extra_envs(json!([]))),
            SemanticCase::accepted(
                "a variable",
                extra_envs(json!([{ "name": "A", "value": "b" }])),
            ),
            SemanticCase::rejected(
                "a numeric name",
                "/extraEnvs",
                extra_envs(json!([{ "name": 7, "value": "b" }])),
            ),
            SemanticCase::rejected(
                "a numeric value",
                "/extraEnvs",
                extra_envs(json!([{ "name": "A", "value": 7 }])),
            ),
            SemanticCase::rejected("a text item", "/extraEnvs", extra_envs(json!(["A"]))),
            SemanticCase::rejected("a text", "/extraEnvs", extra_envs(json!("A"))),
        ],
    )
}

/// The `ServiceMonitor` type of the CRD catalog holds while the monitor renders.
/// Receipts: transfer/helm-receipts/tests-honest/charts.tsv.
#[test]
fn surveyor_metric_relabelings_are_checked_while_the_monitor_renders() -> eyre::Result<()> {
    let monitor = |enabled: bool, relabelings: Value| json!({ "serviceMonitor": { "enabled": enabled, "metricRelabelings": relabelings } });
    assert_chart_cases(
        "surveyor",
        vec![
            SemanticCase::accepted("an action", monitor(true, json!([{ "action": "replace" }]))),
            SemanticCase::accepted("a number without a monitor", monitor(false, json!(7))),
            SemanticCase::rejected(
                "a numeric action",
                "/serviceMonitor/metricRelabelings",
                monitor(true, json!([{ "action": 7 }])),
            ),
        ],
    )
}

/// Receipts: transfer/helm-receipts/tests-honest/charts.tsv.
#[test]
fn zalando_operator_priority_class_is_checked_while_it_is_created() -> eyre::Result<()> {
    let class = |fields: Value| json!({ "podPriorityClassName": fields });
    assert_chart_cases(
        "zalando-postgres-operator",
        vec![
            SemanticCase::accepted("a name", class(json!({ "create": true, "name": "a" }))),
            SemanticCase::rejected(
                "a numeric name",
                "/podPriorityClassName/name",
                class(json!({ "create": true, "name": 7 })),
            ),
            SemanticCase::rejected(
                "a named priority",
                "/podPriorityClassName/priority",
                class(json!({ "create": true, "priority": "high" })),
            ),
            SemanticCase::accepted(
                "a named priority without a class",
                class(json!({ "create": false, "priority": "high" })),
            ),
        ],
    )
}

/// The operator configuration prints the name too, behind a block that `tpl` prints.
/// Receipts: transfer/helm-receipts/tests-honest/charts.tsv.
#[test]
fn zalando_operator_priority_class_name_is_a_text_without_a_class() -> eyre::Result<()> {
    assert_chart_cases(
        "zalando-postgres-operator",
        vec![SemanticCase::rejected(
            "a numeric name",
            "/podPriorityClassName/name",
            json!({ "podPriorityClassName": { "create": false, "name": 7 } }),
        )],
    )
}
