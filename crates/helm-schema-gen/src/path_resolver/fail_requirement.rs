use super::{
    SchemaNode, Value, empty_schema, guard_value_to_json, is_empty_schema, merge_schema_list,
    optional_leaf_object_path_schema, required_object_path_schema, type_schema,
};
use crate::condition_encoding::{AbsenceDefaults, ConditionFragmentCache, ConditionPolarity};

/// Schema for `fail`-branch requirements. Non-member requirements accept
/// null alongside the demanded type: fail tests routinely sit behind
/// `default`-chained locals, where a null input takes the fallback and
/// renders. Member requirements stay exact (a null member value really
/// aborts).
#[expect(
    clippy::too_many_lines,
    reason = "keeping this semantic lowering operation together makes its state transitions easier to audit"
)]
pub(crate) fn fail_requirement_schema<'a>(
    implications: impl IntoIterator<Item = &'a helm_schema_core::ContractRequirementImplication>,
) -> (Value, usize) {
    let mut parts = Vec::new();
    let mut insertion_abstentions = 0;
    for implication in implications {
        let requirement = fail_value_requirement_schema(
            &implication.requirements,
            if matches!(
                &implication.target,
                helm_schema_core::ContractRequirementTarget::Value
            ) {
                crate::requirement_domain::RequirementPosition::WholeValue
            } else {
                crate::requirement_domain::RequirementPosition::Member
            },
        );
        if is_empty_schema(&requirement) {
            continue;
        }
        match &implication.target {
            helm_schema_core::ContractRequirementTarget::Value => parts.push(requirement),
            helm_schema_core::ContractRequirementTarget::Members { allow_integer } => {
                let mut arms = vec![
                    serde_json::json!({ "type": "array", "items": requirement }),
                    serde_json::json!({
                        "type": "object",
                        "additionalProperties": requirement,
                    }),
                ];
                if *allow_integer {
                    arms.extend(integer_range_schema(&implication.requirements));
                }
                arms.push(serde_json::json!({ "type": "null" }));
                parts.push(serde_json::json!({ "anyOf": arms }));
            }
            helm_schema_core::ContractRequirementTarget::MembersExceptKeys {
                keys,
                allow_integer,
            } => {
                let properties = keys
                    .iter()
                    .map(|key| (key.clone(), serde_json::json!({})))
                    .collect::<serde_json::Map<_, _>>();
                let mut arms = vec![
                    serde_json::json!({ "type": "array", "items": requirement }),
                    serde_json::json!({
                        "type": "object",
                        "properties": properties,
                        "additionalProperties": requirement,
                    }),
                ];
                if *allow_integer {
                    arms.extend(integer_range_schema(&implication.requirements));
                }
                arms.push(serde_json::json!({ "type": "null" }));
                parts.push(serde_json::json!({ "anyOf": arms }));
            }
            helm_schema_core::ContractRequirementTarget::MembersMatchingPrefix { prefix } => {
                let pattern = format!("^{}", helm_schema_core::escape_regex_literal(prefix));
                parts.push(serde_json::json!({
                    "anyOf": [
                        {
                            "type": "object",
                            "patternProperties": { (pattern): requirement },
                        },
                        { "type": "array", "maxItems": 0 },
                        { "type": "null" },
                    ]
                }));
            }
            helm_schema_core::ContractRequirementTarget::MembersAt {
                target_path,
                allow_integer,
            }
            | helm_schema_core::ContractRequirementTarget::MembersAtWhere {
                target_path,
                allow_integer,
                ..
            } => {
                // Nil-tolerant consumers can accept an absent leaf. A type exclusion also
                // admits absence because the rejected value must have the excluded type.
                let tolerant_leaf =
                    implication
                        .requirements
                        .iter()
                        .all(|requirement| match requirement {
                            helm_schema_core::FailValueRequirement::TruthyImpliesSchemaType(_)
                            | helm_schema_core::FailValueRequirement::NotEquals(_)
                            | helm_schema_core::FailValueRequirement::Iterable { .. } => true,
                            helm_schema_core::FailValueRequirement::MemberHost {
                                handled_kinds,
                                complete_domain: _,
                            } => handled_kinds.iter().any(|kind| kind == "null"),
                            _ => false,
                        })
                        || implication.requirements.iter().any(|requirement| {
                            matches!(
                                requirement,
                                helm_schema_core::FailValueRequirement::NotSchemaType(_)
                            )
                        });
                let member = match &implication.target {
                    // A per-member selector binds only the members the
                    // chart's own gate routes to the consumer; every other
                    // member — and every non-object one, which cannot hold
                    // the selector field — passes the arm unconstrained. The
                    // gated leaf stays OPTIONAL: the selector says which
                    // members reach the consumer, not that the consumer
                    // aborts when its operand is missing, which is the
                    // separate absence claim's fact (an empty target path
                    // carries exactly that claim, as its own required
                    // member).
                    helm_schema_core::ContractRequirementTarget::MembersAtWhere {
                        guard, ..
                    } => {
                        let Some(condition) = member_condition_schema(guard) else {
                            continue;
                        };
                        serde_json::json!({
                            "if": condition,
                            "then": optional_leaf_object_path_schema(target_path, requirement, *allow_integer),
                        })
                    }
                    _ if tolerant_leaf => {
                        optional_leaf_object_path_schema(target_path, requirement, *allow_integer)
                    }
                    _ => required_object_path_schema(target_path, requirement, *allow_integer),
                };
                let mut arms = vec![
                    serde_json::json!({ "type": "array", "items": member }),
                    serde_json::json!({
                        "type": "object",
                        "additionalProperties": member,
                    }),
                ];
                if *allow_integer {
                    // Integer iteration yields int members, which can never
                    // host the required field; only zero iterations pass.
                    arms.push(serde_json::json!({ "type": "integer", "maximum": 0 }));
                }
                arms.push(serde_json::json!({ "type": "null" }));
                parts.push(serde_json::json!({ "anyOf": arms }));
            }
            helm_schema_core::ContractRequirementTarget::MembersWhereEquals {
                guard_path,
                value,
                target_path,
            } => {
                let Some(value) = serde_json::to_value(value).ok() else {
                    continue;
                };
                let guard = required_object_path_schema(
                    guard_path,
                    serde_json::json!({ "const": value }),
                    false,
                );
                let (target, abstentions) = crate::schema_tree::insert_path_schema_value(
                    empty_schema(),
                    target_path,
                    requirement,
                );
                insertion_abstentions += abstentions;
                let member = serde_json::json!({ "if": guard, "then": target });
                parts.push(serde_json::json!({
                    "anyOf": [
                        { "type": "array", "items": member },
                        { "type": "object", "additionalProperties": member },
                        { "type": "null" },
                    ]
                }));
            }
            helm_schema_core::ContractRequirementTarget::Keys => {
                let member_kinds = crate::requirement_domain::admitted_json_value_kinds(
                    &implication.requirements,
                    crate::requirement_domain::RequirementPosition::Member,
                );
                let mut object =
                    if member_kinds.contains(&crate::requirement_domain::JsonValueKind::String) {
                        serde_json::json!({ "type": "object" })
                    } else {
                        serde_json::json!({ "type": "object", "maxProperties": 0 })
                    };
                // Pattern requirements constrain each KEY's spelling
                // (traefik's uppercase gate); string keys are structural in
                // YAML maps, so only the pattern itself needs encoding.
                let mut key_schemas = Vec::new();
                for requirement in &implication.requirements {
                    match requirement {
                        helm_schema_core::FailValueRequirement::MatchesPattern {
                            pattern,
                            templated: false,
                        } => {
                            if let Some(pattern) = pattern.ecma_pattern() {
                                key_schemas.push(serde_json::json!({ "pattern": pattern }));
                            }
                        }
                        helm_schema_core::FailValueRequirement::NotMatchesPattern { pattern } => {
                            if let Some(pattern) = pattern.ecma_pattern() {
                                key_schemas
                                    .push(serde_json::json!({ "not": { "pattern": pattern } }));
                            }
                        }
                        helm_schema_core::FailValueRequirement::StringLengthBounds { min, max } => {
                            let mut bounds = serde_json::Map::new();
                            if let Some(min) = min {
                                bounds.insert("minLength".to_string(), serde_json::json!(min));
                            }
                            if let Some(max) = max {
                                bounds.insert("maxLength".to_string(), serde_json::json!(max));
                            }
                            key_schemas.push(Value::Object(bounds));
                        }
                        _ => {}
                    }
                }
                if let Some(object) = object.as_object_mut() {
                    match key_schemas.len() {
                        0 => {}
                        1 => {
                            object.insert(
                                "propertyNames".to_string(),
                                key_schemas.pop().unwrap_or_else(|| serde_json::json!({})),
                            );
                        }
                        _ => {
                            object.insert(
                                "propertyNames".to_string(),
                                serde_json::json!({ "allOf": key_schemas }),
                            );
                        }
                    }
                }
                let array =
                    integer_range_constraint_schema(&implication.requirements, "array", "maxItems");
                let mut arms = vec![object];
                arms.extend(array);
                arms.push(serde_json::json!({ "type": "null" }));
                parts.push(serde_json::json!({
                    "anyOf": arms
                }));
            }
        }
    }
    (merge_schema_list(parts), insertion_abstentions)
}

fn integer_range_schema(requirements: &[helm_schema_core::FailValueRequirement]) -> Option<Value> {
    integer_range_constraint_schema(requirements, "integer", "maximum")
}

fn integer_range_constraint_schema(
    requirements: &[helm_schema_core::FailValueRequirement],
    schema_type: &str,
    maximum_keyword: &str,
) -> Option<Value> {
    use crate::requirement_domain::IntegerRangeConstraint;

    match crate::requirement_domain::integer_range_constraint(requirements)? {
        IntegerRangeConstraint::Any => Some(serde_json::json!({ "type": schema_type })),
        IntegerRangeConstraint::Maximum(maximum) => {
            let mut schema =
                serde_json::Map::from_iter([("type".to_string(), serde_json::json!(schema_type))]);
            schema.insert(maximum_keyword.to_string(), serde_json::json!(maximum));
            Some(Value::Object(schema))
        }
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "keeping this semantic lowering operation together makes its state transitions easier to audit"
)]
fn fail_value_requirement_schema(
    requirements: &[helm_schema_core::FailValueRequirement],
    position: crate::requirement_domain::RequirementPosition,
) -> Value {
    use helm_schema_core::FailValueRequirement;
    let mut parts = Vec::new();
    let mut required_members: Vec<&str> = Vec::new();
    for requirement in requirements {
        match requirement {
            FailValueRequirement::AtField { key, requirement } => {
                let field = fail_value_requirement_schema(
                    std::slice::from_ref(requirement.as_ref()),
                    crate::requirement_domain::RequirementPosition::Member,
                );
                parts.push(serde_json::json!({ "properties": { key: field } }));
            }
            FailValueRequirement::AtIndex { index, requirement } => {
                let mut prefix = vec![Value::Bool(true); *index];
                prefix.push(fail_value_requirement_schema(
                    std::slice::from_ref(requirement.as_ref()),
                    crate::requirement_domain::RequirementPosition::Member,
                ));
                parts.push(serde_json::json!({ "minItems": prefix.len(), "items": prefix }));
            }
            FailValueRequirement::SchemaType(schema_type) => {
                if position == crate::requirement_domain::RequirementPosition::Member {
                    parts.push(type_schema(schema_type));
                } else {
                    parts.push(crate::schema_model::type_union_schema([
                        schema_type.as_str(),
                        "null",
                    ]));
                }
            }
            // No null tolerance: the consumer type-asserts before its nil
            // handling, so an explicit null aborts (absence stays open
            // through the arm's properties anchoring).
            FailValueRequirement::SchemaTypeEvenNull(schema_type) => {
                parts.push(type_schema(schema_type));
            }
            // Only truthy values reach the consumer; every Helm-falsy
            // spelling escapes through the selection and stays accepted.
            FailValueRequirement::TruthyImpliesSchemaType(schema_type) => {
                parts.push(
                    SchemaNode::any_of(vec![
                        SchemaNode::from_value(type_schema(schema_type)),
                        SchemaNode::not(crate::condition_encoding::helm_truthy_condition_schema()),
                    ])
                    .into_value(),
                );
            }
            FailValueRequirement::HelmTruthy => {
                parts.push(crate::condition_encoding::helm_truthy_condition_schema().into_value());
            }
            FailValueRequirement::HelmFalsy => {
                parts.push(
                    SchemaNode::not(crate::condition_encoding::helm_truthy_condition_schema())
                        .into_value(),
                );
            }
            // `properties` constrains only PRESENT keys on objects — an
            // absent or null field differs from every literal, so no
            // `required` rides along.
            FailValueRequirement::FieldNotEquals { path, value } => {
                let Some(value) = guard_value_to_json(value) else {
                    continue;
                };
                let mut node = serde_json::json!({ "not": { "const": value } });
                for segment in path.iter().rev() {
                    node = serde_json::json!({ "properties": { segment: node } });
                }
                parts.push(node);
            }
            // `properties` constrains only PRESENT keys on objects, which
            // is exactly the tolerance the negated truthiness test needs:
            // an absent or falsy field renders, a truthy one aborts.
            FailValueRequirement::FieldHelmFalsy { path } => {
                let mut node =
                    SchemaNode::not(crate::condition_encoding::helm_truthy_condition_schema())
                        .into_value();
                for segment in path.iter().rev() {
                    node = serde_json::json!({ "properties": { segment: node } });
                }
                parts.push(node);
            }
            FailValueRequirement::NotEquals(value) => {
                let Some(value) = guard_value_to_json(value) else {
                    continue;
                };
                parts.push(serde_json::json!({ "not": { "const": value } }));
            }
            FailValueRequirement::NotSchemaType(schema_type) => {
                parts.push(serde_json::json!({ "not": type_schema(schema_type) }));
            }
            FailValueRequirement::HasMember(member)
            | FailValueRequirement::HasMemberEvenDefaulted(member) => {
                required_members.push(member);
            }
            FailValueRequirement::MatchesPattern { pattern, templated } => {
                // JSON Schema patterns are ECMA 262; abstaining on an
                // untranslatable Go/RE2 pattern only widens the arm back
                // to its other requirements.
                if let Some(pattern) = pattern.ecma_pattern() {
                    let matches = serde_json::json!({ "type": "string", "pattern": pattern });
                    if *templated {
                        // The pattern constrains `tpl`'s OUTPUT: a raw value
                        // carrying a template action renders to something
                        // that may match, so admit it alongside the
                        // action-free strings the pattern already accepts.
                        parts.push(serde_json::json!({
                            "anyOf": [
                                matches,
                                { "type": "string", "pattern": "\\{\\{" },
                            ]
                        }));
                    } else {
                        parts.push(matches);
                    }
                }
            }
            FailValueRequirement::NotMatchesPattern { pattern } => {
                // Abstaining on an untranslatable pattern only widens the
                // arm back to its other requirements, as for MatchesPattern.
                if let Some(pattern) = pattern.ecma_pattern() {
                    parts.push(serde_json::json!({
                        "type": "string",
                        "not": { "pattern": pattern },
                    }));
                }
            }
            FailValueRequirement::StringLengthBounds { min, max } => {
                let mut bounds = serde_json::Map::new();
                bounds.insert("type".to_string(), serde_json::json!("string"));
                if let Some(min) = min {
                    bounds.insert("minLength".to_string(), serde_json::json!(min));
                }
                if let Some(max) = max {
                    bounds.insert("maxLength".to_string(), serde_json::json!(max));
                }
                parts.push(Value::Object(bounds));
            }
            FailValueRequirement::MemberHost { handled_kinds, .. } => {
                let types = std::iter::once("object").chain(
                    handled_kinds
                        .iter()
                        .filter(|kind| kind.as_str() != "object")
                        .map(String::as_str),
                );
                parts.push(crate::schema_model::type_union_schema(types));
            }
            FailValueRequirement::MatchesValue(pattern) => {
                if let Some(schema) =
                    crate::condition_encoding::encode_value_pattern_schema(pattern)
                {
                    parts.push(schema);
                }
            }
            FailValueRequirement::Iterable { allow_integer } => {
                parts.push(crate::runtime_iterable_schema(*allow_integer));
            }
            // Presence rides the equality (Go's `eq` aborts on nil), so
            // every wrapping level requires its segment and the host must
            // be an object.
            FailValueRequirement::FieldEquals { path, value } => {
                let Some(value) = guard_value_to_json(value) else {
                    continue;
                };
                let mut node = serde_json::json!({ "const": value });
                for segment in path.iter().rev() {
                    node = serde_json::json!({
                        "type": "object",
                        "required": [segment],
                        "properties": { segment: node },
                    });
                }
                parts.push(node);
            }
            FailValueRequirement::FieldPresentNotNull { path } => {
                parts.push(required_object_path_schema(
                    path,
                    serde_json::json!({ "not": { "type": "null" } }),
                    true,
                ));
            }
            // An absent field is falsy, so every wrapping level requires its segment.
            FailValueRequirement::FieldHelmTruthy { path } => {
                let mut node =
                    crate::condition_encoding::helm_truthy_condition_schema().into_value();
                for segment in path.iter().rev() {
                    node = serde_json::json!({
                        "type": "object",
                        "required": [segment],
                        "properties": { segment: node },
                    });
                }
                parts.push(node);
            }
            FailValueRequirement::When { guard, requirement } => {
                if let Some(condition) = member_condition_schema(guard) {
                    parts.push(serde_json::json!({
                        "if": condition,
                        "then": fail_value_requirement_schema(
                            std::slice::from_ref(requirement.as_ref()),
                            position,
                        ),
                    }));
                }
            }
            FailValueRequirement::AnyOf(alternatives) => {
                let arms: Vec<Value> = alternatives
                    .iter()
                    .map(|alternative| fail_value_requirement_schema(alternative, position))
                    .collect();
                // Field-based alternatives all READ a member field, and a
                // field read aborts on non-object members, so the
                // alternation nests inside one object schema. Descendant
                // property insertions then merge as siblings of the inner
                // `anyOf` (a conjunction); emitting a bare `anyOf` would
                // let the union combiner treat the carrier as one more
                // arm and make the alternation vacuous.
                let field_based = alternatives.iter().flatten().all(|requirement| {
                    matches!(
                        requirement,
                        FailValueRequirement::HasMember(_)
                            | FailValueRequirement::FieldEquals { .. }
                            | FailValueRequirement::FieldNotEquals { .. }
                            | FailValueRequirement::FieldHelmFalsy { .. }
                            | FailValueRequirement::FieldPresentNotNull { .. }
                            | FailValueRequirement::FieldHelmTruthy { .. }
                    )
                });
                if field_based {
                    parts.push(serde_json::json!({ "type": "object", "anyOf": arms }));
                } else {
                    parts.push(serde_json::json!({ "anyOf": arms }));
                }
            }
        }
    }
    if !required_members.is_empty() {
        required_members.sort_unstable();
        required_members.dedup();
        parts.push(serde_json::json!({
            "type": "object",
            "required": required_members,
        }));
    }
    // Requirements are CONJUNCTIVE: they must all hold for the tested
    // value. `merge_schema_list` is the evidence-union combiner whose
    // fallback is `anyOf`, which would silently weaken a multi-requirement
    // implication (two not-equals arms union into a tautology).
    let mut conjuncts: Vec<Value> = Vec::new();
    for part in parts {
        if !conjuncts.contains(&part) {
            conjuncts.push(part);
        }
    }
    match conjuncts.len() {
        0 => empty_schema(),
        1 => conjuncts.remove(0),
        _ => serde_json::json!({ "allOf": conjuncts }),
    }
}

fn member_condition_schema(guard: &helm_schema_core::ConditionalGuard) -> Option<Value> {
    let mut cache = ConditionFragmentCache::inline_local();
    let missing = serde_yaml::Value::Null;
    let absence = AbsenceDefaults {
        runtime_defaults: &missing,
        dependency_refill: &missing,
        dependency_roots: &std::collections::BTreeSet::new(),
    };
    if !cache.encodes_fully(guard, &[], &missing, absence) {
        return None;
    }
    cache
        .clauses(
            std::slice::from_ref(guard),
            &[],
            &missing,
            absence,
            ConditionPolarity::Exact,
        )
        .pop()
        .map(SchemaNode::into_value)
}
