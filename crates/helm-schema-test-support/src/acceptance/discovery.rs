use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::Read as _;
use std::path::{Component, Path};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use ahash::AHashMap;
use color_eyre::eyre::{self, WrapErr as _};
use flate2::read::GzDecoder;
use helm_schema::AnalysisSession;
use helm_schema::generation::{GenerateOptions, GeneratedSchema, SchemaProfile};
use helm_schema::provider::ProviderOptions;
use jsonschema::Validator;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use test_util::helm_values::{AcceptanceDocument, AcceptanceInputs, ValuesError};
use test_util::scratch::ScratchDir;
use vfs::VfsPath;

use super::dag_validator::{Draft07DagValidator, FastValidator, NodeId};
use crate::helm::adjudication::ValuesViolationKey;
use crate::source_digest::sha256_hex;

/// The most documents and probes one chart may screen.
pub const MAX_PROBES_PER_CHART: usize = 50_000;
const MAX_THIRD_LEVEL_DELETIONS_PER_CHART: usize = 2_048;
const MAX_GUARD_STATE_PAIRS_PER_CHART: usize = 8;
const MAX_GUARD_ARMS_ATTEMPTED_PER_CHART: usize = 24;
const MAX_GUARD_WITNESS_CANDIDATES_PER_CHART: usize = 128;
const MAX_COMPOSITE_STATE_PAIRS_PER_CHART: usize = 8;

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
/// How guards are sampled under the guard cap.
pub enum GuardSamplingStrategy {
    /// Samples the first guards in deterministic serialized schema order.
    #[default]
    SchemaOrderPrefix,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
/// What one chart's probe battery generated, emitted and dropped.
pub struct ProbeCoverage {
    /// The chart's label.
    pub label: String,
    #[serde(default)]
    /// Its lint lane's accounting.
    pub lint: Option<super::screen::LintCoverage>,
    /// Base probe candidates.
    pub base_candidates: usize,
    /// Base probes emitted.
    pub base_emitted: usize,
    /// Base probes dropped by the cap.
    pub base_dropped: usize,
    /// Third-level deletion candidates.
    pub third_level_candidates: usize,
    /// Third-level deletions emitted.
    pub third_level_emitted: usize,
    /// Third-level deletions dropped by the cap.
    pub third_level_dropped: usize,
    /// Guards discovered in both schemas.
    pub guards_discovered: usize,
    /// How guards were sampled.
    pub guard_sampling_strategy: GuardSamplingStrategy,
    /// Guards attempted.
    pub guards_attempted: usize,
    /// Guard state pairs emitted.
    pub guard_pairs_emitted: usize,
    /// Guards skipped by the cap.
    pub guards_skipped_by_cap: usize,
    /// Guards with no witness pair.
    pub guards_without_witness_pair: usize,
    /// Guard witness candidates.
    pub guard_witness_candidates: usize,
    /// Guard witness attempts that stopped before schema validation.
    #[serde(default)]
    pub guard_witness_aborts: usize,
    /// Guard witness candidates dropped by the cap.
    pub guard_witness_candidates_dropped: usize,
    /// Composite guard targets.
    pub composite_targets: usize,
    /// Composite state pairs emitted.
    pub composite_pairs_emitted: usize,
    /// Composite targets with no payload.
    pub composite_targets_without_payload: usize,
    /// Composite payload sides that stopped before schema validation during search.
    #[serde(default)]
    pub composite_search_aborts: usize,
    /// Composite pairs dropped by the cap.
    pub composite_pairs_dropped_by_cap: usize,
    /// Duplicate values files shared by probe lanes.
    #[serde(default)]
    pub duplicate_probes: usize,
    /// Distinct probes emitted, including inputs Helm did not validate.
    pub total_emitted: usize,
    /// Probes dropped.
    pub total_dropped: usize,
    /// Probes given as a composed document (`ProbeInstance::Coalesced` or
    /// `ProbeInstance::Composed`).
    pub composed_probes: usize,
    /// Composed probes no values file reaches; they are excluded from
    /// screening and adjudication.
    pub unreachable_probes: Vec<UnreachableProbe>,
    /// Emitted values files Helm did not validate.
    #[serde(default)]
    pub inapplicable_probes: Vec<InapplicableProbe>,
}

/// A composed probe no values file reaches.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct UnreachableProbe {
    /// The probe's name.
    pub probe: String,
    /// Why no values file reaches it.
    pub reason: String,
}

/// An emitted probe whose values file Helm never validates.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct InapplicableProbe {
    /// The probe's name.
    pub probe: String,
    /// The values file.
    pub values: Value,
    /// Why Helm did not validate the values file.
    pub reason: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// What the contract says about a semantic control.
pub enum ContractVerdict {
    /// The contract accepts it.
    Accept,
    /// The contract rejects it, for the reason given.
    Reject(&'static str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// How a semantic control reaches Helm.
pub enum Transport {
    /// As a JSON values file.
    ValuesFileJson,
    /// As `--set` assignments.
    Set,
    /// As `--set-string` assignments.
    SetString,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// What a semantic control witnesses.
pub enum ControlCategory {
    /// A rejection the lean profile keeps.
    RetainedTooth,
    /// A rejection the lean profile removes.
    RemovedTooth,
    /// An acceptance both profiles keep.
    PositiveControl,
}

#[derive(Clone, Debug)]
/// One probe's values.
pub enum ProbeInstance {
    /// The chart's defaults alone.
    Defaults,
    /// A sparse override of the defaults.
    SparseOverride(Value),
    /// A complete coalesced document.
    Coalesced(Value),
    /// A values file and the document Helm composes from it.
    Composed {
        /// The values file.
        values: Value,
        /// The document `helm template` composes from `values`.
        document: Value,
    },
}

/// Whether a values file makes Helm compose a probe's document.
#[derive(Clone, Debug, PartialEq)]
pub enum ProbeValuesFile {
    /// This values file does.
    Reachable(Value),
    /// This values file reaches `document`: the probe plus the null
    /// defaults Helm keeps once an override reaches a subchart, which is
    /// the document Helm validates for it.
    ReachableAs {
        /// The values file.
        values: Value,
        /// The document Helm validates.
        document: Value,
    },
    /// None does; the probe is not a document Helm validates.
    Unreachable(String),
}

impl ProbeInstance {
    /// The values file Helm composes into this probe's document.
    ///
    /// A composed probe is reached through its own values file; a bare
    /// coalesced document through the sparse override that separates it from
    /// `defaults`. Either is checked by composing it forward over the chart.
    /// When Helm composes it into the probe plus the null defaults it keeps,
    /// the probe reaches Helm as that document; into any other document, or
    /// when Helm aborts on it, the probe is unreachable.
    ///
    /// # Errors
    ///
    /// Fails when the chart cannot be composed at all.
    pub fn helm_values_file(
        &self,
        chart_dir: &Path,
        defaults: &Value,
    ) -> eyre::Result<ProbeValuesFile> {
        self.helm_values_file_cached(chart_dir, defaults, &mut None)
    }

    /// Reuses parsed inputs owned by this immutable `chart_dir` screen.
    /// Failed loads remain uncached so each probe keeps its original error classification.
    #[tracing::instrument(target = "helm_schema::acceptance", skip_all)]
    pub(super) fn helm_values_file_cached(
        &self,
        chart_dir: &Path,
        defaults: &Value,
        inputs: &mut Option<AcceptanceInputs>,
    ) -> eyre::Result<ProbeValuesFile> {
        let (overlay, composed) = match self {
            Self::Defaults => return Ok(ProbeValuesFile::Reachable(Value::Object(Map::new()))),
            Self::SparseOverride(value) => return Ok(ProbeValuesFile::Reachable(value.clone())),
            Self::Coalesced(composed) => (
                sparse_override_for_composed(defaults, composed)
                    .unwrap_or_else(|| Value::Object(Map::new())),
                composed,
            ),
            Self::Composed { values, document } => (values.clone(), document),
        };
        let reached = match inputs {
            Some(inputs) => inputs.compose(overlay.clone(), AcceptanceDocument::Template),
            None => match AcceptanceInputs::load(chart_dir) {
                Ok(loaded) => {
                    let reached = loaded.compose(overlay.clone(), AcceptanceDocument::Template);
                    *inputs = Some(loaded);
                    reached
                }
                Err(err) => Err(err),
            },
        };
        match reached.map(|values| values.root) {
            Ok(reached) if reached == *composed => Ok(ProbeValuesFile::Reachable(overlay)),
            Ok(reached) if adds_only_kept_nulls(&reached, composed) => {
                Ok(ProbeValuesFile::ReachableAs {
                    values: overlay,
                    document: reached,
                })
            }
            Ok(_) => Ok(ProbeValuesFile::Unreachable(format!(
                "Helm composes the separating override {overlay} into a different document"
            ))),
            Err(ValuesError::NotValidated(reason)) => Ok(ProbeValuesFile::Unreachable(format!(
                "the separating override {overlay}: {reason}"
            ))),
            Err(error) => Err(error.into()),
        }
    }
}

/// Whether `reached` is `composed` plus null-valued keys `composed` lacks:
/// the null defaults Helm keeps once an override reaches a subchart.
fn adds_only_kept_nulls(reached: &Value, composed: &Value) -> bool {
    let (Value::Object(reached), Value::Object(composed)) = (reached, composed) else {
        return reached == composed;
    };
    for (key, value) in composed {
        match reached.get(key) {
            Some(reached) if adds_only_kept_nulls(reached, value) => {}
            _ => return false,
        }
    }
    reached
        .iter()
        .all(|(key, value)| composed.contains_key(key) || value.is_null())
}

/// The sparse override that composes over `defaults` to `composed`, `None`
/// when they are equal.
#[must_use]
pub fn sparse_override_for_composed(defaults: &Value, composed: &Value) -> Option<Value> {
    match (defaults, composed) {
        (Value::Object(defaults), Value::Object(composed)) => {
            let mut patch = Map::new();
            for (key, default) in defaults {
                match composed.get(key) {
                    Some(value) => {
                        if let Some(value) = sparse_override_for_composed(default, value) {
                            patch.insert(key.clone(), value);
                        }
                    }
                    None => {
                        patch.insert(key.clone(), Value::Null);
                    }
                }
            }
            for (key, value) in composed {
                if !defaults.contains_key(key) {
                    patch.insert(key.clone(), value.clone());
                }
            }
            (!patch.is_empty()).then_some(Value::Object(patch))
        }
        _ if defaults == composed => None,
        _ => Some(composed.clone()),
    }
}

#[derive(Clone, Debug)]
/// A named semantic control and its expected verdicts.
pub struct SemanticControl {
    /// The control's name.
    pub name: &'static str,
    /// What it witnesses.
    pub category: ControlCategory,
    /// Its values.
    pub instance: ProbeInstance,
    /// How it reaches Helm.
    pub transport: Transport,
    /// What the contract says.
    pub contract: ContractVerdict,
    /// Whether the lean profile accepts it.
    pub lean_accepts: bool,
    /// Why.
    pub rationale: &'static str,
}

/// Boolean verdicts and the battery's complete transition decision for one document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DocumentJudgment {
    /// Whether the baseline accepts the document.
    pub baseline_accepts: bool,
    /// Whether the candidate accepts the document.
    pub candidate_accepts: bool,
    /// A changed acceptance or a rejection for a newly violated assertion.
    pub transition: bool,
}

/// Compiled baseline and candidate schemas for screening, with the chart's defaults.
pub struct ProfileSchemas {
    full: FastValidator,
    lean: Option<FastValidator>,
    lean_schema: Value,
    candidate_constraint: Option<FastValidator>,
    defaults: Value,
    identical: bool,
    defaults_baseline_errors: OnceLock<Arc<BTreeSet<ValuesViolationKey>>>,
    document_defaults_baseline_errors: Mutex<AHashMap<String, Arc<BTreeSet<ValuesViolationKey>>>>,
}

impl ProfileSchemas {
    #[tracing::instrument(target = "helm_schema::acceptance", skip_all)]
    /// Compiles both schemas over `defaults`.
    ///
    /// # Errors
    ///
    /// Returns an error when a schema does not compile.
    pub fn compile(
        full_schema: &Value,
        lean_schema: &Value,
        defaults: Value,
    ) -> eyre::Result<Self> {
        Self::compile_with_candidate_constraint(full_schema, lean_schema, defaults, None)
    }

    /// Compiles the baseline and candidate, plus an optional independent constraint on the candidate.
    ///
    /// Every schema keeps its own dialect and reference scope.
    ///
    /// # Errors
    ///
    /// Returns an error when a schema does not compile.
    pub fn compile_with_candidate_constraint(
        full_schema: &Value,
        lean_schema: &Value,
        defaults: Value,
        constraint: Option<&Value>,
    ) -> eyre::Result<Self> {
        let identical = constraint.is_none()
            && (std::ptr::eq(full_schema, lean_schema) || full_schema == lean_schema);
        let full = FastValidator::compile(full_schema, "full schema")?;
        let lean = if identical {
            None
        } else {
            Some(FastValidator::compile(lean_schema, "lean schema")?)
        };
        let candidate_constraint = constraint
            .map(|schema| FastValidator::compile(schema, "candidate constraint"))
            .transpose()?;
        Ok(Self {
            full,
            lean,
            lean_schema: lean_schema.clone(),
            candidate_constraint,
            defaults,
            identical,
            defaults_baseline_errors: OnceLock::new(),
            document_defaults_baseline_errors: Mutex::new(AHashMap::new()),
        })
    }

    pub(super) fn identical(&self) -> bool {
        self.identical
    }

    fn lean_validator(&self) -> &FastValidator {
        self.lean.as_ref().unwrap_or(&self.full)
    }

    /// The candidate's primary schema as compiled.
    #[must_use]
    pub fn candidate_schema(&self) -> &Value {
        &self.lean_schema
    }

    /// Applies the same constraint to the candidate and its annotate counterfactual.
    pub(super) fn accepts_with_candidate_constraint(
        &self,
        validator: &Validator,
        instance: &Value,
    ) -> bool {
        validator.is_valid(instance)
            && self
                .candidate_constraint
                .as_ref()
                .is_none_or(|constraint| constraint.is_valid(instance))
    }

    pub(super) fn candidate_accepts(&self, instance: &Value) -> bool {
        self.lean_validator().is_valid(instance)
            && self
                .candidate_constraint
                .as_ref()
                .is_none_or(|constraint| constraint.is_valid(instance))
    }

    fn candidate_errors(&self, instance: &Value) -> Vec<ValuesViolationKey> {
        let mut errors = fast_violations(self.lean_validator(), instance);
        if let Some(constraint) = &self.candidate_constraint {
            errors.extend(fast_violations(constraint, instance));
        }
        errors
    }

    /// Whether the baseline and the candidate accept `instance` as given.
    #[must_use]
    pub fn document_verdicts(&self, instance: &Value) -> (bool, bool) {
        if self.identical {
            let accepts = self.full.is_valid(instance);
            return (accepts, accepts);
        }
        (
            self.full.is_valid(instance),
            self.candidate_accepts(instance),
        )
    }

    /// How the baseline and the candidate judge `probe` composed over the defaults.
    #[must_use]
    pub fn verdicts(&self, probe: &ProbeInstance) -> (bool, bool) {
        let instance = self.compose(probe);
        self.document_verdicts(&instance)
    }

    /// Whether screening proposes `probe` for adjudication: the profiles
    /// disagree on it, or the candidate rejects it for an assertion the
    /// baseline does not violate, which would hide a new false rejection
    /// behind an old one.
    #[must_use]
    pub fn screens_a_flip(&self, probe: &ProbeInstance) -> bool {
        let instance = self.compose(probe);
        self.screen_document(&instance)
    }

    /// Screens an already composed document without applying template defaults.
    #[must_use]
    pub fn screen_document(&self, instance: &Value) -> bool {
        self.judge_document(instance).transition
    }

    /// Judges a document once per schema and retains the verdicts used for screening.
    #[must_use]
    #[tracing::instrument(target = "helm_schema::acceptance", skip_all)]
    pub fn judge_document(&self, instance: &Value) -> DocumentJudgment {
        if self.identical {
            let accepts = self.full.is_valid(instance);
            return DocumentJudgment {
                baseline_accepts: accepts,
                candidate_accepts: accepts,
                transition: false,
            };
        }
        if self.candidate_constraint.is_none()
            && let Some(mut candidate_eval) = self.lean_validator().evaluate_dag(instance)
        {
            let candidate_accepts = candidate_eval.is_valid();
            if candidate_accepts {
                let baseline_accepts = self.full.is_valid(instance);
                return DocumentJudgment {
                    baseline_accepts,
                    candidate_accepts: true,
                    transition: !baseline_accepts,
                };
            }
            if let Some(mut baseline_eval) = self.full.evaluate_dag(instance) {
                let baseline_accepts = baseline_eval.is_valid();
                let transition = baseline_accepts || {
                    let baseline = self
                        .full
                        .collect_violations_from(instance, &mut baseline_eval);
                    let candidate = self
                        .lean_validator()
                        .collect_violations_from(instance, &mut candidate_eval);
                    rejects_for_a_new_reason(&baseline, &candidate)
                };
                return DocumentJudgment {
                    baseline_accepts,
                    candidate_accepts: false,
                    transition,
                };
            }
        }
        let (baseline_accepts, candidate_accepts) = self.document_verdicts(instance);
        let transition = baseline_accepts != candidate_accepts
            || (!candidate_accepts && {
                let (baseline, candidate) = self.errors(instance);
                rejects_for_a_new_reason(&baseline, &candidate)
            });
        DocumentJudgment {
            baseline_accepts,
            candidate_accepts,
            transition,
        }
    }

    /// The candidate's violations of `instance`, sorted, when it is a
    /// transition the candidate rejects; empty otherwise.
    #[must_use]
    pub fn candidate_violations(&self, instance: &Value, transition: bool) -> Vec<String> {
        if !transition || self.candidate_accepts(instance) {
            return Vec::new();
        }
        sorted_violation_identities(&self.candidate_errors(instance))
    }

    /// Both schemas' violations of Helm's coalesced `values`.
    #[must_use]
    pub fn coalesced_errors(
        &self,
        values: &crate::helm::adjudication::CoalescedValues,
    ) -> (Vec<ValuesViolationKey>, Vec<ValuesViolationKey>) {
        self.errors(values.as_json())
    }

    /// Judges the screened composition of `overlay` when Helm produced no coalesced document.
    #[must_use]
    pub fn override_errors(
        &self,
        overlay: &Value,
    ) -> (Vec<ValuesViolationKey>, Vec<ValuesViolationKey>) {
        self.errors(&self.compose(&ProbeInstance::SparseOverride(overlay.clone())))
    }

    fn defaults_baseline_error_set(&self) -> &BTreeSet<ValuesViolationKey> {
        self.defaults_baseline_errors
            .get_or_init(|| {
                Arc::new(
                    fast_violations(&self.full, &self.defaults)
                        .into_iter()
                        .collect(),
                )
            })
            .as_ref()
    }

    /// Whether the baseline rejects a document whose baseline violations are
    /// `baseline_errors` with exactly the violations it rejects `self.defaults` with.
    #[must_use]
    pub fn baseline_rejects_errors_as_defaults(
        &self,
        baseline_errors: &[ValuesViolationKey],
    ) -> bool {
        if baseline_errors.is_empty() {
            return false;
        }
        let defaults = self.defaults_baseline_error_set();
        !defaults.is_empty() && *defaults == baseline_errors.iter().cloned().collect()
    }

    /// Whether the baseline rejects a document whose baseline violations are
    /// `baseline_errors` with exactly the violations it rejects `defaults` with.
    ///
    /// Memoizes baseline violations by the exact serialized bytes of `defaults`.
    #[must_use]
    pub fn baseline_rejects_errors_as_document_defaults(
        &self,
        defaults: &Value,
        baseline_errors: &[ValuesViolationKey],
    ) -> bool {
        if baseline_errors.is_empty() {
            return false;
        }
        let Ok(bytes) = serde_json::to_vec(defaults) else {
            let default_errors = fast_violations(&self.full, defaults);
            return !default_errors.is_empty()
                && default_errors.into_iter().collect::<BTreeSet<_>>()
                    == baseline_errors.iter().cloned().collect();
        };
        let key = sha256_hex(&bytes);
        let default_errors = {
            let cached = self
                .document_defaults_baseline_errors
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&key)
                .cloned();
            if let Some(errors) = cached {
                errors
            } else {
                let computed = Arc::new(
                    fast_violations(&self.full, defaults)
                        .into_iter()
                        .collect::<BTreeSet<_>>(),
                );
                let mut map = self
                    .document_defaults_baseline_errors
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                Arc::clone(map.entry(key).or_insert(computed))
            }
        };
        !default_errors.is_empty() && *default_errors == baseline_errors.iter().cloned().collect()
    }

    /// Whether the baseline rejects the judged document with exactly the
    /// violations it rejects the chart's own coalesced defaults with. Such a
    /// rejection constrains nothing the probe changed, so it is no evidence
    /// about the probe. The judged document is Helm's coalesced values, or
    /// the screened composition of `overlay` without them.
    #[must_use]
    pub fn baseline_rejects_it_as_its_defaults(
        &self,
        values: Option<&crate::helm::adjudication::CoalescedValues>,
        overlay: &Value,
    ) -> bool {
        let defaults = self.defaults_baseline_error_set();
        if defaults.is_empty() {
            return false;
        }
        let judged = match values {
            Some(values) => fast_violations(&self.full, values.as_json()),
            None => fast_violations(
                &self.full,
                &self.compose(&ProbeInstance::SparseOverride(overlay.clone())),
            ),
        };
        judged.into_iter().collect::<BTreeSet<_>>() == *defaults
    }

    /// Both schemas' violations of `instance`.
    #[must_use]
    pub fn errors(&self, instance: &Value) -> (Vec<ValuesViolationKey>, Vec<ValuesViolationKey>) {
        let baseline = fast_violations(&self.full, instance);
        if self.identical {
            return (baseline.clone(), baseline);
        }
        let candidate = self.candidate_errors(instance);
        (baseline, candidate)
    }

    /// Checks that the candidate accepts every probe the baseline accepts.
    ///
    /// # Errors
    ///
    /// Returns the probes the candidate rejects but the baseline accepts.
    pub fn assert_monotone<'a>(
        &self,
        probes: impl IntoIterator<Item = (&'a str, &'a ProbeInstance)>,
    ) -> eyre::Result<()> {
        let mut failures = Vec::new();
        for (name, probe) in probes {
            let (full, lean) = self.verdicts(probe);
            if full && !lean {
                failures.push(format!("{name}: full accepts but lean rejects"));
            }
        }
        eyre::ensure!(
            failures.is_empty(),
            "profile monotonicity failures:\n{}",
            failures.join("\n")
        );
        Ok(())
    }

    /// Checks every control's expected verdicts.
    ///
    /// # Errors
    ///
    /// Returns the controls judged unexpectedly.
    pub fn assert_controls(&self, controls: &[SemanticControl]) -> eyre::Result<()> {
        let mut failures = Vec::new();
        for control in controls {
            let instance = self.compose(&control.instance);
            let full_errors = fast_error_strings(&self.full, &instance)?;
            let mut lean_errors = fast_error_strings(self.lean_validator(), &instance)?;
            if let Some(constraint) = &self.candidate_constraint {
                lean_errors.extend(fast_error_strings(constraint, &instance)?);
            }
            let full = full_errors.is_empty();
            let lean = lean_errors.is_empty();
            let full_matches = match control.contract {
                ContractVerdict::Accept => full,
                ContractVerdict::Reject(_) => !full,
            };
            if !full_matches || lean != control.lean_accepts {
                failures.push(format!(
                    "{} [{:?}, {:?}]: contract={:?}, full={full}, lean={lean}, expected lean={}; {}; full errors={full_errors:?}; lean errors={lean_errors:?}",
                    control.name,
                    control.category,
                    control.transport,
                    control.contract,
                    control.lean_accepts,
                    control.rationale
                ));
            }
        }
        eyre::ensure!(
            failures.is_empty(),
            "semantic control failures:\n{}",
            failures.join("\n")
        );
        Ok(())
    }

    /// The document both schemas judge for `probe`: the defaults, the
    /// defaults coalesced with a sparse override, or a coalesced document.
    #[must_use]
    pub fn composed(&self, probe: &ProbeInstance) -> Value {
        self.compose(probe)
    }

    fn compose(&self, probe: &ProbeInstance) -> Value {
        match probe {
            ProbeInstance::Defaults => self.defaults.clone(),
            // Helm's `CoalesceTables` over the coalesced defaults: a null
            // deletes only a value it meets and otherwise stays.
            ProbeInstance::SparseOverride(value) => {
                test_util::helm_values::coalesce_tables(value, &self.defaults)
            }
            // A literal `{}` is an explicitly empty coalesced document. It
            // must not be confused with the no-override/defaults case.
            ProbeInstance::Coalesced(value) => value.clone(),
            ProbeInstance::Composed {
                values: _,
                document,
            } => document.clone(),
        }
    }
}

/// Generates the full and lean schemas of a corpus chart.
///
/// # Errors
///
/// Returns an error when generation fails.
pub fn generate_profile_schemas(chart_relative_path: &str) -> eyre::Result<(Value, Value)> {
    let (full, lean) = generate_profile_outputs(chart_relative_path)?;
    Ok((full.schema, lean.schema))
}

/// Generates a single emission profile schema for a corpus chart without running other profiles.
///
/// # Errors
///
/// Returns an error when generation fails.
pub fn generate_profile_schema(
    chart_relative_path: &str,
    profile: SchemaProfile,
) -> eyre::Result<Value> {
    Ok(generate_schema(chart_relative_path, profile)?.schema)
}

/// Generates the full and lean outputs of a corpus chart, sharing chart analysis
/// and contract finalization across both emission profiles.
///
/// # Errors
///
/// Returns an error when generation fails.
pub fn generate_profile_outputs(
    chart_relative_path: &str,
) -> eyre::Result<(GeneratedSchema, GeneratedSchema)> {
    let session = profile_session(chart_relative_path, SchemaProfile::Full, false);
    let full = minimize_generated(
        session
            .generated_schema()
            .map_err(eyre::Report::from)
            .wrap_err_with(|| format!("generate Full schema for {chart_relative_path}"))?,
    );
    let lean = minimize_generated(
        session
            .generated_schema_for(SchemaProfile::Lean.into())
            .map_err(eyre::Report::from)
            .wrap_err_with(|| format!("generate Lean schema for {chart_relative_path}"))?,
    );
    Ok((full, lean))
}

fn minimize_generated(mut generated: GeneratedSchema) -> GeneratedSchema {
    generated.schema = helm_schema_json_schema_minify::minimize_schema(
        generated.schema,
        &generated.definition_origins,
        helm_schema_json_schema_minify::DefinitionNames::Source,
    );
    generated
}

/// The analysis session of a corpus chart under `profile`.
#[must_use]
pub fn profile_session(
    chart_relative_path: &str,
    profile: SchemaProfile,
    infer_required: bool,
) -> AnalysisSession {
    AnalysisSession::new(generate_options(
        chart_relative_path,
        profile,
        infer_required,
    ))
}

/// The chart's coalesced default values: what Helm hands the templates when
/// the user supplies nothing. Schemas validate this document, so probes
/// compose over it rather than over the root `values.yaml` alone.
///
/// # Errors
///
/// Returns an error when the chart's values cannot be coalesced.
pub fn read_coalesced_defaults(chart_relative_path: &str) -> eyre::Result<Value> {
    let chart = HelmChartDir::stage(chart_relative_path)?;
    Ok(test_util::helm_values::coalesce_chart_values(
        chart.path(),
        Value::Object(Map::new()),
    )?)
}

/// A corpus chart directory as Helm loads it. The corpus ships a chart
/// whose manifest is only `Chart.template.yaml` (cert-manager); like the
/// Helm adjudicator's private copy, the staged copy names it `Chart.yaml`.
/// Every other chart is used in place.
pub struct HelmChartDir {
    path: std::path::PathBuf,
    _staged: Option<ScratchDir>,
}

impl HelmChartDir {
    /// Copies the chart to a scratch directory Helm may write into.
    ///
    /// # Errors
    ///
    /// Returns an error when the chart cannot be copied.
    pub fn stage(chart_relative_path: &str) -> eyre::Result<Self> {
        let source = chart_path(chart_relative_path);
        if source.join("Chart.yaml").is_file() || !source.join("Chart.template.yaml").is_file() {
            return Ok(Self {
                path: source,
                _staged: None,
            });
        }
        let staged = ScratchDir::new("staged-chart")?;
        let path = staged.path().join("chart");
        copy_dir(&source, &path)?;
        std::fs::copy(path.join("Chart.template.yaml"), path.join("Chart.yaml"))?;
        Ok(Self {
            path,
            _staged: Some(staged),
        })
    }

    /// The staged chart directory.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

fn copy_dir(from: &Path, to: &Path) -> eyre::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

/// Reads a chart's committed schema fixture.
///
/// # Errors
///
/// Returns an error when the fixture cannot be read or parsed.
pub fn read_chart_schema_fixture(chart: &str) -> eyre::Result<Value> {
    let path = test_util::workspace_testdata()
        .join("chart-corpus-schemas")
        .join(format!("{chart}.schema.json"));
    let source =
        std::fs::read_to_string(&path).wrap_err_with(|| format!("read {}", path.display()))?;
    serde_json::from_str(&source).wrap_err_with(|| format!("parse {}", path.display()))
}

/// The chart's structural probe battery over `schemas`.
///
/// # Errors
///
/// Returns an error when the chart cannot be read.
pub fn structural_probe_battery(
    chart_relative_path: &str,
    defaults: &Value,
    schemas: &[&Value],
) -> eyre::Result<Vec<(String, ProbeInstance)>> {
    let (probes, _) =
        structural_probe_battery_with_coverage(chart_relative_path, defaults, schemas)?;
    let chart = HelmChartDir::stage(chart_relative_path)?;
    let inputs = AcceptanceInputs::load(chart.path())?;
    let mut reachable = Vec::with_capacity(probes.len());
    for (name, probe) in probes {
        let probe = match probe {
            ProbeInstance::SparseOverride(values) => match helm_document(&inputs, &values)? {
                Ok(document) => ProbeInstance::Composed { values, document },
                Err(_) => continue,
            },
            ProbeInstance::Defaults => ProbeInstance::Defaults,
            ProbeInstance::Coalesced(document) => ProbeInstance::Coalesced(document),
            ProbeInstance::Composed { values, document } => {
                ProbeInstance::Composed { values, document }
            }
        };
        reachable.push((name, probe));
    }
    Ok(reachable)
}

#[tracing::instrument(
    target = "helm_schema::acceptance",
    skip_all,
    fields(chart = chart_relative_path)
)]
/// The chart's structural probe battery over `schemas`, with its coverage.
///
/// # Errors
///
/// Returns an error when the chart cannot be read.
pub fn structural_probe_battery_with_coverage(
    chart_relative_path: &str,
    defaults: &Value,
    schemas: &[&Value],
) -> eyre::Result<(Vec<(String, ProbeInstance)>, ProbeCoverage)> {
    let dependency_roots = chart_dependency_roots(chart_relative_path)?;
    let chart = HelmChartDir::stage(chart_relative_path)?;
    let inputs = AcceptanceInputs::load(chart.path())?;
    let mut coverage = ProbeCoverage {
        label: chart_relative_path.to_string(),
        ..ProbeCoverage::default()
    };
    let anchors = base_anchors(&inputs, defaults, &dependency_roots, &mut coverage)?;
    let base_aborts = coverage.inapplicable_probes.len();
    let targeted = guard_state_probes(&inputs, schemas, &mut coverage)?;
    let mut seen = HashSet::new();
    let inapplicable_before = coverage.inapplicable_probes.len();
    coverage
        .inapplicable_probes
        .retain(|probe| seen.insert(probe.values.clone()));
    let targeted_aborts = coverage.inapplicable_probes.len() - base_aborts;
    coverage.duplicate_probes = inapplicable_before - coverage.inapplicable_probes.len();

    // Prefer the named controls and then the guard witnesses when lanes share a values file.
    let mut base = distinct_overlays(anchors, &mut seen, &mut coverage.duplicate_probes);
    let targeted = distinct_overlays(targeted, &mut seen, &mut coverage.duplicate_probes);
    base.extend(distinct_overlays(
        base_probes(defaults, &dependency_roots),
        &mut seen,
        &mut coverage.duplicate_probes,
    ));
    coverage.base_candidates = base.len() + base_aborts;
    let third_level = distinct_overlays(
        third_level_probes(defaults, &dependency_roots),
        &mut seen,
        &mut coverage.duplicate_probes,
    );
    coverage.third_level_candidates = third_level.len();

    let non_target_capacity = MAX_PROBES_PER_CHART - targeted.len() - targeted_aborts;
    coverage.base_emitted = coverage.base_candidates.min(non_target_capacity);
    coverage.base_dropped = coverage.base_candidates - coverage.base_emitted;
    let remaining = non_target_capacity - coverage.base_emitted;
    coverage.third_level_emitted = third_level
        .len()
        .min(remaining)
        .min(MAX_THIRD_LEVEL_DELETIONS_PER_CHART);
    coverage.third_level_dropped = third_level.len() - coverage.third_level_emitted;
    let mut probes = base;
    probes.truncate(coverage.base_emitted - base_aborts);
    probes.extend(third_level.into_iter().take(coverage.third_level_emitted));
    probes.extend(targeted);
    coverage.total_emitted = probes.len() + coverage.inapplicable_probes.len();
    coverage.total_dropped = coverage.base_dropped
        + coverage.third_level_dropped
        + 2 * coverage.guards_skipped_by_cap
        + 2 * coverage.guards_without_witness_pair
        + 2 * coverage.composite_targets_without_payload
        + 2 * coverage.composite_pairs_dropped_by_cap;
    Ok((probes, coverage))
}

fn distinct_overlays(
    mut probes: Vec<(String, ProbeInstance)>,
    seen: &mut HashSet<Value>,
    duplicates: &mut usize,
) -> Vec<(String, ProbeInstance)> {
    let before = probes.len();
    probes.retain(|(_, probe)| {
        let key = match probe {
            ProbeInstance::Defaults => Value::Object(Map::new()),
            ProbeInstance::SparseOverride(values)
            | ProbeInstance::Composed {
                values,
                document: _,
            } => values.clone(),
            ProbeInstance::Coalesced(_) => return true,
        };
        seen.insert(key)
    });
    *duplicates += before - probes.len();
    probes
}

fn third_level_probes(
    defaults: &Value,
    protected_roots: &BTreeSet<String>,
) -> Vec<(String, ProbeInstance)> {
    let mut paths = Vec::new();
    collect_paths_at_depth(defaults, &mut Vec::new(), 3, protected_roots, &mut paths);
    paths
        .into_iter()
        .map(|path| {
            let mut patch = Value::Object(Map::new());
            set_path(&mut patch, &path, Value::Null);
            (
                format!("{} <- null deletion [depth 3]", path.join(".")),
                ProbeInstance::SparseOverride(patch),
            )
        })
        .collect()
}

fn base_anchors(
    inputs: &AcceptanceInputs,
    defaults: &Value,
    protected_roots: &BTreeSet<String>,
    coverage: &mut ProbeCoverage,
) -> eyre::Result<Vec<(String, ProbeInstance)>> {
    // Deleted conditions leave their dependencies enabled; Helm fills their scopes.
    let values = Value::Object(
        defaults
            .as_object()
            .into_iter()
            .flat_map(Map::keys)
            .filter(|key| !protected_roots.contains(*key))
            .map(|key| (key.clone(), Value::Null))
            .collect(),
    );
    let outcome = helm_document(inputs, &values)?;
    let mut anchors = Vec::new();
    emit_composed(
        &mut anchors,
        coverage,
        "all declared keys deleted".to_string(),
        values,
        outcome,
    );
    anchors.push(("defaults".to_string(), ProbeInstance::Defaults));
    Ok(anchors)
}

fn base_probes(
    defaults: &Value,
    protected_roots: &BTreeSet<String>,
) -> Vec<(String, ProbeInstance)> {
    let mut paths = Vec::new();
    collect_paths(defaults, &mut Vec::new(), 2, protected_roots, &mut paths);
    let replacements = [
        Value::Null,
        Value::Bool(false),
        Value::Bool(true),
        Value::from(0),
        Value::from(1.5),
        Value::String(String::new()),
        Value::String("3".to_string()),
        Value::String("not-a-value".to_string()),
        Value::Array(Vec::new()),
        Value::Array(vec![Value::Object(Map::new())]),
        Value::Object(Map::new()),
        Value::Object(Map::from_iter([("unknown".to_string(), Value::Bool(true))])),
    ];
    let mut base_probe_buckets = BTreeMap::new();
    for path in paths {
        let display = path.join(".");
        let top_level = path.first().cloned().unwrap_or_default();
        for (replacement_index, replacement) in replacements.iter().enumerate() {
            let mut patch = Value::Object(Map::new());
            set_path(&mut patch, &path, replacement.clone());
            base_probe_buckets
                .entry((top_level.clone(), replacement_index))
                .or_insert_with(Vec::new)
                .push((
                    format!("{display} <- {}", value_shape(replacement)),
                    ProbeInstance::SparseOverride(patch),
                ));
        }
    }
    round_robin_base_probes(Vec::new(), base_probe_buckets)
}

/// The document `helm template` composes from `values`, or why Helm
/// validates none.
///
/// # Errors
///
/// Returns an input the Helm port does not model or cannot read.
#[tracing::instrument(target = "helm_schema::acceptance", skip_all)]
pub(super) fn helm_document(
    inputs: &AcceptanceInputs,
    values: &Value,
) -> eyre::Result<Result<Value, String>> {
    match inputs.compose(values.clone(), AcceptanceDocument::Template) {
        Ok(composed) => Ok(Ok(composed.root)),
        Err(ValuesError::NotValidated(reason)) => Ok(Err(reason)),
        Err(error) => Err(error).wrap_err_with(|| format!("compose the values file {values}")),
    }
}

/// The documents `helm template` composes over one chart from the values
/// files a guard search tries, each composed once: guards share witness
/// candidates, and the chart and document kind are fixed.
struct HelmDocuments<'a> {
    inputs: &'a AcceptanceInputs,
    composed: BTreeMap<String, Result<Value, String>>,
}

impl<'a> HelmDocuments<'a> {
    fn new(inputs: &'a AcceptanceInputs) -> Self {
        Self {
            inputs,
            composed: BTreeMap::new(),
        }
    }

    /// [`helm_document`] of `values`, keyed by its exact JSON.
    fn document(&mut self, values: &Value) -> eyre::Result<Result<&Value, &str>> {
        let composed = match self.composed.entry(serde_json::to_string(values)?) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(helm_document(self.inputs, values)?)
            }
        };
        Ok(composed.as_ref().map_err(String::as_str))
    }
}

/// Interleaves base probes across their buckets so a cap visits every
/// bucket before repeating one.
#[must_use]
pub fn round_robin_base_probes(
    mut probes: Vec<(String, ProbeInstance)>,
    buckets: BTreeMap<(String, usize), Vec<(String, ProbeInstance)>>,
) -> Vec<(String, ProbeInstance)> {
    let mut buckets = buckets
        .into_values()
        .map(Vec::into_iter)
        .collect::<Vec<_>>();
    loop {
        let before = probes.len();
        for bucket in &mut buckets {
            if let Some(probe) = bucket.next() {
                probes.push(probe);
            }
        }
        if probes.len() == before {
            return probes;
        }
    }
}

/// Guard state probes over `schemas`, with their coverage counts. Each
/// witness is a values file and the document Helm composes from it over the
/// chart `inputs` hold; the guard is judged on that document.
///
/// # Errors
///
/// Returns an error when a guard cannot be compiled or a witness candidate
/// needs a Helm behaviour the port does not model.
pub fn guard_state_probes(
    inputs: &AcceptanceInputs,
    schemas: &[&Value],
    coverage: &mut ProbeCoverage,
) -> eyre::Result<Vec<(String, ProbeInstance)>> {
    let mut guards = Vec::new();
    let mut seen = BTreeSet::new();
    for (schema_index, schema) in schemas.iter().enumerate() {
        for (condition, then_schema) in root_if_arms(schema) {
            let key = serde_json::to_string(&(condition, then_schema))
                .wrap_err("serialize root guard arm")?;
            if seen.insert(key) {
                guards.push((schema_index, *schema, condition, then_schema));
            }
        }
    }

    let mut guard_dags: Vec<Option<Draft07DagValidator>> = schemas
        .iter()
        .map(|schema| Draft07DagValidator::new_for_root_guards(schema, false))
        .collect();
    coverage.guards_discovered = guards.len();
    let mut documents = HelmDocuments::new(inputs);
    let mut probes = Vec::new();
    for (index, (schema_index, schema, condition, then_schema)) in guards
        .into_iter()
        .take(MAX_GUARD_ARMS_ATTEMPTED_PER_CHART)
        .enumerate()
    {
        if coverage.guard_pairs_emitted == MAX_GUARD_STATE_PAIRS_PER_CHART {
            break;
        }
        coverage.guards_attempted += 1;
        let guard_dag = guard_dags.get_mut(schema_index).and_then(Option::as_mut);
        let guard_validator = GuardMatcher::compile(guard_dag, schema, condition)?;
        let (witness_candidates, omitted_candidates) =
            synthesized_guard_witness_candidates(schema, condition);
        coverage.guard_witness_candidates += witness_candidates.len() + omitted_candidates;
        coverage.guard_witness_candidates_dropped += omitted_candidates;
        let mut satisfied = None;
        let mut violated = None;
        let guard_dag_ref = guard_dags.get(schema_index).and_then(Option::as_ref);
        for (name, values) in witness_candidates {
            let Ok(document) = documents.document(&values)? else {
                coverage.guard_witness_aborts += 1;
                continue;
            };
            let witness = if guard_validator.is_valid(guard_dag_ref, document) {
                &mut satisfied
            } else {
                &mut violated
            };
            if witness.is_none() {
                *witness = Some((name, values, document.clone()));
            }
            if satisfied.is_some() && violated.is_some() {
                break;
            }
        }
        let (
            Some((satisfied_name, satisfied_values, satisfied_document)),
            Some((violated_name, violated_values, violated_document)),
        ) = (satisfied, violated)
        else {
            coverage.guards_without_witness_pair += 1;
            continue;
        };
        probes.push((
            format!("root guard {index} satisfied [targeted: {satisfied_name}]"),
            ProbeInstance::Composed {
                values: satisfied_values.clone(),
                document: satisfied_document,
            },
        ));
        probes.push((
            format!("root guard {index} violated [targeted: {violated_name}]"),
            ProbeInstance::Composed {
                values: violated_values.clone(),
                document: violated_document,
            },
        ));
        coverage.guard_pairs_emitted += 1;
        let guard_dag = guard_dags.get_mut(schema_index).and_then(Option::as_mut);
        append_composite_state_probes(
            &mut documents,
            index,
            (schema, condition, then_schema),
            guard_dag,
            &guard_validator,
            (&satisfied_values, &violated_values),
            coverage,
            &mut probes,
        )?;
    }

    coverage.guards_skipped_by_cap = coverage
        .guards_discovered
        .saturating_sub(coverage.guards_attempted);
    Ok(probes)
}

enum GuardMatcher {
    Dag(NodeId),
    Fallback(Validator),
}

impl GuardMatcher {
    fn compile(
        dag: Option<&mut Draft07DagValidator>,
        schema: &Value,
        condition: &Value,
    ) -> eyre::Result<Self> {
        if let Some(dag) = dag
            && let Some(node) = dag.compile_condition(schema, condition)
        {
            return Ok(Self::Dag(node));
        }
        Ok(Self::Fallback(compile_root_guard(schema, condition)?))
    }

    fn is_valid(&self, dag: Option<&Draft07DagValidator>, instance: &Value) -> bool {
        match self {
            Self::Dag(node) => dag.is_some_and(|dag| dag.is_valid_node(*node, instance)),
            Self::Fallback(validator) => validator.is_valid(instance),
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "guard discovery shares documents, DAG arena, compiled guard and coverage across composite arms"
)]
fn append_composite_state_probes(
    documents: &mut HelmDocuments<'_>,
    guard_index: usize,
    (schema, condition, then_schema): (&Value, &Value, &Value),
    mut guard_dag: Option<&mut Draft07DagValidator>,
    guard_validator: &GuardMatcher,
    (satisfied, violated): (&Value, &Value),
    coverage: &mut ProbeCoverage,
    probes: &mut Vec<(String, ProbeInstance)>,
) -> eyre::Result<()> {
    let guard_paths = schema_paths(schema, condition);
    let constrained_paths = schema_paths(schema, then_schema)
        .into_iter()
        .filter(|path| {
            !guard_paths
                .iter()
                .any(|guard_path| paths_overlap(path, guard_path))
        })
        .collect::<Vec<_>>();
    coverage.composite_targets += constrained_paths.len();
    let then_validator = GuardMatcher::compile(guard_dag.as_deref_mut(), schema, then_schema)?;
    let guard_dag_ref = guard_dag.as_deref();
    for (target_index, path) in constrained_paths.into_iter().enumerate() {
        if coverage.composite_pairs_emitted == MAX_COMPOSITE_STATE_PAIRS_PER_CHART {
            coverage.composite_pairs_dropped_by_cap += 1;
            continue;
        }
        let Some(composite) = nonconforming_composite_payload(
            documents,
            guard_dag_ref,
            (guard_validator, &then_validator),
            (satisfied, violated),
            &path,
            &mut coverage.composite_search_aborts,
        )?
        else {
            coverage.composite_targets_without_payload += 1;
            continue;
        };
        let CompositePair {
            payload,
            satisfied,
            violated,
        } = composite;
        let path_display = path.join(".");
        for (state, (values, outcome)) in [("satisfied", satisfied), ("violated", violated)] {
            emit_composed(
                probes,
                coverage,
                format!(
                    "root guard {guard_index} {state} + {path_display} <- {} [composite {target_index}]",
                    value_shape(&payload)
                ),
                values,
                outcome,
            );
        }
        coverage.composite_pairs_emitted += 1;
    }
    Ok(())
}

/// Named witness values files for the guard `condition`, and how many the
/// candidate cap omitted.
fn synthesized_guard_witness_candidates(
    schema: &Value,
    condition: &Value,
) -> (Vec<(String, Value)>, usize) {
    let paths = schema_paths(schema, condition);
    let replacements = [
        Value::Null,
        Value::Bool(false),
        Value::Bool(true),
        Value::from(0),
        Value::String(String::new()),
        Value::String("guard-witness".to_string()),
        Value::Array(Vec::new()),
        Value::Object(Map::new()),
    ];
    let mut candidates = vec![("defaults".to_string(), Value::Object(Map::new()))];
    let mut total = 1_usize;
    for path in &paths {
        for replacement in &replacements {
            total += 1;
            if candidates.len() < MAX_GUARD_WITNESS_CANDIDATES_PER_CHART {
                candidates.push((
                    format!("{} <- {}", path.join("."), value_shape(replacement)),
                    values_file(&[(path, replacement)]),
                ));
            }
        }
    }
    let paired_paths = paths.iter().take(8).collect::<Vec<_>>();
    for (left_index, left) in paired_paths.iter().enumerate() {
        for right in paired_paths.iter().skip(left_index + 1) {
            for left_value in [Value::Null, Value::Bool(false), Value::Bool(true)] {
                for right_value in [Value::Null, Value::Bool(false), Value::Bool(true)] {
                    total += 1;
                    if candidates.len() < MAX_GUARD_WITNESS_CANDIDATES_PER_CHART {
                        candidates.push((
                            format!("{} + {}", left.join("."), right.join(".")),
                            values_file(&[(left, &left_value), (right, &right_value)]),
                        ));
                    }
                }
            }
        }
    }
    let omitted = total.saturating_sub(candidates.len());
    (candidates, omitted)
}

/// The canonical identities of the violations `validator` reports on
/// `instance`, sorted and unique: what a rejection's answer is.
#[must_use]
pub fn violation_identities(validator: &Validator, instance: &Value) -> Vec<String> {
    sorted_violation_identities(&violations(validator, instance))
}

fn sorted_violation_identities(violations: &[ValuesViolationKey]) -> Vec<String> {
    let mut violations = violations
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    violations.sort();
    violations.dedup();
    violations
}

/// The violations `validator` reports on a values document.
fn violations(validator: &Validator, instance: &Value) -> Vec<ValuesViolationKey> {
    validator
        .iter_errors(instance)
        .map(|error| ValuesViolationKey::new(&error))
        .collect()
}

fn fast_violations(validator: &FastValidator, instance: &Value) -> Vec<ValuesViolationKey> {
    if let Some(dag_violations) = validator.collect_violations(instance) {
        return dag_violations;
    }
    if validator.is_valid(instance) {
        return Vec::new();
    }
    match validator.full_validator() {
        Ok(full) => violations(full, instance),
        Err(err) => vec![ValuesViolationKey {
            instance_path: String::new(),
            schema_path: String::new(),
            keyword: "schema_compile".to_owned(),
            detail: err.to_string(),
        }],
    }
}

fn fast_error_strings(validator: &FastValidator, instance: &Value) -> eyre::Result<Vec<String>> {
    if validator.is_valid(instance) {
        return Ok(Vec::new());
    }
    Ok(validator
        .full_validator()?
        .iter_errors(instance)
        .map(|error| error.to_string())
        .collect())
}

/// Whether `candidate` holds a violation of an assertion that `baseline`
/// does not violate at the same value. Two schemas place one assertion at
/// different keyword locations, so the violated keyword and its detail
/// identify it.
#[must_use]
pub fn rejects_for_a_new_reason(
    baseline: &[ValuesViolationKey],
    candidate: &[ValuesViolationKey],
) -> bool {
    candidate.iter().any(|violation| {
        !baseline.iter().any(|known| {
            known.instance_path == violation.instance_path
                && known.keyword == violation.keyword
                && known.detail == violation.detail
        })
    })
}

fn values_file(assignments: &[(&Vec<String>, &Value)]) -> Value {
    let mut values = Value::Object(Map::new());
    for (path, value) in assignments {
        set_path(&mut values, path, (*value).clone());
    }
    values
}

fn root_if_arms(schema: &Value) -> Vec<(&Value, &Value)> {
    let mut arms = Vec::new();
    if let (Some(condition), Some(then_schema)) = (schema.get("if"), schema.get("then")) {
        arms.push((condition, then_schema));
    }
    arms.extend(
        schema
            .get("allOf")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|arm| Some((arm.get("if")?, arm.get("then")?))),
    );
    arms
}

fn schema_paths(root: &Value, schema: &Value) -> Vec<Vec<String>> {
    let mut walk = SchemaPathWalk {
        root,
        active: BTreeSet::new(),
        prefix: Vec::new(),
        paths: BTreeSet::new(),
        visits: AHashMap::new(),
    };
    walk.collect(schema);
    walk.paths.into_iter().collect()
}

type BlockedRefs<'a> = BTreeSet<&'a str>;
type VisitsByPrefix<'a> = AHashMap<Vec<String>, Vec<BlockedRefs<'a>>>;

struct SchemaPathWalk<'a> {
    root: &'a Value,
    active: BTreeSet<&'a str>,
    prefix: Vec<String>,
    paths: BTreeSet<Vec<String>>,
    visits: AHashMap<*const Value, VisitsByPrefix<'a>>,
}

impl<'a> SchemaPathWalk<'a> {
    /// Returns the entry references required to reuse the paths this visit covers.
    fn collect(&mut self, schema: &'a Value) -> BlockedRefs<'a> {
        let node = std::ptr::from_ref(schema);
        // Where those same edges are blocked, this visit can only add paths we already have.
        if let Some(blocked) = self
            .visits
            .get(&node)
            .and_then(|prefixes| prefixes.get(&self.prefix))
            .and_then(|visits| {
                visits.iter().find(|blocked| {
                    blocked
                        .iter()
                        .all(|reference| self.active.contains(reference))
                })
            })
        {
            return blocked.clone();
        }

        let mut blocked = BTreeSet::new();
        if let Some(reference) = schema.get("$ref").and_then(Value::as_str)
            && let Some(target) = reference
                .strip_prefix('#')
                .and_then(|pointer| self.root.pointer(pointer))
        {
            if self.active.insert(reference) {
                blocked = self.collect(target);
                self.active.remove(reference);
                // This visit put the reference on the stack, so it was not active on entry.
                blocked.remove(reference);
            } else {
                blocked.insert(reference);
            }
        }
        if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
            for (name, child) in properties {
                self.prefix.push(name.clone());
                self.paths.insert(self.prefix.clone());
                blocked.extend(self.collect(child));
                self.prefix.pop();
            }
        }
        if let Some(required) = schema.get("required").and_then(Value::as_array) {
            for name in required.iter().filter_map(Value::as_str) {
                self.prefix.push(name.to_string());
                self.paths.insert(self.prefix.clone());
                self.prefix.pop();
            }
        }
        for keyword in ["allOf", "anyOf", "oneOf"] {
            for child in schema
                .get(keyword)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                blocked.extend(self.collect(child));
            }
        }
        for keyword in ["not", "if", "then", "else"] {
            if let Some(child) = schema.get(keyword) {
                blocked.extend(self.collect(child));
            }
        }

        let visits = self
            .visits
            .entry(node)
            .or_default()
            .entry(self.prefix.clone())
            .or_default();
        if !visits.iter().any(|visit| visit.is_subset(&blocked)) {
            visits.retain(|visit| !blocked.is_subset(visit));
            visits.push(blocked.clone());
        }
        blocked
    }
}

fn paths_overlap(left: &[String], right: &[String]) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

struct CompositePair {
    payload: Value,
    satisfied: (Value, Result<Value, String>),
    violated: (Value, Result<Value, String>),
}

/// Finds a nonconforming payload while retaining the reachable side of a composition abort.
fn nonconforming_composite_payload(
    documents: &mut HelmDocuments<'_>,
    guard_dag: Option<&Draft07DagValidator>,
    (guard, then_schema): (&GuardMatcher, &GuardMatcher),
    (satisfied, violated): (&Value, &Value),
    path: &[String],
    aborts: &mut usize,
) -> eyre::Result<Option<CompositePair>> {
    for payload in [
        Value::Bool(false),
        Value::Bool(true),
        Value::from(0),
        Value::from(1.5),
        Value::String(String::new()),
        Value::String("not-a-value".to_string()),
        Value::Array(Vec::new()),
        Value::Object(Map::new()),
    ] {
        let mut satisfied_values = satisfied.clone();
        set_path(&mut satisfied_values, path, payload.clone());
        let satisfied_document = documents.document(&satisfied_values)?;
        *aborts += usize::from(satisfied_document.is_err());
        if satisfied_document.is_ok_and(|document| {
            !guard.is_valid(guard_dag, document) || then_schema.is_valid(guard_dag, document)
        }) {
            continue;
        }
        let satisfied_document = satisfied_document.cloned().map_err(str::to_owned);
        let mut violated_values = violated.clone();
        set_path(&mut violated_values, path, payload.clone());
        let violated_document = documents.document(&violated_values)?;
        *aborts += usize::from(violated_document.is_err());
        if violated_document.is_ok_and(|document| guard.is_valid(guard_dag, document))
            || (satisfied_document.is_err() && violated_document.is_err())
        {
            continue;
        }
        return Ok(Some(CompositePair {
            payload,
            satisfied: (satisfied_values, satisfied_document),
            violated: (
                violated_values,
                violated_document.cloned().map_err(str::to_owned),
            ),
        }));
    }
    Ok(None)
}

fn emit_composed(
    probes: &mut Vec<(String, ProbeInstance)>,
    coverage: &mut ProbeCoverage,
    probe: String,
    values: Value,
    outcome: Result<Value, String>,
) {
    match outcome {
        Ok(document) => probes.push((probe, ProbeInstance::Composed { values, document })),
        Err(reason) => coverage.inapplicable_probes.push(InapplicableProbe {
            probe,
            values,
            reason,
        }),
    }
}

fn compile_root_guard(schema: &Value, condition: &Value) -> eyre::Result<Validator> {
    let mut wrapper = Map::new();
    for key in ["$schema", "$defs", "definitions"] {
        if let Some(value) = schema.get(key) {
            wrapper.insert(key.to_string(), value.clone());
        }
    }
    wrapper.insert("allOf".to_string(), Value::Array(vec![condition.clone()]));
    jsonschema::validator_for(&Value::Object(wrapper))
        .map_err(|error| eyre::eyre!("compile root guard: {error}"))
}

fn chart_dependency_roots(chart_relative_path: &str) -> eyre::Result<BTreeSet<String>> {
    let chart = chart_path(chart_relative_path);
    let manifest = chart.join("Chart.yaml");
    let path = if manifest.is_file() {
        manifest
    } else {
        chart.join("Chart.template.yaml")
    };
    let source =
        std::fs::read_to_string(&path).wrap_err_with(|| format!("read {}", path.display()))?;
    let manifest: serde_yaml::Value =
        serde_yaml::from_str(&source).wrap_err_with(|| format!("parse {}", path.display()))?;
    let dependencies = manifest
        .get("dependencies")
        .and_then(serde_yaml::Value::as_sequence)
        .into_iter()
        .flatten();
    let mut roots = BTreeSet::new();
    let mut values_keys_by_name = std::collections::BTreeMap::new();
    for dependency in dependencies {
        let Some(name) = dependency.get("name").and_then(serde_yaml::Value::as_str) else {
            continue;
        };
        let values_key = dependency
            .get("alias")
            .and_then(serde_yaml::Value::as_str)
            .unwrap_or(name);
        values_keys_by_name
            .entry(name.to_string())
            .or_insert_with(Vec::new)
            .push(values_key.to_string());
    }

    let charts_dir = chart.join("charts");
    if charts_dir.is_dir() {
        let mut entries = std::fs::read_dir(&charts_dir)
            .wrap_err_with(|| format!("read {}", charts_dir.display()))?
            .collect::<Result<Vec<_>, _>>()?;
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries {
            let entry_path = entry.path();
            let name = if entry_path.is_dir() {
                chart_name_from_directory(&entry_path)?
            } else if is_chart_archive(&entry_path) {
                chart_name_from_archive(&entry_path)?
            } else {
                None
            };
            if let Some(name) = name {
                if let Some(values_keys) = values_keys_by_name.get(&name) {
                    roots.extend(values_keys.iter().cloned());
                } else {
                    roots.insert(name);
                }
            }
        }
    }
    Ok(roots)
}

fn chart_name_from_directory(chart: &Path) -> eyre::Result<Option<String>> {
    for manifest_name in ["Chart.yaml", "Chart.template.yaml"] {
        let manifest = chart.join(manifest_name);
        if manifest.is_file() {
            return chart_name_from_manifest_bytes(
                &std::fs::read(&manifest)
                    .wrap_err_with(|| format!("read {}", manifest.display()))?,
                &manifest.display().to_string(),
            );
        }
    }
    Ok(None)
}

fn chart_name_from_archive(path: &Path) -> eyre::Result<Option<String>> {
    let file = std::fs::File::open(path).wrap_err_with(|| format!("read {}", path.display()))?;
    let mut archive = tar::Archive::new(GzDecoder::new(file));
    let mut manifests = Vec::new();
    for entry in archive.entries().wrap_err("read chart archive entries")? {
        let mut entry = entry.wrap_err("read chart archive entry")?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let entry_path = entry
            .path()
            .wrap_err("read chart archive entry path")?
            .into_owned();
        let file_name = entry_path.file_name().and_then(|name| name.to_str());
        if !matches!(file_name, Some("Chart.yaml" | "Chart.template.yaml")) {
            continue;
        }
        let depth = archive_entry_depth(&entry_path);
        if depth > 2 {
            continue;
        }
        let mut bytes = Vec::new();
        entry
            .read_to_end(&mut bytes)
            .wrap_err("read chart manifest from archive")?;
        let chart_root = entry_path
            .parent()
            .map(|parent| parent.to_string_lossy().to_string())
            .unwrap_or_default();
        let manifest_priority = usize::from(file_name != Some("Chart.yaml"));
        manifests.push((
            depth,
            chart_root,
            manifest_priority,
            entry_path.to_string_lossy().to_string(),
            bytes,
        ));
    }
    manifests.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| left.1.cmp(&right.1))
            .then_with(|| left.2.cmp(&right.2))
    });
    let Some((_, _, _, manifest_path, bytes)) = manifests.into_iter().next() else {
        return Ok(None);
    };
    chart_name_from_manifest_bytes(&bytes, &format!("{}:{manifest_path}", path.display()))
}

/// The depth of `path` inside an archive, ignoring leading `.` components.
#[must_use]
pub fn archive_entry_depth(path: &Path) -> usize {
    path.components()
        .filter(|component| !matches!(component, Component::CurDir))
        .count()
}

fn chart_name_from_manifest_bytes(bytes: &[u8], source: &str) -> eyre::Result<Option<String>> {
    let manifest: serde_yaml::Value =
        serde_yaml::from_slice(bytes).wrap_err_with(|| format!("parse {source}"))?;
    Ok(manifest
        .get("name")
        .and_then(serde_yaml::Value::as_str)
        .map(str::to_string))
}

fn is_chart_archive(path: &Path) -> bool {
    let is_tgz = path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("tgz"));
    let is_tar_gz = path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("gz"))
        && path
            .file_stem()
            .and_then(|stem| Path::new(stem).extension())
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("tar"));

    is_tgz || is_tar_gz
}

/// A sparse override setting `path` to `value`.
#[must_use]
pub fn sparse_override(path: &[&str], value: Value) -> ProbeInstance {
    let mut override_doc = Value::Object(Map::new());
    let path = path
        .iter()
        .map(|segment| (*segment).to_string())
        .collect::<Vec<_>>();
    set_path(&mut override_doc, &path, value);
    ProbeInstance::SparseOverride(override_doc)
}

fn generate_schema(
    chart_relative_path: &str,
    profile: SchemaProfile,
) -> eyre::Result<GeneratedSchema> {
    profile_session(chart_relative_path, profile, false)
        .generated_schema()
        .map(|mut generated| {
            generated.schema = helm_schema_json_schema_minify::minimize_schema(
                generated.schema,
                &generated.definition_origins,
                helm_schema_json_schema_minify::DefinitionNames::Source,
            );
            generated
        })
        .map_err(eyre::Report::from)
        .wrap_err_with(|| format!("generate {profile:?} schema for {chart_relative_path}"))
}

fn generate_options(
    chart_relative_path: &str,
    profile: SchemaProfile,
    infer_required: bool,
) -> GenerateOptions {
    let chart_dir = chart_path(chart_relative_path);
    let chart_dir = chart_dir.to_string_lossy().to_string();
    GenerateOptions {
        chart_source: VfsPath::new(vfs::PhysicalFS::new(&chart_dir)).into(),
        include_tests: false,
        include_subchart_values: true,
        values_files: Vec::new(),
        infer_required,
        emission: profile.into(),
        authoring: helm_schema::generation::AuthoringPolicy::default(),
        provider: ProviderOptions {
            k8s_versions: vec!["v1.29.0-standalone-strict".to_string()],
            k8s_schema_cache_dir: Some(
                test_util::workspace_testdata()
                    .join("provider-bundle/kubernetes-json-schema-cache"),
            ),
            allow_net: false,
            crd_catalog_cache_dir: Some(
                test_util::workspace_testdata().join("provider-bundle/crds-catalog-cache"),
            ),
            disable_k8s_schemas: false,
            crd_override_dir: Some(
                test_util::workspace_testdata().join("provider-bundle/crds-catalog-cache"),
            ),
            ..Default::default()
        },
    }
}

fn chart_path(chart_relative_path: &str) -> std::path::PathBuf {
    test_util::workspace_testdata()
        .join("charts")
        .join(Path::new(chart_relative_path))
}

fn collect_paths(
    value: &Value,
    prefix: &mut Vec<String>,
    depth: usize,
    protected_roots: &BTreeSet<String>,
    paths: &mut Vec<Vec<String>>,
) {
    let Value::Object(entries) = value else {
        return;
    };
    for (key, child) in entries {
        if prefix.is_empty() && protected_roots.contains(key) {
            continue;
        }
        prefix.push(key.clone());
        paths.push(prefix.clone());
        if depth > 1 {
            collect_paths(child, prefix, depth - 1, protected_roots, paths);
        }
        prefix.pop();
    }
}

fn collect_paths_at_depth(
    value: &Value,
    prefix: &mut Vec<String>,
    depth: usize,
    protected_roots: &BTreeSet<String>,
    paths: &mut Vec<Vec<String>>,
) {
    let Value::Object(entries) = value else {
        return;
    };
    for (key, child) in entries {
        if prefix.is_empty() && protected_roots.contains(key) {
            continue;
        }
        prefix.push(key.clone());
        if prefix.len() == depth {
            paths.push(prefix.clone());
        } else {
            collect_paths_at_depth(child, prefix, depth, protected_roots, paths);
        }
        prefix.pop();
    }
}

fn set_path(target: &mut Value, path: &[String], value: Value) {
    let Some((head, tail)) = path.split_first() else {
        *target = value;
        return;
    };
    if !target.is_object() {
        *target = Value::Object(Map::new());
    }
    let Some(entries) = target.as_object_mut() else {
        return;
    };
    if tail.is_empty() {
        entries.insert(head.clone(), value);
        return;
    }
    let child = entries
        .entry(head.clone())
        .or_insert_with(|| Value::Object(Map::new()));
    set_path(child, tail, value);
}

fn value_shape(value: &Value) -> &'static str {
    match value {
        Value::Null => "null deletion",
        Value::Bool(false) => "false",
        Value::Bool(true) => "true",
        Value::Number(number) if number.is_i64() || number.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(value) if value.is_empty() => "empty string",
        Value::String(value) if value == "3" => "coercible string",
        Value::String(_) => "non-coercible string",
        Value::Array(value) if value.is_empty() => "empty array",
        Value::Array(_) => "empty object item",
        Value::Object(value) if value.is_empty() => "empty object",
        Value::Object(_) => "unknown object member",
    }
}

/// Checks a chart's probe battery for truncation, accounting gaps and the
/// reachable-probe floor.
///
/// # Errors
///
/// Returns the first violated rule.
pub fn validate_probe_coverage(chart: &ProbeCoverage) -> eyre::Result<()> {
    eyre::ensure!(
        chart.base_emitted > 0,
        "targeted probes consumed the base-probe budget: {chart:?}"
    );
    eyre::ensure!(
        chart.base_dropped == 0,
        "base probes were truncated: {chart:?}"
    );
    eyre::ensure!(
        chart.third_level_dropped == 0,
        "depth-three probes were truncated: {chart:?}"
    );
    eyre::ensure!(
        chart.base_candidates == chart.base_emitted,
        "base probe accounting mismatch: {chart:?}"
    );
    eyre::ensure!(
        chart.third_level_candidates == chart.third_level_emitted,
        "depth-three probe accounting mismatch: {chart:?}"
    );
    eyre::ensure!(
        chart.guards_discovered == chart.guards_attempted + chart.guards_skipped_by_cap,
        "guard accounting mismatch: {chart:?}"
    );
    eyre::ensure!(
        chart.guards_attempted == chart.guard_pairs_emitted + chart.guards_without_witness_pair,
        "guard witness accounting mismatch: {chart:?}"
    );
    eyre::ensure!(
        chart.composite_targets
            == chart.composite_pairs_emitted
                + chart.composite_targets_without_payload
                + chart.composite_pairs_dropped_by_cap,
        "composite probe accounting mismatch: {chart:?}"
    );
    eyre::ensure!(
        chart.guard_sampling_strategy == GuardSamplingStrategy::SchemaOrderPrefix,
        "undisclosed guard sampling strategy: {chart:?}"
    );
    eyre::ensure!(chart.total_emitted > 0, "empty probe battery: {chart:?}");
    // Reachable coverage floor: at least half of a chart's composed probes
    // (rounded down) must be documents Helm composes. The battery composes
    // every probe it generates from that probe's values file through Helm's
    // dependency processing and coalescence, so only a values file Helm
    // validates no document for, or a bare coalesced document, is unreachable.
    let reachable = chart
        .composed_probes
        .saturating_sub(chart.unreachable_probes.len());
    eyre::ensure!(
        chart.unreachable_probes.len() <= chart.composed_probes
            && reachable >= chart.composed_probes / 2,
        "too few composed probes are reachable through a values file: {chart:?}"
    );
    Ok(())
}

#[cfg(test)]
#[path = "../tests/schema_paths.rs"]
mod schema_path_tests;
