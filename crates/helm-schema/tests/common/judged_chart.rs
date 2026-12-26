//! A chart's values documents, judged by pinned Helm with the bundled Kubernetes schemas and by the
//! schema generated for the chart.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock, PoisonError};

use color_eyre::eyre::{self, OptionExt as _};
use helm_schema::AnalysisSession;
use helm_schema::generation::{AuthoringPolicy, GenerateOptions, SchemaProfile};
use helm_schema::provider::ProviderOptions;
use helm_schema_test_support::helm::adjudication::{
    HelmProbe, KubernetesVerdict, OfflineKubernetesValidator, PinnedHelmChart,
};
use helm_schema_test_support::helm::invocation::{
    HelmRunner, RENDER_TIMEOUT, find_helm, output_within,
};
use serde_json::Value;
use vfs::{PhysicalFS, VfsPath};

const PINNED_HELM_VERSION: &str = "v4.3.3";

fn bundle() -> PathBuf {
    test_util::workspace_testdata().join("provider-bundle")
}

/// Which side accepts one values document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Verdicts {
    /// Helm renders it (on `-f` or `--set`), and Kubernetes accepts every rendered object.
    pub helm: bool,
    /// The generated schema accepts the values Helm coalesced from it.
    pub schema: bool,
}

/// One Kubernetes release, with its bundled schemas and the CRD schemas.
pub struct Kubernetes {
    /// The `--k8s-version` schemas are generated with.
    release: &'static str,
    validator: OfflineKubernetesValidator,
}

/// The pinned Helm CLI (`v4.3.3`) for `--set` channel checks (ADR 0044).
fn pinned_helm_cli() -> eyre::Result<&'static Path> {
    static HELM_CLI: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    HELM_CLI
        .get_or_init(|| {
            let resolve = || -> eyre::Result<PathBuf> {
                let program = find_helm()?;
                let output = output_within(
                    Command::new(&program)
                        .envs(test_util::scratch::temp_env()?)
                        .args(["version", "--template", "{{.Version}}"]),
                    RENDER_TIMEOUT,
                    "helm version",
                )?;
                eyre::ensure!(
                    output.status.success(),
                    "helm version failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                let version = String::from_utf8(output.stdout)?;
                eyre::ensure!(
                    version == PINNED_HELM_VERSION,
                    "dual-channel adjudication requires Helm {PINNED_HELM_VERSION}, not {version:?}"
                );
                Ok(program)
            };
            resolve().map_err(|error| format!("{error:#}"))
        })
        .as_deref()
        .map_err(|error| eyre::eyre!("{error}"))
}

impl Kubernetes {
    /// Loads the validator for `release` once per process and shares it across tests.
    pub fn shared(release: &'static str) -> eyre::Result<&'static Self> {
        static CACHE: OnceLock<Mutex<BTreeMap<&'static str, &'static Kubernetes>>> =
            OnceLock::new();
        let cache = CACHE.get_or_init(|| Mutex::new(BTreeMap::new()));
        let mut map = cache.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(loaded) = map.get(release) {
            return Ok(*loaded);
        }
        let loaded: &'static Self = Box::leak(Box::new(Self::load(release)?));
        map.insert(release, loaded);
        Ok(loaded)
    }

    fn load(release: &'static str) -> eyre::Result<Self> {
        let validator = OfflineKubernetesValidator::with_crd_catalog(
            &bundle().join("kubernetes-json-schema-cache"),
            &bundle().join("crds-catalog-cache"),
            release,
        )?;
        Ok(Self { release, validator })
    }

    /// The compiled schema of the chart in `directory`.
    pub fn generated_schema(
        &self,
        directory: &Path,
        authoring: AuthoringPolicy,
        include_subchart_values: bool,
    ) -> eyre::Result<jsonschema::Validator> {
        let session = AnalysisSession::new(GenerateOptions {
            chart_source: VfsPath::new(PhysicalFS::new(directory)).into(),
            include_tests: false,
            include_subchart_values,
            values_files: Vec::new(),
            infer_required: false,
            emission: SchemaProfile::Full.into(),
            authoring,
            provider: ProviderOptions {
                k8s_versions: vec![self.release.to_string()],
                k8s_schema_cache_dir: Some(bundle().join("kubernetes-json-schema-cache")),
                crd_catalog_cache_dir: Some(bundle().join("crds-catalog-cache")),
                allow_net: false,
                ..Default::default()
            },
        });
        Ok(jsonschema::validator_for(
            &session.into_generated_schema()?.schema,
        )?)
    }

    /// Both verdicts on the document `probe` rendered (`-f` channel).
    #[allow(
        dead_code,
        reason = "used by counterexamples and live_helm_laws; template_behavior uses judge_overlay"
    )]
    pub fn judge(
        &self,
        runner: &'static HelmRunner,
        probe: HelmProbe,
        schema: &jsonschema::Validator,
    ) -> eyre::Result<Verdicts> {
        let HelmProbe {
            values,
            rendered,
            evidence_dir: _,
        } = probe;
        let helm = rendered.success() && self.validate_rendered(runner, &rendered.stdout, false)?;
        let values = values.ok_or_eyre("Helm could not coalesce the values")?;
        Ok(Verdicts {
            helm,
            schema: schema.is_valid(values.as_json()),
        })
    }

    /// Both verdicts on `overlay` across both Helm value channels (`-f` and `--set`, ADR 0044).
    ///
    /// A document is accepted by Helm if either `-f` (`float64`) or `--set` (`int64`) renders
    /// valid Kubernetes objects; a rejection holds only when both channels fail. The generated
    /// schema is always checked against Helm's coalesced values document.
    #[allow(
        dead_code,
        reason = "used by template_behavior and live_helm_laws; counterexamples reads raw YAML files"
    )]
    pub fn judge_overlay(
        &self,
        runner: &'static HelmRunner,
        chart: &PinnedHelmChart,
        overlay: &Value,
        schema: &jsonschema::Validator,
    ) -> eyre::Result<Verdicts> {
        self.judge_overlay_with_policy(runner, chart, overlay, schema, false)
    }

    /// Like [`Self::judge_overlay`], but allows `Uncertain` Kubernetes verdicts (for envelopes
    /// such as `kind: List` that have no upstream schema when valid, while invalid items fail).
    #[allow(
        dead_code,
        reason = "used by template_behavior for kind: List envelopes"
    )]
    pub fn judge_overlay_allowing_uncertain(
        &self,
        runner: &'static HelmRunner,
        chart: &PinnedHelmChart,
        overlay: &Value,
        schema: &jsonschema::Validator,
    ) -> eyre::Result<Verdicts> {
        self.judge_overlay_with_policy(runner, chart, overlay, schema, true)
    }

    fn judge_overlay_with_policy(
        &self,
        runner: &'static HelmRunner,
        chart: &PinnedHelmChart,
        overlay: &Value,
        schema: &jsonschema::Validator,
        allow_uncertain: bool,
    ) -> eyre::Result<Verdicts> {
        let probe = chart.adjudicate(overlay)?;
        let HelmProbe {
            values,
            rendered,
            evidence_dir,
        } = probe;
        let helm_file = rendered.success()
            && self.validate_rendered(runner, &rendered.stdout, allow_uncertain)?;
        let helm = helm_file
            || self.helm_accepts_via_set(runner, chart, overlay, &evidence_dir, allow_uncertain)?;
        let values = values.ok_or_eyre("Helm could not coalesce the values")?;
        Ok(Verdicts {
            helm,
            schema: schema.is_valid(values.as_json()),
        })
    }

    fn validate_rendered(
        &self,
        runner: &'static HelmRunner,
        stdout: &[u8],
        allow_uncertain: bool,
    ) -> eyre::Result<bool> {
        match self.validator.validate(runner, stdout)? {
            KubernetesVerdict::Valid => Ok(true),
            KubernetesVerdict::Invalid(_) => Ok(false),
            KubernetesVerdict::Uncertain(_) if allow_uncertain => Ok(true),
            KubernetesVerdict::Uncertain(reasons) => eyre::bail!("undecided: {reasons:?}"),
        }
    }

    /// Checks whether Helm's `--set` (`int64`) channel accepts `overlay`.
    fn helm_accepts_via_set(
        &self,
        runner: &'static HelmRunner,
        chart: &PinnedHelmChart,
        overlay: &Value,
        evidence_dir: &Path,
        allow_uncertain: bool,
    ) -> eyre::Result<bool> {
        let args = if let Some(pure_set) = encode_pure_set_args(overlay) {
            if pure_set.is_empty() {
                return Ok(false);
            }
            pure_set
        } else {
            // Fall back to `-f values.json` plus `--set` overrides for top-level/map-nested
            // integer leaves so integers still arrive as `int64` alongside complex values.
            let mut int_overrides = Vec::new();
            collect_map_integer_set_args(overlay, "", &mut int_overrides);
            if int_overrides.is_empty() {
                return Ok(false);
            }
            let mut combined = vec![
                "-f".to_owned(),
                evidence_dir.join("values.json").display().to_string(),
            ];
            combined.extend(int_overrides);
            combined
        };
        let helm = pinned_helm_cli()?;
        let kube_version = chart
            .kubernetes_version()
            .ok_or_eyre("chart has no default Kubernetes version")?;
        let output = output_within(
            Command::new(helm)
                .envs(test_util::scratch::temp_env()?)
                .args([
                    "template",
                    "adjudication",
                    &chart.render_tree().path().display().to_string(),
                    "--namespace",
                    chart.namespace(),
                    "--kube-version",
                    kube_version,
                    "--skip-schema-validation",
                ])
                .args(args),
            RENDER_TIMEOUT,
            "helm template --set",
        )?;
        if !output.status.success() {
            return Ok(false);
        }
        self.validate_rendered(runner, &output.stdout, allow_uncertain)
    }
}

fn is_set_safe_key(key: &str) -> bool {
    !key.is_empty() && !key.contains(['.', '[', ']', '=', ',', '\\', '{', '}'])
}

fn is_set_safe_string(text: &str) -> bool {
    !text.contains(['\n', '\r', '\0', ',', '\\', '{', '}', '[', ']', '='])
}

/// Encodes `overlay` into pure `--set` / `--set-string` arguments when every value is
/// representable without changing its JSON meaning (so integers arrive as Go `int64`).
fn encode_pure_set_args(overlay: &Value) -> Option<Vec<String>> {
    let entries = overlay.as_object()?;
    let mut args = Vec::new();
    encode_map_set_args(entries, "", &mut args)?;
    Some(args)
}

fn encode_map_set_args(
    entries: &serde_json::Map<String, Value>,
    prefix: &str,
    out: &mut Vec<String>,
) -> Option<()> {
    for (key, value) in entries {
        if !is_set_safe_key(key) {
            return None;
        }
        let path = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        encode_value_set_args(&path, value, out)?;
    }
    Some(())
}

fn encode_value_set_args(path: &str, value: &Value, out: &mut Vec<String>) -> Option<()> {
    match value {
        Value::Null => {
            out.push("--set".to_owned());
            out.push(format!("{path}=null"));
            Some(())
        }
        Value::Bool(flag) => {
            out.push("--set".to_owned());
            out.push(format!("{path}={flag}"));
            Some(())
        }
        Value::Number(number) => {
            out.push("--set".to_owned());
            out.push(format!("{path}={number}"));
            Some(())
        }
        Value::String(text) => {
            if !is_set_safe_string(text) {
                return None;
            }
            out.push("--set-string".to_owned());
            out.push(format!("{path}={text}"));
            Some(())
        }
        Value::Array(items) => {
            if items.is_empty() {
                return None;
            }
            for (index, item) in items.iter().enumerate() {
                if item.is_array() {
                    return None;
                }
                encode_value_set_args(&format!("{path}[{index}]"), item, out)?;
            }
            Some(())
        }
        Value::Object(entries) => {
            if entries.is_empty() {
                return None;
            }
            encode_map_set_args(entries, path, out)
        }
    }
}

/// Collects `--set path=int` overrides for integer leaves reachable purely through map keys.
fn collect_map_integer_set_args(value: &Value, prefix: &str, out: &mut Vec<String>) {
    match value {
        Value::Object(entries) => {
            for (key, child) in entries {
                if !is_set_safe_key(key) {
                    continue;
                }
                let path = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                collect_map_integer_set_args(child, &path, out);
            }
        }
        Value::Number(number) if !prefix.is_empty() && (number.is_i64() || number.is_u64()) => {
            out.push("--set".to_owned());
            out.push(format!("{prefix}={number}"));
        }
        _ => {}
    }
}
