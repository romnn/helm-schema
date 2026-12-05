use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use helm_schema_core::{
    ConditionalGuard, ContractSchemaSignals, ContractUse, ContractValuePathFacts, MetadataFieldKind,
};
use helm_schema_gen::{
    PreparedValuesDocuments, ValuesSchemaInput, generate_values_schema_with_report,
};
use helm_schema_ir::{ContractDocument, ContractIr, FinalizedContract};
use helm_schema_k8s::{Diagnostic, DiagnosticSink, LocalSchemaUniverse};
use serde_json::Value;

use crate::analysis::analyze_charts;
use crate::chart;
use crate::error::{CliError, EngineResult};
use crate::explain::{ExplainFormat, PathGenerationDecision};
use crate::generation::{GenerateOptions, GeneratedSchema, ResolvedContract};
use crate::output_pipeline::{
    EmitRequest, FinalOutputPolicy, PolicyInputOptions, PreparedEmitRequest,
    apply_schema_output_pipeline, load_emit_request, prepare_emit_request,
};
use crate::provider_builder;
use crate::values_roots;

/// Public analysis artifact produced by [`AnalysisSession`].
///
/// This keeps the core analysis artifact small and non-duplicated:
/// the guarded contract graph plus the chart-local schema universe extracted
/// from sources such as static and template-rendered CRDs. Typed schema
/// lowering evidence stays available as its own memoized session query via
/// [`AnalysisSession::contract_schema_signals`].
#[derive(Debug, Clone)]
pub struct Analysis {
    /// Guarded contract graph recovered from chart templates.
    pub contract: ContractIr,
    /// Resource schemas declared by the chart's CRDs.
    pub local_schemas: LocalSchemaUniverse,
}

/// Session-level explanation for one values path.
#[derive(Debug, Clone, PartialEq)]
pub struct ValuePathExplanation {
    /// Canonical values path described by the explanation.
    pub path: String,
    /// Contract uses that read exactly this path.
    pub exact_uses: Vec<ContractUse>,
    /// Contract uses that read descendants of this path.
    pub descendant_uses: Vec<ContractUse>,
    /// Aggregate behavioral facts for the path, when analysis found evidence.
    pub value_path_facts: Option<ContractValuePathFacts>,
    /// Values-decidable guards attached to the path.
    pub guard_predicates: Vec<ConditionalGuard>,
    /// Kubernetes metadata roles reached from the path.
    pub metadata_fields: Vec<MetadataFieldKind>,
    /// JSON Schema type hints derived from strict consumers.
    pub type_hints: Vec<Value>,
    /// Whether a defaulting operation supplies an absent value.
    pub has_default_fallback: bool,
    /// The decisions schema generation took for the path; `None` when
    /// generation never resolved, lowered or materialized it.
    ///
    /// Overlay references and requirement-implication references of origin
    /// `requirement_implication` index the path's evidence in
    /// [`AnalysisSession::contract_schema_signals`]. Backprojection
    /// references are opaque identifiers: their implications are
    /// synthesized during lowering and keep no retained record.
    pub generation: Option<PathGenerationDecision>,
}

#[derive(Clone)]
struct PreparedSession {
    analysis: Analysis,
    values_documents: PreparedValuesDocuments,
    shadowed_input_paths: BTreeSet<String>,
    explicit_value_paths: BTreeSet<String>,
    values_descriptions: BTreeMap<String, String>,
}

struct TakenGenerationInputs {
    schema_signals: ContractSchemaSignals,
    local_schemas: LocalSchemaUniverse,
    values_documents: PreparedValuesDocuments,
    shadowed_input_paths: BTreeSet<String>,
    explicit_value_paths: BTreeSet<String>,
    values_descriptions: BTreeMap<String, String>,
}

impl PreparedSession {
    fn from_generate_options(opts: &GenerateOptions) -> EngineResult<Self> {
        let charts = &chart::discover_chart_contexts(&opts.chart_source, opts.include_tests)?;
        let values_files = chart::load_values_files_and_check_keys(charts, &opts.values_files)?;

        let defines = chart::build_define_index(charts)?;
        let composed_values =
            chart::build_composed_values_document(charts, opts.include_subchart_values)?;
        // What a DELETED dependency values root refills with. Absence INSIDE
        // a surviving root needs no document: helm validates the coalesced
        // values, so a key missing there was null-deleted and reads nil
        // however it was declared.
        let dependency_refill_values_yaml = if opts.include_subchart_values {
            chart::build_dependency_refill_values_document(charts)?
        } else {
            serde_yaml::Value::Null
        };
        let values_roots = values_roots::ValuesRoots::from_values_document(&composed_values);
        let values_descriptions = chart::build_composed_values_descriptions(
            charts,
            opts.include_subchart_values,
            &values_files,
        )?;
        let kubernetes_version = primary_kubernetes_version(opts);
        let chart_analysis = analyze_charts(
            charts,
            &defines,
            &values_roots,
            kubernetes_version.as_deref(),
        )?;
        let shadowed_input_paths = chart_analysis.shadowed_input_paths;

        let mut values_documents =
            PreparedValuesDocuments::new(composed_values, dependency_refill_values_yaml);
        if let Some(lint_values) = charts.first().and_then(|chart| chart.files.lint_values()) {
            values_documents = values_documents.with_uncoalesced_root(lint_values);
        }

        Ok(Self {
            analysis: Analysis {
                contract: chart_analysis.contract,
                local_schemas: chart_analysis.local_schema_universe,
            },
            values_documents,
            shadowed_input_paths,
            explicit_value_paths: values_roots.explicit_paths,
            values_descriptions,
        })
    }
}

/// Memoized facade over chart analysis and schema lowering.
///
/// The session keeps chart loading and analysis results available for later
/// queries without forcing callers to re-run discovery, values composition,
/// contract extraction, and chart-local schema collection manually.
pub struct AnalysisSession {
    opts: GenerateOptions,
    diagnostics: DiagnosticSink,
    prepared: SessionCache<PreparedSession>,
    finalized_contract: SessionCache<FinalizedContract>,
    resolved_contract: SessionCache<ResolvedContract>,
    generated_schema: SessionCache<GeneratedSchema>,
    resolved_emission_policy: SessionCache<helm_schema_gen::ResolvedEmissionPolicy>,
    initializing: InitializingPhases,
}

/// A session phase, ordered so that initializing a phase only ever queries
/// phases below it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum SessionPhase {
    EmissionPolicy,
    Prepared,
    FinalizedContract,
    ResolvedContract,
    GeneratedSchema,
}

impl SessionPhase {
    const fn name(self) -> &'static str {
        match self {
            Self::EmissionPolicy => "emission policy",
            Self::Prepared => "prepared",
            Self::FinalizedContract => "finalized contract",
            Self::ResolvedContract => "resolved contract",
            Self::GeneratedSchema => "generated schema",
        }
    }
}

/// The phases each thread of one session is initializing, innermost last.
///
/// A thread may only query phases below the one it is initializing. Every
/// thread therefore takes the cache locks in descending phase order, and a
/// query that would break the order (a callback from inside initialization
/// reaching back up) fails before it blocks.
#[derive(Default)]
pub(crate) struct InitializingPhases(Mutex<HashMap<std::thread::ThreadId, Vec<SessionPhase>>>);

impl InitializingPhases {
    fn check(&self, requested: SessionPhase) -> EngineResult<()> {
        let initializing = lock(&self.0)
            .get(&std::thread::current().id())
            .and_then(|phases| phases.last().copied());
        match initializing {
            Some(initializing) if requested >= initializing => {
                Err(CliError::ReentrantSessionQuery {
                    requested: requested.name(),
                    initializing: initializing.name(),
                })
            }
            _ => Ok(()),
        }
    }

    fn enter(&self, phase: SessionPhase) -> InitializingPhase<'_> {
        lock(&self.0)
            .entry(std::thread::current().id())
            .or_default()
            .push(phase);
        InitializingPhase(self)
    }
}

/// Marks one phase as initializing on the current thread until its
/// initialization returns or unwinds.
struct InitializingPhase<'a>(&'a InitializingPhases);

impl Drop for InitializingPhase<'_> {
    fn drop(&mut self) {
        let mut phases = lock(&self.0.0);
        let thread = std::thread::current().id();
        if let Some(stack) = phases.get_mut(&thread) {
            stack.pop();
            if stack.is_empty() {
                phases.remove(&thread);
            }
        }
    }
}

/// A single-flight memo: concurrent first callers wait for one computation.
///
/// The lock is held while `init` runs; [`InitializingPhases`] keeps every
/// thread's lock acquisitions in descending phase order.
pub(crate) struct SessionCache<T> {
    phase: SessionPhase,
    value: Mutex<Option<Arc<T>>>,
}

impl<T> SessionCache<T> {
    pub(crate) fn new(phase: SessionPhase) -> Self {
        Self {
            phase,
            value: Mutex::new(None),
        }
    }

    pub(crate) fn get_or_try_init(
        &self,
        initializing: &InitializingPhases,
        init: impl FnOnce() -> EngineResult<T>,
    ) -> EngineResult<Arc<T>> {
        initializing.check(self.phase)?;
        let mut guard = lock(&self.value);
        if let Some(value) = guard.as_ref() {
            return Ok(Arc::clone(value));
        }
        let value = {
            let _initializing = initializing.enter(self.phase);
            init()?
        };
        let value = Arc::new(value);
        *guard = Some(Arc::clone(&value));
        Ok(value)
    }

    fn take(&mut self) -> Option<Arc<T>> {
        self.value
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl AnalysisSession {
    /// Creates a memoized session with an internal diagnostic sink.
    #[must_use]
    pub fn new(opts: GenerateOptions) -> Self {
        Self::with_diagnostics(opts, DiagnosticSink::new())
    }

    /// Creates a memoized session that emits diagnostics into `diagnostics`.
    #[must_use]
    pub fn with_diagnostics(opts: GenerateOptions, diagnostics: DiagnosticSink) -> Self {
        Self {
            opts,
            diagnostics,
            prepared: SessionCache::new(SessionPhase::Prepared),
            finalized_contract: SessionCache::new(SessionPhase::FinalizedContract),
            resolved_contract: SessionCache::new(SessionPhase::ResolvedContract),
            generated_schema: SessionCache::new(SessionPhase::GeneratedSchema),
            resolved_emission_policy: SessionCache::new(SessionPhase::EmissionPolicy),
            initializing: InitializingPhases::default(),
        }
    }

    /// Return the memoized chart analysis artifact.
    ///
    /// # Errors
    ///
    /// Returns an error when chart discovery, source loading, parsing, or
    /// structural analysis fails.
    pub fn analysis(&self) -> EngineResult<Analysis> {
        Ok(self.prepared()?.analysis.clone())
    }

    /// Return typed schema-lowering evidence derived from the guarded contract.
    ///
    /// # Errors
    ///
    /// Returns an error when preparing or finalizing chart analysis fails.
    pub fn contract_schema_signals(&self) -> EngineResult<ContractSchemaSignals> {
        Ok(self.finalized_contract()?.schema_signals().clone())
    }

    /// Return the stable versioned contract export document.
    ///
    /// # Errors
    ///
    /// Returns an error when preparing or finalizing chart analysis fails.
    pub fn contract_document(&self) -> EngineResult<ContractDocument> {
        Ok(self.finalized_contract()?.document())
    }

    /// Return the provider-resolved contract schema prior to optional
    /// required-inference and final output-pipeline transforms.
    ///
    /// This query exposes the stage boundary the architecture document calls
    /// `resolved_contract(policy)`: structural contract facts have already
    /// been resolved against providers, but the later heuristic
    /// `--infer-required` mutation has not yet run.
    ///
    /// # Errors
    ///
    /// Returns an error when chart analysis, values composition, or provider
    /// schema resolution fails.
    pub fn resolved_contract(&self) -> EngineResult<ResolvedContract> {
        Ok((*self.resolved()?).clone())
    }

    /// Return the memoized generated values schema: the resolved contract
    /// schema plus the optional `--infer-required` post-pass.
    ///
    /// # Errors
    ///
    /// Returns an error when resolving the contract or preparing chart values fails.
    #[tracing::instrument(skip_all)]
    pub fn generated_schema(&self) -> EngineResult<GeneratedSchema> {
        Ok((*self
            .generated_schema
            .get_or_try_init(&self.initializing, || {
                let resolved = self.resolved()?;
                let mut schema = resolved.schema.clone();
                self.infer_required(&mut schema)?;
                Ok(GeneratedSchema {
                    schema,
                    emission_report: resolved.emission_report.clone(),
                    definition_origins: resolved.definition_origins.clone(),
                })
            })?)
        .clone())
    }

    /// Return a generated values schema under an explicit `emission` policy,
    /// reusing this session's memoized chart analysis and finalized contract.
    ///
    /// # Errors
    ///
    /// Returns an error when chart analysis, contract finalization, emission
    /// policy resolution, or schema generation fails.
    #[tracing::instrument(skip_all)]
    pub fn generated_schema_for(
        &self,
        emission: crate::generation::EmissionSelection,
    ) -> EngineResult<GeneratedSchema> {
        let policy = emission.resolve()?;
        let prepared = self.prepared()?;
        let finalized_contract = self.finalized_contract()?;
        let mut provider_options = self.opts.provider.clone();
        provider_options.local_schema_universe = prepared.analysis.local_schemas.clone();
        let provider = provider_builder::build_provider(&provider_options, Some(&self.diagnostics));

        let mut generated = generate_values_schema_with_report(
            ValuesSchemaInput::new(finalized_contract.schema_signals(), &provider)
                .with_values_documents(&prepared.values_documents)
                .with_shadowed_input_paths(&prepared.shadowed_input_paths)
                .with_values_descriptions(&prepared.values_descriptions)
                .with_emission_policy(policy.policy())
                .with_authoring_policy(self.opts.authoring),
        );
        self.infer_required(&mut generated.schema)?;
        Ok(GeneratedSchema {
            schema: generated.schema,
            emission_report: generated.emission_report,
            definition_origins: generated.definition_origins,
        })
    }

    /// Returns the generated values schema and releases the session's analysis caches.
    ///
    /// Reuses a cached generated result or moves the resolved schema through
    /// optional required inference.
    ///
    /// # Errors
    ///
    /// Returns an error when resolving the contract or preparing chart values fails.
    #[tracing::instrument(skip_all)]
    pub fn into_generated_schema(mut self) -> EngineResult<GeneratedSchema> {
        self.take_generated_schema()
    }

    fn take_generated_schema(&mut self) -> EngineResult<GeneratedSchema> {
        if let Some(generated) = self.generated_schema.take() {
            drop(self.resolved_contract.take());
            drop(self.finalized_contract.take());
            drop(self.prepared.take());
            return Ok(Arc::unwrap_or_clone(generated));
        }
        if let Some(resolved) = self.resolved_contract.take() {
            let ResolvedContract {
                mut schema,
                emission_report,
                definition_origins,
                generation_decisions: _,
            } = Arc::unwrap_or_clone(resolved);
            self.infer_required(&mut schema)?;
            drop(self.finalized_contract.take());
            drop(self.prepared.take());
            return Ok(GeneratedSchema {
                schema,
                emission_report,
                definition_origins,
            });
        }
        let inputs = self.take_generation_inputs()?;
        let mut provider_options = self.opts.provider.clone();
        provider_options.local_schema_universe = inputs.local_schemas;
        let provider = provider_builder::build_provider(&provider_options, Some(&self.diagnostics));
        let mut generated = generate_values_schema_with_report(
            ValuesSchemaInput::new(&inputs.schema_signals, &provider)
                .with_values_documents(&inputs.values_documents)
                .with_shadowed_input_paths(&inputs.shadowed_input_paths)
                .with_values_descriptions(&inputs.values_descriptions)
                .with_emission_policy(self.resolved_emission_policy()?.policy())
                .with_authoring_policy(self.opts.authoring),
        );
        if self.opts.infer_required {
            helm_schema_gen::required_inference::apply_required_inference(
                &mut generated.schema,
                inputs.schema_signals.schema_evidence_by_value_path(),
                &inputs.explicit_value_paths,
            );
        }
        Ok(GeneratedSchema {
            schema: generated.schema,
            emission_report: generated.emission_report,
            definition_origins: generated.definition_origins,
        })
    }

    fn take_generation_inputs(&mut self) -> EngineResult<TakenGenerationInputs> {
        let cached_finalized = self.finalized_contract.take();
        let owned_prepared = match self.prepared.take() {
            Some(prepared) => Arc::unwrap_or_clone(prepared),
            None => PreparedSession::from_generate_options(&self.opts)?,
        };
        let PreparedSession {
            analysis:
                Analysis {
                    contract,
                    local_schemas,
                },
            values_documents,
            shadowed_input_paths,
            explicit_value_paths,
            values_descriptions,
        } = owned_prepared;
        let schema_signals = if let Some(finalized) = cached_finalized {
            Arc::unwrap_or_clone(finalized).into_schema_signals()
        } else {
            let finalized = contract.finalize();
            emit_input_channel_diagnostics(finalized.schema_signals(), &self.diagnostics);
            finalized.into_schema_signals()
        };
        Ok(TakenGenerationInputs {
            schema_signals,
            local_schemas,
            values_documents,
            shadowed_input_paths,
            explicit_value_paths,
            values_descriptions,
        })
    }

    fn infer_required(&self, schema: &mut Value) -> EngineResult<()> {
        if self.opts.infer_required {
            helm_schema_gen::required_inference::apply_required_inference(
                schema,
                self.finalized_contract()?
                    .schema_signals()
                    .schema_evidence_by_value_path(),
                &self.prepared()?.explicit_value_paths,
            );
        }
        Ok(())
    }

    /// Emit the final JSON Schema document through the output pipeline.
    ///
    /// This is the session-level counterpart to the CLI's final output stage:
    /// it starts from the memoized generated schema, applies override/policy
    /// inputs, resolves reference mode, and returns the final document callers
    /// would write to disk.
    ///
    /// # Errors
    ///
    /// Returns an error when generated-schema preparation, override merging,
    /// or reference processing fails.
    pub fn emit(&self, request: EmitRequest) -> EngineResult<Value> {
        let generated = self.generated_schema()?;
        apply_generated_output(
            generated,
            PreparedEmitRequest::empty(request),
            Path::new(self.opts.chart_source.logical_path()),
            self.final_output_policy()?,
        )
    }

    /// Emits the final document and releases the session before output transforms.
    ///
    /// # Errors
    ///
    /// Returns an error when generated-schema preparation or reference processing fails.
    pub fn into_emit(mut self, request: EmitRequest) -> EngineResult<Value> {
        let generated = self.take_generated_schema()?;
        self.into_output(generated, PreparedEmitRequest::empty(request))
    }

    /// Load policy inputs from override paths, then emit the final document.
    ///
    /// # Errors
    ///
    /// Returns an error when an override cannot be loaded or prepared, or
    /// when final output transforms fail.
    pub fn emit_with_policy_paths(
        &self,
        override_paths: &[PathBuf],
        policy_input_options: PolicyInputOptions,
        request: EmitRequest,
    ) -> EngineResult<Value> {
        let (generated, prepared) =
            prepare_policy_output(override_paths, &policy_input_options, request, || {
                self.generated_schema()
            })?;
        apply_generated_output(
            generated,
            prepared,
            Path::new(self.opts.chart_source.logical_path()),
            self.final_output_policy()?,
        )
    }

    /// Loads override paths and releases the session before emitting the final document.
    ///
    /// # Errors
    ///
    /// Returns an error when an override cannot be loaded or prepared, when generation
    /// fails, or when final output transforms fail.
    pub fn into_emit_with_policy_paths(
        mut self,
        override_paths: &[PathBuf],
        policy_input_options: PolicyInputOptions,
        request: EmitRequest,
    ) -> EngineResult<Value> {
        let (generated, prepared) =
            prepare_policy_output(override_paths, &policy_input_options, request, || {
                self.take_generated_schema()
            })?;
        self.into_output(generated, prepared)
    }

    fn into_output(
        self,
        generated: GeneratedSchema,
        prepared: PreparedEmitRequest,
    ) -> EngineResult<Value> {
        let policy = self.final_output_policy()?;
        let chart_dir = self.opts.chart_source.logical_path().to_owned();
        drop(self);
        apply_generated_output(generated, prepared, Path::new(&chart_dir), policy)
    }

    /// Explain one values path using the current contract and chart
    /// evidence, and the decisions the memoized schema generation took for it.
    ///
    /// # Errors
    ///
    /// Returns an error when chart analysis, contract finalization, or schema
    /// generation fails.
    pub fn explain(&self, path: &str) -> EngineResult<ValuePathExplanation> {
        let normalized_path = normalize_values_path(path);
        let finalized_contract = self.finalized_contract()?;
        let uses = finalized_contract.uses();
        let schema_signals = finalized_contract.schema_signals();
        let normalized_values_path = helm_schema_core::ValuesPath::parse(&normalized_path);
        let evidence = schema_signals.evidence_for(&normalized_values_path);

        let exact_uses = uses
            .iter()
            .filter(|use_| use_.source_expr == normalized_values_path)
            .cloned()
            .collect();
        let descendant_uses = uses
            .iter()
            .filter(|use_| use_.source_expr.is_descendant_of(&normalized_values_path))
            .cloned()
            .collect();
        let value_path_facts = evidence.map(|evidence| evidence.facts);
        let guard_predicates = evidence
            .map(|evidence| evidence.guard_predicates.clone())
            .unwrap_or_default();
        let metadata_fields = evidence
            .map(|evidence| evidence.metadata_field_kinds.iter().copied().collect())
            .unwrap_or_default();
        let type_hints: Vec<serde_json::Value> = evidence
            .map(|evidence| {
                let schema_types = &evidence.type_hints;
                schema_types
                    .iter()
                    .map(|schema_type| serde_json::json!({ "type": schema_type }))
                    .collect()
            })
            .unwrap_or_default();
        let has_default_fallback =
            evidence.is_some_and(|evidence| evidence.requiredness.has_default_fallback);
        let generation = self
            .resolved()?
            .generation_decisions
            .path(&normalized_values_path)
            .cloned();

        Ok(ValuePathExplanation {
            path: normalized_path,
            exact_uses,
            descendant_uses,
            value_path_facts,
            guard_predicates,
            metadata_fields,
            type_hints,
            has_default_fallback,
            generation,
        })
    }

    /// Render the generation decisions for one values path as a versioned
    /// report scoped to generation decisions.
    ///
    /// A path generation never reached yields a report with status
    /// `not_observed`.
    ///
    /// # Errors
    ///
    /// Returns an error when chart analysis, contract finalization, or schema
    /// generation fails, or when the report cannot be serialized.
    pub fn explain_generation(&self, path: &str, format: ExplainFormat) -> EngineResult<String> {
        let path = helm_schema_core::ValuesPath::parse(&normalize_values_path(path));
        let finalized_contract = self.finalized_contract()?;
        let resolved = self.resolved()?;
        Ok(crate::explain::generation_report(
            &path,
            resolved.generation_decisions.path(&path),
            finalized_contract.schema_signals().evidence_for(&path),
            format,
        )?)
    }

    #[tracing::instrument(skip_all)]
    fn prepared(&self) -> EngineResult<Arc<PreparedSession>> {
        self.prepared.get_or_try_init(&self.initializing, || {
            PreparedSession::from_generate_options(&self.opts)
        })
    }

    #[tracing::instrument(skip_all)]
    fn finalized_contract(&self) -> EngineResult<Arc<FinalizedContract>> {
        self.finalized_contract
            .get_or_try_init(&self.initializing, || {
                let prepared = self.prepared()?;
                let finalized = prepared.analysis.contract.clone().finalize();
                emit_input_channel_diagnostics(finalized.schema_signals(), &self.diagnostics);
                Ok(finalized)
            })
    }

    #[tracing::instrument(skip_all)]
    fn resolved(&self) -> EngineResult<Arc<ResolvedContract>> {
        self.resolved_contract
            .get_or_try_init(&self.initializing, || {
                let prepared = self.prepared()?;
                let finalized_contract = self.finalized_contract()?;
                let mut provider_options = self.opts.provider.clone();
                provider_options.local_schema_universe = prepared.analysis.local_schemas.clone();
                let provider =
                    provider_builder::build_provider(&provider_options, Some(&self.diagnostics));

                let generated = generate_values_schema_with_report(
                    ValuesSchemaInput::new(finalized_contract.schema_signals(), &provider)
                        .with_values_documents(&prepared.values_documents)
                        .with_shadowed_input_paths(&prepared.shadowed_input_paths)
                        .with_values_descriptions(&prepared.values_descriptions)
                        .with_emission_policy(self.resolved_emission_policy()?.policy())
                        .with_authoring_policy(self.opts.authoring),
                );

                Ok(ResolvedContract {
                    schema: generated.schema,
                    emission_report: generated.emission_report,
                    definition_origins: generated.definition_origins,
                    generation_decisions: generated.generation_decisions,
                })
            })
    }

    fn resolved_emission_policy(&self) -> EngineResult<helm_schema_gen::ResolvedEmissionPolicy> {
        Ok(*self
            .resolved_emission_policy
            .get_or_try_init(&self.initializing, || Ok(self.opts.emission.resolve()?))?)
    }

    fn final_output_policy(&self) -> EngineResult<FinalOutputPolicy> {
        Ok(FinalOutputPolicy::new(
            self.resolved_emission_policy()?,
            self.opts.infer_required,
            self.opts.authoring,
        ))
    }

    #[cfg(all(feature = "bench-support", test))]
    pub(crate) fn benchmark_emission_policies(
        &self,
        policies: &[helm_schema_gen::bench_support::BenchmarkPolicy],
        runs: std::num::NonZeroUsize,
    ) -> EngineResult<helm_schema_gen::bench_support::MultiPolicyBenchmark> {
        let prepared = self.prepared()?;
        let finalized_contract = self.finalized_contract()?;
        let mut provider_options = self.opts.provider.clone();
        provider_options.local_schema_universe = prepared.analysis.local_schemas.clone();
        let provider = provider_builder::build_provider(&provider_options, Some(&self.diagnostics));
        let input = ValuesSchemaInput::new(finalized_contract.schema_signals(), &provider)
            .with_values_documents(&prepared.values_documents)
            .with_shadowed_input_paths(&prepared.shadowed_input_paths)
            .with_values_descriptions(&prepared.values_descriptions)
            .with_authoring_policy(self.opts.authoring);
        Ok(helm_schema_gen::bench_support::benchmark_policies(
            &input, policies, runs,
        ))
    }
}

fn prepare_policy_output(
    override_paths: &[PathBuf],
    options: &PolicyInputOptions,
    request: EmitRequest,
    generate: impl FnOnce() -> EngineResult<GeneratedSchema>,
) -> EngineResult<(GeneratedSchema, PreparedEmitRequest)> {
    let loaded = load_emit_request(override_paths, options, request)?;
    let generated = generate()?;
    let prepared = prepare_emit_request(loaded, options, &generated.schema)?;
    Ok((generated, prepared))
}

fn apply_generated_output(
    generated: GeneratedSchema,
    prepared: PreparedEmitRequest,
    chart_dir: &Path,
    policy: FinalOutputPolicy,
) -> EngineResult<Value> {
    apply_schema_output_pipeline(
        generated.schema,
        &generated.definition_origins,
        prepared,
        chart_dir,
        policy,
    )
}

pub(crate) fn emit_input_channel_diagnostics(
    signals: &ContractSchemaSignals,
    diagnostics: &DiagnosticSink,
) {
    for (value_path, evidence) in signals.schema_evidence_by_value_path() {
        let base_is_ambiguous = evidence.facts.is_direct_ranged_source
            && !evidence.facts.has_destructured_range_use
            && !evidence.facts.has_json_decoded_range_use;
        let guarded_is_ambiguous = evidence.conditional_overlays.iter().any(|overlay| {
            overlay.evidence.facts.is_direct_ranged_source
                && !overlay.evidence.facts.has_destructured_range_use
                && !overlay.evidence.facts.has_json_decoded_range_use
        });
        if base_is_ambiguous || guarded_is_ambiguous {
            diagnostics.push(Diagnostic::InputChannelNumericRangeAmbiguity {
                value_path: value_path.encode(),
            });
        }
    }
}

fn normalize_values_path(path: &str) -> String {
    let path = path.trim();
    if let Some(stripped) = path.strip_prefix(".Values.") {
        stripped.to_string()
    } else if path == ".Values" {
        String::new()
    } else {
        path.to_string()
    }
}

/// The normalized numeric core of the primary configured Kubernetes
/// version (`v1.29.0-standalone-strict` → `1.29.0`): the value
/// `.Capabilities.KubeVersion` conditions evaluate against under this
/// run's provider policy. `None` when no version is configured — the
/// capabilities lanes then abstain instead of guessing a cluster.
fn primary_kubernetes_version(opts: &GenerateOptions) -> Option<String> {
    let token = opts.provider.k8s_versions.first()?;
    let token = token.trim().strip_prefix('v').unwrap_or(token.trim());
    let core: String = token
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    let parts: Vec<&str> = core.split('.').collect();
    if parts.is_empty()
        || parts.len() > 3
        || parts
            .iter()
            .any(|part| part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return None;
    }
    Some(core)
}

#[cfg(test)]
#[path = "tests/session_owned.rs"]
mod tests;

#[cfg(test)]
#[path = "tests/loader_lint.rs"]
mod loader_lint;
