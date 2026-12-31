use helm_schema_core::MemberReach;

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

/// Restore each required key and member type where the reader proved the input supplies it.
pub(super) fn append_omitted_member_arms(
    conditionals: &mut Vec<LoweredConjunct>,
    contract_schema_signals: &ContractSchemaSignals,
    provider_resolutions: &ProviderSchemaResolutions,
) {
    for (value_path, evidence) in contract_schema_signals.schema_evidence_by_value_path() {
        let mut arms = std::collections::BTreeMap::new();
        let uses_with_guards = evidence
            .provider_schema_uses
            .iter()
            .map(|provider_use| (provider_use, &[][..]))
            .chain(evidence.conditional_overlays.iter().flat_map(|overlay| {
                overlay
                    .evidence
                    .provider_schema_uses
                    .iter()
                    .map(|provider_use| (provider_use, overlay.guards.as_slice()))
            }));
        for (provider_use, branch_guards) in uses_with_guards {
            if provider_use.merge_layers.is_some()
                || provider_use.range_key
                || provider_use.omitted_members.is_empty()
                    && provider_use.template_supplied_member_keys.is_empty()
            {
                continue;
            }
            let Some(fragment) = provider_resolutions.fragment_for_use(provider_use) else {
                continue;
            };
            let payload = fragment.schema();
            let mut add = |guard: &ConditionalGuard, schema: Value| {
                let mut guards = branch_guards.to_vec();
                if provider_use.source_reach == helm_schema_core::SourceReach::Truthy {
                    guards.push(ConditionalGuard::Truthy {
                        path: value_path.clone(),
                    });
                }
                guards.push(guard.clone());
                ConditionalGuard::canonicalize_conjunction(&mut guards);
                let key = helm_schema_json_schema_walk::canonical_json_string(&schema);
                arms.insert((guards, key), schema);
            };
            if let Some(required) = payload.get("required").and_then(Value::as_array) {
                for key in required.iter().filter_map(Value::as_str) {
                    let Some(Some(guard)) = provider_use.template_supplied_member_keys.get(key)
                    else {
                        continue;
                    };
                    // No input member can stand in for one that an edit took away.
                    let demand =
                        if provider_use.omitted_members.get(key) == Some(&MemberReach::Never) {
                            Value::Bool(false)
                        } else {
                            serde_json::json!({"required": [key]})
                        };
                    add(guard, demand);
                }
            }
            for (key, reach) in &provider_use.omitted_members {
                if let MemberReach::When(guard) = reach
                    && let Some(member) = payload
                        .get("properties")
                        .and_then(|props| props.get(key))
                        .and_then(|schema| dereferenced_payload_subschema(schema, payload, 8))
                {
                    add(guard, serde_json::json!({"properties": { (key): member }}));
                }
            }
        }
        let target_segments = value_path
            .segments()
            .map(helm_schema_core::Segment::encode_component)
            .collect::<Vec<_>>();
        for ((guards, _), member_schema) in arms {
            conditionals.push(LoweredConjunct::schema(
                EmissionOrigin::OmittedMember,
                ConditionalFlavor::Ordinary,
                value_path.clone(),
                Vec::new(),
                target_segments.clone(),
                guards,
                Vec::new(),
                SchemaNode::from_value(member_schema),
                None,
                ConditionalBaseEffect::None,
                false,
            ));
        }
    }
}

/// Per-key arms for merged map layers: a declared provider member is typed
/// at the sink exactly where this layer supplies that key unchanged, the
/// layer's selection with its member wildcard bound to the key.
pub(super) fn append_merge_shadow_arms(
    conditionals: &mut Vec<LoweredConjunct>,
    contract_schema_signals: &ContractSchemaSignals,
    provider_resolutions: &ProviderSchemaResolutions,
) {
    for evidence in contract_schema_signals
        .schema_evidence_by_value_path()
        .values()
    {
        for provider_use in &evidence.provider_schema_uses {
            let Some(helm_schema_core::MergeProjection::Selected { member }) =
                &provider_use.merge_layers
            else {
                continue;
            };
            append_selected_members(conditionals, provider_resolutions, provider_use, member);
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
            | ContractRequirementTarget::MembersAtWhere {
                guard: _,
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
        | ContractRequirementTarget::MembersAtWhere { allow_integer, .. } => {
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
