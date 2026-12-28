//! Serializer detection over the frozen output graph.
//!
//! Identifies `toYaml` / `toJson` expressions (including wrapping `indent`, `nindent`, `trim`,
//! `tpl`, single-serializer `Capture`, identical-envelope `Select` arms, and partial
//! `ValueNode::Select`s such as `ternary . (. | toYaml) (typeIs "string" .)`) so `superpose`
//! can place one empty slot on pass 1 and resolve its `PayloadShape` directly from go-yaml's tree.

use ahash::AHashMap;
use helm_schema_core::{Guard, Predicate, ValuePattern};

use super::super::relationship::ValueOperation;
use super::super::text::{TextTerm, shared_projection};
use super::super::{Datum, FrozenTest, FrozenValue, Leaf, TextBuffer, TextPart, Value, ValueNode};
use super::possible_layout_guard;

/// Whether `text` consists solely of ASCII YAML space and line-break characters.
///
/// Unlike [`str::trim`], non-YAML Unicode whitespace such as U+00A0 (NBSP) is a
/// non-empty plain scalar in go-yaml, and tabs (`\t`) are rejected as block
/// indentation; both return `false`.
pub(crate) fn is_yaml_whitespace(text: &str) -> bool {
    text.bytes()
        .all(|byte| matches!(byte, b' ' | b'\n' | b'\r'))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum PayloadShape {
    Mapping,
    Scalar,
    Sequence,
}

/// Structural envelope of a detected serializer emission (`toYaml` / `toJson`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DetectedSerializer {
    /// Leading ASCII YAML whitespace emitted before the serializer payload (e.g. `"\n        "`).
    pub(crate) lead_prefix: String,
    /// Trailing ASCII YAML whitespace emitted after the serializer payload.
    pub(crate) trail_suffix: String,
    /// Extra spaces inserted after every internal `\n` of the serializer payload.
    pub(crate) indent_width: usize,
    /// `true` for `toJson` (always emits a flow node), `false` for `toYaml`.
    pub(crate) flow_node: bool,
    /// Over-approximation of inputs for which a non-serializer arm of a `ValueNode::Select`
    /// (for example `typeIs "string" .value` in `ternary .value (.value | toYaml) ...`) can run.
    pub(crate) unknown_guard: Predicate,
    /// Sufficient condition under which every folded non-serializer arm cannot emit unindented
    /// YAML line breaks (`\r`, `\u{85}`, `\u{2028}`, `\u{2029}`) or execute `tpl` actions, so an
    /// indented value slot nested inside a literal block-mapping pair cannot alter earlier fields.
    pub(crate) prefix_safe_guard: Predicate,
    /// Minimum indentation width applied to every folded non-serializer arm (`usize::MAX` when no
    /// non-serializer arm was folded).
    pub(crate) non_serializer_indent: usize,
    /// Whether every folded non-serializer arm begins with a newline (`nindent`) before its
    /// indented lines.
    pub(crate) non_serializer_starts_newline: bool,
}

impl DetectedSerializer {
    /// Whether `self` and `other` share the same placeholder envelope and flow-node class.
    fn same_envelope(&self, other: &Self) -> bool {
        self.lead_prefix == other.lead_prefix
            && self.trail_suffix == other.trail_suffix
            && self.indent_width == other.indent_width
            && self.flow_node == other.flow_node
    }

    /// Renders the placeholder bytes for `shape` wrapped in this serializer's whitespace envelope.
    pub(crate) fn render(&self, shape: PayloadShape) -> String {
        let core = if self.flow_node {
            "{\"00000000\": 00000000}"
        } else {
            match shape {
                PayloadShape::Mapping => "00000000: 00000000",
                PayloadShape::Scalar => "00000000",
                PayloadShape::Sequence => "- 00000000",
            }
        };
        format!("{}{core}{}", self.lead_prefix, self.trail_suffix)
    }
}

/// Detects whether `value` renders a single `toYaml` or `toJson` payload wrapped only in
/// whitespace / `indent` / `nindent` / `trim` / `tpl` (optionally with a symbolic non-capture
/// fallback arm recorded in [`DetectedSerializer::unknown_guard`]).
pub(crate) fn detect_serializer(value: &FrozenValue) -> Option<DetectedSerializer> {
    let mut cache = DetectCache::new(512);
    detect_value(&value.value, false, &mut cache)
}

struct DetectCache {
    remaining: usize,
    values: AHashMap<(*const ValueNode, bool), Option<DetectedSerializer>>,
    buffers: AHashMap<(*const TextBuffer, bool), Option<DetectedSerializer>>,
}

impl DetectCache {
    fn new(remaining: usize) -> Self {
        Self {
            remaining,
            values: AHashMap::new(),
            buffers: AHashMap::new(),
        }
    }

    fn charge(&mut self) -> Option<()> {
        self.remaining = self.remaining.checked_sub(1)?;
        Some(())
    }
}

pub(super) fn buffer_is_empty(buffer: &TextBuffer, remaining: &mut usize) -> bool {
    let Some(next) = remaining.checked_sub(1) else {
        return false;
    };
    *remaining = next;
    buffer.parts.iter().all(|part| match part.content() {
        TextPart::Bytes(bytes) => bytes.is_empty(),
        TextPart::Frozen(value) => value.exact_text().is_some_and(|t| t.is_empty()),
        TextPart::Select {
            decision: _,
            yes,
            no,
        } => buffer_is_empty(yes, remaining) && buffer_is_empty(no, remaining),
        TextPart::Repeat(repeat) => repeat
            .bodies
            .iter()
            .chain(&repeat.breaks)
            .all(|body| buffer_is_empty(body, remaining)),
        TextPart::Unknown(_) => false,
    })
}

fn combine_prefix_safe(left: Predicate, right: Predicate) -> Predicate {
    if left == right {
        left
    } else if left == Predicate::False || right == Predicate::False {
        Predicate::False
    } else {
        Predicate::all(vec![left, right]).normalize_boolean()
    }
}

fn detect_value(
    value: &Value,
    templated: bool,
    cache: &mut DetectCache,
) -> Option<DetectedSerializer> {
    let key = (std::rc::Rc::as_ptr(&value.node), templated);
    if let Some(cached) = cache.values.get(&key) {
        return cached.clone();
    }
    cache.charge()?;
    let result = detect_value_uncached(value, templated, cache);
    cache.values.insert(key, result.clone());
    result
}

fn merge_detected_arms(
    decision: &FrozenTest,
    left: Option<DetectedSerializer>,
    right: Option<DetectedSerializer>,
    non_capture_safe: impl FnOnce(bool) -> Option<(Predicate, usize, bool)>,
) -> Option<DetectedSerializer> {
    match (left, right) {
        (Some(mut l), Some(r)) if l.same_envelope(&r) => {
            if l.unknown_guard != r.unknown_guard {
                l.unknown_guard = Predicate::Or(vec![
                    Predicate::all(vec![possible_layout_guard(decision, true), l.unknown_guard]),
                    Predicate::all(vec![
                        possible_layout_guard(decision, false),
                        r.unknown_guard,
                    ]),
                ])
                .normalize_boolean();
            }
            l.prefix_safe_guard = combine_prefix_safe(l.prefix_safe_guard, r.prefix_safe_guard);
            l.non_serializer_indent = l.non_serializer_indent.min(r.non_serializer_indent);
            l.non_serializer_starts_newline &= r.non_serializer_starts_newline;
            Some(l)
        }
        (Some(mut det), None) => {
            let (arm_safe, arm_indent, arm_newline) = non_capture_safe(false)?;
            det.unknown_guard = Predicate::Or(vec![
                possible_layout_guard(decision, false),
                Predicate::all(vec![
                    possible_layout_guard(decision, true),
                    det.unknown_guard,
                ]),
            ])
            .normalize_boolean();
            det.prefix_safe_guard = combine_prefix_safe(det.prefix_safe_guard, arm_safe);
            det.non_serializer_indent = det.non_serializer_indent.min(arm_indent);
            det.non_serializer_starts_newline &= arm_newline;
            Some(det)
        }
        (None, Some(mut det)) => {
            let (arm_safe, arm_indent, arm_newline) = non_capture_safe(true)?;
            det.unknown_guard = Predicate::Or(vec![
                possible_layout_guard(decision, true),
                Predicate::all(vec![
                    possible_layout_guard(decision, false),
                    det.unknown_guard,
                ]),
            ])
            .normalize_boolean();
            det.prefix_safe_guard = combine_prefix_safe(det.prefix_safe_guard, arm_safe);
            det.non_serializer_indent = det.non_serializer_indent.min(arm_indent);
            det.non_serializer_starts_newline &= arm_newline;
            Some(det)
        }
        _ => None,
    }
}

fn detect_value_uncached(
    value: &Value,
    templated: bool,
    cache: &mut DetectCache,
) -> Option<DetectedSerializer> {
    match value.node.as_ref() {
        ValueNode::Select { decision, yes, no } => {
            if std::rc::Rc::ptr_eq(&yes.node, &no.node) {
                return detect_value(yes, templated, cache);
            }
            if let Some(text) = shared_projection(value) {
                return detect_term(text.term, templated, cache);
            }
            let left = detect_value(yes, templated, cache);
            let right = detect_value(no, templated, cache);
            merge_detected_arms(decision, left, right, |non_ser_is_yes| {
                let arm = if non_ser_is_yes { yes } else { no };
                is_symbolic_non_capture(arm)
                    .then(|| symbolic_non_capture_safe_guard(arm, templated, 16))
            })
        }
        ValueNode::Leaf(Leaf {
            datum: Datum::Text(text),
            origin: _,
        }) => detect_term(text.term(), templated, cache),
        ValueNode::Leaf(Leaf { datum: _, origin }) => {
            let derivation = origin.derivation.as_ref()?;
            if derivation.operation != ValueOperation::Trim {
                return None;
            }
            let mut inner = detect_value(&derivation.source.value, templated, cache)?;
            inner.lead_prefix.clear();
            inner.trail_suffix.clear();
            inner.non_serializer_indent = 0;
            inner.non_serializer_starts_newline = false;
            Some(inner)
        }
    }
}

fn symbolic_non_capture_safe_guard(
    value: &Value,
    templated: bool,
    depth: usize,
) -> (Predicate, usize, bool) {
    let Some(next) = depth.checked_sub(1) else {
        return (Predicate::False, 0, false);
    };
    if let Some(path) = value.identity()
        && value.operation_preimage().is_none()
    {
        // Raw strings piped directly to `indent`/`nindent` (without `toYaml`) are indented only
        // after `\n`, not `\r`. Require `Contained` (no `\u{85}`, `\u{2028}`, `\u{2029}`), no `{{`
        // when templated, and no `\r`, so a carriage return cannot reset the column and overwrite
        // an earlier sibling key.
        let mut required = vec![
            Predicate::from(Guard::MatchesValue {
                path: path.clone(),
                pattern: ValuePattern::Contained.into(),
            }),
            Predicate::from(Guard::MatchesPattern {
                path: path.clone(),
                pattern: "\r".to_owned(),
                templated: false,
            })
            .negated(),
        ];
        if templated {
            required.push(Predicate::from(Guard::MatchesValue {
                path: path.clone(),
                pattern: ValuePattern::TemplateActionFree.into(),
            }));
        }
        let guard = Predicate::all(required);
        return (guard, 0, false);
    }
    match value.node.as_ref() {
        ValueNode::Leaf(Leaf {
            datum: Datum::Text(text),
            origin: _,
        }) => match text.term() {
            TextTerm::Resolved { term, literal: _ } => match term.as_ref() {
                TextTerm::Indent {
                    value: inner,
                    width,
                    newline,
                } => {
                    let (g, indent, nl) =
                        symbolic_non_capture_safe_guard(&inner.value, templated, next);
                    (g, indent.saturating_add(*width), nl || *newline)
                }
                TextTerm::Tpl { source, result: _ } => {
                    let (g, _, _) = symbolic_non_capture_safe_guard(&source.value, true, next);
                    (g, 0, false)
                }
                _ => (Predicate::False, 0, false),
            },
            TextTerm::Indent {
                value: inner,
                width,
                newline,
            } => {
                let (g, indent, nl) =
                    symbolic_non_capture_safe_guard(&inner.value, templated, next);
                (g, indent.saturating_add(*width), nl || *newline)
            }
            TextTerm::Tpl { source, result: _ } => {
                let (g, _, _) = symbolic_non_capture_safe_guard(&source.value, true, next);
                (g, 0, false)
            }
            TextTerm::Capture { .. }
            | TextTerm::Yaml { .. }
            | TextTerm::Json { .. }
            | TextTerm::Quote { .. }
            | TextTerm::Encoded { .. } => (Predicate::False, 0, false),
        },
        ValueNode::Leaf(_) | ValueNode::Select { .. } => (Predicate::False, 0, false),
    }
}

fn is_symbolic_non_capture(value: &Value) -> bool {
    if value.constant().is_some() {
        return false;
    }
    !value_contains_structure(value, 16)
}

fn value_contains_structure(value: &Value, depth: usize) -> bool {
    let Some(next) = depth.checked_sub(1) else {
        return true;
    };
    match value.node.as_ref() {
        ValueNode::Select {
            decision: _,
            yes: _,
            no: _,
        } => true,
        ValueNode::Leaf(Leaf {
            datum: Datum::Text(text),
            origin: _,
        }) => term_contains_structure(text.term(), next),
        ValueNode::Leaf(Leaf { datum: _, origin }) => {
            origin.derivation.as_ref().is_some_and(|derivation| {
                derivation.operation == ValueOperation::Trim
                    && value_contains_structure(&derivation.source.value, next)
            })
        }
    }
}

fn term_contains_structure(term: &TextTerm, depth: usize) -> bool {
    let Some(next) = depth.checked_sub(1) else {
        return true;
    };
    match term {
        TextTerm::Capture {
            graph,
            strip_marker: _,
        } => buffer_contains_structure(graph, next),
        TextTerm::Resolved { term, literal: _ } => term_contains_structure(term, next),
        TextTerm::Indent {
            value,
            width: _,
            newline: _,
        } => value_contains_structure(&value.value, next),
        TextTerm::Tpl { source: _, result } => value_contains_structure(&result.value, next),
        TextTerm::Yaml {
            value: _,
            pretty: _,
        }
        | TextTerm::Json {
            value: _,
            pretty: _,
            escape_html: _,
            literal: _,
        }
        | TextTerm::Quote { value: _ }
        | TextTerm::Encoded {
            value: _,
            alphabet: _,
        } => false,
    }
}

/// Whether `graph` carries literal or branching layout beyond one opaque symbolic text value.
///
/// An unexecuted `tpl` call returns a single-part capture around its opaque result; treating that
/// wrapper as structured would prevent serializer folding on non-string defaults.
fn buffer_contains_structure(graph: &TextBuffer, depth: usize) -> bool {
    let Some(next) = depth.checked_sub(1) else {
        return true;
    };
    let mut opaque_parts = 0_usize;
    for node in &graph.parts {
        match node.content() {
            TextPart::Bytes(bytes) if is_yaml_whitespace(bytes) => {}
            TextPart::Frozen(value)
                if value.value.constant().is_none()
                    && !value_contains_structure(&value.value, next) =>
            {
                opaque_parts += 1;
                if opaque_parts > 1 {
                    return true;
                }
            }
            TextPart::Unknown(_) => {
                opaque_parts += 1;
                if opaque_parts > 1 {
                    return true;
                }
            }
            TextPart::Bytes(_)
            | TextPart::Frozen(_)
            | TextPart::Select {
                decision: _,
                yes: _,
                no: _,
            }
            | TextPart::Repeat(_) => return true,
        }
    }
    false
}

fn detect_term(
    term: &TextTerm,
    templated: bool,
    cache: &mut DetectCache,
) -> Option<DetectedSerializer> {
    cache.charge()?;
    match term {
        TextTerm::Resolved { term, literal: _ } => detect_term(term, templated, cache),
        TextTerm::Yaml {
            value: _,
            pretty: _,
        } => Some(DetectedSerializer {
            lead_prefix: String::new(),
            trail_suffix: String::new(),
            indent_width: 0,
            flow_node: false,
            unknown_guard: Predicate::False,
            prefix_safe_guard: Predicate::True,
            non_serializer_indent: usize::MAX,
            non_serializer_starts_newline: true,
        }),
        TextTerm::Json {
            value: _,
            pretty: _,
            escape_html: _,
            literal: _,
        } => Some(DetectedSerializer {
            lead_prefix: String::new(),
            trail_suffix: String::new(),
            indent_width: 0,
            flow_node: true,
            unknown_guard: Predicate::False,
            prefix_safe_guard: Predicate::True,
            non_serializer_indent: usize::MAX,
            non_serializer_starts_newline: true,
        }),
        TextTerm::Indent {
            value,
            width,
            newline,
        } => {
            if *width > 1024 {
                return None;
            }
            let mut inner = detect_value(&value.value, templated, cache)?;
            inner.lead_prefix = super::super::text::indent(&inner.lead_prefix, *width, *newline);
            if *width > 0 && inner.trail_suffix.contains('\n') {
                inner.trail_suffix = inner
                    .trail_suffix
                    .replace('\n', &format!("\n{}", " ".repeat(*width)));
            }
            inner.indent_width = inner.indent_width.checked_add(*width)?;
            inner.non_serializer_indent = inner.non_serializer_indent.saturating_add(*width);
            inner.non_serializer_starts_newline |= *newline;
            (inner
                .lead_prefix
                .len()
                .saturating_add(inner.trail_suffix.len())
                <= 64 * 1024)
                .then_some(inner)
        }
        TextTerm::Tpl { source, result } => {
            if let Some(found) = detect_value(&source.value, true, cache) {
                return Some(found);
            }
            detect_value(&result.value, true, cache)
        }
        TextTerm::Capture {
            graph,
            strip_marker: _,
        } => detect_buffer(graph, templated, cache),
        TextTerm::Quote { value: _ }
        | TextTerm::Encoded {
            value: _,
            alphabet: _,
        } => None,
    }
}

/// Detects a `TextPart::Select` where one arm is a serializer emission (`toYaml` / `toJson`)
/// and the other arm is a non-empty symbolic non-capture (for example `tpl .Values.extra . | indent N`),
/// returning the detected serializer envelope and which arm (`true` = `yes`, `false` = `no`) holds it.
pub(crate) fn detect_partial_select_serializer(
    decision: &FrozenTest,
    yes: &TextBuffer,
    no: &TextBuffer,
) -> Option<(DetectedSerializer, bool)> {
    let mut cache = DetectCache::new(512);
    let left = detect_buffer(yes, false, &mut cache);
    let right = detect_buffer(no, false, &mut cache);
    let ser_is_yes = match (&left, &right) {
        (Some(_), None) => true,
        (None, Some(_)) => false,
        _ => return None,
    };
    let mut remaining = 64_usize;
    let det = merge_detected_arms(decision, left, right, |non_ser_is_yes| {
        let other = if non_ser_is_yes { yes } else { no };
        buffer_is_symbolic_non_capture(other, &mut remaining)
            .then(|| buffer_non_capture_safe_guard(other, false, &mut remaining))
    })?;
    Some((det, ser_is_yes))
}

fn buffer_non_capture_safe_guard(
    graph: &TextBuffer,
    templated: bool,
    remaining: &mut usize,
) -> (Predicate, usize, bool) {
    let Some(next) = remaining.checked_sub(1) else {
        return (Predicate::False, 0, false);
    };
    *remaining = next;
    let mut found = None;
    for node in &graph.parts {
        match node.content() {
            TextPart::Bytes(bytes) if is_yaml_whitespace(bytes) => {}
            TextPart::Frozen(value) if found.is_none() => {
                found = Some(symbolic_non_capture_safe_guard(&value.value, templated, 16));
            }
            _ => return (Predicate::False, 0, false),
        }
    }
    found.unwrap_or((Predicate::False, 0, false))
}

fn buffer_is_symbolic_non_capture(graph: &TextBuffer, remaining: &mut usize) -> bool {
    let Some(next) = remaining.checked_sub(1) else {
        return false;
    };
    *remaining = next;
    let mut has_symbolic = false;
    for node in &graph.parts {
        match node.content() {
            TextPart::Bytes(bytes) if is_yaml_whitespace(bytes) => {}
            TextPart::Frozen(value) if !has_symbolic && is_symbolic_non_capture(&value.value) => {
                has_symbolic = true;
            }
            _ => return false,
        }
    }
    has_symbolic
}

fn detect_buffer(
    graph: &TextBuffer,
    templated: bool,
    cache: &mut DetectCache,
) -> Option<DetectedSerializer> {
    let key = (std::ptr::from_ref(graph), templated);
    if let Some(cached) = cache.buffers.get(&key) {
        return cached.clone();
    }
    cache.charge()?;
    let result = detect_buffer_uncached(graph, templated, cache);
    cache.buffers.insert(key, result.clone());
    result
}

fn detect_buffer_uncached(
    graph: &TextBuffer,
    templated: bool,
    cache: &mut DetectCache,
) -> Option<DetectedSerializer> {
    let mut lead = String::new();
    let mut trail = String::new();
    let mut found: Option<DetectedSerializer> = None;
    for node in &graph.parts {
        match node.content() {
            TextPart::Bytes(bytes) if is_yaml_whitespace(bytes) => {
                if found.is_none() {
                    lead.push_str(bytes);
                } else {
                    trail.push_str(bytes);
                }
            }
            TextPart::Frozen(value) => {
                if let Some(text) = value.exact_text()
                    && is_yaml_whitespace(&text)
                {
                    if found.is_none() {
                        lead.push_str(&text);
                    } else {
                        trail.push_str(&text);
                    }
                } else if found.is_none() {
                    found = Some(detect_value(&value.value, templated, cache)?);
                } else {
                    return None;
                }
            }
            TextPart::Select {
                decision: _,
                yes,
                no,
            } if buffer_is_empty(yes, &mut 64) && buffer_is_empty(no, &mut 64) => {}
            TextPart::Repeat(repeat)
                if repeat
                    .bodies
                    .iter()
                    .chain(&repeat.breaks)
                    .all(|body| buffer_is_empty(body, &mut 64)) => {}
            TextPart::Select { decision, yes, no } if found.is_none() => {
                if std::rc::Rc::ptr_eq(yes, no) {
                    found = Some(detect_buffer(yes, templated, cache)?);
                } else {
                    let left = detect_buffer(yes, templated, cache);
                    let right = detect_buffer(no, templated, cache);
                    let mut remaining = 64_usize;
                    found = Some(merge_detected_arms(
                        decision,
                        left,
                        right,
                        |non_ser_is_yes| {
                            let arm = if non_ser_is_yes { yes } else { no };
                            buffer_is_symbolic_non_capture(arm, &mut remaining).then(|| {
                                buffer_non_capture_safe_guard(arm, templated, &mut remaining)
                            })
                        },
                    )?);
                }
            }
            _ => return None,
        }
    }
    let mut det = found?;
    lead.push_str(&det.lead_prefix);
    det.lead_prefix = lead;
    det.trail_suffix.push_str(&trail);
    (det.lead_prefix.len().saturating_add(det.trail_suffix.len()) <= 64 * 1024).then_some(det)
}
