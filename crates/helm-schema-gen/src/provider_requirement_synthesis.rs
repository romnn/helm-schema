//! Null-intolerant provider output slots require their source leaves.
//!
//! When a direct scalar `.Values` hole renders into a typed resource field,
//! Helm still renders on a missing or null source — emitting an explicit null
//! the provider then rejects (a Service `port` or PVC storage request, for
//! example). The source leaf must therefore be present and non-null wherever
//! the render is live, including an unconditional render. The output field
//! need not itself be required: an optional typed field is still invalid when
//! the rendered manifest explicitly supplies null.
//!
//! The projection is deliberately bounded to unconditional uses backed by a
//! non-null chart default, or branch overlays with exact decoded guards that
//! are dormant on a missing default. This keeps intentionally unset chart
//! inputs valid while still rejecting a null override that deletes a
//! provider-valid default.
//! When raw lint is part of the contract, it can omit a member the root
//! leaves to the dependency to supply during coalescing. Ordered merge layers also
//! abstain: absence in one layer selects a lower layer rather than rendering
//! null, so presence is a property of the combined result, not any individual
//! source path. Path-wide serialization or fragment facts from a separate use
//! cannot erase an independent direct provider hole; all-use nullability still
//! makes defaulted and self-guarded paths abstain. The requirements ride the
//! same root-anchored arm machinery as `fail` implications.

use std::collections::BTreeMap;

use ahash::AHashMap;
use helm_schema_core::{
    ConditionalGuard, ContractRequirementImplication, ContractRequirementTarget,
    ContractSchemaSignals, FailValueRequirement, ProviderSchemaUse, RequirementCondition,
    RequirementConditionNode, RequirementDecision, RequirementGuard, ValueKind, ValuesPath,
};
use serde_json::Value;
use serde_yaml::Value as YamlValue;

use crate::provider_resolution::ProviderSchemaResolutions;

#[tracing::instrument(skip_all)]
pub(crate) fn synthesized_required_source_implications(
    contract_schema_signals: &ContractSchemaSignals,
    values_yaml_doc: &YamlValue,
    runtime_defaults_doc: &YamlValue,
    dependency_defaults_doc: &YamlValue,
    uncoalesced_root: Option<&YamlValue>,
    provider_resolutions: &ProviderSchemaResolutions,
) -> BTreeMap<ValuesPath, Vec<ContractRequirementImplication>> {
    let mut implications: BTreeMap<ValuesPath, Vec<ContractRequirementImplication>> =
        BTreeMap::new();
    let mut evaluated = crate::condition_encoding::GuardValueEvalCache::default();

    for (value_path, evidence) in contract_schema_signals.schema_evidence_by_value_path() {
        let segments = value_path
            .segments()
            .map(helm_schema_core::Segment::encode_component)
            .collect::<Vec<_>>();
        let Some((leaf_segment, parent_segments)) = segments.split_last() else {
            continue;
        };
        if segments.iter().any(|segment| segment == "*") {
            continue;
        }
        if source_has_runtime_default(runtime_defaults_doc, value_path) {
            continue;
        }
        let supplied_after_raw_lint = uncoalesced_root.is_some_and(|root| {
            crate::values_yaml::yaml_value_at_values_path(root, value_path).is_none()
                && source_has_non_null_default(dependency_defaults_doc, value_path)
        });
        let mut require_source =
            |guards: Vec<ConditionalGuard>, require_present: bool, require_non_null: bool| {
                if require_present && !supplied_after_raw_lint {
                    push_implication(
                        &mut implications,
                        ValuesPath::from_segments(parent_segments.iter().map(|segment| {
                            helm_schema_core::Segment::from_encoded_component(segment)
                        })),
                        ContractRequirementImplication::new(
                            guards.clone(),
                            ContractRequirementTarget::Value,
                            vec![FailValueRequirement::HasMemberEvenDefaulted(
                                leaf_segment.clone(),
                            )],
                        ),
                    );
                }
                if require_non_null {
                    push_implication(
                        &mut implications,
                        value_path.clone(),
                        ContractRequirementImplication::new(
                            guards,
                            ContractRequirementTarget::Value,
                            vec![FailValueRequirement::NotSchemaType("null".to_string())],
                        ),
                    );
                }
            };
        let base_facts = evidence.facts;
        if base_facts.has_unconditional_render_use
            && source_has_non_null_default(values_yaml_doc, value_path)
            && !base_facts.is_nullable
            && evidence.provider_schema_uses.iter().any(|use_| {
                use_.outer_guards.is_empty()
                    && provider_use_requires_source(provider_resolutions, use_)
            })
        {
            require_source(Vec::new(), true, true);
        }
        for overlay in &evidence.conditional_overlays {
            if overlay.guards.is_empty() {
                continue;
            }
            if !source_has_non_null_default(values_yaml_doc, value_path)
                && crate::condition_encoding::evaluate_guard_set_on_values_with_cache(
                    &overlay.guards,
                    values_yaml_doc,
                    &mut evaluated,
                ) != Some(false)
            {
                continue;
            }
            // A guard that excludes absence or null on the leaf itself keeps
            // that dormant state open, whereas a prefix survival guard that
            // merely mentions the leaf (e.g. `flag ∨ preserved(leaf)`) stays
            // active when the leaf is missing or null.
            let Some((require_present, require_non_null)) =
                overlay_leaf_requirements(&overlay.guards, value_path)
            else {
                continue;
            };
            // Self-`default` fallbacks and self-truthy field guards are
            // dropped from overlay guard sets as source null-tolerance, so
            // the branch's nullability fact is the marker that absence
            // renders something else (or nothing) instead of a null.
            let facts = overlay.evidence.facts;
            if facts.is_nullable {
                continue;
            }
            if !overlay
                .evidence
                .provider_schema_uses
                .iter()
                .any(|use_| provider_use_requires_source(provider_resolutions, use_))
            {
                continue;
            }
            require_source(overlay.guards.clone(), require_present, require_non_null);
        }
    }

    implications
}

fn overlay_leaf_requirements(
    guards: &[ConditionalGuard],
    value_path: &ValuesPath,
) -> Option<(bool, bool)> {
    let (require_present, require_non_null) = if guards
        .iter()
        .any(|guard| guard.value_paths().contains(value_path))
    {
        (
            guards_may_hold_at_leaf(guards, value_path, LeafState::Absent),
            guards_may_hold_at_leaf(guards, value_path, LeafState::Null),
        )
    } else {
        (true, true)
    };
    (require_present || require_non_null).then_some((require_present, require_non_null))
}

/// The ranged-member half of the required-source projection: a wildcard
/// member LEAF (`extraPorts.*.containerPort`, `…httpHeaders.*.name`)
/// rendered into a null-intolerant provider slot emits an explicit null for
/// every member missing the leaf, which the provider rejects. Guards
/// split by scope: collection-level guards ride the arm as outer guards,
/// while a member-scoped truthiness guard becomes the ESCAPE alternative
/// of a per-member disjunction (promtail's `service` arm renders its own
/// port, so only service-less members need `containerPort`). Any other
/// member-scoped guard shape abstains — firing wider than the real branch
/// would reject members the chart renders.
#[expect(
    clippy::too_many_lines,
    reason = "keeping this semantic lowering operation together makes its state transitions easier to audit"
)]
#[tracing::instrument(skip_all)]
pub(crate) fn synthesized_ranged_member_required_implications(
    contract_schema_signals: &ContractSchemaSignals,
    runtime_defaults_doc: &YamlValue,
    provider_resolutions: &ProviderSchemaResolutions,
) -> BTreeMap<ValuesPath, Vec<ContractRequirementImplication>> {
    let mut implications: BTreeMap<ValuesPath, Vec<ContractRequirementImplication>> =
        BTreeMap::new();

    for (value_path, evidence) in contract_schema_signals.schema_evidence_by_value_path() {
        let segments = value_path
            .segments()
            .map(helm_schema_core::Segment::encode_component)
            .collect::<Vec<_>>();
        let Some(star) = segments.iter().position(|segment| segment == "*") else {
            continue;
        };
        let Some(collection_segments) = segments.get(..star) else {
            continue;
        };
        let Some(field_segments) = segments.get(star + 1..) else {
            continue;
        };
        if collection_segments.is_empty()
            || field_segments.is_empty()
            || field_segments.iter().any(|segment| segment == "*")
        {
            continue;
        }
        let collection_path = ValuesPath::from_segments(
            collection_segments
                .iter()
                .map(|segment| helm_schema_core::Segment::from_encoded_component(segment)),
        );
        let mut member_scope = collection_path.clone();
        member_scope.push_each_member();

        let base_uses = std::iter::once((
            &[] as &[helm_schema_core::ConditionalGuard],
            evidence.facts,
            &evidence.provider_schema_uses,
        ));
        let overlay_uses = evidence.conditional_overlays.iter().map(|overlay| {
            (
                overlay.guards.as_slice(),
                overlay.evidence.facts,
                &overlay.evidence.provider_schema_uses,
            )
        });
        for (guards, facts, uses) in base_uses.chain(overlay_uses) {
            if facts.is_nullable {
                continue;
            }
            if !uses.iter().any(|use_| {
                use_.split_segment.is_none()
                    && provider_use_requires_source(provider_resolutions, use_)
            }) {
                continue;
            }
            let mut outer_guards = Vec::new();
            let mut member_guards = Vec::new();
            let mut undecodable = false;
            let scope_depth = member_scope.segments().len();
            for guard in guards {
                let paths = guard.value_paths();
                if paths
                    .iter()
                    .all(|path| path.segments().all(|segment| !segment.is_each_member()))
                {
                    outer_guards.push(guard.clone());
                } else if paths.iter().all(|path| {
                    (path == &member_scope || path.is_descendant_of(&member_scope))
                        && path
                            .segments()
                            .skip(scope_depth)
                            .all(|segment| !segment.is_each_member())
                }) {
                    member_guards.push(guard.clone().map_value_paths(&mut |path| {
                        ValuesPath::from_segments(path.segments().skip(scope_depth))
                    }));
                } else {
                    undecodable = true;
                    break;
                }
            }
            if undecodable {
                continue;
            }
            let defaulted_keys = runtime_defaulted_member_keys(
                runtime_defaults_doc,
                collection_segments,
                field_segments,
            );
            let presence = FailValueRequirement::FieldPresentNotNull {
                path: field_segments.to_vec(),
            };
            let requirement = if member_guards.is_empty() {
                presence
            } else {
                FailValueRequirement::When {
                    guard: ConditionalGuard::AllOf(member_guards.into()),
                    requirement: Box::new(presence),
                }
            };
            push_implication(
                &mut implications,
                collection_path.clone(),
                ContractRequirementImplication::new(
                    outer_guards,
                    // An integer iterable has no members to constrain;
                    // leaving that lane open is the safe direction.
                    defaulted_keys.map_or(
                        ContractRequirementTarget::Members {
                            allow_integer: true,
                        },
                        |keys| ContractRequirementTarget::MembersExceptKeys {
                            keys,
                            allow_integer: true,
                        },
                    ),
                    vec![requirement],
                ),
            );
        }
    }

    implications
}

fn source_has_non_null_default(values_yaml_doc: &YamlValue, value_path: &ValuesPath) -> bool {
    crate::values_yaml::yaml_value_at_values_path(values_yaml_doc, value_path)
        .is_some_and(|value| !value.is_null())
}

fn source_has_runtime_default(runtime_defaults_doc: &YamlValue, value_path: &ValuesPath) -> bool {
    crate::values_yaml::yaml_value_at_values_path(runtime_defaults_doc, value_path).is_some()
}

fn runtime_defaulted_member_keys(
    runtime_defaults_doc: &YamlValue,
    collection_segments: &[String],
    field_segments: &[String],
) -> Option<std::collections::BTreeSet<String>> {
    let YamlValue::Mapping(members) =
        crate::values_yaml::yaml_value_at_segments(runtime_defaults_doc, collection_segments)?
    else {
        return None;
    };
    let keys = members
        .iter()
        .filter_map(|(key, member)| {
            let key = key.as_str()?;
            crate::values_yaml::yaml_value_at_segments(member, field_segments)
                .filter(|default| !default.is_null())
                .map(|_| key.to_string())
        })
        .collect::<std::collections::BTreeSet<_>>();
    (!keys.is_empty()).then_some(keys)
}

fn provider_use_requires_source(
    provider_resolutions: &ProviderSchemaResolutions,
    provider_use: &ProviderSchemaUse,
) -> bool {
    let eligible = provider_use.kind == ValueKind::Scalar
        || (provider_use.nil_omitting && provider_use.split_segment.is_none());
    eligible
        && !provider_use.is_self_range_collection
        && provider_use.source_reach == helm_schema_core::SourceReach::Any
        && provider_use.merge_layers.is_none()
        && !provider_use.range_key
        && provider_resolutions.use_rejects_null(provider_use)
}

/// Keeps proved segment failures on the truthy arm of base provider uses.
#[tracing::instrument(skip_all)]
pub(crate) fn synthesized_split_segment_implications(
    contract_schema_signals: &ContractSchemaSignals,
    provider_resolutions: &ProviderSchemaResolutions,
) -> BTreeMap<ValuesPath, Vec<ContractRequirementImplication>> {
    let mut implications: BTreeMap<ValuesPath, Vec<ContractRequirementImplication>> =
        BTreeMap::new();
    for (value_path, evidence) in contract_schema_signals.schema_evidence_by_value_path() {
        for use_ in &evidence.provider_schema_uses {
            let Some(segment) = &use_.split_segment else {
                continue;
            };
            if use_.kind != ValueKind::Scalar {
                continue;
            }
            let Some(pattern) = provider_resolutions
                .fragment_for_use(use_)
                .and_then(|fragment| {
                    crate::resolve_policy::split_segment_rejection_pattern(
                        fragment.schema(),
                        segment,
                    )
                })
            else {
                continue;
            };
            push_implication(
                &mut implications,
                value_path.clone(),
                ContractRequirementImplication::new(
                    vec![helm_schema_core::ConditionalGuard::Truthy {
                        path: value_path.clone(),
                    }],
                    ContractRequirementTarget::Value,
                    vec![FailValueRequirement::NotMatchesPattern {
                        pattern: helm_schema_core::RequirementPattern::Ecma(pattern),
                    }],
                ),
            );
        }
    }
    implications
}

/// Range-KEY slot uses: `- name: {{ $key }}` renders each key of a directly
/// ranged collection at a provider slot. When that slot admits only
/// strings, the integer keys of a non-empty LIST lane cannot render
/// validly, so the collection's key domain must be strings; an empty list
/// runs zero iterations and stays open, as do maps (JSON object keys are
/// always strings, so the arm is vacuous for them beyond documentation).
#[tracing::instrument(skip_all)]
pub(crate) fn synthesized_range_key_implications(
    contract_schema_signals: &ContractSchemaSignals,
    provider_resolutions: &ProviderSchemaResolutions,
) -> BTreeMap<ValuesPath, Vec<ContractRequirementImplication>> {
    let mut implications: BTreeMap<ValuesPath, Vec<ContractRequirementImplication>> =
        BTreeMap::new();
    for (value_path, evidence) in contract_schema_signals.schema_evidence_by_value_path() {
        let overlay_uses = evidence.conditional_overlays.iter().flat_map(|overlay| {
            overlay
                .evidence
                .provider_schema_uses
                .iter()
                .map(move |use_| (overlay.guards.as_slice(), use_))
        });
        for (branch_guards, use_) in evidence
            .provider_schema_uses
            .iter()
            .map(|use_| (&[] as &[helm_schema_core::ConditionalGuard], use_))
            .chain(overlay_uses)
        {
            if !use_.range_key || use_.kind != ValueKind::Scalar {
                continue;
            }
            let Some(fragment) = provider_resolutions.fragment_for_use(use_) else {
                continue;
            };
            if crate::schema_node::SchemaNode::from_value(fragment.schema().clone()).runtime_types()
                != std::collections::BTreeSet::from([crate::schema_node::JsonSchemaType::String])
            {
                continue;
            }
            let mut requirements = vec![FailValueRequirement::SchemaType("string".to_string())];
            // The slot's own string constraints hold for every rendered
            // key, so they project onto the collection's key domain
            // (traefik's Gateway listener names must spell the CRD's
            // lowercase SectionName). Only top-level keywords project:
            // union-shaped fragments keep the plain string typing.
            if let Some(pattern) = fragment.schema().get("pattern").and_then(Value::as_str) {
                requirements.push(FailValueRequirement::MatchesPattern {
                    pattern: helm_schema_core::RequirementPattern::Ecma(pattern.to_owned()),
                    templated: false,
                });
            }
            let min = fragment.schema().get("minLength").and_then(Value::as_u64);
            let max = fragment.schema().get("maxLength").and_then(Value::as_u64);
            if min.is_some() || max.is_some() {
                requirements.push(FailValueRequirement::StringLengthBounds { min, max });
            }
            // No self-truthy guard: the Keys encoding itself leaves the
            // empty-array, null, and (vacuously) absent lanes open, and a
            // self-truthy guard would trip the base-replacement rule for
            // self-guarded arms, erasing the path's independent base facts.
            push_implication(
                &mut implications,
                value_path.clone(),
                ContractRequirementImplication::new(
                    branch_guards.to_vec(),
                    ContractRequirementTarget::Keys,
                    requirements,
                ),
            );
        }
    }
    implications
}

fn push_implication(
    implications: &mut BTreeMap<ValuesPath, Vec<ContractRequirementImplication>>,
    target_value_path: ValuesPath,
    implication: ContractRequirementImplication,
) {
    let entries = implications.entry(target_value_path).or_default();
    if !entries.contains(&implication) {
        entries.push(implication);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LeafState {
    Absent,
    Null,
}

fn guards_may_hold_at_leaf(
    guards: &[ConditionalGuard],
    target: &ValuesPath,
    state: LeafState,
) -> bool {
    let probe_doc = leaf_probe_document(target, state);
    let mut memo = AHashMap::new();
    guards
        .iter()
        .all(|guard| eval_guard_at_leaf(guard, target, &probe_doc, &mut memo) != Some(false))
}

fn leaf_probe_document(target: &ValuesPath, state: LeafState) -> YamlValue {
    let mut doc = match state {
        LeafState::Absent => return YamlValue::Mapping(serde_yaml::Mapping::new()),
        LeafState::Null => YamlValue::Null,
    };
    let segments = target
        .segments()
        .map(helm_schema_core::Segment::encode_component)
        .collect::<Vec<_>>();
    for segment in segments.into_iter().rev() {
        let mut map = serde_yaml::Mapping::new();
        map.insert(YamlValue::String(segment), doc);
        doc = YamlValue::Mapping(map);
    }
    doc
}

fn eval_guard_at_leaf(
    guard: &ConditionalGuard,
    target: &ValuesPath,
    probe_doc: &YamlValue,
    memo: &mut AHashMap<usize, Option<bool>>,
) -> Option<bool> {
    match guard {
        ConditionalGuard::Validity(_) => None,
        ConditionalGuard::Not(inner) => {
            let key = std::sync::Arc::as_ptr(inner).addr();
            if let Some(&cached) = memo.get(&key) {
                return cached.map(|value| !value);
            }
            let value = eval_guard_at_leaf(inner, target, probe_doc, memo);
            memo.insert(key, value);
            value.map(|v| !v)
        }
        ConditionalGuard::AllOf(children) => {
            let key = std::sync::Arc::as_ptr(children).addr();
            if let Some(&cached) = memo.get(&key) {
                return cached;
            }
            let result = eval_junction_at_leaf(children, false, target, probe_doc, memo);
            memo.insert(key, result);
            result
        }
        ConditionalGuard::AnyOf(children) => {
            let key = std::sync::Arc::as_ptr(children).addr();
            if let Some(&cached) = memo.get(&key) {
                return cached;
            }
            let result = eval_junction_at_leaf(children, true, target, probe_doc, memo);
            memo.insert(key, result);
            result
        }
        ConditionalGuard::Decision(graph) => {
            let key = std::sync::Arc::as_ptr(graph).addr();
            if let Some(&cached) = memo.get(&key) {
                return cached;
            }
            let result = eval_requirement_guard_at_leaf(graph, target, probe_doc, memo);
            memo.insert(key, result);
            result
        }
        ConditionalGuard::Requirement(graph) => {
            eval_requirement_condition_at_leaf(graph, target, probe_doc, memo)
        }
        atom => crate::condition_encoding::single_guard_path(atom)
            .filter(|path| *path == target || path.is_descendant_of(target))
            .and_then(|_| {
                crate::condition_encoding::evaluate_guard_on_known_values(atom, probe_doc)
            }),
    }
}

fn eval_junction_at_leaf(
    children: &[ConditionalGuard],
    decisive: bool,
    target: &ValuesPath,
    probe_doc: &YamlValue,
    memo: &mut AHashMap<usize, Option<bool>>,
) -> Option<bool> {
    let mut outcome = Some(!decisive);
    for child in children {
        match eval_guard_at_leaf(child, target, probe_doc, memo) {
            Some(value) if value == decisive => return Some(decisive),
            Some(_) => {}
            None => outcome = None,
        }
    }
    outcome
}

fn eval_requirement_guard_at_leaf(
    graph: &RequirementGuard,
    target: &ValuesPath,
    probe_doc: &YamlValue,
    memo: &mut AHashMap<usize, Option<bool>>,
) -> Option<bool> {
    let mut values = Vec::with_capacity(graph.decisions().len() + 2);
    values.push(Some(false));
    values.push(Some(true));
    for RequirementDecision {
        test,
        when_true,
        when_false,
    } in graph.decisions()
    {
        let yes = values.get(*when_true).copied().flatten();
        let no = values.get(*when_false).copied().flatten();
        let value = match eval_guard_at_leaf(test, target, probe_doc, memo) {
            Some(true) => yes,
            Some(false) => no,
            None if yes == no => yes,
            None => None,
        };
        values.push(value);
    }
    values.get(graph.root()).copied().flatten()
}

fn eval_requirement_condition_at_leaf(
    graph: &RequirementCondition,
    target: &ValuesPath,
    probe_doc: &YamlValue,
    memo: &mut AHashMap<usize, Option<bool>>,
) -> Option<bool> {
    let mut values = AHashMap::<usize, Option<bool>>::new();
    for id in graph.reachable_ids() {
        let value = match graph.node(id)? {
            RequirementConditionNode::False => Some(false),
            RequirementConditionNode::True => Some(true),
            RequirementConditionNode::Guard(guard) => {
                eval_guard_at_leaf(guard, target, probe_doc, memo)
            }
            RequirementConditionNode::And(ids) => {
                let mut outcome = Some(true);
                for child in ids {
                    match values.get(child).copied().flatten() {
                        Some(false) => {
                            outcome = Some(false);
                            break;
                        }
                        Some(true) => {}
                        None => outcome = None,
                    }
                }
                outcome
            }
            RequirementConditionNode::Or(ids) => {
                let mut outcome = Some(false);
                for child in ids {
                    match values.get(child).copied().flatten() {
                        Some(true) => {
                            outcome = Some(true);
                            break;
                        }
                        Some(false) => {}
                        None => outcome = None,
                    }
                }
                outcome
            }
            RequirementConditionNode::Decision(RequirementDecision {
                test,
                when_true,
                when_false,
            })
            | RequirementConditionNode::Split(RequirementDecision {
                test,
                when_true,
                when_false,
            }) => {
                let yes = values.get(when_true).copied().flatten();
                let no = values.get(when_false).copied().flatten();
                match eval_guard_at_leaf(test, target, probe_doc, memo) {
                    Some(true) => yes,
                    Some(false) => no,
                    None if yes == no => yes,
                    None => None,
                }
            }
        };
        values.insert(id, value);
    }
    values.get(&graph.root()).copied().flatten()
}
