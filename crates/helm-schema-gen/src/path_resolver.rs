use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use helm_schema_core::{ConditionalGuard, ValuesPath};
use serde_json::{Map, Value};
use serde_yaml::Value as YamlValue;

use helm_schema_core::{ContractPathSchemaEvidence, ContractSchemaSignals, MetadataFieldKind};

use crate::DeclaredTypes;
use crate::generation_decisions::{
    GenerationDecisions, IndependentChannels, IndependentQualification, PathResolution,
};
use crate::merge::{intersect_schema_list, merge_schema_list};
use crate::provider_resolution::ProviderSchemaResolutions;
use crate::provider_schema::ProviderSchemaCandidate;
#[cfg(test)]
use crate::resolve_policy::ValuePathSchemaInputs;
use crate::resolve_policy::{
    PolicyOutcome, ResolvePolicy, ValuePathSchemaFacts, ValuePathSchemaValues,
};
use crate::schema_model::{empty_schema, guard_value_to_json, is_empty_schema, type_schema};
use crate::schema_node::SchemaNode;
use crate::values_yaml::{ValuesYamlPathFacts, ValuesYamlPathInfo, build_values_yaml_path_info};

#[derive(Clone)]
pub(crate) struct ResolvedPathSchema {
    pub(crate) value_path: ValuesPath,
    pub(crate) path_segments: Vec<String>,
    pub(crate) schema: Value,
    /// Runtime evidence resolved without the chart's declared default shape.
    ///
    /// Conditional-base ownership must consult this form: a whole-path
    /// reference makes `values.yaml` shape available to ordinary inference,
    /// but does not prove that shape is required while every consumer is
    /// dormant.
    pub(crate) structural_schema: Value,
    /// Independently executing consumers, without declaration or guard hints.
    /// Wildcard contracts remain in their range-scoped requirement lane.
    pub(crate) independent_base_contract: Option<IndependentBaseContract>,
    pub(crate) values_yaml_schema: Value,
    pub(crate) provider_schema_candidate: Option<ProviderSchemaCandidate>,
    pub(crate) used_as_serialized: bool,
    pub(crate) used_as_pathless_fragment: bool,
    pub(crate) accepted_dependency_values_root_fragment: bool,
}

/// A literal-path contract qualified independently of declaration and guard hints.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IndependentBaseContract {
    literal_path: Vec<String>,
    schema: Value,
}

impl IndependentBaseContract {
    pub(crate) fn literal_path(&self) -> &[String] {
        &self.literal_path
    }

    pub(crate) fn schema(&self) -> SchemaNode {
        SchemaNode::foreign(self.schema.clone())
    }
}

pub(crate) struct PathSchemaResolver<'a> {
    schema_evidence_by_value_path: &'a BTreeMap<ValuesPath, ContractPathSchemaEvidence>,
    values_yaml_info: BTreeMap<ValuesPath, ValuesYamlPathInfo>,
    declared_types: DeclaredTypes,
    runtime_default_paths: BTreeSet<ValuesPath>,
    provider_resolutions: &'a ProviderSchemaResolutions,
}

impl<'a> PathSchemaResolver<'a> {
    pub(crate) fn new(
        contract_signals: &'a ContractSchemaSignals,
        values_yaml_doc: &YamlValue,
        runtime_defaults_doc: &YamlValue,
        helm_global_namespaces: &BTreeSet<ValuesPath>,
        declared_types: DeclaredTypes,
        provider_resolutions: &'a ProviderSchemaResolutions,
    ) -> Self {
        let mut values_yaml_info = build_values_yaml_path_info(
            values_yaml_doc,
            contract_signals.referenced_value_paths(),
            contract_signals.pruned_parent_value_paths(),
            contract_signals.unconditionally_omitted_value_paths(),
            helm_global_namespaces,
        );
        let evidence_by_path = contract_signals.schema_evidence_by_value_path();
        // An unresolved region cannot retype unobserved children through an ancestor-only host.
        values_yaml_info.retain(|path, info| {
            if unobserved_parent_in_unknown_region(path, evidence_by_path) {
                return false;
            }
            if evidence_by_path.get(path).is_some_and(|evidence| {
                evidence.facts.accepted_dependency_values_root_fragment
                    || !evidence.facts.has_non_control_use
                        && evidence.facts.has_referenced_descendants
            }) && let Some(properties) = info
                .schema
                .get_mut("properties")
                .and_then(Value::as_object_mut)
            {
                // A member-access host, like a dependency's section, documents its unread siblings.
                // The children's own consumptions supply their constraints.
                for child in properties.values_mut() {
                    *child = crate::values_yaml::property_slots(child);
                }
            }
            true
        });
        Self {
            schema_evidence_by_value_path: evidence_by_path,
            values_yaml_info,
            declared_types,
            runtime_default_paths: contract_signals
                .referenced_value_paths()
                .iter()
                .filter(|path| {
                    crate::values_yaml::yaml_value_at_values_path(runtime_defaults_doc, path)
                        .is_some()
                })
                .cloned()
                .collect(),
            provider_resolutions,
        }
    }

    /// Resolve overlay/branch evidence in isolation, without a values.yaml
    /// document.
    pub(crate) fn resolve_single_path_evidence(
        value_path: &ValuesPath,
        evidence: &ContractPathSchemaEvidence,
        provider_resolutions: &ProviderSchemaResolutions,
    ) -> (ResolvedPathSchema, PathResolution) {
        resolve_path_evidence(
            value_path,
            evidence,
            None,
            DeclaredTypes::Assert,
            false,
            provider_resolutions,
        )
    }

    /// Resolve every referenced path, recording each resolution's policy
    /// decisions as the path's base resolution.
    #[tracing::instrument(skip_all)]
    pub(crate) fn resolve_all(
        self,
        decisions: &mut GenerationDecisions,
    ) -> Vec<ResolvedPathSchema> {
        let Self {
            schema_evidence_by_value_path,
            values_yaml_info,
            declared_types,
            runtime_default_paths,
            provider_resolutions,
        } = self;
        schema_evidence_by_value_path
            .iter()
            .filter(|(_, evidence)| {
                evidence.is_referenced_value_path || !evidence.requirement_implications.is_empty()
            })
            .map(|(value_path, evidence)| {
                let (resolved, resolution) = resolve_path_evidence(
                    value_path,
                    evidence,
                    values_yaml_info.get(value_path),
                    declared_types,
                    runtime_default_paths.contains(value_path),
                    provider_resolutions,
                );
                decisions.path_mut(value_path).base = Some(resolution);
                resolved
            })
            .collect()
    }
}

fn unobserved_parent_in_unknown_region(
    path: &ValuesPath,
    evidence_by_path: &BTreeMap<ValuesPath, ContractPathSchemaEvidence>,
) -> bool {
    let Some(evidence) = evidence_by_path.get(path) else {
        return false;
    };
    if evidence.facts.has_non_control_use || !evidence.facts.has_referenced_descendants {
        return false;
    }
    let mut ancestor = Some(path.clone());
    while let Some(path) = ancestor {
        if evidence_by_path
            .get(&path)
            .is_some_and(|evidence| evidence.facts.has_unknown_read_region)
        {
            return true;
        }
        ancestor = path.parent();
    }
    false
}

/// What the type of a shipped default may demand of `path`, in every row of it alike: nothing
/// once some use prints the value as text or replaces it. An opaque use, such as a print into
/// block text, still demands the type under its own guard (ADR 0043).
pub(crate) fn declared_types_at(
    path: &ValuesPath,
    evidence: &ContractPathSchemaEvidence,
    declared_shape: Option<&Value>,
    declared_types: DeclaredTypes,
) -> DeclaredTypes {
    if serialization_suppresses_declaration(evidence)
        || opaque_scalar_default_is_replaced(path, evidence, declared_shape)
    {
        DeclaredTypes::Annotate
    } else {
        declared_types
    }
}

fn opaque_scalar_default_is_replaced(
    path: &ValuesPath,
    evidence: &ContractPathSchemaEvidence,
    declared_shape: Option<&Value>,
) -> bool {
    // List items, object admissions and bound member defaults need their own replacements.
    evidence
        .opaque_consumption_guards
        .as_ref()
        .is_some_and(|guards| !guards.is_empty())
        && path.segments().all(|segment| segment.literal().is_some())
        && declared_shape
            .and_then(|shape| shape.get("type"))
            .and_then(Value::as_str)
            .is_some_and(|kind| matches!(kind, "boolean" | "integer" | "number" | "string"))
}

pub(crate) fn serialization_suppresses_declaration(evidence: &ContractPathSchemaEvidence) -> bool {
    evidence.facts.used_as_serialized || evidence.has_unlowerable_serialized_use
}

fn resolve_path_evidence(
    value_path: &ValuesPath,
    evidence: &ContractPathSchemaEvidence,
    values_yaml_info: Option<&ValuesYamlPathInfo>,
    declared_types: DeclaredTypes,
    has_runtime_default: bool,
    provider_resolutions: &ProviderSchemaResolutions,
) -> (ResolvedPathSchema, PathResolution) {
    let path_segments = value_path
        .segments()
        .map(helm_schema_core::Segment::encode_component)
        .collect();
    let used_as_serialized = evidence.facts.used_as_serialized;
    let used_as_pathless_fragment = evidence.facts.used_as_pathless_fragment;
    let accepted_dependency_values_root_fragment =
        evidence.facts.accepted_dependency_values_root_fragment;
    let declared_types = declared_types_at(
        value_path,
        evidence,
        values_yaml_info.map(|info| &info.schema),
        declared_types,
    );
    let (shared, provider_schema_candidate) =
        build_shared_path_schema_values(value_path, evidence, provider_resolutions);
    let PolicyOutcomes {
        independent_base_contract,
        independent_contract,
        structural,
        effective,
    } = resolve_policy_outcomes(
        value_path,
        evidence,
        values_yaml_info,
        declared_types,
        has_runtime_default,
        shared,
    );
    let mut schema = effective.schema;
    if let Some(values_yaml_info) = values_yaml_info {
        for declared_default in &values_yaml_info.declared_defaults {
            schema = crate::resolve_policy::open_objects_rejecting_declared_members(
                schema,
                declared_default,
            );
        }
    }
    let provider_schema_candidate =
        provider_schema_candidate.filter(|provider_schema| provider_schema.survives_as(&schema));

    let resolved = ResolvedPathSchema {
        value_path: value_path.clone(),
        path_segments,
        schema,
        structural_schema: structural.schema,
        independent_base_contract,
        values_yaml_schema: values_yaml_info
            .map(|path_info| path_info.schema.clone())
            .unwrap_or_else(empty_schema),
        provider_schema_candidate,
        used_as_serialized,
        used_as_pathless_fragment,
        accepted_dependency_values_root_fragment,
    };
    let resolution = PathResolution {
        effective: effective.evaluation,
        structural: structural.evaluation,
        independent_contract,
    };
    (resolved, resolution)
}

struct PolicyOutcomes {
    independent_base_contract: Option<IndependentBaseContract>,
    independent_contract: IndependentQualification,
    structural: PolicyOutcome,
    effective: PolicyOutcome,
}

fn resolve_policy_outcomes(
    value_path: &ValuesPath,
    evidence: &ContractPathSchemaEvidence,
    values_yaml_info: Option<&ValuesYamlPathInfo>,
    declared_types: DeclaredTypes,
    has_runtime_default: bool,
    shared: SharedPathSchemaValues,
) -> PolicyOutcomes {
    let SharedPathSchemaValues {
        provider: provider_schema,
        guard_predicate: guard_predicate_schema,
        type_hint: type_hint_schema,
        guarded_type_hint: guarded_type_hint_schema,
        fallback_type_hint: fallback_type_hint_schema,
    } = shared;
    let mut structural_values_yaml_facts = ValuesYamlPathFacts::absent();
    structural_values_yaml_facts.declared_types = declared_types;
    let structural_facts = ValuePathSchemaFacts::new(evidence.facts, structural_values_yaml_facts);

    let needs_effective_resolve = values_yaml_info.is_some() || has_runtime_default;
    let all_hints_and_guards_empty = is_empty_schema(&guard_predicate_schema)
        && is_empty_schema(&type_hint_schema)
        && is_empty_schema(&guarded_type_hint_schema)
        && is_empty_schema(&fallback_type_hint_schema);
    let provider_non_empty = !is_empty_schema(&provider_schema);
    let strict_string = evidence.has_unconditional_string_requirement();
    let needs_separate_independent = !all_hints_and_guards_empty
        && (strict_string || provider_non_empty)
        && value_path
            .segments()
            .all(|segment| segment.literal().is_some());

    let separate_independent = needs_separate_independent.then(|| {
        independent_base_contract_from_provider_outcome(
            value_path,
            structural_facts,
            IndependentChannels {
                strict_string,
                provider: provider_non_empty,
            },
            None,
            Some(&provider_schema),
        )
    });

    let (structural, effective) = if needs_effective_resolve {
        let structural =
            ResolvePolicy::resolve_schema_for_value_path_values(ValuePathSchemaValues {
                facts: structural_facts,
                provider_schema: provider_schema.clone(),
                values_yaml_schema: empty_schema(),
                guard_predicate_schema: guard_predicate_schema.clone(),
                type_hint_schema: type_hint_schema.clone(),
                guarded_type_hint_schema: guarded_type_hint_schema.clone(),
                fallback_type_hint_schema: fallback_type_hint_schema.clone(),
            });
        let mut effective_values_yaml_facts = values_yaml_info.map_or_else(
            ValuesYamlPathFacts::absent,
            super::values_yaml::ValuesYamlPathInfo::facts,
        );
        effective_values_yaml_facts.has_runtime_default = has_runtime_default;
        effective_values_yaml_facts.declared_types = declared_types;
        let effective_facts =
            ValuePathSchemaFacts::new(evidence.facts, effective_values_yaml_facts);
        let values_yaml_schema = values_yaml_info
            .map(|path_info| path_info.schema.clone())
            .unwrap_or_else(empty_schema);
        let effective =
            ResolvePolicy::resolve_schema_for_value_path_values(ValuePathSchemaValues {
                facts: effective_facts,
                provider_schema,
                values_yaml_schema,
                guard_predicate_schema,
                type_hint_schema,
                guarded_type_hint_schema,
                fallback_type_hint_schema,
            });
        (structural, effective)
    } else {
        let structural =
            ResolvePolicy::resolve_schema_for_value_path_values(ValuePathSchemaValues {
                facts: structural_facts,
                provider_schema,
                values_yaml_schema: empty_schema(),
                guard_predicate_schema,
                type_hint_schema,
                guarded_type_hint_schema,
                fallback_type_hint_schema,
            });
        let effective = structural.clone();
        (structural, effective)
    };

    let (independent_base_contract, independent_contract) =
        separate_independent.unwrap_or_else(|| {
            independent_base_contract_from_provider_outcome(
                value_path,
                structural_facts,
                IndependentChannels {
                    strict_string,
                    provider: provider_non_empty,
                },
                Some(&structural),
                None,
            )
        });

    PolicyOutcomes {
        independent_base_contract,
        independent_contract,
        structural,
        effective,
    }
}

#[cfg(test)]
pub(crate) fn independent_base_contract(
    value_path: &ValuesPath,
    inputs: &ValuePathSchemaInputs,
) -> (Option<IndependentBaseContract>, IndependentQualification) {
    let ValuePathSchemaInputs::Complete {
        facts,
        provider_schema,
        ..
    } = inputs;
    let provider_value = provider_schema.clone().into_value();
    independent_base_contract_from_provider_outcome(
        value_path,
        *facts,
        IndependentChannels {
            strict_string: false,
            provider: !is_empty_schema(&provider_value),
        },
        None,
        Some(&provider_value),
    )
}

fn independent_base_contract_from_provider_outcome(
    value_path: &ValuesPath,
    facts: ValuePathSchemaFacts,
    channels: IndependentChannels,
    reusable_outcome: Option<&PolicyOutcome>,
    provider_schema: Option<&Value>,
) -> (Option<IndependentBaseContract>, IndependentQualification) {
    let Some(literal_path) = value_path
        .segments()
        .map(|segment| segment.literal().map(str::to_string))
        .collect::<Option<Vec<_>>>()
    else {
        return (None, IndependentQualification::WildcardPath);
    };
    if !channels.strict_string && !channels.provider {
        return (None, IndependentQualification::NoIndependentConsumer);
    }
    // The base can retain a provider preimage. A raw string requirement already
    // has its own implication, which also supplies the explanation's string channel.
    let provider_contract = if let Some(outcome) = reusable_outcome {
        outcome.clone()
    } else {
        ResolvePolicy::resolve_schema_for_value_path_values(ValuePathSchemaValues {
            facts,
            provider_schema: provider_schema.cloned().unwrap_or_else(empty_schema),
            values_yaml_schema: empty_schema(),
            guard_predicate_schema: empty_schema(),
            type_hint_schema: empty_schema(),
            guarded_type_hint_schema: empty_schema(),
            fallback_type_hint_schema: empty_schema(),
        })
    };
    let PolicyOutcome { schema, evaluation } = provider_contract;
    let contract = (channels.provider && !is_empty_schema(&schema) && schema != Value::Bool(true))
        .then_some(IndependentBaseContract {
            literal_path,
            schema,
        });
    if contract.is_none() && !channels.strict_string {
        return (
            None,
            IndependentQualification::RejectedEmpty {
                channels,
                evaluation,
            },
        );
    }
    (
        contract,
        IndependentQualification::Qualified {
            channels,
            evaluation,
        },
    )
}

/// The schema one provider use demands of the path.
struct ProviderDemand {
    candidate: Arc<ProviderSchemaCandidate>,
    /// The use reads truthy values only, and another use of the path reads more.
    truthy_only: bool,
}

fn provider_demands_for_path_evidence(
    evidence: &ContractPathSchemaEvidence,
    provider_resolutions: &ProviderSchemaResolutions,
) -> Vec<ProviderDemand> {
    let mut demands: Vec<ProviderDemand> = Vec::new();

    for provider_use in &evidence.provider_schema_uses {
        // Merge-layer uses resolve through synthesized arms instead: the
        // preferred layer as a whole-payload arm under its own truthiness,
        // a shadowed layer as per-key arms scoped to unshadowed keys.
        // Range-KEY uses likewise: their slot constrains the key domain,
        // never the collection's value schema.
        if provider_use.merge_layers.is_some() || provider_use.range_key {
            continue;
        }
        let Some(candidate) = provider_resolutions.candidate_for_use(provider_use) else {
            continue;
        };
        let truthy_only = reads_truthy_among_others(evidence, provider_use);
        if let Some(existing) = demands
            .iter_mut()
            .find(|existing| Arc::ptr_eq(&existing.candidate, &candidate))
        {
            existing.truthy_only &= truthy_only;
        } else {
            demands.push(ProviderDemand {
                candidate,
                truthy_only,
            });
        }
    }

    demands
}

/// Whether `provider_use` reads truthy values only while another use of the path reads more. Where
/// every use does, the path's falsy escape covers them all.
fn reads_truthy_among_others(
    evidence: &ContractPathSchemaEvidence,
    provider_use: &helm_schema_core::ProviderSchemaUse,
) -> bool {
    provider_use.source_reach == helm_schema_core::SourceReach::Truthy
        && !evidence.facts.all_render_uses_self_guarded.holds()
}

/// What a use demands of the path: its slot's schema for the values that reach it.
fn demanded_schema(schema: Value, truthy_only: bool) -> Value {
    if truthy_only && !is_empty_schema(&schema) {
        crate::merge::union_schema_list(vec![
            schema,
            crate::resolve_policy::scalar_preimage::helm_falsy_schema(),
        ])
    } else {
        schema
    }
}

struct SharedPathSchemaValues {
    provider: Value,
    guard_predicate: Value,
    type_hint: Value,
    guarded_type_hint: Value,
    fallback_type_hint: Value,
}

fn build_shared_path_schema_values(
    value_path: &ValuesPath,
    evidence: &ContractPathSchemaEvidence,
    provider_resolutions: &ProviderSchemaResolutions,
) -> (SharedPathSchemaValues, Option<ProviderSchemaCandidate>) {
    let provider_demands = provider_demands_for_path_evidence(evidence, provider_resolutions);
    let (provider, provider_schema_candidate) =
        provider_schema_for_path(&provider_demands, metadata_schema(evidence));
    (
        SharedPathSchemaValues {
            provider,
            guard_predicate: guard_predicate_schema(
                &value_path.encode(),
                &evidence.guard_predicates,
            ),
            type_hint: type_hint_schema(&evidence.type_hints),
            guarded_type_hint: type_hint_schema(&evidence.guarded_type_hints),
            fallback_type_hint: type_hint_schema(&evidence.fallback_type_hints),
        },
        provider_schema_candidate,
    )
}

fn provider_schema_for_path(
    provider_demands: &[ProviderDemand],
    metadata_schema: Value,
) -> (Value, Option<ProviderSchemaCandidate>) {
    let single_provider_schema = match provider_demands {
        [
            ProviderDemand {
                candidate,
                truthy_only: false,
            },
        ] => Some(candidate),
        _ => None,
    };
    let provider_schema = if let Some(provider_schema) = single_provider_schema {
        provider_schema.schema().clone()
    } else {
        intersect_schema_list(
            provider_demands
                .iter()
                .map(|demand| {
                    demanded_schema(demand.candidate.schema().clone(), demand.truthy_only)
                })
                .collect(),
        )
    };
    let provider_schema_candidate = if is_empty_schema(&metadata_schema) {
        single_provider_schema.map(|candidate| candidate.as_ref().clone())
    } else {
        None
    };

    let provider_schema = intersect_schema_list(vec![provider_schema, metadata_schema]);

    (provider_schema, provider_schema_candidate)
}

fn metadata_field_schema(field: MetadataFieldKind) -> Value {
    match field {
        MetadataFieldKind::StringMap => string_map_schema(),
        // Null leaves the field unset.
        MetadataFieldKind::Name | MetadataFieldKind::Namespace => {
            serde_json::json!({ "type": ["string", "null"] })
        }
    }
}

fn metadata_schema(evidence: &ContractPathSchemaEvidence) -> Value {
    intersect_schema_list(
        evidence
            .metadata_field_kinds
            .iter()
            .copied()
            .map(|field| {
                let mut occurrences = Vec::new();
                for use_ in &evidence.provider_schema_uses {
                    if metadata_role(&use_.path) != Some(field) {
                        continue;
                    }
                    let serialized = use_.kind == helm_schema_core::ValueKind::YamlSerialized;
                    let schema = if field == MetadataFieldKind::StringMap && serialized {
                        serialized_string_map_schema()
                    } else {
                        metadata_field_schema(field)
                    };
                    let policy = crate::resolve_policy::ProviderValueUsePolicy::new(
                        use_.kind,
                        use_.stringified,
                        use_.is_self_range_collection,
                        use_.template_supplied_member_keys.clone(),
                        use_.split_segment.clone(),
                        use_.omitted_members.clone(),
                    )
                    .with_plain_scalar_placement(use_.plain_scalar_placement)
                    .with_text_preimage(use_.text_preimage.clone());
                    occurrences.push(demanded_schema(
                        ResolvePolicy::provider_schema_for_value_use(&schema, &policy)
                            .unwrap_or(schema),
                        reads_truthy_among_others(evidence, use_),
                    ));
                }
                if occurrences.is_empty() {
                    let schema = if field == MetadataFieldKind::StringMap
                        && evidence.facts.used_as_yaml_serialized
                    {
                        serialized_string_map_schema()
                    } else {
                        metadata_field_schema(field)
                    };
                    if evidence.facts.used_as_yaml_serialized {
                        crate::resolve_policy::scalar_preimage::serialized_yaml_provider_preimage(
                            schema,
                        )
                    } else {
                        schema
                    }
                } else {
                    intersect_schema_list(occurrences)
                }
            })
            .collect(),
    )
}

fn metadata_role(path: &helm_schema_core::YamlPath) -> Option<MetadataFieldKind> {
    let [.., parent, field] = path.0.as_slice() else {
        return None;
    };
    if parent != "metadata" {
        return None;
    }
    match field.as_str() {
        "annotations" | "labels" => Some(MetadataFieldKind::StringMap),
        "name" => Some(MetadataFieldKind::Name),
        "namespace" => Some(MetadataFieldKind::Namespace),
        _ => None,
    }
}

mod fail_requirement;

pub(crate) use fail_requirement::fail_requirement_schema;

/// Like [`required_object_path_schema`], but the LEAF member stays
/// optional: nil-tolerant requirements (comparison operands) constrain the
/// field only when it is present. Intermediate segments stay required
/// because field access through an absent parent aborts rendering with a
/// nil-pointer error before the tolerant leaf comparison runs.
fn optional_leaf_object_path_schema(path: &[String], leaf: Value, allow_integer: bool) -> Value {
    let Some((last, parents)) = path.split_last() else {
        return leaf;
    };
    if last == "*" {
        // A ranged member exists by construction; only named fields can be
        // absent and therefore receive the nil-tolerant optional-leaf rule.
        return required_object_path_schema(path, leaf, allow_integer);
    }
    let leaf_host = serde_json::json!({
        "type": "object",
        "properties": { (last.clone()): leaf },
    });
    required_object_path_schema(parents, leaf_host, allow_integer)
}

fn required_object_path_schema(path: &[String], leaf: Value, allow_integer: bool) -> Value {
    let (schema, _) = path
        .iter()
        .rfold((leaf, false), |(schema, optional), segment| {
            if segment == "*" {
                // An absent collection visits no members.
                // The range operation itself owns the admissible integer lane.
                let mut arms = vec![
                    serde_json::json!({ "type": "array", "items": schema }),
                    serde_json::json!({ "type": "object", "additionalProperties": schema }),
                    serde_json::json!({ "type": "null" }),
                ];
                if allow_integer {
                    arms.push(serde_json::json!({ "type": "integer" }));
                }
                (serde_json::json!({ "anyOf": arms }), true)
            } else if optional {
                (
                    serde_json::json!({
                        "type": "object",
                        "properties": { (segment.clone()): schema },
                    }),
                    false,
                )
            } else {
                (
                    serde_json::json!({
                        "type": "object",
                        "properties": { (segment.clone()): schema },
                        "required": [segment],
                    }),
                    false,
                )
            }
        });
    schema
}

fn type_hint_schema(schema_types: &BTreeSet<String>) -> Value {
    if schema_types.is_empty() {
        return empty_schema();
    }

    merge_schema_list(
        schema_types
            .iter()
            .map(|schema_type| type_schema(schema_type))
            .collect(),
    )
}

fn guard_predicate_schema(value_path: &str, guard_predicates: &[ConditionalGuard]) -> Value {
    merge_schema_list(
        guard_predicates
            .iter()
            .filter_map(|predicate| ResolvePolicy::guard_predicate_schema(value_path, predicate))
            .collect(),
    )
}

fn string_map_schema() -> Value {
    let mut schema = Map::new();
    schema.insert("type".to_string(), Value::String("object".to_string()));
    schema.insert("additionalProperties".to_string(), type_schema("string"));
    Value::Object(schema)
}

pub(crate) fn serialized_string_map_schema() -> Value {
    serde_json::json!({"type": ["object", "null"], "additionalProperties": {"type": ["string", "null"]}})
}
