//! A chart's values documents, judged by pinned Helm with the bundled Kubernetes schemas and by the
//! schema generated for the chart.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock, PoisonError};

use color_eyre::eyre::{self, OptionExt as _};
use helm_schema::AnalysisSession;
use helm_schema::generation::{AuthoringPolicy, GenerateOptions, SchemaProfile};
use helm_schema::provider::ProviderOptions;
use helm_schema_test_support::acceptance::adjudicate::{
    classify_lint_execution, schema_free_lint_rejects,
};
use helm_schema_test_support::helm::adjudication::{
    HelmProbe, KubernetesVerdict, OfflineKubernetesValidator, PinnedHelmChart,
};
use helm_schema_test_support::helm::invocation::{
    HelmRunner, RENDER_TIMEOUT, find_helm, output_within, preserve_failure,
};
use helm_schema_test_support::helm::lint::{LintClassification, LintErrorKind};
use serde_json::Value;
use test_util::helm_values::{AcceptanceDocument, ValuesOptions};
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
    /// The generated schema accepts the document in the checked commands.
    pub schema: bool,
}

/// One root schema, compiled for screening and serialized for Helm.
pub struct GeneratedSchema {
    validator: jsonschema::Validator,
    bytes: Vec<u8>,
}

impl GeneratedSchema {
    /// Checks one values document against the root schema.
    pub fn is_valid(&self, values: &Value) -> bool {
        self.validator.is_valid(values)
    }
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
    ) -> eyre::Result<GeneratedSchema> {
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
        let schema = session.into_generated_schema()?.schema;
        Ok(GeneratedSchema {
            validator: jsonschema::validator_for(&schema)?,
            bytes: serde_json::to_vec(&schema)?,
        })
    }

    /// Template verdicts and any lint-only refusal on the same values file.
    #[allow(
        dead_code,
        reason = "used by counterexamples and live_helm_laws; template_behavior uses judge_overlay"
    )]
    pub fn judge(
        &self,
        runner: &'static HelmRunner,
        chart: &PinnedHelmChart,
        kube_version: &str,
        probe: HelmProbe,
        schema: &GeneratedSchema,
    ) -> eyre::Result<(Verdicts, Option<PathBuf>)> {
        let HelmProbe {
            values,
            rendered,
            evidence_dir,
        } = probe;
        let helm = rendered.success() && self.validate_rendered(runner, &rendered.stdout, false)?;
        let values = values.ok_or_eyre("Helm could not coalesce the values")?;
        let verdicts = Verdicts {
            helm,
            schema: schema.is_valid(values.as_json()),
        };
        let lint = if verdicts.helm && verdicts.schema {
            let file = evidence_dir.join("values.json");
            let overlay = ValuesOptions {
                value_files: vec![file.clone()],
                ..ValuesOptions::default()
            }
            .merge_values()
            .ok();
            Self::lint_refusal(chart, kube_version, &file, overlay.as_ref(), schema)?
        } else {
            None
        };
        Ok((verdicts, lint))
    }

    fn lint_refusal(
        chart: &PinnedHelmChart,
        kube_version: &str,
        file: &Path,
        overlay: Option<&Value>,
        schema: &GeneratedSchema,
    ) -> eyre::Result<Option<PathBuf>> {
        // Confirm discrepancies with Helm so a composition gap or a schema-free lint error
        // cannot turn into a reported schema refusal.
        let documents = overlay.map(|overlay| chart.acceptance_documents(overlay));
        if documents.as_ref().is_some_and(|documents| {
            [
                AcceptanceDocument::LintRaw,
                AcceptanceDocument::LintCoalescedTwice,
            ]
            .iter()
            .all(|kind| {
                documents
                    .get(kind)
                    .and_then(|document| document.as_ref().ok())
                    .is_some_and(|values| schema.is_valid(values))
            })
        }) {
            return Ok(None);
        }
        let bytes = fs::read(file)?;
        let (candidate, evidence) =
            chart.adjudicate_lint_with_schema(&bytes, kube_version, &schema.bytes)?;
        let LintClassification::Reject { errors } = classify_lint_execution(&candidate)? else {
            return Ok(None);
        };
        if errors
            .iter()
            .all(|error| error.kind == LintErrorKind::Semantic)
        {
            return Ok(None);
        }
        let control = chart.adjudicate_schema_free_lint(&bytes, kube_version)?;
        if schema_free_lint_rejects(&classify_lint_execution(&control.execution)?)? {
            return Ok(None);
        }
        if let Some(documents) = documents {
            for (kind, document) in documents {
                if let Ok(document) = document {
                    fs::write(
                        evidence.join(format!("{kind:?}.json")),
                        serde_json::to_vec_pretty(&document)?,
                    )?;
                }
            }
        }
        let evidence = preserve_failure(&evidence);
        eprintln!(
            "lint-only refusal at {}:\n{}{}",
            evidence.display(),
            String::from_utf8_lossy(&candidate.stdout),
            String::from_utf8_lossy(&candidate.stderr)
        );
        Ok(Some(evidence))
    }

    /// Both verdicts on `overlay` across both Helm value channels (`-f` and `--set`, ADR 0044).
    ///
    /// A document is accepted by Helm if either `-f` (`float64`) or `--set` (`int64`) renders
    /// valid Kubernetes objects; a rejection holds only when both channels fail. The generated
    /// schema checks Helm's template document, plus lint's documents when the file channel renders.
    #[allow(
        dead_code,
        reason = "used by template_behavior and live_helm_laws; counterexamples reads raw YAML files"
    )]
    pub fn judge_overlay(
        &self,
        runner: &'static HelmRunner,
        chart: &PinnedHelmChart,
        overlay: &Value,
        schema: &GeneratedSchema,
        expect_lint_refusal: bool,
    ) -> eyre::Result<Verdicts> {
        self.judge_overlay_with_policy(runner, chart, overlay, schema, false, expect_lint_refusal)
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
        schema: &GeneratedSchema,
    ) -> eyre::Result<Verdicts> {
        self.judge_overlay_with_policy(runner, chart, overlay, schema, true, false)
    }

    fn judge_overlay_with_policy(
        &self,
        runner: &'static HelmRunner,
        chart: &PinnedHelmChart,
        overlay: &Value,
        schema: &GeneratedSchema,
        allow_uncertain: bool,
        expect_lint_refusal: bool,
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
        let mut allowed = schema.is_valid(values.as_json());
        let mut lint = None;
        if helm_file && allowed {
            let version = chart
                .kubernetes_version()
                .ok_or_eyre("chart has no default Kubernetes version")?;
            lint = Self::lint_refusal(
                chart,
                version,
                &evidence_dir.join("values.json"),
                Some(overlay),
                schema,
            )?;
        }
        eyre::ensure!(
            !expect_lint_refusal || lint.is_some(),
            "expected the recorded lint-only refusal on {overlay}"
        );
        allowed &= lint.is_none() || expect_lint_refusal;
        Ok(Verdicts {
            helm,
            schema: allowed,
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
