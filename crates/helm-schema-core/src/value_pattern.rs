//! Typed structural membership used by values-decidable output predicates.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use std::collections::BTreeMap;

use crate::{CollectionQuantifier, GuardValue};

/// An exact JSON value in a form that can be ordered and interned in predicates.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ValueLiteral {
    /// A scalar value.
    Scalar(GuardValue),
    /// An ordered array.
    Array(Vec<Self>),
    /// An object with an exact set of keys.
    Object(BTreeMap<String, Self>),
}

impl ValueLiteral {
    fn matches(&self, value: &Value) -> bool {
        match (self, value) {
            (Self::Scalar(GuardValue::Null), Value::Null) => true,
            (Self::Scalar(GuardValue::Bool(expected)), Value::Bool(actual)) => expected == actual,
            (Self::Scalar(GuardValue::String(expected)), Value::String(actual)) => {
                expected == actual
            }
            (Self::Scalar(GuardValue::Int(expected)), Value::Number(actual)) => {
                actual.as_i64() == Some(*expected)
                    || actual.as_f64().is_some_and(|number| {
                        (number == 0.0 && *expected == 0)
                            || number.to_string() == expected.to_string()
                    })
            }
            (Self::Scalar(GuardValue::Float(expected)), Value::Number(actual)) => {
                expected.parse::<f64>().ok() == actual.as_f64()
            }
            (Self::Array(expected), Value::Array(actual)) => {
                expected.len() == actual.len()
                    && expected
                        .iter()
                        .zip(actual)
                        .all(|(item, value)| item.matches(value))
            }
            (Self::Object(expected), Value::Object(actual)) => {
                expected.len() == actual.len()
                    && expected
                        .iter()
                        .all(|(key, item)| actual.get(key).is_some_and(|value| item.matches(value)))
            }
            _ => false,
        }
    }
}

/// A bounded structural pattern over one JSON value.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValuePattern {
    /// Every JSON value.
    Any,
    /// The JSON null value.
    Null,
    /// A null, Boolean, or number.
    Scalar,
    /// No string or mapping key contains a template action opener or Helm's removed marker,
    /// and no mapping key is YAML 1.1's `<<` merge key.
    TemplateFree,
    /// No string or mapping key contains a template action opener.
    TemplateActionFree,
    /// No string or mapping key contains Helm's removed marker, and no mapping key is YAML 1.1's
    /// `<<` merge key.
    MarkerFree,
    /// Every string and mapping key has a spelling stable in a YAML flow node.
    YamlFlowStable,
    /// A nullable map of nullable strings, as decoded by Helm's metadata reader.
    StringMap,
    /// A string matching the regular expression.
    String {
        /// Regular expression tested against the string.
        ///
        /// The interpreter lowers chart-authored Go regexes before building this pattern.
        pattern: String,
    },
    /// A string equal to one of the sorted distinct literal values.
    StringEnum(Vec<String>),
    /// An array containing every required prefix item in order.
    Array {
        /// Required items, beginning at index zero.
        prefix: Vec<Self>,
        /// Pattern for remaining items; `None` forbids additional items.
        items: Option<Box<Self>>,
    },
    /// An object whose property names and values match their respective patterns.
    Object {
        /// Pattern applied to every property name as a string.
        keys: Box<Self>,
        /// Pattern applied to every property value.
        values: Box<Self>,
    },
    /// A value equal to this literal, including the key set and array order.
    Literal(ValueLiteral),
    /// The enclosed pattern does not match.
    Not(Box<Self>),
    /// Every alternative matches; an empty list matches every JSON value.
    AllOf(Vec<Self>),
    /// An array has at least one matching item; an empty array does not match.
    Contains(Box<Self>),
    /// At least one alternative matches; an empty list matches nothing.
    AnyOf(Vec<Self>),
}

impl ValuePattern {
    /// Characters that withdraw a proved YAML flow spelling.
    pub const YAML_FLOW_UNSTABLE_STRING_PATTERN: &str = "[^A-Za-z0-9_ ./-]";

    /// Tests JSON membership, returning `None` when an invalid pattern prevents a verdict.
    #[must_use]
    pub fn matches(&self, value: &Value) -> Option<bool> {
        match self {
            Self::Any => Some(true),
            Self::Null => Some(value.is_null()),
            Self::Scalar => Some(matches!(
                value,
                Value::Null | Value::Bool(_) | Value::Number(_)
            )),
            Self::TemplateFree => Some(serialized_text_unchanged(value, true)),
            Self::TemplateActionFree => {
                Some(serialized_texts_match(value, |text| !text.contains("{{")))
            }
            Self::MarkerFree => Some(serialized_text_unchanged(value, false)),
            Self::YamlFlowStable => {
                static PATTERN: std::sync::LazyLock<Result<regex::Regex, regex::Error>> =
                    std::sync::LazyLock::new(|| {
                        regex::Regex::new(ValuePattern::YAML_FLOW_UNSTABLE_STRING_PATTERN)
                    });
                let pattern = PATTERN.as_ref().ok()?;
                Some(serialized_texts_match(value, |text| {
                    !pattern.is_match(text)
                }))
            }
            Self::StringMap => Some(match value {
                Value::Null => true,
                Value::Object(fields) => fields
                    .values()
                    .all(|value| value.is_string() || value.is_null()),
                Value::Bool(_) | Value::Number(_) | Value::String(_) | Value::Array(_) => false,
            }),
            Self::String { pattern } => match value {
                Value::String(value) => {
                    crate::compiled_regex(pattern).map(|pattern| pattern.is_match(value))
                }
                Value::Null
                | Value::Bool(_)
                | Value::Number(_)
                | Value::Array(_)
                | Value::Object(_) => Some(false),
            },
            Self::StringEnum(values) => Some(match value {
                Value::String(value) => values.binary_search(value).is_ok(),
                Value::Null
                | Value::Bool(_)
                | Value::Number(_)
                | Value::Array(_)
                | Value::Object(_) => false,
            }),
            Self::Array { prefix, items } => matches_array(prefix, items.as_deref(), value),
            Self::Object { keys, values } => matches_object(keys, values, value),
            Self::Literal(literal) => Some(literal.matches(value)),
            Self::Not(pattern) => pattern.matches(value).map(|matched| !matched),
            Self::AllOf(patterns) => quantify(
                CollectionQuantifier::All,
                patterns.iter().map(|pattern| pattern.matches(value)),
            ),
            Self::Contains(pattern) => match value {
                Value::Array(values) => quantify(
                    CollectionQuantifier::Any,
                    values.iter().map(|value| pattern.matches(value)),
                ),
                Value::Null
                | Value::Bool(_)
                | Value::Number(_)
                | Value::String(_)
                | Value::Object(_) => Some(false),
            },
            Self::AnyOf(patterns) => quantify(
                CollectionQuantifier::Any,
                patterns.iter().map(|pattern| pattern.matches(value)),
            ),
        }
    }
}

fn matches_array(
    prefix: &[ValuePattern],
    items: Option<&ValuePattern>,
    value: &Value,
) -> Option<bool> {
    let Value::Array(values) = value else {
        return Some(false);
    };
    if values.len() < prefix.len() || (items.is_none() && values.len() != prefix.len()) {
        return Some(false);
    }
    quantify(
        CollectionQuantifier::All,
        values
            .iter()
            .enumerate()
            .map(|(index, value)| prefix.get(index).or(items)?.matches(value)),
    )
}

fn matches_object(keys: &ValuePattern, values: &ValuePattern, value: &Value) -> Option<bool> {
    let Value::Object(fields) = value else {
        return Some(false);
    };
    quantify(
        CollectionQuantifier::All,
        fields.iter().flat_map(|(key, value)| {
            [
                keys.matches(&Value::String(key.clone())),
                values.matches(value),
            ]
        }),
    )
}

fn quantify(
    quantifier: CollectionQuantifier,
    matches: impl Iterator<Item = Option<bool>>,
) -> Option<bool> {
    let decisive = match quantifier {
        CollectionQuantifier::All => false,
        CollectionQuantifier::Any => true,
    };
    let mut unknown = false;
    for result in matches {
        match result {
            Some(value) => {
                if value == decisive {
                    return Some(value);
                }
            }
            None => unknown = true,
        }
    }
    (!unknown).then_some(!decisive)
}

fn serialized_text_unchanged(value: &Value, templated: bool) -> bool {
    let preserved =
        |text: &str| !text.contains("<no value>") && (!templated || !text.contains("{{"));
    serialized_entries_match(value, |key| key != "<<" && preserved(key), preserved)
}

fn serialized_texts_match(value: &Value, preserved: impl Fn(&str) -> bool) -> bool {
    serialized_entries_match(value, &preserved, &preserved)
}

fn serialized_entries_match(
    value: &Value,
    preserved_key: impl Fn(&str) -> bool,
    preserved_value: impl Fn(&str) -> bool,
) -> bool {
    let mut pending = vec![value];
    while let Some(value) = pending.pop() {
        match value {
            Value::String(text) if !preserved_value(text) => return false,
            Value::Array(items) => pending.extend(items),
            Value::Object(fields) => {
                if fields.keys().any(|key| !preserved_key(key)) {
                    return false;
                }
                pending.extend(fields.values());
            }
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
        }
    }
    true
}

#[cfg(test)]
#[path = "tests/value_pattern.rs"]
mod tests;
