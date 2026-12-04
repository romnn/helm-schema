use super::{
    BTreeSet, ConditionalBaseEffect, ConditionalFlavor, ConditionalGuard, ConditionalPathOverlay,
    ContractSchemaSignals, EmissionOrigin, LoweredConjunct, ProviderSchemaFragment,
    ProviderSchemaResolutions, ResolvedPathSchema, SchemaNode, Value,
};
use crate::generation_decisions::{ContainmentCheck, ContainmentShortCircuit};
use crate::schema_node::JsonSchemaType;

pub(crate) fn member_descendant_projection(
    target_segments: &[String],
    descendants: &[&ResolvedPathSchema],
    insertion_abstentions: &mut usize,
) -> Option<Value> {
    let mut member_schema = descendants
        .iter()
        .filter_map(|descendant| {
            let relative = descendant.path_segments.strip_prefix(target_segments)?;
            (relative == ["*"]
                && !crate::schema_model::is_empty_schema(&descendant.structural_schema))
            .then(|| descendant.structural_schema.clone())
        })
        .reduce(crate::merge::merge_two_schemas);
    let mut has_descendant = member_schema.is_some();

    for descendant in descendants {
        let Some(relative) = descendant.path_segments.strip_prefix(target_segments) else {
            continue;
        };
        let Some(("*", tail)) = relative
            .split_first()
            .map(|(head, tail)| (head.as_str(), tail))
        else {
            continue;
        };
        if tail.is_empty() {
            continue;
        }
        has_descendant = true;
        let current = member_schema
            .take()
            .unwrap_or_else(|| SchemaNode::untyped_member_host().into_value());
        let (inserted, abstentions) = crate::schema_tree::insert_path_schema_value(
            current,
            tail,
            descendant.structural_schema.clone(),
        );
        *insertion_abstentions += abstentions;
        member_schema = Some(inserted);
    }
    if !has_descendant {
        return None;
    }
    Some(member_schema.unwrap_or_else(|| SchemaNode::untyped_member_host().into_value()))
}

pub(super) fn structural_collection_member_projection(schema: &Value) -> Option<Value> {
    if crate::schema_model::is_empty_schema(schema) {
        return None;
    }
    let object = schema.as_object()?;

    for keyword in ["anyOf", "oneOf"] {
        let Some(arms) = object.get(keyword).and_then(Value::as_array) else {
            continue;
        };
        let members = arms
            .iter()
            .filter_map(structural_collection_member_projection)
            .collect::<Vec<_>>();
        if members.is_empty() {
            return None;
        }
        if members.iter().any(crate::schema_model::is_empty_schema) {
            return Some(crate::schema_model::empty_schema());
        }
        return Some(
            SchemaNode::any_of(members.into_iter().map(SchemaNode::foreign).collect()).into_value(),
        );
    }

    if let Some(arms) = object.get("allOf").and_then(Value::as_array) {
        let members = arms
            .iter()
            .filter_map(structural_collection_member_projection)
            .filter(|member| !crate::schema_model::is_empty_schema(member))
            .collect::<Vec<_>>();
        if !members.is_empty() {
            return Some(
                SchemaNode::all_of(members.into_iter().map(SchemaNode::foreign).collect())
                    .into_value(),
            );
        }
    }

    let schema_types = match object.get("type") {
        Some(Value::String(schema_type)) => vec![schema_type.as_str()],
        Some(Value::Array(schema_types)) => schema_types
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>(),
        _ => Vec::new(),
    };
    let object_lane = schema_types.contains(&"object")
        || (schema_types.is_empty()
            && object.keys().any(|keyword| {
                matches!(
                    keyword.as_str(),
                    "additionalProperties"
                        | "maxProperties"
                        | "minProperties"
                        | "patternProperties"
                        | "properties"
                        | "propertyNames"
                        | "required"
                )
            }));
    let array_lane = schema_types.contains(&"array")
        || (schema_types.is_empty()
            && object.keys().any(|keyword| {
                matches!(
                    keyword.as_str(),
                    "additionalItems"
                        | "contains"
                        | "items"
                        | "maxItems"
                        | "minItems"
                        | "prefixItems"
                        | "uniqueItems"
                )
            }));
    if !object_lane && !array_lane {
        return None;
    }

    let mut members = Vec::new();
    if object_lane {
        let member = match object.get("additionalProperties") {
            Some(Value::Bool(_)) | None => crate::schema_model::empty_schema(),
            Some(schema) => schema.clone(),
        };
        members.push(member);
    }
    if array_lane {
        let member = match object.get("items") {
            Some(schema) if !schema.is_boolean() && !schema.is_array() => schema.clone(),
            _ => crate::schema_model::empty_schema(),
        };
        members.push(member);
    }
    if members.iter().any(crate::schema_model::is_empty_schema) {
        return Some(crate::schema_model::empty_schema());
    }
    match members.as_slice() {
        [] => None,
        [member] => Some(member.clone()),
        _ => Some(
            SchemaNode::any_of(members.into_iter().map(SchemaNode::foreign).collect()).into_value(),
        ),
    }
}

/// Per-key arms for members a guard-scoped `omit` may remove before the
/// sink reads the map: the whole-payload projection subtracts them, and
/// each key whose RETAIN guards lowered comes back as
/// `if retain-guards then map.key matches the provider's member schema`
/// (external-secrets' `adaptSecurityContext` — `runAsUser` stays
/// integer-typed exactly where the `OpenShift` adaptation certainly does
/// not run). Keys without retain guards stay subtracted: their survival
/// is undecidable, so their typing abstains.
pub(super) fn append_omitted_member_arms(
    conditionals: &mut Vec<LoweredConjunct>,
    contract_schema_signals: &ContractSchemaSignals,
    provider_resolutions: &ProviderSchemaResolutions,
) {
    for (value_path, evidence) in contract_schema_signals.schema_evidence_by_value_path() {
        let mut arms: BTreeSet<(String, Vec<ConditionalGuard>, String)> = BTreeSet::new();
        // A provider use recorded on a conditional overlay branch fires
        // only under the branch guards, so its re-add arms must carry them
        // too (external-secrets renders the adapted context only under
        // `.enabled` and a member-count gate).
        let uses_with_guards = evidence
            .provider_schema_uses
            .iter()
            .map(|provider_use| (provider_use, Vec::new()))
            .chain(evidence.conditional_overlays.iter().flat_map(|overlay| {
                overlay
                    .evidence
                    .provider_schema_uses
                    .iter()
                    .map(|provider_use| (provider_use, overlay.guards.clone()))
            }));
        for (provider_use, branch_guards) in uses_with_guards {
            if provider_use.omitted_members.is_empty() {
                continue;
            }
            let Some(fragment) = provider_resolutions.fragment_for_use(provider_use) else {
                continue;
            };
            let payload = fragment.schema();
            let Some(properties) = payload.get("properties").and_then(Value::as_object) else {
                continue;
            };
            for (member, retain_guards) in &provider_use.omitted_members {
                if retain_guards.is_empty() {
                    continue;
                }
                let Some(member_schema) = properties
                    .get(member)
                    .and_then(|schema| dereferenced_payload_subschema(schema, payload, 8))
                else {
                    continue;
                };
                let mut guards = branch_guards.clone();
                guards.extend(retain_guards.iter().cloned());
                ConditionalGuard::canonicalize_conjunction(&mut guards);
                arms.insert((
                    member.clone(),
                    guards,
                    helm_schema_json_schema_walk::canonical_json_string(&member_schema),
                ));
            }
        }
        let target_segments = value_path
            .segments()
            .map(helm_schema_core::Segment::encode_component)
            .collect::<Vec<_>>();
        for (member, guards, member_schema) in arms {
            let Ok(member_schema) = serde_json::from_str::<Value>(&member_schema) else {
                continue;
            };
            conditionals.push(LoweredConjunct::schema(
                EmissionOrigin::OmittedMember,
                ConditionalFlavor::Ordinary,
                value_path.clone(),
                Vec::new(),
                target_segments.clone(),
                guards,
                Vec::new(),
                SchemaNode::from_value(serde_json::json!({
                    "properties": { member: member_schema }
                })),
                None,
                ConditionalBaseEffect::None,
                false,
            ));
        }
    }
}

/// Per-key arms for SHADOWED merge layers: with destination-first
/// `merge preferred legacy`, a legacy member reaches the provider slot only
/// where every earlier layer lacks that key, so each provider property `k`
/// gets an arm `if no earlier layer has k, then legacy.k matches the
/// provider's member schema` (velero's deprecated `securityContext` beside
/// `podSecurityContext`). The arms are finite — enumerated from the
/// resolved provider payload's own properties — and the earlier layers'
/// whole-payload typing rides its ordinary self-truthy branch.
#[expect(
    clippy::too_many_lines,
    reason = "keeping this semantic lowering operation together makes its state transitions easier to audit"
)]
pub(super) fn append_merge_shadow_arms(
    conditionals: &mut Vec<LoweredConjunct>,
    contract_schema_signals: &ContractSchemaSignals,
    provider_resolutions: &ProviderSchemaResolutions,
) {
    for (value_path, evidence) in contract_schema_signals.schema_evidence_by_value_path() {
        for provider_use in &evidence.provider_schema_uses {
            let merge = match &provider_use.merge_layers {
                Some(helm_schema_core::MergeProjection::Selected { member }) => {
                    append_selected_members(
                        conditionals,
                        provider_resolutions,
                        provider_use,
                        member,
                    );
                    continue;
                }
                Some(helm_schema_core::MergeProjection::Ordered(merge)) => merge,
                None => continue,
            };
            let fragment = provider_resolutions.fragment_for_use(provider_use);
            let payload = fragment.map(ProviderSchemaFragment::schema);
            let target_segments = value_path
                .segments()
                .map(helm_schema_core::Segment::encode_component)
                .collect::<Vec<_>>();
            // The whole payload types this layer exactly where no earlier
            // layer can shadow it: the preferred layer's keys always win
            // (its guard is its own truthiness alone), and a shadowed layer
            // is fully visible when every earlier layer is Helm-empty. The
            // layer-absence form is the only member typing a payload with
            // DYNAMIC member names admits (KPS's rule annotations under
            // `additionalProperties: {type: string}`); enumerated members
            // additionally get the finer per-key arms below. A sink whose
            // provider fragment is unavailable still types through its
            // metadata field kind (keda's CRD annotations merge).
            let provider_whole = payload
                .filter(|payload| payload.is_object())
                .and_then(|payload| dereferenced_payload_subschema(payload, payload, 8))
                .map(|mut whole| {
                    if let Some(object) = whole.as_object_mut() {
                        object.remove("$defs");
                        object.remove("definitions");
                    }
                    whole
                });
            let metadata_whole = metadata_sink_schema(&provider_use.path.0);
            let whole = match (provider_whole, metadata_whole) {
                (Some(provider_whole), Some(metadata_whole)) => {
                    Some(crate::merge::merge_schema_list(vec![
                        provider_whole,
                        metadata_whole,
                    ]))
                }
                (whole, None) | (None, whole) => whole,
            };
            if let Some(mut whole) = whole {
                if merge.own_transform() == helm_schema_core::MergeLayerTransform::NilScrubbed {
                    null_relax_member_schemas(&mut whole);
                }
                let own_guard = match merge.own_transform() {
                    helm_schema_core::MergeLayerTransform::ParsedMap => ConditionalGuard::TypeIs {
                        path: value_path.clone(),
                        schema_type: "object".to_string(),
                    },
                    helm_schema_core::MergeLayerTransform::Identity
                    | helm_schema_core::MergeLayerTransform::NilScrubbed => {
                        ConditionalGuard::Truthy {
                            path: value_path.clone(),
                        }
                    }
                };
                let mut guards = vec![own_guard];
                guards.extend(merge.shadowed_by().map(|earlier| {
                    let earlier_live = match earlier.transform {
                        helm_schema_core::MergeLayerTransform::ParsedMap => {
                            ConditionalGuard::AllOf(
                                vec![
                                    ConditionalGuard::TypeIs {
                                        path: earlier.path.clone(),
                                        schema_type: "object".to_string(),
                                    },
                                    ConditionalGuard::Truthy {
                                        path: earlier.path.clone(),
                                    },
                                ]
                                .into(),
                            )
                        }
                        helm_schema_core::MergeLayerTransform::Identity
                        | helm_schema_core::MergeLayerTransform::NilScrubbed => {
                            ConditionalGuard::Truthy {
                                path: earlier.path.clone(),
                            }
                        }
                    };
                    ConditionalGuard::Not(std::sync::Arc::new(earlier_live))
                }));
                guards.extend(provider_use.outer_guards.iter().cloned());
                ConditionalGuard::canonicalize_conjunction(&mut guards);
                let base_effect = if evidence.facts.has_unlayered_non_control_use {
                    ConditionalBaseEffect::Preserve
                } else {
                    ConditionalBaseEffect::Own
                };
                conditionals.push(LoweredConjunct::schema(
                    EmissionOrigin::MergeShadow,
                    ConditionalFlavor::Ordinary,
                    value_path.clone(),
                    Vec::new(),
                    target_segments.clone(),
                    guards,
                    Vec::new(),
                    SchemaNode::from_value(whole),
                    None,
                    base_effect,
                    false,
                ));
            }
            if merge.position() == 0 {
                continue;
            }
            let Some(payload) = payload else {
                continue;
            };
            let Some(properties) = payload.get("properties").and_then(Value::as_object) else {
                continue;
            };
            for (member, member_schema) in properties {
                let Some(mut member_schema) =
                    dereferenced_payload_subschema(member_schema, payload, 8)
                else {
                    continue;
                };
                if merge.own_transform() == helm_schema_core::MergeLayerTransform::NilScrubbed {
                    null_relax_member_schemas(&mut member_schema);
                    member_schema = serde_json::json!({
                        "anyOf": [member_schema, { "type": "null" }]
                    });
                }
                let mut guards: Vec<ConditionalGuard> = merge
                    .shadowed_by()
                    .map(|earlier| {
                        ConditionalGuard::Not(std::sync::Arc::new(ConditionalGuard::HasKey {
                            path: earlier.path.clone(),
                            key: member.clone(),
                        }))
                    })
                    .collect();
                guards.extend(provider_use.outer_guards.iter().cloned());
                ConditionalGuard::canonicalize_conjunction(&mut guards);
                let target_schema = serde_json::json!({
                    "properties": { member: member_schema }
                });
                conditionals.push(LoweredConjunct::schema(
                    EmissionOrigin::MergeShadow,
                    ConditionalFlavor::Ordinary,
                    value_path.clone(),
                    Vec::new(),
                    target_segments.clone(),
                    guards,
                    Vec::new(),
                    SchemaNode::from_value(target_schema),
                    None,
                    ConditionalBaseEffect::None,
                    false,
                ));
            }
        }
    }
}

fn append_selected_members(
    conditionals: &mut Vec<LoweredConjunct>,
    provider_resolutions: &ProviderSchemaResolutions,
    provider_use: &helm_schema_core::ProviderSchemaUse,
    selection: &ConditionalGuard,
) {
    if provider_use
        .resource
        .kind_candidates
        .iter()
        .any(|kind| !kind.is_empty() && *kind != provider_use.resource.kind)
    {
        return;
    }
    let Some(payload) = provider_resolutions
        .fragment_for_use(provider_use)
        .map(ProviderSchemaFragment::schema)
    else {
        return;
    };
    let Some(properties) = payload.get("properties").and_then(Value::as_object) else {
        return;
    };
    let path = &provider_use.value_path;
    for (key, schema) in properties {
        if provider_use.omitted_members.contains_key(key) {
            continue;
        }
        let Some(schema) = dereferenced_payload_subschema(schema, payload, 8) else {
            continue;
        };
        let mut guards = provider_use.outer_guards.clone();
        guards.push(selection.clone().map_value_paths(&mut |path| {
            helm_schema_core::ValuesPath::from_segments(path.segments().map(
                |segment| match segment {
                    helm_schema_core::Segment::EachMember => {
                        helm_schema_core::Segment::Literal(key.clone())
                    }
                    helm_schema_core::Segment::Literal(_) => segment.clone(),
                },
            ))
        }));
        conditionals.push(LoweredConjunct::schema(
            EmissionOrigin::MergeShadow,
            ConditionalFlavor::Ordinary,
            path.clone(),
            Vec::new(),
            path.segments()
                .map(helm_schema_core::Segment::encode_component)
                .collect(),
            guards,
            Vec::new(),
            SchemaNode::from_value(serde_json::json!({"properties":{ key: schema }})),
            None,
            ConditionalBaseEffect::None,
            false,
        ));
    }
}

/// Admit `null` for every MEMBER of a nil-scrubbed layer's payload
/// schema, recursively: the scrub removes nil map members at any depth
/// before the sink renders, so a null member spelling never reaches the
/// provider. The payload's own top level keeps its typing — the layer
/// arm already scopes it by the layer's truthiness. List items stay
/// strict (the scrub copies non-map members verbatim, nested nulls
/// included). A provider-`required` member nulled away renders as a
/// missing field the provider rejects; the relaxation deliberately
/// abstains from re-encoding that as an input rejection.
fn null_relax_member_schemas(schema: &mut Value) {
    let Some(object) = schema.as_object_mut() else {
        return;
    };
    for group in ["allOf", "anyOf", "oneOf"] {
        if let Some(Value::Array(arms)) = object.get_mut(group) {
            for arm in arms {
                null_relax_member_schemas(arm);
            }
        }
    }
    for members_key in ["properties", "patternProperties"] {
        if let Some(Value::Object(members)) = object.get_mut(members_key) {
            for member in members.values_mut() {
                null_relax_member_schemas(member);
                if member.is_object() {
                    let original = std::mem::take(member);
                    *member = serde_json::json!({ "anyOf": [original, { "type": "null" }] });
                }
            }
        }
    }
    if let Some(additional) = object.get_mut("additionalProperties")
        && additional.is_object()
    {
        null_relax_member_schemas(additional);
        let original = std::mem::take(additional);
        *additional = serde_json::json!({ "anyOf": [original, { "type": "null" }] });
    }
}

/// The sink's metadata field-kind schema when the slot is a
/// `metadata.annotations`/`metadata.labels` string map. Scalar metadata
/// fields never host a map merge, so only the string-map kinds apply.
fn metadata_sink_schema(path: &[String]) -> Option<Value> {
    let parent = path
        .len()
        .checked_sub(2)
        .and_then(|index| path.get(index))?;
    if parent != "metadata" {
        return None;
    }
    matches!(path.last()?.as_str(), "labels" | "annotations").then(|| {
        serde_json::json!({
            "type": "object",
            "additionalProperties": { "type": "string" },
        })
    })
}

/// Replace payload-internal `$ref`s with their payload-level definitions so
/// a property subschema stays self-contained when copied into an arm.
/// Cyclic or unresolved references abstain via the depth bound.
fn dereferenced_payload_subschema(schema: &Value, payload: &Value, depth: u8) -> Option<Value> {
    if depth == 0 {
        return None;
    }
    match schema {
        Value::Object(object) => {
            if let Some(reference) = object.get("$ref").and_then(Value::as_str) {
                let parsed = helm_schema_json_schema_walk::parse_definition_reference(reference)?;
                if !parsed.suffix.is_empty() {
                    return None;
                }
                let definition = payload.get(parsed.keyword.as_str())?.get(&parsed.name)?;
                return dereferenced_payload_subschema(definition, payload, depth - 1);
            }
            let mut out = serde_json::Map::new();
            for (key, value) in object {
                out.insert(
                    key.clone(),
                    dereferenced_payload_subschema(value, payload, depth)?,
                );
            }
            Some(Value::Object(out))
        }
        Value::Array(items) => Some(Value::Array(
            items
                .iter()
                .map(|item| dereferenced_payload_subschema(item, payload, depth))
                .collect::<Option<_>>()?,
        )),
        other => Some(other.clone()),
    }
}

pub(super) fn is_unconditional_self_presence_overlay(
    target_value_path: &helm_schema_core::ValuesPath,
    overlay: &ConditionalPathOverlay,
) -> bool {
    matches!(
        overlay.guards.as_slice(),
        [guard]
            if matches!(guard, ConditionalGuard::Not(_))
                && guard.is_self_presence_for(target_value_path)
    )
}

pub(super) fn is_bare_iterable_implication(
    implication: &helm_schema_core::ContractRequirementImplication,
) -> bool {
    matches!(
        &implication.target,
        helm_schema_core::ContractRequirementTarget::Value
    ) && matches!(
        implication.requirements.as_slice(),
        [helm_schema_core::FailValueRequirement::Iterable { .. }]
    )
}

pub(super) fn member_implication_covers_range_domain(
    implications: &[helm_schema_core::ContractRequirementImplication],
    guards: &[ConditionalGuard],
    allow_integer: bool,
) -> bool {
    implications.iter().any(|implication| {
        use helm_schema_core::ContractRequirementTarget;
        if !implication.outer_guards.iter().eq(guards.iter()) {
            return false;
        }
        match &implication.target {
            ContractRequirementTarget::Members {
                allow_integer: member_allow_integer,
            }
            | ContractRequirementTarget::MembersExceptKeys {
                keys: _,
                allow_integer: member_allow_integer,
            } => !*member_allow_integer || allow_integer,
            ContractRequirementTarget::MembersWhereEquals {
                guard_path: _,
                value: _,
                target_path: _,
            } => true,
            ContractRequirementTarget::Value
            | ContractRequirementTarget::Keys
            | ContractRequirementTarget::MembersMatchingPrefix { prefix: _ }
            | ContractRequirementTarget::MembersAt {
                target_path: _,
                allow_integer: _,
            }
            | ContractRequirementTarget::MembersAtWhereTruthy {
                guard_path: _,
                target_path: _,
                allow_integer: _,
            } => false,
        }
    })
}

/// Whether the structural schema's runtime types contain the types a
/// requirement admits.
pub(super) fn structural_domain_containment(
    structural_schema: &Value,
    implication: &helm_schema_core::ContractRequirementImplication,
) -> ContainmentCheck {
    if crate::schema_model::is_empty_schema(structural_schema) {
        return ContainmentCheck::NotEvaluated {
            short_circuit_reason: ContainmentShortCircuit::EmptyStructuralDomain,
        };
    }
    let requirement_types = fail_requirement_runtime_types(implication);
    let structural_types = SchemaNode::from_value(structural_schema.clone()).runtime_types();
    let contains = requirement_types.is_subset(&structural_types);
    ContainmentCheck::Evaluated {
        structural_types,
        requirement_types,
        contains,
    }
}

fn fail_requirement_runtime_types(
    implication: &helm_schema_core::ContractRequirementImplication,
) -> BTreeSet<JsonSchemaType> {
    use helm_schema_core::ContractRequirementTarget;

    match &implication.target {
        ContractRequirementTarget::Members { allow_integer }
        | ContractRequirementTarget::MembersExceptKeys { allow_integer, .. }
        | ContractRequirementTarget::MembersAt { allow_integer, .. }
        | ContractRequirementTarget::MembersAtWhereTruthy { allow_integer, .. } => {
            let mut types = BTreeSet::from([
                JsonSchemaType::Array,
                JsonSchemaType::Null,
                JsonSchemaType::Object,
            ]);
            if *allow_integer {
                types.insert(JsonSchemaType::Integer);
            }
            types
        }
        ContractRequirementTarget::MembersMatchingPrefix { .. }
        | ContractRequirementTarget::MembersWhereEquals { .. }
        | ContractRequirementTarget::Keys => BTreeSet::from([
            JsonSchemaType::Array,
            JsonSchemaType::Null,
            JsonSchemaType::Object,
        ]),
        ContractRequirementTarget::Value => crate::requirement_domain::admitted_json_value_kinds(
            &implication.requirements,
            crate::requirement_domain::RequirementPosition::WholeValue,
        )
        .into_iter()
        .map(json_kind_runtime_type)
        .collect(),
    }
}

fn json_kind_runtime_type(kind: crate::requirement_domain::JsonValueKind) -> JsonSchemaType {
    match kind {
        crate::requirement_domain::JsonValueKind::Null => JsonSchemaType::Null,
        crate::requirement_domain::JsonValueKind::Boolean => JsonSchemaType::Boolean,
        crate::requirement_domain::JsonValueKind::Integer => JsonSchemaType::Integer,
        crate::requirement_domain::JsonValueKind::NonIntegerNumber => JsonSchemaType::Number,
        crate::requirement_domain::JsonValueKind::String => JsonSchemaType::String,
        crate::requirement_domain::JsonValueKind::Array => JsonSchemaType::Array,
        crate::requirement_domain::JsonValueKind::Object => JsonSchemaType::Object,
    }
}
