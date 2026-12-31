use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::rc::Rc;

use helm_schema_core::{Guard, GuardValue, Predicate, ValueLiteral, ValuePattern, ValuesPath};
use serde_json::Value as Json;

use super::relationship::{Derivation, RelationshipQuery, TextFormat, ValueOperation};
use super::{
    Coverage, Datum, FrozenTest, FrozenValue, HeapVersion, Leaf, State, TextBuffer, Value,
    ValueNode,
};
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

pub(super) const REMOVED_MARKER: &str = "<no value>";

/// Each render removes markers once. A deletion can form another marker
/// that stays in the result until the next render.
pub(super) fn strip_marker_text(text: &str) -> String {
    text.replace(REMOVED_MARKER, "")
}

pub(super) fn captured_text(graph: &TextBuffer, strip_marker: bool) -> Option<String> {
    let text = graph.exact_text()?;
    Some(if strip_marker {
        strip_marker_text(&text)
    } else {
        text
    })
}

/// The two texts of a captured text that is nothing but one choice.
pub(super) fn chosen_texts(value: &Value) -> Option<(&Rc<FrozenTest>, [Value; 2])> {
    let ValueNode::Leaf(Leaf {
        datum: Datum::Text(text),
        origin: _,
    }) = value.node.as_ref()
    else {
        return None;
    };
    let TextTerm::Capture {
        graph,
        strip_marker: false,
    } = text.term()
    else {
        return None;
    };
    let super::TextPart::Select { decision, yes, no } = graph.parts.single()?.content() else {
        return None;
    };
    Some((decision, [yes, no].map(|arm| capture(arm, false))))
}

pub(super) fn capture(graph: &TextBuffer, strip_marker: bool) -> Value {
    if !strip_marker
        && let Some(super::TextPart::Frozen(value)) =
            graph.parts.single().map(super::OutputNode::content)
        && let Some(string) = value.immutable_string()
    {
        return string.clone();
    }
    captured(graph, strip_marker)
}

/// The text that a helper prints. A plain string is that string. A choice stays inside the text: a
/// helper whose result is written back to the values it reads would add its choices to them with
/// every call.
pub(super) fn printed_by_helper(graph: &TextBuffer) -> Value {
    let text = capture(graph, false);
    match text.node.as_ref() {
        ValueNode::Leaf(_) => text,
        ValueNode::Select {
            decision: _,
            yes: _,
            no: _,
        } => captured(graph, false),
    }
}

fn captured(graph: &TextBuffer, strip_marker: bool) -> Value {
    let inputs = graph.inputs();
    if let Some(text) = captured_text(graph, strip_marker) {
        if inputs.is_empty() {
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

pub(super) fn ends_with_marker_prefix(text: &str) -> bool {
    (1..REMOVED_MARKER.len()).any(|len| {
        REMOVED_MARKER
            .get(..len)
            .is_some_and(|prefix| text.ends_with(prefix))
    })
}

pub(super) fn starts_with_marker_suffix(text: &str) -> bool {
    (1..REMOVED_MARKER.len()).any(|start| {
        REMOVED_MARKER
            .get(start..)
            .is_some_and(|suffix| text.starts_with(suffix))
    })
}

/// A marker can straddle a choice. Read the whole span between dynamic
/// fields at once and leave the stored capture intact for other readers.
pub(super) fn rendered_capture(graph: &Rc<TextBuffer>) -> Option<Rc<TextBuffer>> {
    use super::{OutputNode, TextPart};

    let literal = |node: &OutputNode| match node.content() {
        TextPart::Bytes(_) | TextPart::Select { .. } => true,
        TextPart::Frozen(value) => value.literal().is_some(),
        TextPart::Unknown(_) | TextPart::Repeat(_) => false,
    };
    let mut budget = super::work::WorkBudget::new(4 * super::output::OUTPUT_EVENT_LIMIT);
    budget.charge(graph.parts.len()).then_some(())?;
    let nodes = graph.parts.iter().collect::<Vec<_>>();
    let mut output = Vec::new();
    let mut copied = 0;
    let mut end = 0;
    for run in nodes.chunk_by(|a, b| literal(a) && literal(b)) {
        let start = end;
        end += run.len();
        let mut occurrences = BTreeSet::new();
        if !touches_marker(run, &mut occurrences, &mut budget)? {
            continue;
        }
        let span = TextBuffer::immutable_text(run.iter().copied().cloned().collect::<Vec<_>>());
        let occurrences: Vec<_> = occurrences.into_iter().collect();
        let mut branches = super::MAX_SCALAR_DISPATCH_STATES;
        let stripped = alternatives(
            &Resolution::plain(&|_| None),
            &mut budget,
            &mut branches,
            || None,
            &|query, remaining| {
                let text = strip_marker_text(&resolve_buffer(&span, query, remaining)?);
                // A dynamic neighbor could supply the rest of the marker.
                let open = (start > 0 && starts_with_marker_suffix(&text))
                    || (end < nodes.len() && ends_with_marker_prefix(&text));
                Ok((!open).then(|| OutputNode {
                    part: TextPart::Bytes(text),
                    occurrences: occurrences.clone(),
                }))
            },
            &|decision, yes, no| {
                let (yes, no) = (yes?, no?);
                if yes.same_part(&no) {
                    return Some(yes);
                }
                let [yes, no] = [yes, no].map(|arm| Rc::new(TextBuffer::immutable_text(vec![arm])));
                Some(OutputNode {
                    part: TextPart::Select { decision, yes, no },
                    occurrences: occurrences.clone(),
                })
            },
        )?;
        output.extend(nodes.get(copied..start)?.iter().copied().cloned());
        output.push(stripped);
        copied = end;
    }
    if copied == 0 {
        return Some(Rc::clone(graph));
    }
    output.extend(nodes.get(copied..)?.iter().copied().cloned());
    Some(Rc::new(TextBuffer::immutable_text(output)))
}

fn touches_marker(
    nodes: &[&super::OutputNode],
    occurrences: &mut BTreeSet<super::ObservationId>,
    budget: &mut super::work::WorkBudget,
) -> Option<bool> {
    use super::TextPart;

    let candidate = |text: &str| text.contains('<') || starts_with_marker_suffix(text);
    let mut found = false;
    let mut pending = nodes.to_vec();
    let mut seen = BTreeSet::new();
    while let Some(node) = pending.pop() {
        if !seen.insert(std::ptr::from_ref(node)) {
            continue;
        }
        occurrences.extend(node.occurrences.iter().copied());
        match node.content() {
            TextPart::Bytes(bytes) => found |= candidate(bytes),
            TextPart::Frozen(value) => match value.literal() {
                Some(GuardValue::Null) => found = true,
                Some(GuardValue::String(text)) => found |= candidate(text),
                _ => {}
            },
            TextPart::Select { yes, no, .. } => {
                budget
                    .charge(yes.parts.len() + no.parts.len())
                    .then_some(())?;
                pending.extend(yes.parts.iter().chain(&no.parts));
            }
            TextPart::Repeat(_) | TextPart::Unknown(_) => {}
        }
    }
    Some(found)
}

fn opaque(graph: &TextBuffer) -> bool {
    let Some(node) = graph.parts.single() else {
        return false;
    };
    match node.content() {
        super::TextPart::Unknown(_) => true,
        super::TextPart::Frozen(value) => {
            value.identity().is_none()
                && matches!(
                    value.value.node.as_ref(),
                    ValueNode::Leaf(Leaf {
                        datum: Datum::Unknown(super::UnknownValue {
                            types: super::TypeCoverage::Unresolved,
                            aliases: _,
                        }) | Datum::Scalar {
                            go_type: super::ScalarType::String,
                            content: None
                        },
                        origin: super::Origin {
                            derivation: None,
                            identity: _,
                            influences: _,
                            lost: _,
                            read: _,
                        },
                    })
                )
        }
        super::TextPart::Bytes(_)
        | super::TextPart::Repeat(_)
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
            &Resolution::plain(&|_| None),
            &mut (4 * super::output::OUTPUT_EVENT_LIMIT),
        )
        .ok()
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
        // Only a reader that needs distinct spellings should split a decision.
        let mut remaining = 4 * super::output::OUTPUT_EVENT_LIMIT;
        let before = remaining;
        let resolved = resolve(term, &Resolution::plain(outcome), &mut remaining);
        if !budget.charge(before - remaining + 1) {
            return None;
        }
        let text = match resolved {
            Ok(text) => text,
            Err(Unresolved::Unknown | Unresolved::Choice(_)) => return Some(original.clone()),
            Err(Unresolved::Exhausted) => {
                budget.exhaust();
                return None;
            }
        };
        self.resolved(original, text, &mut budget.remaining)
            .map_err(|_| budget.exhaust())
            .ok()
    }

    fn resolved(
        &self,
        original: &Value,
        text: String,
        remaining: &mut usize,
    ) -> Result<Value, Unresolved> {
        let ValueNode::Leaf(Leaf { datum: _, origin }) = original.node.as_ref() else {
            return Err(Unresolved::Unknown);
        };
        *remaining = remaining
            .checked_sub(origin.influences.len() + 1 + text.len())
            .ok_or(Unresolved::Exhausted)?;
        let resolved = TextTerm::Resolved {
            term: Rc::clone(&self.0),
            literal: GuardValue::String(text),
        };
        Ok(Value {
            node: Rc::new(ValueNode::Leaf(Leaf {
                datum: Datum::Text(Self(Rc::new(resolved), self.has_extra_influences())),
                origin: origin.clone(),
            })),
        })
    }
}

/// The same operation carries the same choices and heap snapshot at every use.
#[derive(Clone, Copy, Debug)]
pub(super) struct TextOperation<'a> {
    pub(super) term: &'a TextTerm,
}

impl PartialEq for TextOperation<'_> {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.term, other.term)
    }
}
impl Eq for TextOperation<'_> {}

/// Only queries that ignore the selected literal may share a read across projections.
pub(super) fn shared_projection(value: &Value) -> Option<TextOperation<'_>> {
    let mut pending = vec![value];
    let mut seen = std::collections::HashSet::new();
    let mut common = None;
    while let Some(value) = pending.pop() {
        if !seen.insert(Rc::as_ptr(&value.node)) {
            continue;
        }
        if seen.len() >= 2 * super::heap_select::MAX_JOIN_LEAVES {
            return None;
        }
        match value.node.as_ref() {
            ValueNode::Select {
                decision: _,
                yes,
                no,
            } => pending.extend([yes, no]),
            ValueNode::Leaf(Leaf {
                datum: Datum::Text(text),
                origin: _,
            }) => {
                let mut term = text.term();
                while let TextTerm::Resolved {
                    term: inner,
                    literal: _,
                } = term
                {
                    term = inner;
                }
                let operation = TextOperation { term };
                if *common.get_or_insert(operation) != operation {
                    return None;
                }
            }
            ValueNode::Leaf(Leaf {
                datum: _,
                origin: _,
            }) => return None,
        }
    }
    common
}

pub(super) fn serializes_decoded_capture(term: &TextTerm) -> bool {
    fn term_has_capture(term: &TextTerm, remaining: &mut usize) -> bool {
        let Some(next) = remaining.checked_sub(1) else {
            return false;
        };
        *remaining = next;
        match term {
            TextTerm::Resolved { term, literal: _ } => term_has_capture(term, remaining),
            TextTerm::Indent {
                value,
                width: _,
                newline: _,
            } => value_has_capture(&value.value, false, remaining),
            TextTerm::Yaml { value, pretty: _ }
            | TextTerm::Json {
                value,
                pretty: _,
                escape_html: _,
                literal: _,
            } => value_has_capture(&value.value, true, remaining),
            TextTerm::Capture {
                graph: _,
                strip_marker: _,
            }
            | TextTerm::Quote { value: _ }
            | TextTerm::Tpl {
                source: _,
                result: _,
            }
            | TextTerm::Encoded {
                value: _,
                alphabet: _,
            } => false,
        }
    }

    fn value_has_capture(value: &Value, serializer_input: bool, remaining: &mut usize) -> bool {
        let Some(next) = remaining.checked_sub(1) else {
            return false;
        };
        *remaining = next;
        match value.node.as_ref() {
            ValueNode::Select {
                decision: _,
                yes,
                no,
            } => {
                value_has_capture(yes, serializer_input, remaining)
                    || value_has_capture(no, serializer_input, remaining)
            }
            ValueNode::Leaf(Leaf {
                datum: Datum::Text(text),
                origin: _,
            }) if !serializer_input => term_has_capture(text.term(), remaining),
            ValueNode::Leaf(Leaf { datum: _, origin }) => {
                serializer_input
                    && origin.derivation.as_ref().is_some_and(|derivation| {
                        matches!(
                            derivation.operation,
                            ValueOperation::DecodeCapture {
                                decoder: _,
                                sealed: _
                            }
                        )
                    })
            }
        }
    }
    use super::relationship::ValueOperation;
    term_has_capture(term, &mut 64)
}

/// The values of which `buffer` prints one on every path, and nothing else beside white space,
/// each with its encoder.
pub(super) fn sole_serializations(
    buffer: &TextBuffer,
) -> Option<Vec<(&'static str, &FrozenValue)>> {
    let mut found = Serializations::default();
    found.in_buffer(buffer)?.then_some(found.values)
}

#[derive(Default)]
struct Serializations<'a> {
    values: Vec<(&'static str, &'a FrozenValue)>,
    /// The shared nodes already walked, and whether each prints a value.
    walked: BTreeMap<*const (), bool>,
}

impl<'a> Serializations<'a> {
    /// Whether `buffer` prints one value on every path (`true`) or none on any; `None` where the
    /// paths differ or something else is printed.
    fn in_buffer(&mut self, buffer: &'a TextBuffer) -> Option<bool> {
        let mut printed = false;
        for part in &buffer.parts {
            let prints = match part.content() {
                super::TextPart::Bytes(bytes) if bytes.trim().is_empty() => false,
                super::TextPart::Frozen(value) => self.in_text(&value.value)?,
                super::TextPart::Select {
                    decision: _,
                    yes,
                    no,
                } => {
                    let yes = self.once(Rc::as_ptr(yes).cast(), |walk| walk.in_buffer(yes))?;
                    let no = self.once(Rc::as_ptr(no).cast(), |walk| walk.in_buffer(no))?;
                    (yes == no).then_some(yes)?
                }
                super::TextPart::Repeat(repeated) => {
                    let super::RepeatedOutput {
                        bodies,
                        breaks,
                        inputs: _,
                    } = repeated.as_ref();
                    for pass in bodies.iter().chain(breaks) {
                        // A pass that prints a value may print another one next time.
                        if self.in_buffer(pass)? {
                            return None;
                        }
                    }
                    false
                }
                super::TextPart::Bytes(_) | super::TextPart::Unknown(_) => return None,
            };
            if printed && prints {
                return None;
            }
            printed |= prints;
        }
        Some(printed)
    }

    fn in_text(&mut self, text: &'a Value) -> Option<bool> {
        self.once(Rc::as_ptr(&text.node).cast(), |walk| {
            let leaf = match text.node.as_ref() {
                ValueNode::Select {
                    decision: _,
                    yes,
                    no,
                } => {
                    let yes = walk.in_text(yes)?;
                    return (yes == walk.in_text(no)?).then_some(yes);
                }
                ValueNode::Leaf(leaf) => leaf,
            };
            let Datum::Text(text) = &leaf.datum else {
                return None;
            };
            walk.values.push(match text.term() {
                TextTerm::Yaml {
                    value,
                    pretty: false,
                } => ("toYaml", value),
                TextTerm::Json {
                    value,
                    pretty: false,
                    escape_html: true,
                    literal: _,
                } => ("toJson", value),
                _ => return None,
            });
            Some(true)
        })
    }

    fn once(
        &mut self,
        node: *const (),
        walk: impl FnOnce(&mut Self) -> Option<bool>,
    ) -> Option<bool> {
        if let Some(prints) = self.walked.get(&node) {
            return Some(*prints);
        }
        let prints = walk(self)?;
        self.walked.insert(node, prints);
        Some(prints)
    }
}

#[derive(Clone, Copy)]
enum InputDefault<'a> {
    Guarded(&'a DefaultInputs<'a>),
    Probe(&'a DefaultInputs<'a>),
}

struct Resolution<'a> {
    outcome: &'a Outcome<'a>,
    input: Option<InputDefault<'a>>,
}

impl<'a> Resolution<'a> {
    fn plain(outcome: &'a Outcome<'a>) -> Self {
        Self {
            outcome,
            input: None,
        }
    }

    fn default(
        &self,
        value: &Value,
        heap: &HeapVersion,
        remaining: &mut usize,
        accepts_integer: fn(i64) -> bool,
    ) -> Result<Json, Unresolved> {
        let input = self.input.ok_or(Unresolved::Unknown)?;
        let defaults = match input {
            InputDefault::Guarded(defaults) | InputDefault::Probe(defaults) => defaults,
        };
        let (json, test) = defaults
            .candidate(value, heap, remaining, accepts_integer)
            .ok_or(Unresolved::Unknown)?;
        match (self.outcome)(&test) {
            Some(true) => Ok(json),
            Some(false) => Err(Unresolved::Unknown),
            None => match input {
                InputDefault::Probe(_) => Ok(json),
                InputDefault::Guarded(_) => Err(Unresolved::Choice(test)),
            },
        }
    }

    fn yaml_leaf(
        &self,
        value: &Value,
        heap: &HeapVersion,
        remaining: &mut usize,
        accepts_integer: fn(i64) -> bool,
    ) -> Result<Json, Unresolved> {
        if let ValueNode::Leaf(Leaf {
            datum: Datum::Text(text),
            origin: _,
        }) = value.node.as_ref()
        {
            return resolve(text.term(), self, remaining).map(Json::String);
        }
        if let ValueNode::Leaf(Leaf {
            datum:
                Datum::Scalar {
                    go_type: super::ScalarType::String,
                    content: _,
                },
            origin,
        }) = value.node.as_ref()
            && let Some(derivation) = origin.derivation.as_deref()
        {
            return derivation_text(derivation, self, remaining, TextSpelling::String)
                .map(Json::String);
        }
        self.default(value, heap, remaining, accepts_integer)
    }

    fn yaml_value(
        &self,
        value: &FrozenValue,
        pretty: bool,
        remaining: &mut usize,
    ) -> Result<Json, Unresolved> {
        let accepts_integer: fn(i64) -> bool = if pretty {
            decimal_spelling_is_invariant
        } else {
            |_| true
        };
        let mut query = super::output::JsonQuery {
            preserve_nil_collections: pretty,
            remaining: Some(remaining),
            outcome: self.outcome,
            leaf: Some(&|value, heap, remaining| {
                self.yaml_leaf(value, heap, remaining, accepts_integer)
            }),
            choice: None,
        };
        let json = value.json_with(&mut query);
        let choice = query.choice;
        json.ok_or_else(|| match choice {
            Some(decision) => Unresolved::Choice(decision),
            None if *remaining == 0 => Unresolved::Exhausted,
            None => Unresolved::Unknown,
        })
    }
}

struct DefaultInputs<'a> {
    arena: &'a super::Arena,
    db: &'a crate::analysis_db::IrAnalysisDb,
}

impl DefaultInputs<'_> {
    fn candidate(
        &self,
        value: &Value,
        heap: &HeapVersion,
        remaining: &mut usize,
        accepts_integer: fn(i64) -> bool,
    ) -> Option<(Json, Rc<FrozenTest>)> {
        let ValueNode::Leaf(Leaf { datum, origin }) = value.node.as_ref() else {
            return None;
        };
        if origin.derivation.is_some() {
            return None;
        }
        let path = if let Datum::Map {
            view: super::MapType::Interface,
            target: Some(id),
        } = datum
        {
            let [path] = heap.input_paths.original_paths(id) else {
                return None;
            };
            path
        } else {
            origin.identity.as_ref()?
        };
        if path.segments().next().is_none()
            || path
                .segments()
                .any(helm_schema_core::Segment::is_each_member)
        {
            return None;
        }
        let json = self.db.chart_default(path)?;
        if json.is_null()
            || matches!(datum, Datum::Map { .. }) && !json.is_object()
            || matches!(
                datum,
                Datum::Unknown(super::UnknownValue {
                    types: super::TypeCoverage::InputNonMap,
                    ..
                })
            ) && json.is_object()
        {
            return None;
        }
        let literal = value_literal(&json, remaining, 20, accepts_integer)?;
        let equal = default_equality(path, literal);
        let equal = if json.is_object() || json.is_array() {
            if heap.unindexed_input_members_may_be_written(path) {
                return None;
            }
            let inputs = self.arena.input_objects.borrow();
            let mut query = RelationshipQuery::new(&inputs, &self.arena.predicate_memo, *remaining);
            let unchanged = query.original_unchanged_guard(path, heap);
            *remaining -= query.work();
            Predicate::all(vec![equal, unchanged?])
        } else {
            equal
        };
        let test = self
            .arena
            .decision(equal.clone(), equal.negated(), Coverage::Exact);
        Some((json.into_owned(), test))
    }
}

pub(super) fn default_equality(path: &ValuesPath, literal: ValueLiteral) -> Predicate {
    let (schema_type, nonempty) = match &literal {
        ValueLiteral::Scalar(value) => {
            return Predicate::from(Guard::Eq {
                path: path.clone(),
                value: value.clone(),
            });
        }
        ValueLiteral::Array(items) => ("array", !items.is_empty()),
        ValueLiteral::Object(fields) => ("object", !fields.is_empty()),
    };
    let truthy = Predicate::from(Guard::Truthy { path: path.clone() });
    Predicate::all(vec![
        Predicate::from(Guard::MatchesValue {
            path: path.clone(),
            pattern: ValuePattern::Literal(literal).into(),
        }),
        Predicate::from(Guard::TypeIs {
            path: path.clone(),
            schema_type: schema_type.to_owned(),
        }),
        if nonempty { truthy } else { truthy.negated() },
    ])
}

pub(super) fn decimal_spelling_is_invariant(integer: i64) -> bool {
    // Go's shortest float format uses an exponent at 1e6 and preserves the sign of zero.
    integer != 0 && integer.unsigned_abs() < 1_000_000
}

pub(super) fn value_literal(
    json: &Json,
    remaining: &mut usize,
    depth: usize,
    accepts_integer: fn(i64) -> bool,
) -> Option<ValueLiteral> {
    *remaining = remaining.checked_sub(1)?;
    let depth = depth.checked_sub(1)?;
    Some(match json {
        Json::Null => ValueLiteral::Scalar(GuardValue::Null),
        Json::Bool(value) => ValueLiteral::Scalar(GuardValue::Bool(*value)),
        Json::Number(value) => {
            let integer = value.as_i64()?;
            if integer.unsigned_abs() > 9_007_199_254_740_991 || !accepts_integer(integer) {
                return None;
            }
            ValueLiteral::Scalar(GuardValue::Int(integer))
        }
        Json::String(text) => {
            *remaining = remaining.checked_sub(text.len().div_ceil(16))?;
            ValueLiteral::Scalar(GuardValue::String(text.clone()))
        }
        Json::Array(items) => ValueLiteral::Array(
            items
                .iter()
                .map(|item| value_literal(item, remaining, depth, accepts_integer))
                .collect::<Option<_>>()?,
        ),
        Json::Object(fields) => ValueLiteral::Object(
            fields
                .iter()
                .map(|(key, item)| {
                    *remaining = remaining.checked_sub(key.len().div_ceil(16))?;
                    Some((
                        key.clone(),
                        value_literal(item, remaining, depth, accepts_integer)?,
                    ))
                })
                .collect::<Option<_>>()?,
        ),
    })
}

impl State {
    /// Resolve only the scalar being observed. A symbolic arm keeps its frozen
    /// derivation, and reading a collection never forces its members.
    pub(super) fn read_scalar(&self, value: &Value) -> Value {
        spelled(value, &self.known_outcome())
    }

    /// The outcomes that the taken path fixes.
    fn known_outcome(&self) -> impl Fn(&FrozenTest) -> Option<bool> {
        let runtime = self.heap.arena.path_guard(&self.active);
        move |test| {
            self.active
                .selected(test)
                .or_else(|| runtime.implies_test(test))
        }
    }
}

/// `value` with an arm for each spelling of its texts that the `known` outcomes leave open.
pub(super) fn spelled(value: &Value, known: &Outcome<'_>) -> Value {
    value.map_choices(|leaf| {
        let ValueNode::Leaf(Leaf { datum, .. }) = leaf.node.as_ref() else {
            return leaf.clone();
        };
        match datum {
            Datum::Text(text) if leaf.constant().is_none() => {
                let read = |query: &Resolution<'_>, remaining: &mut usize| {
                    let bytes = resolve(text.term(), query, remaining)?;
                    text.resolved(leaf, bytes, remaining)
                };
                read_choices(known, || leaf.clone(), &read, &Value::select)
            }
            Datum::Text(_)
            | Datum::Scalar { .. }
            | Datum::Map { .. }
            | Datum::Sequence(_)
            | Datum::Strings(_)
            | Datum::Slot { .. }
            | Datum::Unknown(_) => leaf.clone(),
        }
    })
}

/// What a call runs, decision by decision.
#[derive(Clone, PartialEq, Eq)]
pub(super) enum Target {
    /// The template of this name, or the program with this source.
    Spelled(String),
    /// The program holds no action, so it prints itself, whether or not its text is known.
    Itself,
    Unknown,
    Choice {
        decision: Rc<FrozenTest>,
        yes: Rc<Target>,
        no: Rc<Target>,
    },
}

impl Target {
    fn choose(decision: Rc<FrozenTest>, yes: Self, no: Self) -> Self {
        match decision.constant_outcome() {
            Some(true) => yes,
            Some(false) => no,
            None if yes == no => yes,
            None => Self::Choice {
                decision,
                yes: Rc::new(yes),
                no: Rc::new(no),
            },
        }
    }
}

pub(super) fn names(name: &FrozenValue, state: &State) -> Target {
    if let Some(GuardValue::String(name)) = name.literal() {
        return Target::Spelled(name.clone());
    }
    let known = state.known_outcome();
    let read = |query: &Resolution<'_>, remaining: &mut usize| {
        value_string(name, query, remaining).map(Target::Spelled)
    };
    read_choices(&known, || Target::Unknown, &read, &Target::choose)
}

/// The programs `program` spells.
pub(super) fn programs(
    program: &FrozenValue,
    state: &State,
    db: &crate::analysis_db::IrAnalysisDb,
) -> Target {
    let input = DefaultInputs {
        arena: &state.heap.arena,
        db,
    };
    let known = state.known_outcome();
    let needs_render = |text: &str| text.contains("{{") || text.contains(REMOVED_MARKER);
    let read = |query: &Resolution<'_>, remaining: &mut usize| {
        let plain = Resolution::plain(query.outcome);
        match value_string(program, &plain, remaining) {
            Ok(text) if needs_render(&text) => return Ok(Target::Spelled(text)),
            Ok(_) => return Ok(Target::Itself),
            Err(Unresolved::Unknown) => {}
            Err(unresolved) => return Err(unresolved),
        }
        let mut parts = Vec::new();
        printed_value(program, &plain, remaining, &mut parts)?;
        if super::text_actions::renders_verbatim(&assembled(parts), state) {
            return Ok(Target::Itself);
        }

        // Test the default spelling before adding choices for equality to each default.
        // A spelling found this way only runs under those equalities.
        let probe = Resolution {
            outcome: query.outcome,
            input: Some(InputDefault::Probe(&input)),
        };
        if !needs_render(&value_string(program, &probe, remaining)?) {
            return Err(Unresolved::Unknown);
        }
        let guarded = Resolution {
            input: Some(InputDefault::Guarded(&input)),
            ..probe
        };
        value_string(program, &guarded, remaining).map(Target::Spelled)
    };
    read_choices(&known, || Target::Unknown, &read, &Target::choose)
}

/// The one value that prints `parts`.
fn assembled(parts: Vec<Printed>) -> Value {
    if let [Printed::Value(value)] = parts.as_slice() {
        return value.value.clone();
    }
    let nodes = parts.into_iter().map(|part| {
        super::OutputNode::from(match part {
            Printed::Text(text) => super::TextPart::Bytes(text),
            Printed::Value(value) => super::TextPart::Frozen(value),
        })
    });
    capture(
        &TextBuffer::immutable_text(nodes.collect::<Vec<_>>()),
        false,
    )
}

fn read_choices<T>(
    known: &Outcome<'_>,
    unknown: impl Fn() -> T + Copy,
    read: &dyn Fn(&Resolution<'_>, &mut usize) -> Result<T, Unresolved>,
    join: &dyn Fn(Rc<FrozenTest>, T, T) -> T,
) -> T {
    let mut budget = super::work::WorkBudget::new(4 * super::output::OUTPUT_EVENT_LIMIT);
    let mut branches = super::MAX_SCALAR_DISPATCH_STATES;
    alternatives(
        &Resolution::plain(known),
        &mut budget,
        &mut branches,
        unknown,
        read,
        join,
    )
}

/// Read the frozen graph at a demand for concrete spellings.
/// Only the result of the read is joined, so the source never acquires new branches. An arm that
/// the work does not reach is unknown; what the others print stays known.
fn alternatives<T>(
    query: &Resolution<'_>,
    budget: &mut super::work::WorkBudget,
    branches: &mut usize,
    unknown: impl Fn() -> T + Copy,
    read: &dyn Fn(&Resolution<'_>, &mut usize) -> Result<T, Unresolved>,
    join: &dyn Fn(Rc<FrozenTest>, T, T) -> T,
) -> T {
    match read(query, &mut budget.remaining) {
        Ok(value) => value,
        Err(Unresolved::Choice(decision)) if *branches > 0 => {
            *branches -= 1;
            let mut arm = |taken| {
                alternatives(
                    &Resolution {
                        outcome: &|test| {
                            if test.id == decision.id {
                                Some(taken)
                            } else {
                                (query.outcome)(test)
                            }
                        },
                        input: query.input,
                    },
                    budget,
                    branches,
                    unknown,
                    read,
                    join,
                )
            };
            let yes = arm(true);
            let no = arm(false);
            join(decision, yes, no)
        }
        Err(Unresolved::Unknown | Unresolved::Choice(_)) => unknown(),
        Err(Unresolved::Exhausted) => {
            budget.exhaust();
            unknown()
        }
    }
}

/// Read each proved spelling once, with the guard under which it is printed.
pub(super) fn exact_arms(
    value: &FrozenValue,
    budget: &mut super::work::WorkBudget,
) -> impl Iterator<Item = (Predicate, String)> {
    exact_spellings(budget, |query, remaining| {
        value_text(value, query, remaining)
    })
}

pub(super) fn buffer_arms(
    buffer: &TextBuffer,
    budget: &mut super::work::WorkBudget,
) -> impl Iterator<Item = (Predicate, String)> {
    exact_spellings(budget, |query, remaining| {
        resolve_buffer(buffer, query, remaining)
    })
}

fn exact_spellings(
    budget: &mut super::work::WorkBudget,
    read: impl Fn(&Resolution<'_>, &mut usize) -> Result<String, Unresolved>,
) -> impl Iterator<Item = (Predicate, String)> {
    let mut branches = budget.remaining;
    alternatives(
        &Resolution::plain(&|_| None),
        budget,
        &mut branches,
        BTreeMap::new,
        &|query, remaining| {
            let text = read(query, remaining)?;
            Ok(BTreeMap::from([(text, Predicate::True)]))
        },
        &|decision, yes, no| {
            super::merged::select_facts(&decision, [yes, no], Predicate::normalize_boolean)
        },
    )
    .into_iter()
    .map(|(text, guard)| (guard, text))
}

fn resolve(
    term: &TextTerm,
    query: &Resolution<'_>,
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
            let text = resolve_buffer(graph, query, remaining)?;
            Ok(if *strip_marker {
                strip_marker_text(&text)
            } else {
                text
            })
        }
        TextTerm::Indent {
            value,
            width,
            newline,
        } => {
            let text = value_text(value, query, remaining)?;
            let lines = text.bytes().filter(|byte| *byte == b'\n').count() + 1;
            width
                .checked_mul(lines)
                .and_then(|padding| text.len().checked_add(padding))
                .and_then(|length| length.checked_add(usize::from(*newline)))
                .filter(|length| *length <= 64 * 1024)
                .ok_or(Unresolved::Exhausted)?;
            Ok(indent(&text, *width, *newline))
        }
        TextTerm::Yaml { value, pretty } => yaml_text(value, *pretty, query, remaining),
        TextTerm::Json {
            value,
            pretty,
            escape_html,
            literal,
        } => match literal {
            Some(helm_schema_core::GuardValue::String(text)) => Ok(text.clone()),
            Some(_) => Err(Unresolved::Unknown),
            None => {
                let json = query.yaml_value(value, false, remaining)?;
                json_text(&json, *pretty, *escape_html).ok_or(Unresolved::Unknown)
            }
        },
        TextTerm::Tpl { source, result } => match value_text(result, query, remaining) {
            Err(Unresolved::Unknown) if query.input.is_some() => {
                let text = value_string(source, query, remaining)?;
                if text.contains("{{") {
                    Err(Unresolved::Unknown)
                } else {
                    Ok(strip_marker_text(&text))
                }
            }
            resolved => resolved,
        },
        TextTerm::Quote { value } => {
            let source = value_string(value, query, remaining)?;
            go_quote(&source).ok_or(Unresolved::Unknown)
        }
        TextTerm::Encoded {
            value: _,
            alphabet: _,
        } => Err(Unresolved::Unknown),
    }
}

/// The bytes that Go's encoder prints for `json`.
pub(super) fn json_text(json: &Json, pretty: bool, escape_html: bool) -> Option<String> {
    let text = if pretty {
        serde_json::to_string_pretty(json)
    } else {
        serde_json::to_string(json)
    };
    let text = text
        .ok()?
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    Some(if escape_html {
        text.replace('<', "\\u003c")
            .replace('>', "\\u003e")
            .replace('&', "\\u0026")
    } else {
        text
    })
}

fn yaml_text(
    value: &FrozenValue,
    pretty: bool,
    query: &Resolution<'_>,
    remaining: &mut usize,
) -> Result<String, Unresolved> {
    *remaining = remaining.checked_sub(1).ok_or(Unresolved::Exhausted)?;
    match value.value.node.as_ref() {
        ValueNode::Select { decision, yes, no } => yaml_text(
            &FrozenValue {
                heap: Rc::clone(&value.heap),
                value: selected(decision, yes, no, query)?.clone(),
            },
            pretty,
            query,
            remaining,
        ),
        ValueNode::Leaf(Leaf {
            datum: Datum::Text(text),
            origin: _,
        }) => yaml_bytes(
            &serde_json::Value::String(resolve(&text.0, query, remaining)?),
            pretty,
            0,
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
            let json = query.yaml_value(value, pretty, remaining)?;
            yaml_bytes(&json, pretty, 0, remaining)
        }
    }
}

pub(super) fn go_quote(source: &str) -> Option<String> {
    if !source.is_ascii()
        || source
            .bytes()
            .any(|byte| byte.is_ascii_control() && !matches!(byte, b'\n' | b'\r' | b'\t'))
    {
        return None;
    }
    serde_json::to_string(source).ok()
}

fn yaml_string(text: &str, column: usize) -> Result<String, Unresolved> {
    if text.is_empty() {
        return Ok(r#""""#.to_owned());
    }
    if helm_schema_syntax::plain_scalar_divergence(text, true).is_some()
        && text.bytes().all(|byte| byte.is_ascii_alphabetic())
    {
        return Ok(format!("\"{text}\""));
    }
    // The pinned emitters single-quote block strings with flow indicators at the start
    // or a colon at the end. Long strings with spaces may wrap at the emitter's width.
    if text.starts_with('{') || text.ends_with(':') {
        let width = text.len() + text.matches('\'').count() + 2;
        if column + width <= 80 && text.bytes().all(|byte| (b' '..=b'~').contains(&byte)) {
            return Ok(format!("'{}'", text.replace('\'', "''")));
        }
        return Err(Unresolved::Unknown);
    }
    // A dotted address has too many decimal points to resolve as a number.
    let starts_plain = text
        .starts_with(|c: char| c.is_ascii_alphabetic() || matches!(c, '_' | '/'))
        || text.contains('/')
        || text.bytes().filter(|byte| *byte == b'.').count() >= 2;
    if starts_plain
        && !text.starts_with(['-', '.'])
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_./:-".contains(&byte))
    {
        return Ok(text.to_owned());
    }
    Err(Unresolved::Unknown)
}

fn yaml_keys_in_order<'a>(keys: impl Iterator<Item = &'a str> + Clone) -> bool {
    for (left, right) in keys.clone().zip(keys.skip(1)) {
        if left >= right {
            return false;
        }
        let mut previous_is_digit = false;
        for (left, right) in left.bytes().zip(right.bytes()) {
            if left == right {
                previous_is_digit = left.is_ascii_digit();
                continue;
            }
            if left.is_ascii_digit()
                || right.is_ascii_digit()
                || left.is_ascii_alphabetic() && !right.is_ascii_alphabetic()
                || previous_is_digit && left.is_ascii_alphabetic() != right.is_ascii_alphabetic()
            {
                return false;
            }
            break;
        }
    }
    true
}

fn yaml_bytes(
    value: &serde_json::Value,
    pretty: bool,
    column: usize,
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
        serde_json::Value::String(text) => output = yaml_string(text, column)?,
        serde_json::Value::Array(items) if items.is_empty() => output.push_str("[]"),
        serde_json::Value::Object(fields) if fields.is_empty() => output.push_str("{}"),
        serde_json::Value::Array(items) => {
            for item in items {
                let child = yaml_bytes(item, pretty, column + 2, remaining)?;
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
            if !yaml_keys_in_order(fields.keys().map(String::as_str)) {
                return Err(Unresolved::Unknown);
            }
            for (key, value) in fields {
                if key.len() > 128 {
                    return Err(Unresolved::Unknown);
                }
                let key = yaml_string(key, column)?;
                output.push_str(&key);
                output.push(':');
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
                    let child = yaml_bytes(value, pretty, column + width, remaining)?;
                    output.push_str(&indent(&child, width, false));
                } else {
                    output.push(' ');
                    output.push_str(&yaml_bytes(
                        value,
                        pretty,
                        column + key.len() + 2,
                        remaining,
                    )?);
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
    query: &Resolution<'_>,
) -> Result<&'a T, Unresolved> {
    (query.outcome)(decision)
        .map(|taken| if taken { yes } else { no })
        .ok_or_else(|| Unresolved::Choice(Rc::clone(decision)))
}

/// The text a choice prints. Where nothing decides it, both arms may still print the same.
fn printed<T>(
    decision: &Rc<super::FrozenTest>,
    yes: &T,
    no: &T,
    query: &Resolution<'_>,
    mut read: impl FnMut(&T) -> Result<String, Unresolved>,
) -> Result<String, Unresolved> {
    if let Some(taken) = (query.outcome)(decision) {
        return read(if taken { yes } else { no });
    }
    match read(yes) {
        Ok(text) if read(no).is_ok_and(|other| other == text) => Ok(text),
        Ok(_) | Err(_) => Err(Unresolved::Choice(Rc::clone(decision))),
    }
}

/// A part of what a text prints in one outcome of its choices.
pub(crate) enum Printed {
    Text(String),
    /// A value of the user, or one with the chart's default behind it.
    Value(FrozenValue),
}

/// One outcome of every choice a text depends on, and what it prints there.
pub(super) struct PrintedArm {
    pub(super) edges: Vec<super::DecisionEdge>,
    pub(super) parts: Vec<Printed>,
}

impl TextBuffer {
    /// What this text prints in each outcome of its choices, without the arms nothing is known of.
    pub(super) fn printed_arms(&self) -> Vec<PrintedArm> {
        let mut budget = super::work::WorkBudget::new(4 * super::output::OUTPUT_EVENT_LIMIT);
        let mut branches = super::MAX_SCALAR_DISPATCH_STATES;
        alternatives(
            &Resolution::plain(&FrozenTest::constant_outcome),
            &mut budget,
            &mut branches,
            Vec::new,
            &|query, remaining| {
                let mut parts = Vec::new();
                printed_parts(self, query, remaining, &mut parts)?;
                Ok(vec![PrintedArm {
                    edges: Vec::new(),
                    parts,
                }])
            },
            &|test, yes, no| {
                [(true, yes), (false, no)]
                    .into_iter()
                    .flat_map(|(taken, arms)| arms.into_iter().map(move |arm| (taken, arm)))
                    .map(|(taken, mut arm)| {
                        let test = Rc::clone(&test);
                        arm.edges.push(super::DecisionEdge { test, taken });
                        arm
                    })
                    .collect()
            },
        )
    }
}

fn printed_parts(
    graph: &TextBuffer,
    query: &Resolution<'_>,
    remaining: &mut usize,
    parts: &mut Vec<Printed>,
) -> Result<(), Unresolved> {
    for node in &graph.parts {
        *remaining = remaining.checked_sub(1).ok_or(Unresolved::Exhausted)?;
        match node.content() {
            super::TextPart::Bytes(text) => parts.push(Printed::Text(text.clone())),
            super::TextPart::Frozen(value) => printed_value(value, query, remaining, parts)?,
            super::TextPart::Select { decision, yes, no } => {
                printed_parts(selected(decision, yes, no, query)?, query, remaining, parts)?;
            }
            super::TextPart::Unknown(_) | super::TextPart::Repeat(_) => {
                return Err(Unresolved::Unknown);
            }
        }
    }
    Ok(())
}

fn printed_value(
    value: &FrozenValue,
    query: &Resolution<'_>,
    remaining: &mut usize,
    parts: &mut Vec<Printed>,
) -> Result<(), Unresolved> {
    match value_text(value, query, remaining) {
        Ok(text) => {
            parts.push(Printed::Text(text));
            return Ok(());
        }
        Err(Unresolved::Unknown) => {}
        Err(unresolved) => return Err(unresolved),
    }
    if let ValueNode::Select { decision, yes, no } = value.value.node.as_ref()
        && let Ok(arm) = selected(decision, yes, no, query)
    {
        let arm = FrozenValue::at(Rc::clone(&value.heap), arm.clone());
        return printed_value(&arm, query, remaining, parts);
    }
    if let ValueNode::Leaf(Leaf {
        datum: Datum::Text(text),
        origin: _,
    }) = value.value.node.as_ref()
        && let TextTerm::Capture {
            graph,
            strip_marker: false,
        } = text.term()
    {
        return printed_parts(graph, query, remaining, parts);
    }
    parts.push(Printed::Value(value.clone()));
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TextSpelling {
    Emission,
    Scalar,
    String,
}

fn value_string(
    value: &FrozenValue,
    query: &Resolution<'_>,
    remaining: &mut usize,
) -> Result<String, Unresolved> {
    value_text_with_format(value, query, remaining, TextSpelling::String)
}

fn value_text(
    value: &FrozenValue,
    query: &Resolution<'_>,
    remaining: &mut usize,
) -> Result<String, Unresolved> {
    value_text_with_format(value, query, remaining, TextSpelling::Emission)
}

fn value_text_with_format(
    value: &FrozenValue,
    query: &Resolution<'_>,
    remaining: &mut usize,
    spelling: TextSpelling,
) -> Result<String, Unresolved> {
    *remaining = remaining.checked_sub(1).ok_or(Unresolved::Exhausted)?;
    match value.value.node.as_ref() {
        ValueNode::Select { decision, yes, no } => {
            if query.input.is_none()
                && value.identity().is_some()
                && (query.outcome)(decision).is_none()
            {
                return Err(Unresolved::Unknown);
            }
            printed(decision, yes, no, query, |arm| {
                let arm = FrozenValue::at(Rc::clone(&value.heap), arm.clone());
                value_text_with_format(&arm, query, remaining, spelling)
            })
        }
        ValueNode::Leaf(Leaf {
            datum: Datum::Text(text),
            origin: _,
        }) => resolve(&text.0, query, remaining),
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
            let exact = match spelling {
                TextSpelling::Emission => value.exact_text(),
                TextSpelling::Scalar => super::operations::scalar_text(&value.value),
                TextSpelling::String if value.go_type() == super::kinds::GoType::String => {
                    value.exact_text()
                }
                TextSpelling::String => None,
            };
            if let Some(text) = exact {
                return Ok(text);
            }
            let Some(derivation) = origin.derivation.as_deref() else {
                return match query.default(&value.value, &value.heap, remaining, |_| false)? {
                    Json::String(text) => Ok(text),
                    Json::Bool(flag) if spelling != TextSpelling::String => Ok(flag.to_string()),
                    _ => Err(Unresolved::Unknown),
                };
            };
            derivation_text(derivation, query, remaining, spelling)
        }
    }
}

fn derivation_text(
    derivation: &Derivation,
    query: &Resolution<'_>,
    remaining: &mut usize,
    spelling: TextSpelling,
) -> Result<String, Unresolved> {
    match &derivation.operation {
        ValueOperation::Text(transform) => {
            let source = value_text(&derivation.source, query, remaining)?;
            transform
                .apply(&source, 64 * 1024)
                .ok_or(Unresolved::Unknown)
        }
        ValueOperation::Trim => Ok(value_text(&derivation.source, query, remaining)?
            .trim()
            .to_owned()),
        ValueOperation::Format(TextFormat::Value) => {
            value_text_with_format(&derivation.source, query, remaining, TextSpelling::Scalar)
        }
        ValueOperation::Format(TextFormat::String)
            if query.input.is_some()
                || derivation.source.go_type() == super::kinds::GoType::String =>
        {
            value_string(&derivation.source, query, remaining)
        }
        ValueOperation::Copy => {
            value_text_with_format(&derivation.source, query, remaining, spelling)
        }
        ValueOperation::Join { separator } => {
            // Text formatting of the other kinds is not executed here. Bytes print raw, so they
            // must not arrive as the base64 text that json writes for them.
            let Json::Array(items) = query.yaml_value(&derivation.source, true, remaining)? else {
                return Err(Unresolved::Unknown);
            };
            let items: Option<Vec<_>> = items.iter().map(Json::as_str).collect();
            Ok(items.ok_or(Unresolved::Unknown)?.join(separator))
        }
        ValueOperation::Format(_)
        | ValueOperation::Capability { decision: _ }
        | ValueOperation::Length(_)
        | ValueOperation::Keys
        | ValueOperation::Decode(_)
        | ValueOperation::DecodeCapture {
            decoder: _,
            sealed: _,
        }
        | ValueOperation::Substring
        | ValueOperation::StringParameter(_)
        | ValueOperation::SplitMap { separator: _ }
        | ValueOperation::SplitLiteral { separator: _ }
        | ValueOperation::DecodedMember(_)
        | ValueOperation::SplitSegment(_)
        | ValueOperation::Numeric(_)
        | ValueOperation::DecodedNumber
        | ValueOperation::Descriptor { kind_only: _ }
        | ValueOperation::Item(_)
        | ValueOperation::Member(_)
        | ValueOperation::Pick(_)
        | ValueOperation::IntProgression { nonempty: _ }
        | ValueOperation::SequenceParts(_)
        | ValueOperation::MergedParts { post_heap: _ }
        | ValueOperation::JoinedParts {
            join_id: _,
            unknown_writes: _,
            input_path: _,
            layers: _,
        }
        | ValueOperation::Summarized(_) => Err(Unresolved::Unknown),
    }
}

#[cfg(test)]
pub(super) fn buffer_text(
    buffer: &TextBuffer,
    outcome: &Outcome<'_>,
    remaining: &mut usize,
) -> Result<String, Unresolved> {
    resolve_buffer(buffer, &Resolution::plain(outcome), remaining)
}

fn resolve_buffer(
    buffer: &TextBuffer,
    query: &Resolution<'_>,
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
            super::TextPart::Frozen(value) => value_text(value, query, remaining)?,
            super::TextPart::Unknown(_) | super::TextPart::Repeat(_) => {
                return Err(Unresolved::Unknown);
            }
            super::TextPart::Select { decision, yes, no } => {
                printed(decision, yes, no, query, |arm| {
                    resolve_buffer(arm, query, remaining)
                })?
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
