use std::collections::BTreeSet;
use std::fmt;
use std::rc::Rc;

use helm_schema_core::ValuesPath;

use super::{Datum, FrozenValue, Leaf, TextBuffer, Value, ValueNode};
use crate::losses::lost;

#[derive(Clone, Debug)]
pub(super) struct FrozenText(pub(super) Rc<TextTerm>, bool);

pub(super) enum TextTerm {
    Resolved {
        term: Rc<TextTerm>,
        literal: helm_schema_core::GuardValue,
    },
    Encoded {
        value: FrozenValue,
        alphabet: crate::function_semantics::OutputAlphabet,
    },
    Capture {
        graph: Rc<TextBuffer>,
        strip_marker: bool,
    },
    Quote {
        value: FrozenValue,
    },
    Yaml {
        value: FrozenValue,
        pretty: bool,
    },
    Json {
        value: FrozenValue,
        pretty: bool,
        escape_html: bool,
        literal: Option<helm_schema_core::GuardValue>,
    },
    Tpl {
        source: FrozenValue,
        result: FrozenValue,
    },
    Indent {
        value: FrozenValue,
        width: usize,
        newline: bool,
    },
}

impl fmt::Debug for TextTerm {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Resolved { term: _, literal } => {
                formatter.debug_tuple("Resolved").field(literal).finish()
            }
            Self::Encoded { value, alphabet } => formatter
                .debug_struct("Encoded")
                .field("snapshot", &value.heap.id.ordinal)
                .field("alphabet", alphabet)
                .finish_non_exhaustive(),
            Self::Capture {
                graph,
                strip_marker,
            } => formatter
                .debug_struct("Capture")
                .field("terms", &graph.parts.len())
                .field("strip_marker", strip_marker)
                .finish_non_exhaustive(),
            Self::Quote { value } => formatter
                .debug_struct("Quote")
                .field("snapshot", &value.heap.id.ordinal)
                .finish_non_exhaustive(),
            Self::Yaml { value, pretty } => formatter
                .debug_struct("Yaml")
                .field("snapshot", &value.heap.id.ordinal)
                .field("pretty", pretty)
                .finish_non_exhaustive(),
            Self::Json {
                value,
                pretty,
                escape_html,
                literal: _,
            } => formatter
                .debug_struct("Json")
                .field("snapshot", &value.heap.id.ordinal)
                .field("pretty", pretty)
                .field("escape_html", escape_html)
                .finish_non_exhaustive(),
            Self::Tpl { source, result: _ } => formatter
                .debug_struct("Tpl")
                .field("snapshot", &source.heap.id.ordinal)
                .finish_non_exhaustive(),
            Self::Indent {
                value,
                width,
                newline,
            } => formatter
                .debug_struct("Indent")
                .field("snapshot", &value.heap.id.ordinal)
                .field("width", width)
                .field("newline", newline)
                .finish_non_exhaustive(),
        }
    }
}

impl PartialEq for FrozenText {
    fn eq(&self, other: &Self) -> bool {
        let Self(term, extra) = self;
        let Self(other_term, other_extra) = other;
        if extra != other_extra {
            return false;
        }
        if Rc::ptr_eq(term, other_term) {
            return true;
        }
        if let (
            TextTerm::Resolved { term, literal },
            TextTerm::Resolved {
                term: other_term,
                literal: other_literal,
            },
        ) = (term.as_ref(), other_term.as_ref())
        {
            return Rc::ptr_eq(term, other_term) && literal == other_literal;
        }
        false
    }
}
impl Eq for FrozenText {}

impl Value {
    pub(super) fn frozen_text(term: TextTerm, inputs: BTreeSet<ValuesPath>) -> Self {
        let mut leaf = Self::leaf(Datum::Text(FrozenText::new(term)));
        if let ValueNode::Leaf(Leaf { datum: _, origin }) = Rc::make_mut(&mut leaf.node) {
            if !inputs.is_empty() {
                origin.lost.get_or_insert(lost!(flat TextCapture));
            }
            origin.influences.extend(inputs);
        }
        leaf
    }
}

/// Sprig omits nil interfaces, while typed nil maps and slices still print.
pub(super) fn quote_nil_condition(value: &FrozenValue) -> Option<helm_schema_core::Predicate> {
    use super::kinds::GoType;
    use helm_schema_core::Predicate;
    match value.go_type() {
        GoType::Nil => Some(Predicate::True),
        GoType::Unknown => value.identity().map(super::kinds::input_nil_predicate),
        GoType::Bool
        | GoType::String
        | GoType::Int
        | GoType::Int64
        | GoType::Uint64
        | GoType::Float64
        | GoType::Map
        | GoType::Slice => Some(Predicate::False),
    }
}

pub(super) fn capture(graph: &TextBuffer, strip_marker: bool) -> Value {
    let inputs = graph.inputs();
    if let Some(text) = graph.exact_text() {
        let text = if strip_marker {
            text.replace("<no value>", "")
        } else {
            text
        };
        if inputs.is_empty() || !serialized_buffer(graph, &|_| None, &mut 1024) {
            return Value::string(&text);
        }
        return Value::frozen_text(
            TextTerm::Resolved {
                term: Rc::new(TextTerm::Capture {
                    graph: Rc::new(TextBuffer::immutable_text(graph.parts.clone())),
                    strip_marker,
                }),
                literal: helm_schema_core::GuardValue::String(text),
            },
            inputs,
        );
    }
    // A widened node carries dependencies but no text structure to retain.
    if opaque(graph) {
        return Value::scalar(super::ScalarType::String, None)
            .with_influences(inputs, lost!(flat TextCapture));
    }
    Value::frozen_text(
        TextTerm::Capture {
            graph: Rc::new(TextBuffer::immutable_text(graph.parts.clone())),
            strip_marker,
        },
        inputs,
    )
}

fn opaque(graph: &TextBuffer) -> bool {
    let Some(node) = graph.parts.single() else {
        return false;
    };
    match node.content() {
        super::TextPart::Unknown(_) | super::TextPart::Repeat(_) => true,
        super::TextPart::Frozen(value) => {
            value.identity().is_none()
                && matches!(
                    value.value.node.as_ref(),
                    ValueNode::Leaf(Leaf {
                        datum: Datum::Unknown(super::UnknownValue {
                            types: super::TypeCoverage::Unresolved,
                            aliases: _,
                        }),
                        origin: _,
                    })
                )
        }
        super::TextPart::Bytes(_)
        | super::TextPart::Select {
            decision: _,
            yes: _,
            no: _,
        } => false,
    }
}

pub(super) enum Unresolved {
    Choice(Rc<super::FrozenTest>),
    Unknown,
    Exhausted,
}

type Outcome<'a> = dyn Fn(&super::FrozenTest) -> Option<bool> + 'a;

impl FrozenText {
    pub(super) fn new(term: TextTerm) -> Self {
        Self(Rc::new(term), false)
    }

    pub(super) fn term(&self) -> &TextTerm {
        let Self(term, _) = self;
        term.as_ref()
    }

    pub(super) fn has_extra_influences(&self) -> bool {
        let Self(_, extra) = self;
        *extra
    }

    pub(super) fn mark_extra_influences(&mut self) {
        let Self(_, extra) = self;
        *extra = true;
    }

    pub(super) fn exact_text(&self) -> Option<String> {
        let Self(term, _) = self;
        resolve(
            term,
            &|_| None,
            &mut (4 * super::output::OUTPUT_EVENT_LIMIT),
        )
        .ok()
    }

    pub(super) fn projected(&self, original: &Value, outcome: &Outcome<'_>) -> Value {
        self.projected_with_budget(
            original,
            outcome,
            &mut super::work::WorkBudget::new(usize::MAX),
        )
        .unwrap_or_else(|| original.clone())
    }

    pub(super) fn projected_with_budget(
        &self,
        original: &Value,
        outcome: &Outcome<'_>,
        budget: &mut super::work::WorkBudget,
    ) -> Option<Value> {
        let Self(term, _) = self;
        if matches!(
            term.as_ref(),
            TextTerm::Resolved { .. }
                | TextTerm::Json {
                    literal: Some(_),
                    ..
                }
        ) {
            return Some(original.clone());
        }
        // Exhaustion publishes no partial frontier that later queries could refine again.
        let projected = self.project(
            original,
            outcome,
            &mut (4 * super::output::OUTPUT_EVENT_LIMIT),
            budget,
        );
        if budget.is_exhausted() {
            None
        } else {
            Some(projected.unwrap_or_else(|| original.clone()))
        }
    }

    fn project(
        &self,
        original: &Value,
        outcome: &Outcome<'_>,
        remaining: &mut usize,
        budget: &mut super::work::WorkBudget,
    ) -> Option<Value> {
        let Self(term, extra) = self;
        let before = *remaining;
        let resolved = resolve(term, outcome, remaining);
        if !budget.charge(before - *remaining + 1) {
            return None;
        }
        match resolved {
            Ok(text) => {
                let mut serialized_work = 1024;
                let serialized = serialized_term(term, outcome, &mut serialized_work);
                if !budget.charge(1024 - serialized_work + text.len()) {
                    return None;
                }
                if !serialized {
                    return Some(Value::string(&text));
                }
                let origin_work = match original.node.as_ref() {
                    ValueNode::Leaf(Leaf { datum: _, origin }) => origin.influences.len() + 1,
                    ValueNode::Select {
                        decision: _,
                        yes: _,
                        no: _,
                    } => return None,
                };
                if !budget.charge(origin_work) {
                    return None;
                }
                let mut resolved = Value::frozen_text(
                    TextTerm::Resolved {
                        term: Rc::clone(term),
                        literal: helm_schema_core::GuardValue::String(text),
                    },
                    original.inputs(),
                );
                if *extra
                    && let ValueNode::Leaf(Leaf {
                        datum: Datum::Text(frozen),
                        origin: _,
                    }) = Rc::make_mut(&mut resolved.node)
                {
                    frozen.mark_extra_influences();
                }
                Some(resolved)
            }
            Err(Unresolved::Unknown) => Some(original.clone()),
            Err(Unresolved::Exhausted) => None,
            Err(Unresolved::Choice(decision)) => {
                let mut branch = |taken| {
                    self.project(
                        original,
                        &|test| {
                            if test.id == decision.id {
                                Some(taken)
                            } else {
                                outcome(test)
                            }
                        },
                        remaining,
                        budget,
                    )
                };
                let yes = branch(true)?;
                let no = branch(false)?;
                super::heap_select::choice(&decision, yes, no, budget)
            }
        }
    }
}

fn serialized_value(value: &Value, outcome: &Outcome<'_>, remaining: &mut usize) -> bool {
    let Some(next) = remaining.checked_sub(1) else {
        return true;
    };
    *remaining = next;
    match value.node.as_ref() {
        ValueNode::Select { decision, yes, no } => match outcome(decision) {
            Some(true) => serialized_value(yes, outcome, remaining),
            Some(false) => serialized_value(no, outcome, remaining),
            None => {
                serialized_value(yes, outcome, remaining)
                    || serialized_value(no, outcome, remaining)
            }
        },
        ValueNode::Leaf(Leaf {
            datum: Datum::Text(text),
            origin: _,
        }) => serialized_term(&text.0, outcome, remaining),
        ValueNode::Leaf(Leaf {
            datum: _,
            origin: _,
        }) => false,
    }
}

fn serialized_buffer(buffer: &TextBuffer, outcome: &Outcome<'_>, remaining: &mut usize) -> bool {
    for part in &buffer.parts {
        let Some(next) = remaining.checked_sub(1) else {
            return true;
        };
        *remaining = next;
        let serialized = match part.content() {
            super::TextPart::Frozen(value) => serialized_value(&value.value, outcome, remaining),
            super::TextPart::Select { decision, yes, no } => match outcome(decision) {
                Some(true) => serialized_buffer(yes, outcome, remaining),
                Some(false) => serialized_buffer(no, outcome, remaining),
                None => {
                    serialized_buffer(yes, outcome, remaining)
                        || serialized_buffer(no, outcome, remaining)
                }
            },
            super::TextPart::Bytes(_)
            | super::TextPart::Unknown(_)
            | super::TextPart::Repeat(_) => false,
        };
        if serialized {
            return true;
        }
    }
    false
}

fn serialized_term(term: &TextTerm, outcome: &Outcome<'_>, remaining: &mut usize) -> bool {
    let Some(next) = remaining.checked_sub(1) else {
        return true;
    };
    *remaining = next;
    match term {
        TextTerm::Yaml {
            value: _,
            pretty: _,
        }
        | TextTerm::Json {
            value: _,
            pretty: _,
            escape_html: _,
            literal: _,
        } => true,
        TextTerm::Resolved { term, literal: _ } => serialized_term(term, outcome, remaining),
        TextTerm::Capture {
            graph,
            strip_marker: _,
        } => serialized_buffer(graph, outcome, remaining),
        TextTerm::Indent {
            value,
            width: _,
            newline: _,
        } => serialized_value(&value.value, outcome, remaining),
        TextTerm::Tpl { source, result } => {
            serialized_value(&source.value, outcome, remaining)
                || serialized_value(&result.value, outcome, remaining)
        }
        TextTerm::Quote { value: _ }
        | TextTerm::Encoded {
            value: _,
            alphabet: _,
        } => false,
    }
}

fn resolve(
    term: &TextTerm,
    outcome: &Outcome<'_>,
    remaining: &mut usize,
) -> Result<String, Unresolved> {
    *remaining = remaining.checked_sub(1).ok_or(Unresolved::Exhausted)?;
    match term {
        TextTerm::Resolved { term: _, literal } => match literal {
            helm_schema_core::GuardValue::String(text) => Ok(text.clone()),
            _ => Err(Unresolved::Unknown),
        },
        TextTerm::Capture {
            graph,
            strip_marker,
        } => {
            let text = buffer_text(graph, outcome, remaining)?;
            Ok(if *strip_marker {
                text.replace("<no value>", "")
            } else {
                text
            })
        }
        TextTerm::Indent {
            value,
            width,
            newline,
        } => {
            let text = value_text(value, outcome, remaining)?;
            let lines = text.bytes().filter(|byte| *byte == b'\n').count() + 1;
            width
                .checked_mul(lines)
                .and_then(|padding| text.len().checked_add(padding))
                .and_then(|length| length.checked_add(usize::from(*newline)))
                .filter(|length| *length <= 64 * 1024)
                .ok_or(Unresolved::Exhausted)?;
            Ok(indent(&text, *width, *newline))
        }
        TextTerm::Yaml { value, pretty } => yaml_text(value, *pretty, outcome, remaining),
        TextTerm::Json {
            value: _,
            pretty: _,
            escape_html: _,
            literal,
        } => match literal {
            Some(helm_schema_core::GuardValue::String(text)) => Ok(text.clone()),
            _ => Err(Unresolved::Unknown),
        },
        TextTerm::Tpl { source: _, result } => value_text(result, outcome, remaining),
        TextTerm::Quote { value: _ }
        | TextTerm::Encoded {
            value: _,
            alphabet: _,
        } => Err(Unresolved::Unknown),
    }
}

fn yaml_text(
    value: &FrozenValue,
    pretty: bool,
    outcome: &Outcome<'_>,
    remaining: &mut usize,
) -> Result<String, Unresolved> {
    *remaining = remaining.checked_sub(1).ok_or(Unresolved::Exhausted)?;
    match value.value.node.as_ref() {
        ValueNode::Select { decision, yes, no } => yaml_text(
            &FrozenValue {
                heap: Rc::clone(&value.heap),
                value: selected(decision, yes, no, outcome)?.clone(),
            },
            pretty,
            outcome,
            remaining,
        ),
        ValueNode::Leaf(Leaf {
            datum: Datum::Text(text),
            origin: _,
        }) => yaml_bytes(
            &serde_json::Value::String(resolve(&text.0, outcome, remaining)?),
            pretty,
            remaining,
        ),
        ValueNode::Leaf(Leaf {
            datum:
                Datum::Scalar {
                    go_type: _,
                    content: _,
                }
                | Datum::Map { view: _, target: _ }
                | Datum::Sequence(_)
                | Datum::Strings(_)
                | Datum::Slot {
                    backing: _,
                    index: _,
                }
                | Datum::Unknown(_),
            origin: _,
        }) => {
            let mut query = super::output::JsonQuery {
                preserve_nil_collections: pretty,
                remaining: Some(remaining),
                outcome,
                choice: None,
            };
            let json = value.json_with(&mut query);
            let choice = query.choice;
            let json = json.ok_or_else(|| match choice {
                Some(decision) => Unresolved::Choice(decision),
                None if *remaining == 0 => Unresolved::Exhausted,
                None => Unresolved::Unknown,
            })?;
            yaml_bytes(&json, pretty, remaining)
        }
    }
}

fn yaml_string(text: &str) -> Result<String, Unresolved> {
    // Both pinned emitters agree on this subset; other spelling stays frozen.
    if !text.bytes().all(|byte| byte.is_ascii_alphabetic()) {
        return Err(Unresolved::Unknown);
    }
    if helm_schema_syntax::plain_scalar_divergence(text, true).is_some() {
        Ok(format!("\"{text}\""))
    } else {
        Ok(text.to_owned())
    }
}

fn yaml_bytes(
    value: &serde_json::Value,
    pretty: bool,
    remaining: &mut usize,
) -> Result<String, Unresolved> {
    *remaining = remaining.checked_sub(1).ok_or(Unresolved::Exhausted)?;
    let mut output = String::new();
    match value {
        serde_json::Value::Null => output.push_str("null"),
        serde_json::Value::Bool(value) => output.push_str(if *value { "true" } else { "false" }),
        serde_json::Value::Number(number) => {
            output = number.as_i64().ok_or(Unresolved::Unknown)?.to_string();
        }
        serde_json::Value::String(text) => output = yaml_string(text)?,
        serde_json::Value::Array(items) if items.is_empty() => output.push_str("[]"),
        serde_json::Value::Object(fields) if fields.is_empty() => output.push_str("{}"),
        serde_json::Value::Array(items) => {
            for item in items {
                let child = yaml_bytes(item, pretty, remaining)?;
                output.push_str("- ");
                let mut lines = child.split('\n');
                output.push_str(lines.next().unwrap_or_default());
                for line in lines {
                    output.push('\n');
                    output.push_str("  ");
                    output.push_str(line);
                }
                output.push('\n');
                if output.len() > 64 * 1024 {
                    return Err(Unresolved::Unknown);
                }
            }
            output.pop();
        }
        serde_json::Value::Object(fields) => {
            // Alphabetic keys have the same order in BTreeMap and Go's natural comparator.
            for (key, value) in fields {
                if key.len() > 128 {
                    return Err(Unresolved::Unknown);
                }
                output.push_str(&yaml_string(key)?);
                output.push(':');
                let child = yaml_bytes(value, pretty, remaining)?;
                let collection = match value {
                    serde_json::Value::Array(items) => !items.is_empty(),
                    serde_json::Value::Object(fields) => !fields.is_empty(),
                    serde_json::Value::Null
                    | serde_json::Value::Bool(_)
                    | serde_json::Value::Number(_)
                    | serde_json::Value::String(_) => false,
                };
                if collection {
                    output.push('\n');
                    let width = if !pretty && value.is_array() { 0 } else { 2 };
                    output.push_str(&indent(&child, width, false));
                } else {
                    output.push(' ');
                    output.push_str(&child);
                }
                output.push('\n');
                if output.len() > 64 * 1024 {
                    return Err(Unresolved::Unknown);
                }
            }
            output.pop();
        }
    }
    (output.len() <= 64 * 1024)
        .then_some(output)
        .ok_or(Unresolved::Unknown)
}

fn selected<'a, T>(
    decision: &Rc<super::FrozenTest>,
    yes: &'a T,
    no: &'a T,
    outcome: &Outcome<'_>,
) -> Result<&'a T, Unresolved> {
    outcome(decision)
        .map(|taken| if taken { yes } else { no })
        .ok_or_else(|| Unresolved::Choice(Rc::clone(decision)))
}

fn value_text(
    value: &FrozenValue,
    outcome: &Outcome<'_>,
    remaining: &mut usize,
) -> Result<String, Unresolved> {
    *remaining = remaining.checked_sub(1).ok_or(Unresolved::Exhausted)?;
    match value.value.node.as_ref() {
        ValueNode::Select { decision, yes, no } => {
            if value.identity().is_some() && outcome(decision).is_none() {
                return Err(Unresolved::Unknown);
            }
            value_text(
                &FrozenValue {
                    heap: Rc::clone(&value.heap),
                    value: selected(decision, yes, no, outcome)?.clone(),
                },
                outcome,
                remaining,
            )
        }
        ValueNode::Leaf(Leaf {
            datum: Datum::Text(text),
            origin: _,
        }) => resolve(&text.0, outcome, remaining),
        ValueNode::Leaf(Leaf {
            datum:
                Datum::Scalar {
                    go_type: _,
                    content: _,
                }
                | Datum::Map { view: _, target: _ }
                | Datum::Sequence(_)
                | Datum::Strings(_)
                | Datum::Slot {
                    backing: _,
                    index: _,
                }
                | Datum::Unknown(_),
            origin,
        }) => {
            if let Some(text) = value.exact_text() {
                return Ok(text);
            }
            let Some(derivation) = origin.derivation.as_deref() else {
                return Err(Unresolved::Unknown);
            };
            match &derivation.operation {
                super::relationship::ValueOperation::Text(transform) => {
                    let source = value_text(&derivation.source, outcome, remaining)?;
                    transform
                        .apply(&source, 64 * 1024)
                        .ok_or(Unresolved::Unknown)
                }
                super::relationship::ValueOperation::Trim => {
                    Ok(value_text(&derivation.source, outcome, remaining)?
                        .trim()
                        .to_owned())
                }
                super::relationship::ValueOperation::Format(
                    super::relationship::TextFormat::Value,
                ) => value_text(&derivation.source, outcome, remaining),
                super::relationship::ValueOperation::Format(
                    super::relationship::TextFormat::String,
                ) if derivation.source.go_type() == super::kinds::GoType::String => {
                    value_text(&derivation.source, outcome, remaining)
                }
                super::relationship::ValueOperation::Format(_)
                | super::relationship::ValueOperation::Capability { decision: _ }
                | super::relationship::ValueOperation::Length { nonempty: _ }
                | super::relationship::ValueOperation::Decode(_)
                | super::relationship::ValueOperation::DecodeCapture {
                    decoder: _,
                    sealed: _,
                }
                | super::relationship::ValueOperation::IntProgression { nonempty: _ }
                | super::relationship::ValueOperation::SplitLiteral { separator: _ }
                | super::relationship::ValueOperation::SplitSegment(_)
                | super::relationship::ValueOperation::Numeric(_)
                | super::relationship::ValueOperation::DecodedNumber
                | super::relationship::ValueOperation::Descriptor { kind_only: _ }
                | super::relationship::ValueOperation::Item(_)
                | super::relationship::ValueOperation::Member(_)
                | super::relationship::ValueOperation::Copy
                | super::relationship::ValueOperation::Pick(_)
                | super::relationship::ValueOperation::Merge { overwrite: _ }
                | super::relationship::ValueOperation::SequenceParts
                | super::relationship::ValueOperation::LoopActionFree {
                    guard: _,
                    unknown_writes: _,
                    preserved_collections: _,
                } => Err(Unresolved::Unknown),
            }
        }
    }
}

pub(super) fn buffer_text(
    buffer: &TextBuffer,
    outcome: &Outcome<'_>,
    remaining: &mut usize,
) -> Result<String, Unresolved> {
    if buffer.parts.iter().any(|node| {
        matches!(
            node.content(),
            super::TextPart::Unknown(_) | super::TextPart::Repeat(_)
        )
    }) {
        return Err(Unresolved::Unknown);
    }
    let mut text = String::new();
    for node in &buffer.parts {
        *remaining = remaining.checked_sub(1).ok_or(Unresolved::Exhausted)?;
        let part = match node.content() {
            super::TextPart::Bytes(bytes) => bytes.clone(),
            super::TextPart::Frozen(value) => value_text(value, outcome, remaining)?,
            super::TextPart::Unknown(_) | super::TextPart::Repeat(_) => {
                return Err(Unresolved::Unknown);
            }
            super::TextPart::Select { decision, yes, no } => {
                buffer_text(selected(decision, yes, no, outcome)?, outcome, remaining)?
            }
        };
        text.push_str(&part);
        if text.len() > 64 * 1024 {
            return Err(Unresolved::Unknown);
        }
    }
    Ok(text)
}

pub(super) fn bounded_replace(text: &str, from: &str, to: &str, limit: usize) -> Option<String> {
    let occurrences = text.matches(from).count();
    let removed = occurrences.checked_mul(from.len())?;
    let added = occurrences.checked_mul(to.len())?;
    let length = text.len().checked_sub(removed)?.checked_add(added)?;
    (length <= limit).then(|| text.replace(from, to))
}

pub(super) fn indent(text: &str, width: usize, newline: bool) -> String {
    let prefix = " ".repeat(width);
    let mut output = text
        .split('\n')
        .map(|line| format!("{prefix}{line}"))
        .collect::<Vec<_>>()
        .join("\n");
    if newline {
        output.insert(0, '\n');
    }
    output
}

#[cfg(test)]
#[path = "../tests/runtime_text_terms.rs"]
mod tests;
