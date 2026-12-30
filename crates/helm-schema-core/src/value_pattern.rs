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
    /// An integer in a closed interval.
    IntegerRange {
        /// Inclusive lower bound.
        minimum: i64,
        /// Inclusive upper bound.
        maximum: i64,
    },
    /// No string or mapping key contains a template action opener.
    TemplateActionFree,
    /// Helm's `toYaml` writes this value as itself, inside the block its call site opens: no
    /// string or mapping key contains Helm's removed marker, a character the YAML reader
    /// refuses or breaks a line on ([`ValuePattern::CONTAINED_FORBIDDEN_CHARACTERS`]), or an
    /// explicit block-scalar indentation trigger
    /// ([`ValuePattern::CONTAINED_EXPLICIT_BLOCK_INDENT_PATTERN`]), and no mapping key is
    /// YAML 1.1's `<<` merge key or longer than
    /// [`ValuePattern::CONTAINED_KEY_MAX_CHARACTERS`] characters. A sufficient condition, never
    /// a necessary one.
    Contained,
    /// JSON prints every string and mapping key without a YAML line break.
    JsonStringsOnOneLine,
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
    /// An object with a matching field, irrespective of its other fields.
    Field {
        /// Name of the required field.
        key: String,
        /// Pattern applied to its value, including an explicit null.
        value: Box<Self>,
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
    /// Of the YAML line breaks, Go's JSON encoder leaves only NEL unescaped.
    pub const JSON_UNESCAPED_LINE_BREAK: &str = "\u{85}";

    /// Characters that withdraw a proved YAML flow spelling.
    pub const YAML_FLOW_UNSTABLE_STRING_PATTERN: &str = "[^A-Za-z0-9_ ./-]";

    /// Characters that keep `toYaml` from writing a value as itself inside its block: the
    /// characters go-yaml v2's reader refuses (U+007F, U+0080 to U+0084, U+0086 to U+009F,
    /// U+FFFE, U+FFFF), which make Helm's intermediate JSON-to-YAML step fail and the whole
    /// serialization empty; NEL (U+0085), which that step folds into a space or a line break;
    /// and LS and PS (U+2028, U+2029), which the emitter writes raw into a literal block and the
    /// reader breaks the line on.
    pub const CONTAINED_FORBIDDEN_CHARACTERS: &str =
        "[\u{7f}-\u{9f}\u{2028}\u{2029}\u{fffe}\u{ffff}]";

    /// Multiline strings for which `go-yaml v2` emits an explicit block-scalar indentation
    /// indicator (`|2`, `|2-`, `|2+`) relative to root column 0: strings starting with `\n`, or
    /// starting with ASCII space and containing `\n`. Under `nindent`, an explicit indicator
    /// shifts decoded content and can swallow following siblings at a block-mapping splice.
    pub const CONTAINED_EXPLICIT_BLOCK_INDENT_PATTERN: &str = r"^\n|^ [^\n]*\n";

    /// The longest mapping key a contained value may have, in characters. Go's JSON encoder
    /// writes a character as at most six bytes, and the intermediate YAML reader refuses a
    /// simple key of more than 1024.
    pub const CONTAINED_KEY_MAX_CHARACTERS: usize = 170;

    /// The longest mapping key a flow-stable value may have, in characters. Every character in
    /// `[A-Za-z0-9_ ./-]` encodes to one byte in Go's JSON output, so 1,022 characters plus the
    /// enclosing quotes reach `go.yaml.in/yaml/v2`'s 1,024-rune simple-key limit.
    pub const YAML_FLOW_STABLE_KEY_MAX_CHARACTERS: usize = 1_022;

    /// Whether `text` satisfies the string-leaf alphabet of [`Self::YamlFlowStable`].
    #[must_use]
    pub fn is_yaml_flow_stable_string(text: &str) -> bool {
        text.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b' ' | b'.' | b'/' | b'-')
        })
    }

    /// Whether `key` satisfies the mapping-key obligation of [`Self::YamlFlowStable`]: at most
    /// [`Self::YAML_FLOW_STABLE_KEY_MAX_CHARACTERS`] characters in the flow-stable alphabet.
    #[must_use]
    pub fn is_yaml_flow_stable_key(key: &str) -> bool {
        key.len() <= Self::YAML_FLOW_STABLE_KEY_MAX_CHARACTERS
            && Self::is_yaml_flow_stable_string(key)
    }

    /// Whether `character` is one of [`Self::CONTAINED_FORBIDDEN_CHARACTERS`].
    #[must_use]
    pub const fn is_contained_forbidden_char(character: char) -> bool {
        matches!(
            character,
            '\u{7f}'..='\u{9f}' | '\u{2028}' | '\u{2029}' | '\u{fffe}' | '\u{ffff}'
        )
    }

    /// Whether `go-yaml v2` emits an explicit block-scalar indentation indicator for `text`.
    #[must_use]
    pub fn has_explicit_block_indent(text: &str) -> bool {
        text.starts_with('\n') || (text.starts_with(' ') && text.contains('\n'))
    }

    /// Whether `text` satisfies the string-leaf obligation of [`Self::Contained`]: no Helm
    /// marker, no character in [`Self::CONTAINED_FORBIDDEN_CHARACTERS`], and no explicit
    /// block-scalar indentation trigger ([`Self::has_explicit_block_indent`]).
    #[must_use]
    pub fn is_contained_string(text: &str) -> bool {
        !text.contains("<no value>")
            && !text.chars().any(Self::is_contained_forbidden_char)
            && !Self::has_explicit_block_indent(text)
    }

    /// Whether `key` satisfies the mapping-key obligation of [`Self::Contained`]: not `<<`, at
    /// most [`Self::CONTAINED_KEY_MAX_CHARACTERS`] characters, and
    /// [`Self::is_contained_string`].
    #[must_use]
    pub fn is_contained_key(key: &str) -> bool {
        key != "<<"
            && key.chars().count() <= Self::CONTAINED_KEY_MAX_CHARACTERS
            && Self::is_contained_string(key)
    }

    /// Whether this is [`Self::TemplateActionFree`], or that domain widened by literal strings
    /// and keys at some nesting: the values whose template actions are all known.
    #[must_use]
    pub fn is_action_free_except_literals(&self) -> bool {
        match self {
            Self::TemplateActionFree => true,
            Self::AnyOf(arms) => {
                arms.first() == Some(&Self::TemplateActionFree)
                    && arms.iter().all(|arm| match arm {
                        Self::TemplateActionFree | Self::StringEnum(_) => true,
                        Self::Array {
                            prefix,
                            items: Some(items),
                        } => prefix.is_empty() && items.is_action_free_except_literals(),
                        Self::Object { keys, values } => {
                            keys.is_action_free_except_literals()
                                && values.is_action_free_except_literals()
                        }
                        _ => false,
                    })
            }
            _ => false,
        }
    }

    /// Tests JSON membership, returning `None` when an invalid pattern prevents a verdict.
    #[must_use]
    pub fn matches(&self, value: &Value) -> Option<bool> {
        match self {
            Self::Any => Some(true),
            Self::Null => Some(value.is_null()),
            Self::IntegerRange { minimum, maximum } => {
                let integer = value.as_i64().or_else(|| {
                    let number = value.as_f64()?;
                    number.to_string().parse::<i64>().ok()
                });
                Some(integer.is_some_and(|number| *minimum <= number && number <= *maximum))
            }
            Self::Scalar => Some(matches!(
                value,
                Value::Null | Value::Bool(_) | Value::Number(_)
            )),
            Self::TemplateActionFree => {
                Some(serialized_texts_match(value, |text| !text.contains("{{")))
            }
            Self::Contained => Some(serialized_entries_match(
                value,
                Self::is_contained_key,
                Self::is_contained_string,
            )),
            Self::JsonStringsOnOneLine => Some(serialized_texts_match(value, |text| {
                !text.contains(Self::JSON_UNESCAPED_LINE_BREAK)
            })),
            Self::YamlFlowStable => Some(serialized_entries_match(
                value,
                Self::is_yaml_flow_stable_key,
                Self::is_yaml_flow_stable_string,
            )),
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
            Self::Field { key, value: field } => value
                .get(key.as_str())
                .map_or(Some(false), |item| field.matches(item)),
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
