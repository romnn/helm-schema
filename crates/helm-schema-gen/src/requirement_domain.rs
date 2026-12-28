use std::collections::BTreeSet;

use helm_schema_core::{FailValueRequirement, GuardValue};

/// One disjoint JSON value kind admitted by a runtime requirement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum JsonValueKind {
    Null,
    Boolean,
    Integer,
    NonIntegerNumber,
    String,
    Array,
    Object,
}

/// Where a value requirement is evaluated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RequirementPosition {
    WholeValue,
    Member,
}

/// Constraint on the integer count whose generated members all satisfy a requirement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IntegerRangeConstraint {
    Any,
    Maximum(i64),
}

pub(crate) fn admitted_json_value_kinds(
    requirements: &[FailValueRequirement],
    position: RequirementPosition,
) -> BTreeSet<JsonValueKind> {
    all_json_value_kinds()
        .into_iter()
        .filter(|kind| {
            requirements
                .iter()
                .all(|requirement| requirement_admits_kind(requirement, *kind, position))
        })
        .collect()
}

pub(crate) fn json_value_kinds_for_schema_type(schema_type: &str) -> BTreeSet<JsonValueKind> {
    match schema_type {
        "null" => BTreeSet::from([JsonValueKind::Null]),
        "boolean" => BTreeSet::from([JsonValueKind::Boolean]),
        "integer" => BTreeSet::from([JsonValueKind::Integer]),
        "number" => BTreeSet::from([JsonValueKind::Integer, JsonValueKind::NonIntegerNumber]),
        "string" => BTreeSet::from([JsonValueKind::String]),
        "array" => BTreeSet::from([JsonValueKind::Array]),
        "object" => BTreeSet::from([JsonValueKind::Object]),
        _ => BTreeSet::new(),
    }
}

pub(crate) fn integer_range_constraint(
    requirements: &[FailValueRequirement],
) -> Option<IntegerRangeConstraint> {
    let mut constraint = IntegerRangeConstraint::Any;
    for requirement in requirements {
        constraint = intersect_integer_constraints(
            constraint,
            requirement_integer_range_constraint(requirement)?,
        );
    }
    Some(constraint)
}

fn requirement_admits_kind(
    requirement: &FailValueRequirement,
    kind: JsonValueKind,
    position: RequirementPosition,
) -> bool {
    match requirement {
        FailValueRequirement::SchemaType(required) => {
            json_value_kinds_for_schema_type(required).contains(&kind)
                || position == RequirementPosition::WholeValue && kind == JsonValueKind::Null
        }
        FailValueRequirement::SchemaTypeEvenNull(required) => {
            json_value_kinds_for_schema_type(required).contains(&kind)
        }
        FailValueRequirement::AtIndex { .. }
        | FailValueRequirement::AtField { .. }
        | FailValueRequirement::TruthyImpliesSchemaType(_)
        | FailValueRequirement::HelmFalsy
        | FailValueRequirement::FieldHelmFalsy { .. }
        | FailValueRequirement::FieldNotEquals { .. }
        | FailValueRequirement::NotEquals(_)
        | FailValueRequirement::When {
            guard: _,
            requirement: _,
        } => true,
        FailValueRequirement::HelmTruthy => kind != JsonValueKind::Null,
        FailValueRequirement::FieldEquals { .. }
        | FailValueRequirement::FieldPresentNotNull { .. }
        | FailValueRequirement::FieldHelmTruthy { .. }
        | FailValueRequirement::HasMember(_)
        | FailValueRequirement::HasMemberEvenDefaulted(_) => kind == JsonValueKind::Object,
        FailValueRequirement::NotSchemaType(rejected) => {
            !json_value_kinds_for_schema_type(rejected).contains(&kind)
        }
        FailValueRequirement::MatchesPattern { .. }
        | FailValueRequirement::NotMatchesPattern { .. }
        | FailValueRequirement::StringLengthBounds { .. } => kind == JsonValueKind::String,
        FailValueRequirement::MemberHost { handled_kinds, .. } => {
            kind == JsonValueKind::Object
                || handled_kinds
                    .iter()
                    .any(|handled| json_value_kinds_for_schema_type(handled).contains(&kind))
        }
        FailValueRequirement::MatchesValue(pattern) => value_pattern_may_match_kind(pattern, kind),
        FailValueRequirement::Iterable { allow_integer } => {
            matches!(
                kind,
                JsonValueKind::Array | JsonValueKind::Null | JsonValueKind::Object
            ) || *allow_integer && kind == JsonValueKind::Integer
        }
        FailValueRequirement::AnyOf(alternatives) => alternatives.iter().any(|alternative| {
            alternative
                .iter()
                .all(|requirement| requirement_admits_kind(requirement, kind, position))
        }),
    }
}

fn requirement_integer_range_constraint(
    requirement: &FailValueRequirement,
) -> Option<IntegerRangeConstraint> {
    match requirement {
        FailValueRequirement::SchemaType(required)
        | FailValueRequirement::SchemaTypeEvenNull(required) => Some(
            if json_value_kinds_for_schema_type(required).contains(&JsonValueKind::Integer) {
                IntegerRangeConstraint::Any
            } else {
                IntegerRangeConstraint::Maximum(0)
            },
        ),
        FailValueRequirement::TruthyImpliesSchemaType(required) => Some(
            if json_value_kinds_for_schema_type(required).contains(&JsonValueKind::Integer) {
                IntegerRangeConstraint::Any
            } else {
                IntegerRangeConstraint::Maximum(1)
            },
        ),
        FailValueRequirement::HelmTruthy
        | FailValueRequirement::FieldEquals { .. }
        | FailValueRequirement::FieldPresentNotNull { .. }
        | FailValueRequirement::FieldHelmTruthy { .. }
        | FailValueRequirement::HasMember(_)
        | FailValueRequirement::HasMemberEvenDefaulted(_)
        | FailValueRequirement::MatchesPattern { .. }
        | FailValueRequirement::NotMatchesPattern { .. }
        | FailValueRequirement::StringLengthBounds { .. } => {
            Some(IntegerRangeConstraint::Maximum(0))
        }
        FailValueRequirement::HelmFalsy => Some(IntegerRangeConstraint::Maximum(1)),
        FailValueRequirement::NotEquals(GuardValue::Int(value)) => Some(if *value < 0 {
            IntegerRangeConstraint::Any
        } else {
            IntegerRangeConstraint::Maximum(*value)
        }),
        FailValueRequirement::NotEquals(GuardValue::Float(_)) => None,
        FailValueRequirement::NotEquals(
            GuardValue::String(_) | GuardValue::Bool(_) | GuardValue::Null,
        )
        | FailValueRequirement::AtIndex { .. }
        | FailValueRequirement::AtField { .. }
        | FailValueRequirement::FieldHelmFalsy { .. }
        | FailValueRequirement::FieldNotEquals { .. }
        | FailValueRequirement::When {
            guard: _,
            requirement: _,
        } => Some(IntegerRangeConstraint::Any),
        FailValueRequirement::NotSchemaType(rejected) => Some(
            if json_value_kinds_for_schema_type(rejected).contains(&JsonValueKind::Integer) {
                IntegerRangeConstraint::Maximum(0)
            } else {
                IntegerRangeConstraint::Any
            },
        ),
        FailValueRequirement::MemberHost { handled_kinds, .. } => Some(
            if handled_kinds.iter().any(|handled| {
                json_value_kinds_for_schema_type(handled).contains(&JsonValueKind::Integer)
            }) {
                IntegerRangeConstraint::Any
            } else {
                IntegerRangeConstraint::Maximum(0)
            },
        ),
        FailValueRequirement::MatchesValue(pattern) => Some(
            if value_pattern_may_match_kind(pattern, JsonValueKind::Integer) {
                IntegerRangeConstraint::Any
            } else {
                IntegerRangeConstraint::Maximum(0)
            },
        ),
        FailValueRequirement::Iterable { allow_integer } => Some(if *allow_integer {
            IntegerRangeConstraint::Any
        } else {
            IntegerRangeConstraint::Maximum(0)
        }),
        FailValueRequirement::AnyOf(alternatives) => {
            let mut constraint = None;
            for alternative in alternatives {
                let alternative = integer_range_constraint(alternative)?;
                constraint = Some(match constraint {
                    None => alternative,
                    Some(current) => union_integer_constraints(current, alternative),
                });
            }
            Some(constraint.unwrap_or(IntegerRangeConstraint::Maximum(0)))
        }
    }
}

fn all_json_value_kinds() -> BTreeSet<JsonValueKind> {
    BTreeSet::from([
        JsonValueKind::Null,
        JsonValueKind::Boolean,
        JsonValueKind::Integer,
        JsonValueKind::NonIntegerNumber,
        JsonValueKind::String,
        JsonValueKind::Array,
        JsonValueKind::Object,
    ])
}

fn intersect_integer_constraints(
    left: IntegerRangeConstraint,
    right: IntegerRangeConstraint,
) -> IntegerRangeConstraint {
    match (left, right) {
        (IntegerRangeConstraint::Any, constraint) | (constraint, IntegerRangeConstraint::Any) => {
            constraint
        }
        (IntegerRangeConstraint::Maximum(left), IntegerRangeConstraint::Maximum(right)) => {
            IntegerRangeConstraint::Maximum(left.min(right))
        }
    }
}

fn union_integer_constraints(
    left: IntegerRangeConstraint,
    right: IntegerRangeConstraint,
) -> IntegerRangeConstraint {
    match (left, right) {
        (IntegerRangeConstraint::Any, _) | (_, IntegerRangeConstraint::Any) => {
            IntegerRangeConstraint::Any
        }
        (IntegerRangeConstraint::Maximum(left), IntegerRangeConstraint::Maximum(right)) => {
            IntegerRangeConstraint::Maximum(left.max(right))
        }
    }
}

fn value_pattern_may_match_kind(
    pattern: &helm_schema_core::ValuePattern,
    kind: JsonValueKind,
) -> bool {
    use helm_schema_core::{ValueLiteral, ValuePattern};
    match pattern {
        ValuePattern::Any
        | ValuePattern::Contained
        | ValuePattern::TemplateActionFree
        | ValuePattern::JsonStringsOnOneLine
        | ValuePattern::YamlFlowStable => true,
        ValuePattern::Null => kind == JsonValueKind::Null,
        ValuePattern::Scalar => matches!(
            kind,
            JsonValueKind::Null
                | JsonValueKind::Boolean
                | JsonValueKind::Integer
                | JsonValueKind::NonIntegerNumber
        ),
        ValuePattern::IntegerRange { .. } => kind == JsonValueKind::Integer,
        ValuePattern::StringMap => matches!(kind, JsonValueKind::Null | JsonValueKind::Object),
        ValuePattern::String { .. } | ValuePattern::StringEnum(_) => kind == JsonValueKind::String,
        ValuePattern::Array { .. } | ValuePattern::Contains(_) => kind == JsonValueKind::Array,
        ValuePattern::Object { .. } | ValuePattern::Field { .. } => kind == JsonValueKind::Object,
        ValuePattern::Literal(literal) => match literal {
            ValueLiteral::Scalar(GuardValue::Null) => kind == JsonValueKind::Null,
            ValueLiteral::Scalar(GuardValue::Bool(_)) => kind == JsonValueKind::Boolean,
            ValueLiteral::Scalar(GuardValue::Int(_)) => kind == JsonValueKind::Integer,
            ValueLiteral::Scalar(GuardValue::Float(text)) => {
                text.parse::<f64>().ok().is_none_or(|number| {
                    if number.fract() == 0.0 {
                        kind == JsonValueKind::Integer
                    } else {
                        kind == JsonValueKind::NonIntegerNumber
                    }
                })
            }
            ValueLiteral::Scalar(GuardValue::String(_)) => kind == JsonValueKind::String,
            ValueLiteral::Array(_) => kind == JsonValueKind::Array,
            ValueLiteral::Object(_) => kind == JsonValueKind::Object,
        },
        ValuePattern::Not(inner) => !value_pattern_covers_entire_kind(inner, kind),
        ValuePattern::AllOf(parts) => parts
            .iter()
            .all(|part| value_pattern_may_match_kind(part, kind)),
        ValuePattern::AnyOf(parts) => parts
            .iter()
            .any(|part| value_pattern_may_match_kind(part, kind)),
    }
}

fn value_pattern_covers_entire_kind(
    pattern: &helm_schema_core::ValuePattern,
    kind: JsonValueKind,
) -> bool {
    use helm_schema_core::ValuePattern;
    match pattern {
        ValuePattern::Any => true,
        ValuePattern::Null => kind == JsonValueKind::Null,
        ValuePattern::Scalar => matches!(
            kind,
            JsonValueKind::Null
                | JsonValueKind::Boolean
                | JsonValueKind::Integer
                | JsonValueKind::NonIntegerNumber
        ),
        ValuePattern::String { pattern } => pattern.is_empty() && kind == JsonValueKind::String,
        ValuePattern::Array { prefix, items } => {
            kind == JsonValueKind::Array
                && prefix.is_empty()
                && matches!(items.as_deref(), Some(ValuePattern::Any))
        }
        ValuePattern::Object { keys, values } => {
            kind == JsonValueKind::Object
                && matches!(keys.as_ref(), ValuePattern::Any)
                && matches!(values.as_ref(), ValuePattern::Any)
        }
        ValuePattern::Not(inner) => !value_pattern_may_match_kind(inner, kind),
        ValuePattern::AllOf(parts) => parts
            .iter()
            .all(|part| value_pattern_covers_entire_kind(part, kind)),
        ValuePattern::AnyOf(parts) => parts
            .iter()
            .any(|part| value_pattern_covers_entire_kind(part, kind)),
        ValuePattern::IntegerRange { .. }
        | ValuePattern::Field { .. }
        | ValuePattern::Contained
        | ValuePattern::TemplateActionFree
        | ValuePattern::JsonStringsOnOneLine
        | ValuePattern::YamlFlowStable
        | ValuePattern::StringMap
        | ValuePattern::StringEnum(_)
        | ValuePattern::Literal(_)
        | ValuePattern::Contains(_) => false,
    }
}
