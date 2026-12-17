use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use helm_schema_core::{ContractSchemaSignals, GuardConjunction, Predicate};
use helm_schema_json_schema_minify::DefinitionOrigin;
use serde_json::Value;
use serde_yaml::Value as YamlValue;

use crate::base_schema::{BaseOwner, ConditionalTargetIndex, classify_base};
use crate::condition_encoding::{
    HELM_TRUTHY_DEFINITION_NAME, helm_truthy_definition_schema, value_references_helm_truthy,
};
use crate::emission_policy::{EmissionClass, EmissionPolicy};
use crate::emission_report::{EmissionReport, FactRecord, InsertionAbstentionCounts};
use crate::generation_decisions::{
    BaseOwnerDecision, ChannelDisposition, DropReason, GenerationDecisions,
};
use crate::overlay_lowering::{
    ConditionalHostPreparation, LoweredConjunct, append_selected_constraints,
    append_terminal_clauses, collect_conditional_schemas, prepare_conditional_hosts,
};
use crate::path_resolver::{PathSchemaResolver, ResolvedPathSchema};
use crate::provider_definitions::{
    extract_provider_definitions, extract_repeated_provider_payloads, insert_definitions_into_root,
    prune_unreachable_provider_definitions,
};
use crate::schema_tree::{SchemaDocument, draft07_root_document};
use crate::uncoalesced_root::UncoalescedRootGate;
use crate::values_yaml::{known_json_projection, unknown_paths};
use crate::{AuthoringPolicy, ValuesSchemaInput};

pub(crate) struct LoweredEmissionPlan<'signals> {
    predicate_memo: helm_schema_core::PredicateMemo,
    contract_schema_signals: &'signals ContractSchemaSignals,
    documents: RootValuesDocuments,
    values_descriptions: BTreeMap<String, String>,
    projection: ProjectionInputs,
    provider_terminal_clauses: Vec<GuardConjunction>,
    support: EmissionSupportPlan,
    insertion_abstentions: InsertionAbstentionCounts,
    decisions: GenerationDecisions,
    authoring_policy: AuthoringPolicy,
}

#[derive(Default)]
struct ProjectionInputs {
    resolved_paths: Vec<ResolvedPathSchema>,
    conditional_schemas: Vec<LoweredConjunct>,
}

#[derive(Clone)]
pub(crate) struct RootValuesDocuments {
    pub(super) composed: YamlValue,
    /// The composed defaults with every subchart enabled, before
    /// render-time default merges, as JSON with null-valued keys deleted
    /// the way Helm's coalescing leaves them. Not Helm's defaults-only
    /// coalesce: a subchart a condition disables still contributes, which
    /// is the document the lint gate needs, since an override can enable it.
    coalesced_defaults: Value,
    /// The `helm lint` template-rule defaults (`CoalesceValues` run twice after
    /// `ProcessDependencies` copies dependency defaults with `MergeValues`),
    /// which preserves nested `null` defaults inside dependency tables while
    /// deleting top-level nulls at the root and at each dependency root. `None`
    /// when identical to `coalesced_defaults`.
    coalesced_lint_defaults: Option<Value>,
    /// The root `values.yaml` as written, when the caller supplied it.
    uncoalesced_root: Option<Value>,
    /// Members of either lint document whose collision winners differ.
    lint_unknown: BTreeSet<Vec<String>>,
    input_defaults: YamlValue,
    pub(super) runtime_defaults: YamlValue,
    pub(super) dependency_refill: YamlValue,
    guarded: Vec<GuardedRootValuesDocuments>,
}

#[derive(Clone)]
struct GuardedRootValuesDocuments {
    guards: Vec<helm_schema_core::ConditionalGuard>,
    activation: Predicate,
    composed: YamlValue,
    runtime_defaults: YamlValue,
    dependency_refill: YamlValue,
}

pub(crate) enum GuardedDefaultsSelection {
    Selected(Option<usize>),
    Unresolved,
}

impl RootValuesDocuments {
    fn prepare(
        input: &ValuesSchemaInput<'_>,
        dependency_roots: &BTreeSet<Vec<String>>,
        predicate_memo: &helm_schema_core::PredicateMemo,
    ) -> Self {
        let contract_schema_signals = input.contract_schema_signals;
        let values = input.values_documents;
        let mut composed = values.map_or(YamlValue::Null, |docs| docs.composed.clone());
        // Taken before render-time default merges: Helm validates, and
        // `helm lint` compares against, the coalesced values alone.
        let composed_json = known_json_projection(&composed).unwrap_or_default();
        let coalesced_lint_defaults =
            build_coalesced_lint_defaults(&composed_json, dependency_roots);
        let mut coalesced_defaults = composed_json;
        drop_null_members(&mut coalesced_defaults);
        crate::values_yaml::apply_values_default_sources(
            &mut composed,
            contract_schema_signals.values_default_sources(),
        );
        let mut input_defaults = composed.clone();
        crate::values_yaml::remove_values_paths(
            &mut input_defaults,
            input.shadowed_input_paths.unwrap_or(&BTreeSet::new()),
        );
        // A schema validates the COALESCED document, in which every chart's
        // and every subchart's declared defaults have already been applied.
        // A key missing from it was therefore null-deleted, and helm's
        // coalescing carries that deletion through the subchart stage too
        // (verified against helm v4.2.3: `--set kid.grp=null` renders
        // `kid: {flag: true, global: {}}` and aborts on `.Values.grp.enabled`
        // whether the parent, the subchart, or both declared `grp`). Nothing
        // a chart DECLARES can refill such a key; only a render-time merge
        // inside the templates (`set $ "Values" (mustMergeOverwrite defaults
        // .Values)`) can, and those are exactly the `ValuesDefaultSource`
        // facts. So this document starts empty and holds only them.
        let mut runtime_defaults = YamlValue::Null;
        crate::values_yaml::copy_values_default_sources(
            &mut runtime_defaults,
            &composed,
            contract_schema_signals.values_default_sources(),
        );
        let mut dependency_refill =
            values.map_or(YamlValue::Null, |docs| docs.dependency_refill.clone());
        crate::values_yaml::copy_values_default_sources(
            &mut dependency_refill,
            &composed,
            contract_schema_signals.values_default_sources(),
        );
        let guarded = prepare_guarded_values_documents(
            contract_schema_signals,
            &composed,
            &runtime_defaults,
            &dependency_refill,
            predicate_memo,
        );
        // Unknown members stay local: the lint gate judges every constraint that does not
        // examine one of them against the known part of each document.
        let uncoalesced = values.and_then(|docs| docs.uncoalesced_root.as_ref());
        let mut lint_unknown = BTreeSet::new();
        for document in uncoalesced.into_iter().chain([&composed]) {
            unknown_paths(document, &mut Vec::new(), &mut lint_unknown);
        }
        let uncoalesced_root = uncoalesced.and_then(known_json_projection);
        Self {
            composed,
            coalesced_defaults,
            coalesced_lint_defaults,
            uncoalesced_root,
            lint_unknown,
            input_defaults,
            runtime_defaults,
            dependency_refill,
            guarded,
        }
    }

    pub(crate) fn guarded_activations(
        &self,
    ) -> Vec<crate::requirement_activation::GuardedActivation> {
        self.guarded
            .iter()
            .map(
                |documents| crate::requirement_activation::GuardedActivation {
                    predicate: documents.activation.clone(),
                    guard_count: documents.guards.len(),
                },
            )
            .collect()
    }

    pub(crate) fn selected_guarded_defaults(
        &self,
        active: &BTreeSet<usize>,
        unknown: &BTreeSet<usize>,
    ) -> GuardedDefaultsSelection {
        let rank = |index: usize| {
            self.guarded
                .get(index)
                .map(|entry| (entry.guards.len(), index))
        };
        let best_active = active.iter().copied().max_by_key(|index| rank(*index));
        let best_unknown = unknown.iter().copied().max_by_key(|index| rank(*index));
        if best_unknown.and_then(rank) > best_active.and_then(rank) {
            return GuardedDefaultsSelection::Unresolved;
        }
        GuardedDefaultsSelection::Selected(best_active)
    }

    pub(crate) fn guarded_source_index(
        &self,
        guards: &[helm_schema_core::ConditionalGuard],
    ) -> Option<usize> {
        self.guarded
            .iter()
            .position(|documents| documents.guards == guards)
    }

    #[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn condition_context<'a, 'guard>(
        &'a self,
        guards: impl IntoIterator<Item = &'guard helm_schema_core::ConditionalGuard>,
        dependency_roots: &'a BTreeSet<Vec<String>>,
        predicate_memo: &helm_schema_core::PredicateMemo,
    ) -> (
        Option<usize>,
        &'a YamlValue,
        crate::condition_encoding::AbsenceDefaults<'a>,
    ) {
        let guarded = self.guarded_context_index(
            || {
                helm_schema_core::Predicate::all(
                    guards
                        .into_iter()
                        .map(helm_schema_core::ConditionalGuard::predicate)
                        .collect(),
                )
            },
            predicate_memo,
        );
        self.condition_context_at(guarded, dependency_roots)
    }

    pub(crate) fn guarded_context_index(
        &self,
        predicate: impl FnOnce() -> Predicate,
        predicate_memo: &helm_schema_core::PredicateMemo,
    ) -> Option<usize> {
        let predicate = std::cell::LazyCell::new(predicate);
        self.guarded
            .iter()
            .enumerate()
            .filter(|(_, documents)| {
                predicate_memo.exactly_implies(&predicate, &documents.activation)
            })
            .max_by_key(|(_, documents)| documents.guards.len())
            .map(|(index, _)| index)
    }

    pub(crate) fn condition_context_at<'a>(
        &'a self,
        index: Option<usize>,
        dependency_roots: &'a BTreeSet<Vec<String>>,
    ) -> (
        Option<usize>,
        &'a YamlValue,
        crate::condition_encoding::AbsenceDefaults<'a>,
    ) {
        let guarded = self.guarded.get(index.unwrap_or(usize::MAX));
        let (values_document, composed, runtime_defaults, dependency_refill) = guarded.map_or(
            (
                None,
                &self.composed,
                &self.runtime_defaults,
                &self.dependency_refill,
            ),
            |documents| {
                (
                    index,
                    &documents.composed,
                    &documents.runtime_defaults,
                    &documents.dependency_refill,
                )
            },
        );
        (
            values_document,
            composed,
            crate::condition_encoding::AbsenceDefaults {
                runtime_defaults,
                dependency_refill,
                dependency_roots,
            },
        )
    }
}

#[tracing::instrument(skip_all)]
fn prepare_guarded_values_documents(
    signals: &ContractSchemaSignals,
    composed: &YamlValue,
    runtime_defaults: &YamlValue,
    dependency_refill: &YamlValue,
    predicate_memo: &helm_schema_core::PredicateMemo,
) -> Vec<GuardedRootValuesDocuments> {
    let guarded_sources = signals
        .guarded_values_default_sources()
        .iter()
        .map(|fact| (fact.outer_guards.clone(), fact.source.clone()))
        .collect::<Vec<_>>();
    guarded_sources
        .iter()
        .map(|(branch_guards, _)| branch_guards)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|branch_guards| {
            let branch_predicate = helm_schema_core::Predicate::all(
                branch_guards
                    .iter()
                    .map(helm_schema_core::ConditionalGuard::predicate)
                    .collect(),
            );
            let sources = guarded_sources
                .iter()
                .filter(|(source_guards, _)| {
                    predicate_memo.exactly_implies(
                        &branch_predicate,
                        &helm_schema_core::Predicate::all(
                            source_guards
                                .iter()
                                .map(helm_schema_core::ConditionalGuard::predicate)
                                .collect(),
                        ),
                    )
                })
                .map(|(_, source)| source.clone())
                .collect::<BTreeSet<_>>();
            let mut branch_composed = composed.clone();
            crate::values_yaml::apply_values_default_sources(&mut branch_composed, &sources);
            let mut branch_runtime_defaults = runtime_defaults.clone();
            crate::values_yaml::copy_values_default_sources(
                &mut branch_runtime_defaults,
                &branch_composed,
                &sources,
            );
            let mut branch_dependency_refill = dependency_refill.clone();
            crate::values_yaml::copy_values_default_sources(
                &mut branch_dependency_refill,
                &branch_composed,
                &sources,
            );
            GuardedRootValuesDocuments {
                guards: branch_guards.clone(),
                activation: branch_predicate,
                composed: branch_composed,
                runtime_defaults: branch_runtime_defaults,
                dependency_refill: branch_dependency_refill,
            }
        })
        .collect()
}

struct EmissionSupportPlan {
    conditional_targets: ConditionalTargetIndex,
    owning_paths: BTreeSet<Vec<String>>,
    preserving_paths: BTreeSet<Vec<String>>,
    accepted_values_root_paths: Vec<Vec<String>>,
    /// Every dependency instance's values root; with the analyzed chart's
    /// empty root, the chart values roots.
    dependency_roots: BTreeSet<Vec<String>>,
    default_fill_skip_paths: BTreeSet<Vec<String>>,
    conditional_hosts: ConditionalHostPreparation,
}

#[derive(Clone)]
pub(crate) struct ProjectedTree {
    pub(crate) document: SchemaDocument,
    pub(crate) emission_report: EmissionReport,
    /// The base owner materialized for each resolved path.
    pub(crate) base_owners: BTreeMap<helm_schema_core::ValuesPath, BaseOwnerDecision>,
    provider_definitions: BTreeMap<String, Value>,
    condition_definitions: BTreeMap<String, Value>,
    /// Content origins of the private provider-definition handles.
    definition_origins: BTreeMap<String, Vec<DefinitionOrigin>>,
}

#[derive(Clone)]
pub(crate) struct MaterializedTree {
    pub(crate) schema: Value,
    pub(crate) emission_report: EmissionReport,
    provider_definitions: BTreeMap<String, Value>,
    condition_definitions: BTreeMap<String, Value>,
    definition_origins: BTreeMap<String, Vec<DefinitionOrigin>>,
}

pub(crate) struct CompletedGeneratedSchema {
    pub(crate) schema: Value,
    pub(crate) emission_report: EmissionReport,
    pub(crate) definition_origins: BTreeMap<String, Vec<DefinitionOrigin>>,
}

impl<'signals> LoweredEmissionPlan<'signals> {
    #[tracing::instrument(skip_all)]
    pub(crate) fn build(input: &ValuesSchemaInput<'signals>) -> Self {
        let predicate_memo = helm_schema_core::PredicateMemo::new();
        let contract_schema_signals = input.contract_schema_signals;
        let dependency_roots = dependency_values_roots(contract_schema_signals);
        let documents = RootValuesDocuments::prepare(input, &dependency_roots, &predicate_memo);
        let provider_resolutions = crate::provider_resolution::ProviderSchemaResolutions::resolve(
            contract_schema_signals,
            input.provider,
        );
        let mut decisions = GenerationDecisions::default();
        let helm_global_namespaces = helm_global_namespaces(&dependency_roots);
        let resolved_paths = PathSchemaResolver::new(
            contract_schema_signals,
            &documents.input_defaults,
            &documents.runtime_defaults,
            &helm_global_namespaces,
            input.authoring_policy.declared_types,
            &provider_resolutions,
        )
        .resolve_all(&mut decisions);
        let (conditional_schemas, insertion_abstentions) = collect_conditional_schemas(
            &resolved_paths,
            contract_schema_signals,
            &documents,
            input
                .values_documents
                .and_then(|values| values.uncoalesced_root.as_ref()),
            &provider_resolutions,
            input.authoring_policy.declared_types,
            &mut decisions,
        );
        let support = EmissionSupportPlan::build(
            contract_schema_signals,
            &resolved_paths,
            &conditional_schemas,
            dependency_roots,
            &decisions,
        );

        let mut provider_terminal_clauses = provider_resolutions
            .unavailable_resources
            .into_iter()
            .map(GuardConjunction::from)
            .collect::<Vec<_>>();
        for guards in &mut provider_terminal_clauses {
            guards.canonicalize();
        }

        Self {
            predicate_memo,
            contract_schema_signals,
            documents,
            values_descriptions: input.values_descriptions.cloned().unwrap_or_default(),
            projection: ProjectionInputs {
                resolved_paths,
                conditional_schemas,
            },
            provider_terminal_clauses,
            support,
            insertion_abstentions,
            decisions,
            authoring_policy: input.authoring_policy,
        }
    }

    /// The plan's decisions completed by the base owners one projection
    /// materialized.
    pub(crate) fn into_generation_decisions(
        self,
        base_owners: BTreeMap<helm_schema_core::ValuesPath, BaseOwnerDecision>,
    ) -> GenerationDecisions {
        let mut decisions = self.decisions;
        for (path, base_owner) in base_owners {
            decisions.path_mut(&path).base_owner = Some(base_owner);
        }
        decisions
    }

    #[tracing::instrument(skip_all)]
    pub(crate) fn project_once(&mut self, policy: EmissionPolicy) -> ProjectedTree {
        let ProjectionInputs {
            resolved_paths,
            conditional_schemas,
        } = std::mem::take(&mut self.projection);
        let mut report = EmissionReport::default();
        report.insertion_abstentions = self.insertion_abstentions;
        let selected = ProjectionInputs {
            resolved_paths,
            conditional_schemas: select_conjuncts(
                conditional_schemas.into_iter().map(Cow::Owned),
                policy,
                &mut report,
            ),
        };
        let terminal_clauses = self.select_terminal_clauses(policy, &mut report);
        self.project_inputs(selected, &terminal_clauses, report)
    }

    #[cfg(any(test, feature = "bench-support"))]
    pub(crate) fn project(&self, policy: EmissionPolicy) -> ProjectedTree {
        let mut report = EmissionReport::default();
        report.insertion_abstentions = self.insertion_abstentions;
        let selected = ProjectionInputs {
            resolved_paths: self.projection.resolved_paths.clone(),
            conditional_schemas: select_conjuncts(
                self.projection
                    .conditional_schemas
                    .iter()
                    .map(Cow::Borrowed),
                policy,
                &mut report,
            ),
        };
        let terminal_clauses = self.select_terminal_clauses(policy, &mut report);
        self.project_inputs(selected, &terminal_clauses, report)
    }

    fn select_terminal_clauses(
        &self,
        policy: EmissionPolicy,
        report: &mut EmissionReport,
    ) -> Vec<&GuardConjunction> {
        self.contract_schema_signals
            .terminal_clauses()
            .iter()
            .chain(&self.provider_terminal_clauses)
            .filter(|guards| {
                let class = EmissionClass::terminal(guards);
                let selected = policy.selects(&class);
                report.record_fact(FactRecord {
                    class: &class,
                    selected,
                });
                selected
            })
            .collect()
    }

    #[tracing::instrument(skip_all)]
    fn project_inputs(
        &self,
        projection: ProjectionInputs,
        terminal_clauses: &[&GuardConjunction],
        mut emission_report: EmissionReport,
    ) -> ProjectedTree {
        let ProjectionInputs {
            mut resolved_paths,
            conditional_schemas: mut selected_conditionals,
        } = projection;
        // Candidate metadata is consumed only after selection. Projection owns the payloads;
        // repeated benchmark projections clone only selected schema payloads.
        let mut definition_origins = BTreeMap::new();
        let mut provider_definitions = extract_provider_definitions(
            &mut resolved_paths,
            &mut selected_conditionals,
            &self.values_descriptions,
            &mut definition_origins,
        );
        let (mut document, base_document_abstentions, base_owners) = materialize_base_document(
            self.contract_schema_signals,
            &self.documents.input_defaults,
            &resolved_paths,
            &self.support,
            self.authoring_policy,
        );
        emission_report.insertion_abstentions.base_document += base_document_abstentions;
        self.support.conditional_hosts.apply(&mut document);
        let mut uncoalesced_root_gate = UncoalescedRootGate::new(
            self.documents.uncoalesced_root.as_ref(),
            &self.documents.coalesced_defaults,
            &provider_definitions,
        )
        .with_coalesced_lint_defaults(self.documents.coalesced_lint_defaults.as_ref())
        .with_unknown(&self.documents.lint_unknown);
        uncoalesced_root_gate.reserve_condition_names(&document.clone().into_value());
        for conditional in &selected_conditionals {
            uncoalesced_root_gate.reserve_condition_names(&conditional.schema.clone().into_value());
        }
        append_selected_constraints(
            &mut document,
            selected_conditionals,
            &self.documents,
            &self.support.dependency_roots,
            &mut emission_report,
            &self.predicate_memo,
            &mut uncoalesced_root_gate,
        );
        if !terminal_clauses.is_empty() {
            uncoalesced_root_gate.begin_terminal_conditions();
            append_terminal_clauses(
                &mut document,
                terminal_clauses,
                self.contract_schema_signals,
                &self.documents,
                &self.support.dependency_roots,
                &self.predicate_memo,
                &mut uncoalesced_root_gate,
            );
        }
        uncoalesced_root_gate.compact_condition_junctions(&document);
        let condition_definitions = uncoalesced_root_gate.take_condition_definitions();
        definition_origins.extend(
            condition_definitions
                .keys()
                .cloned()
                .map(|name| (name, Vec::new())),
        );
        emission_report.lint_withdrawals = uncoalesced_root_gate.into_relaxed();
        prune_unreachable_provider_definitions(&document, &mut provider_definitions);

        ProjectedTree {
            document,
            emission_report,
            base_owners,
            provider_definitions,
            condition_definitions,
            definition_origins,
        }
    }

    pub(crate) fn complete(&self, projected: ProjectedTree) -> CompletedGeneratedSchema {
        let projected = self.merge_missing_defaults(projected);
        let projected = self.reserve_helm_global_namespaces(projected);
        let materialized = self.preserve_declared_defaults(projected);
        let materialized = Self::extract_repeated_payloads(materialized);
        let materialized = Self::insert_shared_definitions(materialized);
        let materialized = Self::insert_condition_definitions(materialized);
        let materialized = self.apply_values_descriptions(materialized);
        finish_generated(
            materialized.schema,
            materialized.emission_report,
            materialized.definition_origins,
            self.authoring_policy.root,
        )
    }

    pub(crate) fn merge_missing_defaults(&self, mut projected: ProjectedTree) -> ProjectedTree {
        let _span = tracing::info_span!("merge_missing_defaults").entered();
        projected
            .emission_report
            .canonicalization
            .default_backfill_abstentions += projected
            .document
            .merge_missing_values_yaml_defaults_under_roots(
                &self.documents.input_defaults,
                &self.support.accepted_values_root_paths,
                &self.support.default_fill_skip_paths,
                self.authoring_policy.declared_types,
            );
        projected
    }

    /// Reserves Helm's `global` namespace at every chart values root, after
    /// default backfill so no declared default can re-type it.
    ///
    /// A namespace no contract reaches stays unconstrained. Every evidence
    /// row at or below a namespace is a template use (a direct read, or a
    /// dependency's read projected onto each ancestor namespace Helm merges
    /// into it) or a dependency values-root registration, which carries
    /// Helm's table assertion on an instance aliased `global`. Values-file
    /// seeds never reach a namespace, and `is_referenced_value_path` /
    /// `has_referenced_descendants` are not consulted: seeds and
    /// registrations set both, so they prove no read.
    pub(crate) fn reserve_helm_global_namespaces(
        &self,
        mut projected: ProjectedTree,
    ) -> ProjectedTree {
        let evidence = self.contract_schema_signals.schema_evidence_by_value_path();
        for chart_root in chart_values_roots(&self.support.dependency_roots) {
            let namespace = helm_global_namespace(chart_root);
            let consumed = evidence
                .keys()
                .any(|path| *path == namespace || path.is_descendant_of(&namespace));
            projected
                .document
                .reserve_helm_global_namespace(chart_root, consumed);
        }
        projected
    }

    pub(crate) fn preserve_declared_defaults(&self, projected: ProjectedTree) -> MaterializedTree {
        let ProjectedTree {
            document,
            emission_report,
            base_owners: _,
            provider_definitions,
            condition_definitions,
            definition_origins,
        } = projected;
        let mut schema = document.into_emitted_value();
        if let Some(declared_defaults) = known_json_projection(&self.documents.input_defaults)
            && declared_defaults.is_object()
        {
            let _span = tracing::info_span!("preserve_declared_defaults").entered();
            schema = crate::resolve_policy::preserve_declared_default_with_definitions(
                schema,
                &declared_defaults,
                &condition_definitions,
            );
        }
        MaterializedTree {
            schema,
            emission_report,
            provider_definitions,
            condition_definitions,
            definition_origins,
        }
    }

    pub(crate) fn extract_repeated_payloads(
        mut materialized: MaterializedTree,
    ) -> MaterializedTree {
        {
            let _span = tracing::info_span!("extract_repeated_provider_payloads").entered();
            materialized
                .provider_definitions
                .extend(extract_repeated_provider_payloads(
                    &mut materialized.schema,
                    &mut materialized.definition_origins,
                ));
        }
        materialized
    }

    pub(crate) fn insert_shared_definitions(
        mut materialized: MaterializedTree,
    ) -> MaterializedTree {
        let truthy_span = tracing::info_span!("helm_truthy_scan").entered();
        if value_references_helm_truthy(&materialized.schema)
            || materialized
                .condition_definitions
                .values()
                .any(value_references_helm_truthy)
            || materialized
                .provider_definitions
                .values()
                .any(value_references_helm_truthy)
        {
            materialized.provider_definitions.insert(
                HELM_TRUTHY_DEFINITION_NAME.to_string(),
                helm_truthy_definition_schema(),
            );
        }
        drop(truthy_span);
        let definitions = crate::resolve_policy::scalar_preimage::serialized_definitions(
            std::iter::once(&materialized.schema)
                .chain(materialized.condition_definitions.values())
                .chain(materialized.provider_definitions.values()),
        );
        materialized.provider_definitions.extend(definitions);
        insert_definitions_into_root(
            &mut materialized.schema,
            std::mem::take(&mut materialized.provider_definitions),
        );
        materialized
    }

    pub(crate) fn insert_condition_definitions(
        mut materialized: MaterializedTree,
    ) -> MaterializedTree {
        insert_definitions_into_root(
            &mut materialized.schema,
            std::mem::take(&mut materialized.condition_definitions),
        );
        crate::condition_encoding::compact_large_condition_definitions(
            &mut materialized.schema,
            &mut materialized.definition_origins,
        );
        materialized
    }

    pub(crate) fn apply_values_descriptions(
        &self,
        mut materialized: MaterializedTree,
    ) -> MaterializedTree {
        {
            let _span = tracing::info_span!("apply_values_descriptions").entered();
            crate::schema_tree::apply_values_descriptions(
                &mut materialized.schema,
                &self.values_descriptions,
            );
        }
        materialized
    }

    #[cfg(feature = "bench-support")]
    pub(crate) fn benchmark_retained_candidate_bytes(&self) -> usize {
        fn record_candidate(
            candidate: Option<&crate::provider_schema::ProviderSchemaCandidate>,
            payloads: &mut BTreeSet<String>,
        ) {
            let Some(candidate) = candidate else {
                return;
            };
            payloads.insert(candidate.key().to_string());
            if let Some(definition) = candidate.source_definition_schema() {
                payloads.insert(helm_schema_json_schema_walk::canonical_json_string(
                    definition,
                ));
            }
        }

        let mut payloads = BTreeSet::new();
        for resolved in &self.projection.resolved_paths {
            record_candidate(resolved.provider_schema_candidate.as_ref(), &mut payloads);
        }
        for conjunct in &self.projection.conditional_schemas {
            record_candidate(conjunct.provider_candidate.as_ref(), &mut payloads);
        }
        payloads.iter().map(String::len).sum()
    }
}

#[tracing::instrument(skip_all, fields(conjuncts = conjuncts.len()))]
fn select_conjuncts<'conjunct>(
    conjuncts: impl ExactSizeIterator<Item = Cow<'conjunct, LoweredConjunct>>,
    policy: EmissionPolicy,
    report: &mut EmissionReport,
) -> Vec<LoweredConjunct> {
    debug_assert!(policy.is_valid());
    conjuncts
        .flat_map(requirement_policy_conjuncts)
        .filter_map(|conjunct| {
            let selected = policy.selects(&conjunct.class);
            report.record_fact(FactRecord {
                class: &conjunct.class,
                selected,
            });
            if selected {
                Some(conjunct.into_owned())
            } else {
                None
            }
        })
        .collect()
}

fn requirement_policy_conjuncts(
    conjunct: Cow<'_, LoweredConjunct>,
) -> Vec<Cow<'_, LoweredConjunct>> {
    use crate::emission_policy::GuardScopes;
    use helm_schema_core::{ConditionalGuard, RequirementConditionBuilder};

    let EmissionClass::Conditional {
        guards,
        anchor,
        flavor,
    } = &conjunct.class
    else {
        return vec![conjunct];
    };
    // Any ordinary outer or nested guard makes every proof region conditional.
    if !guards.nested.is_empty()
        || guards.outer.is_empty()
        || guards
            .outer
            .iter()
            .any(|guard| !matches!(guard, ConditionalGuard::Requirement(_)))
    {
        return vec![conjunct];
    }
    let mut graphs = guards.outer.iter().filter_map(|guard| match guard {
        ConditionalGuard::Requirement(graph) => Some(graph),
        _ => None,
    });
    let Some(first) = graphs.next() else {
        return vec![conjunct];
    };
    let graph = if let Some(second) = graphs.next() {
        let mut builder = RequirementConditionBuilder::default();
        let roots = std::iter::once(first)
            .chain(std::iter::once(second))
            .chain(graphs)
            .map(|graph| builder.guard(ConditionalGuard::Requirement(graph.clone())))
            .collect::<Vec<_>>();
        let root = builder.and(roots);
        builder.freeze().root(root, false)
    } else {
        first.clone()
    };
    let Some(partitions) = crate::terminal_conditions::partition_requirement(
        &graph,
        |_, _| true,
        |left, right| *left || *right,
    ) else {
        return vec![conjunct];
    };
    if partitions.len() == 1 && partitions.first().is_some_and(|part| part.context) {
        return vec![conjunct];
    }
    let anchor = anchor.clone();
    let flavor = *flavor;
    let mut source = Some(conjunct);
    let count = partitions.len();
    let mut selected = Vec::with_capacity(count);
    for (index, part) in partitions.into_iter().enumerate() {
        let source = if index + 1 == count {
            source.take()
        } else {
            source.clone()
        };
        let Some(source) = source else {
            continue;
        };
        let mut source = source.into_owned();
        source.class = if part.context {
            EmissionClass::Conditional {
                guards: GuardScopes::new(
                    vec![ConditionalGuard::Requirement(part.condition)],
                    Vec::new(),
                ),
                anchor: anchor.clone(),
                flavor,
            }
        } else {
            EmissionClass::Mandatory
        };
        selected.push(Cow::Owned(source));
    }
    selected
}

impl EmissionSupportPlan {
    fn build(
        contract_schema_signals: &ContractSchemaSignals,
        resolved_paths: &[ResolvedPathSchema],
        conditional_schemas: &[LoweredConjunct],
        dependency_roots: BTreeSet<Vec<String>>,
        decisions: &GenerationDecisions,
    ) -> Self {
        // Keep conditional targets in base classification even when their
        // arms are omitted. A reduced document is the full document minus
        // constraints, not a reclassification of guarded evidence.
        let conditional_targets = ConditionalTargetIndex::from_conditionals(conditional_schemas);
        let no_owning_ancestors = BTreeSet::new();
        let no_preserving_ancestors = BTreeSet::new();
        let owning_paths = resolved_paths
            .iter()
            .filter(|resolved_path| {
                classify_base(
                    resolved_path,
                    &conditional_targets,
                    &no_owning_ancestors,
                    &no_preserving_ancestors,
                )
                .owner
                .owns_descendants()
            })
            .map(|resolved_path| resolved_path.path_segments.clone())
            .collect::<BTreeSet<_>>();
        let preserving_paths = resolved_paths
            .iter()
            .filter(|resolved_path| {
                classify_base(
                    resolved_path,
                    &conditional_targets,
                    &no_owning_ancestors,
                    &no_preserving_ancestors,
                )
                .owner
                .preserves_descendants()
            })
            .map(|resolved_path| resolved_path.path_segments.clone())
            .collect::<BTreeSet<_>>();
        let accepted_values_root_paths = contract_schema_signals
            .schema_evidence_by_value_path()
            .iter()
            .filter(|(_, evidence)| evidence.facts.accepted_values_root_fragment)
            .map(|(path, _)| path.segments().map(tree_segment_spelling).collect())
            .collect::<Vec<_>>();
        // A serialized path's schema is deliberately unconstrained; the
        // declared-default filler keeps the slot without re-typing it,
        // exactly like a conditional target.
        // The filler also honors the resolver's decision to leave control-only inputs untyped.
        let mut default_fill_skip_paths = conditional_targets.guarded_only_paths.clone();
        for resolved_path in resolved_paths {
            let control_only = decisions
                .path(&resolved_path.value_path)
                .and_then(|path| path.base.as_ref())
                .is_some_and(|resolution| {
                    matches!(
                        resolution.effective.declared_default,
                        ChannelDisposition::Dropped {
                            reason: DropReason::ControlOnlyWithoutContract,
                        }
                    )
                });
            if resolved_path.used_as_serialized || control_only {
                default_fill_skip_paths.insert(resolved_path.path_segments.clone());
            }
        }
        for (value_path, evidence) in contract_schema_signals.schema_evidence_by_value_path() {
            if evidence.facts.used_as_yaml_serialized {
                default_fill_skip_paths
                    .insert(value_path.segments().map(tree_segment_spelling).collect());
            }
        }
        // A directly ranged path accepts the runtime iterable domain, which
        // is wider than any declared default; the filler must not re-type it.
        for value_path in contract_schema_signals.direct_ranged_value_paths() {
            default_fill_skip_paths
                .insert(value_path.segments().map(tree_segment_spelling).collect());
        }
        // A member omitted before every provider sink is governed by its own
        // evidence. Refilling its default would restore the removed parent
        // contract.
        for value_path in contract_schema_signals.unconditionally_omitted_value_paths() {
            default_fill_skip_paths
                .insert(value_path.segments().map(tree_segment_spelling).collect());
        }
        // Helm's `global` namespace is reserved without a declared shape.
        for chart_root in chart_values_roots(&dependency_roots) {
            let mut namespace = chart_root.to_vec();
            namespace.push("global".to_string());
            default_fill_skip_paths.insert(namespace);
        }
        let mut support = Self {
            conditional_targets,
            owning_paths,
            preserving_paths,
            accepted_values_root_paths,
            dependency_roots,
            default_fill_skip_paths,
            conditional_hosts: ConditionalHostPreparation::default(),
        };
        support.conditional_hosts = prepare_conditional_hosts(conditional_schemas);
        support
    }
}

fn materialize_base_document(
    contract_schema_signals: &ContractSchemaSignals,
    input_defaults: &YamlValue,
    resolved_paths: &[ResolvedPathSchema],
    support: &EmissionSupportPlan,
    authoring_policy: AuthoringPolicy,
) -> (
    SchemaDocument,
    usize,
    BTreeMap<helm_schema_core::ValuesPath, BaseOwnerDecision>,
) {
    // An opaque rebind cannot name every raw key. Withdraw only the authoring
    // closure before adding actual contracts, which retain their own closures.
    let mut document = SchemaDocument::new_root_object(authoring_policy.root);
    let raw_root = helm_schema_core::ValuesPath::default();
    if authoring_policy.root == crate::RootPolicy::Closed
        && contract_schema_signals
            .opaque_values_root_paths()
            .contains(&raw_root)
    {
        document.open_values_root(&raw_root);
    }
    let mut insertion_abstentions = 0;
    let mut base_owners = BTreeMap::new();
    let base_span = tracing::info_span!("base_path_insertion").entered();
    for resolved_path in resolved_paths {
        let decision = classify_base(
            resolved_path,
            &support.conditional_targets,
            &support.owning_paths,
            &support.preserving_paths,
        );
        base_owners.insert(resolved_path.value_path.clone(), decision);
        let owner = decision.owner;
        let Some(schema) = owner.schema(resolved_path) else {
            continue;
        };
        if owner == BaseOwner::IndependentContract
            && let Some(contract) = &resolved_path.independent_base_contract
        {
            document.conjoin_literal_path_schema(contract.literal_path(), schema);
            continue;
        }
        // A 1-var range admits integer counts under `--set` (ADR 0044), so an empty bare `*`
        // base leaf must not overwrite the parent slot with an array|object-only seed; its
        // executed `Iterable { allow_integer: true }` requirement and any collection-guarded
        // member overlays supply the exact domain.
        if schema.is_empty_slot()
            && resolved_path
                .value_path
                .item_parent()
                .is_some_and(|parent| parent_admits_integer_range(contract_schema_signals, &parent))
        {
            continue;
        }
        let materialized_member_schema = schema.clone();
        if owner.replaces() {
            insertion_abstentions +=
                document.replace_values_path_schema(&resolved_path.value_path, schema);
        } else {
            insertion_abstentions +=
                document.insert_values_path_schema(&resolved_path.value_path, schema);
        }
        let Some((last, parent_segments)) = resolved_path.path_segments.split_last() else {
            continue;
        };
        if last != "*"
            || parent_segments.iter().any(|segment| segment == "*")
            || !contract_schema_signals
                .evidence_for(&resolved_path.value_path)
                .is_some_and(|evidence| evidence.facts.is_direct_ranged_source)
        {
            continue;
        }
        let Some(declared) =
            crate::values_yaml::yaml_value_at_segments(input_defaults, parent_segments)
        else {
            continue;
        };
        document.materialize_declared_member_schema(
            parent_segments,
            declared,
            &materialized_member_schema,
        );
    }
    drop(base_span);
    (document, insertion_abstentions, base_owners)
}

fn parent_admits_integer_range(
    signals: &ContractSchemaSignals,
    parent: &helm_schema_core::ValuesPath,
) -> bool {
    let Some(evidence) = signals.evidence_for(parent) else {
        return false;
    };
    let mut admits_integer = false;
    for implication in &evidence.requirement_implications {
        if !matches!(
            implication.target,
            helm_schema_core::ContractRequirementTarget::Value
        ) {
            continue;
        }
        for requirement in &implication.requirements {
            if let helm_schema_core::FailValueRequirement::Iterable { allow_integer } = requirement
            {
                if *allow_integer {
                    admits_integer = true;
                } else if implication.outer_guards.is_empty() {
                    return false;
                }
            }
        }
    }
    admits_integer
}

/// Every dependency instance's values root, as tree segments.
fn dependency_values_roots(signals: &ContractSchemaSignals) -> BTreeSet<Vec<String>> {
    signals
        .schema_evidence_by_value_path()
        .iter()
        .filter(|(_, evidence)| evidence.facts.accepted_dependency_values_root_fragment)
        .map(|(path, _)| path.segments().map(tree_segment_spelling).collect())
        .collect()
}

/// The analyzed chart's empty root followed by every dependency root.
fn chart_values_roots(dependency_roots: &BTreeSet<Vec<String>>) -> impl Iterator<Item = &[String]> {
    std::iter::once(&[][..]).chain(dependency_roots.iter().map(Vec::as_slice))
}

/// Helm's `global` namespace beneath every chart values root.
fn helm_global_namespaces(
    dependency_roots: &BTreeSet<Vec<String>>,
) -> BTreeSet<helm_schema_core::ValuesPath> {
    chart_values_roots(dependency_roots)
        .map(helm_global_namespace)
        .collect()
}

/// Helm's `global` namespace beneath a chart values root.
fn helm_global_namespace(chart_root: &[String]) -> helm_schema_core::ValuesPath {
    helm_schema_core::ValuesPath::from_segments(
        chart_root
            .iter()
            .cloned()
            .chain(std::iter::once("global".to_string()))
            .map(helm_schema_core::Segment::from),
    )
}

fn tree_segment_spelling(segment: &helm_schema_core::Segment) -> String {
    segment.literal().unwrap_or("*").to_owned()
}

pub(crate) fn finish_generated(
    schema: Value,
    mut emission_report: EmissionReport,
    definition_origins: BTreeMap<String, Vec<DefinitionOrigin>>,
    root_policy: crate::RootPolicy,
) -> CompletedGeneratedSchema {
    emission_report.carriers =
        count_emitted_carriers(&schema, emission_report.carriers.grouping_fan_in);
    CompletedGeneratedSchema {
        schema: draft07_root_document(schema, root_policy),
        emission_report,
        definition_origins,
    }
}

fn count_emitted_carriers(
    schema: &Value,
    grouping_fan_in: usize,
) -> crate::emission_report::CarrierCounts {
    fn visit(
        schema: &Value,
        path_depth: usize,
        counts: &mut crate::emission_report::CarrierCounts,
    ) {
        let Some(object) = schema.as_object() else {
            if let Some(items) = schema.as_array() {
                for item in items {
                    if item.is_object() || item.is_array() {
                        visit(item, path_depth, counts);
                    }
                }
            }
            return;
        };
        if object.len() == 1
            && let Some((key, child)) = object.iter().next()
        {
            if child.is_object() || child.is_array() {
                let child_depth = if matches!(
                    key.as_str(),
                    "properties" | "items" | "additionalProperties"
                ) {
                    path_depth + 1
                } else {
                    path_depth
                };
                visit(child, child_depth, counts);
            }
            return;
        }
        let mut has_if = false;
        let mut has_then = false;
        for (key, child) in object {
            let key_str = key.as_str();
            if key_str == "if" {
                has_if = true;
            } else if key_str == "then" {
                has_then = true;
            }
            if !child.is_object() && !child.is_array() {
                continue;
            }
            let child_depth = if matches!(key_str, "properties" | "items" | "additionalProperties")
            {
                path_depth + 1
            } else {
                path_depth
            };
            visit(child, child_depth, counts);
        }
        if has_if && has_then {
            counts.condition_nodes += 1;
            if path_depth == 0 {
                counts.root += 1;
            } else {
                counts.local += 1;
            }
        }
    }

    let mut counts = crate::emission_report::CarrierCounts {
        grouping_fan_in,
        ..crate::emission_report::CarrierCounts::default()
    };
    visit(schema, 0, &mut counts);
    counts
}

/// Deletes null-valued object members along object chains; lists are
/// replaced wholesale by Helm's coalescing and keep their members.
fn drop_null_members(value: &mut Value) {
    if let Value::Object(members) = value {
        members.retain(|_, member| !member.is_null());
        for member in members.values_mut() {
            drop_null_members(member);
        }
    }
}

/// Builds the document `helm lint`'s template rule validates (`CoalesceValues`
/// run twice after `ProcessDependencies` copies dependency defaults with
/// `MergeValues`): root nulls and direct top-level nulls at each dependency
/// root are deleted, while nested null defaults inside dependency tables
/// survive (`childChartMergeTrue` skips `cleanNilValues` on the second coalesce
/// pass). Returns `None` when no nested dependency null survives.
fn build_coalesced_lint_defaults(
    composed_json: &Value,
    dependency_roots: &BTreeSet<Vec<String>>,
) -> Option<Value> {
    if dependency_roots.is_empty() {
        return None;
    }
    let mut doc = composed_json.clone();
    let mut path = Vec::new();
    retain_nested_dependency_nulls(&mut doc, &mut path, dependency_roots, false).then_some(doc)
}

fn retain_nested_dependency_nulls(
    value: &mut Value,
    path: &mut Vec<String>,
    dependency_roots: &BTreeSet<Vec<String>>,
    inside_dependency_table: bool,
) -> bool {
    let Value::Object(members) = value else {
        return false;
    };
    let is_dependency_root = dependency_roots.contains(path);
    let mut kept_null = false;
    if inside_dependency_table && !is_dependency_root {
        kept_null |= members.values().any(Value::is_null);
    } else {
        members.retain(|_, member| !member.is_null());
    }
    let in_dependency = inside_dependency_table || is_dependency_root;
    for (key, member) in members.iter_mut() {
        path.push(key.clone());
        let child_inside_dependency_table = in_dependency && !dependency_roots.contains(path);
        kept_null |= retain_nested_dependency_nulls(
            member,
            path,
            dependency_roots,
            child_inside_dependency_table,
        );
        path.pop();
    }
    kept_null
}
