//! Destination-facing interpretation of a frozen input relationship.

use super::TextBuffer;
use super::relationship::{
    Decoder, Preimage, Relationship, TextFormat, TextTransform, ValueOperation,
};
use super::text::TextTerm;
use crate::losses::{Lost, lost};
use helm_schema_core::{Guard, Predicate, ValuePattern, ValuesPath};
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::rc::Rc;

pub(crate) struct RelationshipUse<'a> {
    /// The merged map this layer's members reach, judged as a whole.
    pub(crate) merged: Option<Rc<super::merged::MergedMember>>,
    pub(crate) condition: Predicate,
    pub(crate) source: Cow<'a, ValuesPath>,
    pub(crate) output_path: Vec<String>,
    pub(crate) omitted_members: BTreeSet<String>,
    pub(crate) kind: crate::ValueKind,
    pub(crate) strip_marker: bool,
    pub(crate) flow_node: bool,
    pub(crate) stringified: bool,
    pub(crate) nil_omitting: bool,
    pub(crate) digest: bool,
    pub(crate) text_preimage: Option<helm_schema_core::TextPreimage>,
    pub(crate) split_segment: Option<&'a helm_schema_core::SplitSegmentUse>,
    pub(crate) capture: Option<(&'a Rc<TextBuffer>, &'a super::FrozenValue)>,
}
struct Transfer<'a> {
    result: RelationshipUse<'a>,
    decoder: Option<Decoder>,
    serialized: bool,
    trim: bool,
    capture_bound: bool,
    text_opaque: bool,
}

impl<'a> Relationship<'a> {
    /// The destination-facing use of this relationship, or the loss that keeps a destination's
    /// demand from being pulled back through its transforms.
    #[tracing::instrument(skip_all)]
    pub(crate) fn destination(self) -> Result<RelationshipUse<'a>, &'static Lost> {
        let Self {
            condition,
            source,
            output_path,
            omitted_members,
            capture,
            preimage,
        } = self;
        let super::relationship::Source::Input(source) = source else {
            return Err(lost!(pullback Concat));
        };
        // The outer quote skips a nil input. An inner quote may instead leave
        // an empty string for a later operation to render.
        let nil_omitting = matches!(
            preimage.first(),
            Some(Preimage::Text(text)) if matches!(
                text.term,
                TextTerm::Quote { value }
                    if value.identity() == Some(source.as_ref())
                        && value.go_type() == super::kinds::GoType::Unknown
            )
        );
        let mut transfer = Transfer {
            result: RelationshipUse {
                merged: None,
                condition,
                source,
                output_path,
                omitted_members,
                kind: crate::ValueKind::Scalar,
                strip_marker: false,
                flow_node: false,
                stringified: false,
                nil_omitting,
                digest: false,
                capture: None,
                text_preimage: None,
                split_segment: None,
            },
            decoder: None,
            serialized: false,
            trim: false,
            capture_bound: false,
            text_opaque: false,
        };
        for (index, step) in preimage.iter().enumerate() {
            let inner = preimage.get(index + 1..).unwrap_or_default();
            transfer.step(step, inner, capture)?;
        }
        let Transfer {
            mut result,
            decoder,
            serialized: _,
            trim,
            capture_bound,
            text_opaque: _,
        } = transfer;
        if decoder.is_some() {
            return Err(lost!(pullback Decode));
        }
        if trim {
            return Err(lost!(pullback TextEdit));
        }
        if capture.is_some() && result.capture.is_none() && !capture_bound {
            return Err(lost!(pullback TextCapture));
        }
        if result.merged.is_some()
            && (result.kind != crate::ValueKind::YamlSerialized
                || result.text_preimage.is_some()
                || result.capture.is_some()
                || result.digest)
        {
            return Err(lost!(LayeredMap));
        }
        if result.strip_marker {
            for key in &mut result.output_path {
                *key = super::text::strip_marker_text(key);
            }
        }
        Ok(result)
    }
}

/// The selection of a merged layer as a guard over member wildcard paths, when every atom lowers.
pub(crate) fn member_guard(predicate: &Predicate) -> Option<helm_schema_core::ConditionalGuard> {
    let mut memo = ahash::AHashMap::new();
    member_guard_memo(predicate, &mut memo)
}

fn member_guard_memo(
    predicate: &Predicate,
    memo: &mut ahash::AHashMap<usize, Option<helm_schema_core::ConditionalGuard>>,
) -> Option<helm_schema_core::ConditionalGuard> {
    use helm_schema_core::{ConditionalGuard, PredicateKind};
    let id = predicate.node_id();
    if let Some(cached) = memo.get(&id) {
        return cached.clone();
    }
    let result = match predicate.kind() {
        PredicateKind::True => Some(ConditionalGuard::AllOf(Vec::new().into())),
        PredicateKind::False => Some(ConditionalGuard::AnyOf(Vec::new().into())),
        PredicateKind::Approximate { .. } => None,
        PredicateKind::Guard(guard) => ConditionalGuard::try_from(guard).ok(),
        PredicateKind::Not(inner) => {
            member_guard_memo(inner, memo).map(|guard| ConditionalGuard::Not(guard.into()))
        }
        PredicateKind::And(terms) => terms
            .iter()
            .map(|term| member_guard_memo(term, memo))
            .collect::<Option<Vec<_>>>()
            .map(|guards| ConditionalGuard::AllOf(guards.into())),
        PredicateKind::Or(terms) => terms
            .iter()
            .map(|term| member_guard_memo(term, memo))
            .collect::<Option<Vec<_>>>()
            .map(|guards| ConditionalGuard::AnyOf(guards.into())),
    };
    memo.insert(id, result.clone());
    result
}

impl<'a> Transfer<'a> {
    fn step(
        &mut self,
        step: &Preimage<'a>,
        inner: &[Preimage<'a>],
        capture: Option<&'a super::FrozenValue>,
    ) -> Result<(), &'static Lost> {
        if self.result.split_segment.is_some()
            && !matches!(
                step,
                Preimage::Operation(edge)
                    if matches!(edge.operation, ValueOperation::Copy | ValueOperation::Member(_))
            )
        {
            return Err(lost!(pullback Split));
        }
        match step {
            Preimage::Merged(member) => {
                if !self.serialized || self.decoder.is_some() || self.result.stringified {
                    return Err(lost!(LayeredMap));
                }
                self.result.merged = Some(Rc::clone(member));
            }
            // The relationship's condition excludes the sources that `tpl` executes.
            Preimage::TemplateSource(_) => self.strip_nil_marker(inner),
            Preimage::Operation(edge) => self.operation(&edge.operation, inner)?,
            Preimage::Text(text) => {
                if let TextTerm::Capture {
                    graph: _,
                    strip_marker: true,
                } = text.term
                {
                    self.strip_nil_marker(inner);
                }
                self.text(text.term, capture)?;
            }
        }
        Ok(())
    }

    /// `tpl` removes Helm's nil marker from the text it returns. The destination's own pullback
    /// covers a marker that reaches it, but an edit outside the call may respell the marker.
    fn strip_nil_marker(&mut self, inner: &[Preimage<'a>]) {
        if self.result.text_preimage.is_none() {
            return;
        }
        let source = self.result.source.as_ref();
        if inner_steps_preserve_string_identity(inner, source) {
            self.result.condition = Predicate::all(vec![
                self.result.condition.clone(),
                Predicate::from(Guard::NotMatchesPattern {
                    path: source.clone(),
                    pattern: "<no value>".to_owned(),
                }),
            ]);
        } else {
            self.opaque_text();
            self.result.kind = crate::ValueKind::Serialized;
        }
    }

    fn operation(
        &mut self,
        operation: &'a ValueOperation,
        inner: &[Preimage<'a>],
    ) -> Result<(), &'static Lost> {
        match operation {
            ValueOperation::Decode(value)
            | ValueOperation::DecodeCapture {
                decoder: value,
                sealed: _,
            } if self.decoder.is_none() => {
                self.opaque_text();
                self.decoder = Some(*value);
            }
            ValueOperation::Copy | ValueOperation::Pick(_) | ValueOperation::Member(_) => {}
            ValueOperation::Format(TextFormat::Value | TextFormat::String) => {
                if self.serialized && self.decoder.is_none() {
                    return Err(lost!(pullback Printf));
                }
                self.result.stringified = true;
                self.result.kind = crate::ValueKind::Serialized;
            }
            ValueOperation::Numeric(_) | ValueOperation::Descriptor { kind_only: _ } => {
                self.opaque_text();
                self.result.kind = crate::ValueKind::Serialized;
            }
            ValueOperation::DecodedNumber => {
                // JSON/YAML numbers from `.Values` already decode as finite float64; text
                // spelling (e.g. `-0`, scientific notation) stays opaque while YAML/JSON
                // value identity survives.
                self.opaque_text();
            }
            ValueOperation::Text(transform) => {
                self.result.stringified = true;
                // A transform without a character-wise preimage (`trunc`, `trimPrefix`,
                // `trimSuffix`, multi-character `replace`, `split._0`) is still the exact
                // identity on its unedited string subdomain when no strictly inner step
                // alters the string text. Outside that subdomain, the row widens cleanly.
                if transform
                    .preimage()
                    .and_then(|inner_map| self.compose_text(inner_map).ok())
                    .is_none()
                {
                    let identity_guard = (!self.serialized
                        && self.decoder.is_none()
                        && !self.text_opaque
                        && !self.trim
                        && self.result.output_path.is_empty()
                        && inner_steps_preserve_string_identity(
                            inner,
                            self.result.source.as_ref(),
                        ))
                    .then(|| text_transform_identity_guard(transform, self.result.source.as_ref()))
                    .flatten();
                    if let Some(guard) = identity_guard {
                        self.result.condition =
                            Predicate::all(vec![self.result.condition.clone(), guard]);
                    } else {
                        self.opaque_text();
                        self.result.kind = crate::ValueKind::Serialized;
                    }
                }
            }
            ValueOperation::Trim => self.trim = true,
            ValueOperation::SplitSegment(segment)
                if self.result.kind == crate::ValueKind::Scalar
                    && self.decoder.is_none()
                    && !self.trim
                    && !self.result.stringified
                    && !self.text_opaque =>
            {
                self.result.split_segment = Some(segment);
                self.result.stringified = true;
            }
            ValueOperation::Capability { decision: _ } => {
                return Err(lost!(pullback Capability));
            }
            ValueOperation::Length(_) => return Err(lost!(pullback Length)),
            ValueOperation::Keys => return Err(lost!(pullback Keys)),
            ValueOperation::Item(_) => return Err(lost!(flat Index)),
            ValueOperation::Decode(_)
            | ValueOperation::DecodeCapture {
                decoder: _,
                sealed: _,
            } => return Err(lost!(pullback Decode)),
            ValueOperation::Substring | ValueOperation::StringParameter(_) => {
                return Err(lost!(pullback TextEdit));
            }
            ValueOperation::SplitMap { separator: _ }
            | ValueOperation::SplitLiteral { separator: _ }
            | ValueOperation::SplitSegment(_) => {
                return Err(lost!(pullback Split));
            }
            ValueOperation::IntProgression { nonempty: _ } => {
                return Err(lost!(pullback Arithmetic));
            }
            ValueOperation::Join { separator: _ } => return Err(lost!(pullback Concat)),
            ValueOperation::DecodedMember(_) => return Err(lost!(pullback Decode)),
            ValueOperation::MergedParts { post_heap: _ } => return Err(lost!(pullback Merge)),
            ValueOperation::JoinedParts {
                join_id: _,
                unknown_writes: _,
                input_path: _,
                layers: _,
            } => {
                return Err(lost!(flat HeapJoin));
            }
            ValueOperation::SequenceParts(_) => return Err(lost!(pullback Concat)),
            ValueOperation::Summarized(_) => return Err(lost!(flat LoopSummary)),
        }
        Ok(())
    }

    fn compose_text(&mut self, inner: helm_schema_core::TextPreimage) -> Result<(), &'static Lost> {
        if self.text_opaque {
            return Ok(());
        }
        self.result.text_preimage = Some(match self.result.text_preimage.take() {
            Some(outer) => inner.then(&outer).ok_or(lost!(pullback TextEdit))?,
            None => inner,
        });
        Ok(())
    }

    fn opaque_text(&mut self) {
        self.result.text_preimage = None;
        self.text_opaque = true;
    }

    fn serializer(
        &mut self,
        value: &super::FrozenValue,
        json: Option<bool>,
        pretty: bool,
    ) -> Result<(), &'static Lost> {
        self.opaque_text();
        if self.trim && json.is_none() {
            if pretty {
                return Err(lost!(pullback TextEdit));
            }
            let path = self.result.source.as_ref();
            let mut conditions = vec![
                self.result.condition.clone(),
                trimmed_yaml(path, TrimmedYaml::Decoded),
            ];
            if value.identity() != Some(path) {
                if self.decoder.is_some() {
                    return Err(lost!(pullback TextEdit));
                }
                let Some(arena) = value.heap.arena.upgrade() else {
                    return Err(lost!(pullback TextEdit));
                };
                let mut remaining = 4096;
                let edges = super::text_actions::trimmed_placement(
                    value,
                    &arena.input_objects.borrow(),
                    &arena.predicate_memo,
                    &mut remaining,
                );
                if edges == Predicate::False {
                    return Err(lost!(pullback TextEdit));
                }
                conditions.push(edges);
            }
            self.result.condition = Predicate::all(conditions);
        }
        if let Some(decoder) = self.decoder.take() {
            let matching = match decoder {
                Decoder::YamlMap | Decoder::YamlSequence => true,
                Decoder::JsonMap | Decoder::JsonSequence | Decoder::JsonValue => json.is_some(),
            };
            if !matching {
                return Err(lost!(pullback Decode));
            }
            let mut conditions = vec![
                self.result.condition.clone(),
                decoded_shape(
                    value,
                    decoder,
                    &self.result.output_path,
                    &self.result.source,
                )
                .ok_or(lost!(pullback Decode))?,
            ];
            if matches!(decoder, Decoder::YamlMap | Decoder::YamlSequence) {
                // YAML decoders interpret `<<` merge keys at any depth; keep the non-flow-stable
                // region open instead of cancelling `Decode(Yaml)` against `toYaml` / `toJson`.
                conditions.push(self.result.flow_condition());
            } else if json == Some(false) {
                // Unescaped JSON keeps Helm's nil marker readable, and a `tpl` in between drops it.
                conditions.push(self.result.unchanged_condition());
            }
            self.result.condition = Predicate::all(conditions);
        } else {
            if self.serialized {
                return Err(lost!(pullback Serialize));
            }
            self.result.kind = crate::ValueKind::YamlSerialized;
            self.serialized = true;
            self.result.stringified = false;
            self.result.strip_marker = !json.unwrap_or(false);
            self.result.flow_node = json.is_some();
        }
        self.trim = false;
        Ok(())
    }

    fn text(
        &mut self,
        text: &'a TextTerm,
        capture: Option<&'a super::FrozenValue>,
    ) -> Result<(), &'static Lost> {
        match text {
            TextTerm::Yaml { value, pretty } => self.serializer(value, None, *pretty)?,
            TextTerm::Json {
                value,
                pretty,
                escape_html,
                literal: _,
            } => self.serializer(value, Some(*escape_html), *pretty)?,
            TextTerm::Capture {
                graph,
                strip_marker: _,
            } => {
                if self.decoder == Some(Decoder::YamlMap)
                    && let Some(capture) = capture
                {
                    self.result.capture = Some((graph, capture));
                    self.result.kind = crate::ValueKind::Scalar;
                    self.result.strip_marker = false;
                    self.result.flow_node = false;
                    self.decoder = None;
                    self.serialized = false;
                    self.trim = false;
                } else if self.decoder.is_none() {
                    if !self.capture_bound
                        && let Some(value) = capture
                        && let Some(relation) = capture_preimage(graph, value, &mut 128)
                    {
                        self.compose_text(relation)?;
                        self.capture_bound = true;
                    }
                    if self.serialized {
                        return Err(lost!(pullback TextCapture));
                    }
                    self.result.stringified = true;
                }
            }
            TextTerm::Quote { value: _ } => {
                self.opaque_text();
                self.result.kind = crate::ValueKind::Serialized;
                self.result.stringified = true;
            }
            TextTerm::Encoded {
                value: _,
                alphabet: _,
            } => {
                self.opaque_text();
                self.result.digest = true;
            }
            TextTerm::Resolved { term, literal: _ }
                if super::text::serializes_decoded_capture(term) =>
            {
                self.text(term, capture)?;
            }
            TextTerm::Resolved {
                term: _,
                literal: _,
            }
            | TextTerm::Indent {
                value: _,
                width: _,
                newline: _,
            } => {}
            // `tpl` takes a string and returns one, so no container is printed here.
            TextTerm::Tpl {
                source: _,
                result: _,
            } => self.result.stringified |= !self.serialized,
        }
        Ok(())
    }
}
impl RelationshipUse<'_> {
    pub(crate) fn same_payload(&self, other: &Self) -> bool {
        let Self {
            merged,
            condition: _,
            source,
            output_path,
            omitted_members,
            kind,
            strip_marker,
            flow_node,
            stringified,
            nil_omitting,
            digest,
            text_preimage,
            split_segment,
            capture,
        } = self;
        let Self {
            merged: other_merged,
            condition: _,
            source: other_source,
            output_path: other_output_path,
            omitted_members: other_omitted_members,
            kind: other_kind,
            strip_marker: other_strip_marker,
            flow_node: other_flow_node,
            stringified: other_stringified,
            nil_omitting: other_nil_omitting,
            digest: other_digest,
            text_preimage: other_text_preimage,
            split_segment: other_split_segment,
            capture: other_capture,
        } = other;
        let same_merge = match (merged, other_merged) {
            (None, None) => true,
            (Some(left), Some(right)) => Rc::ptr_eq(left, right),
            (Some(_), None) | (None, Some(_)) => false,
        };
        same_merge
            && source == other_source
            && output_path == other_output_path
            && omitted_members == other_omitted_members
            && kind == other_kind
            && strip_marker == other_strip_marker
            && flow_node == other_flow_node
            && stringified == other_stringified
            && nil_omitting == other_nil_omitting
            && digest == other_digest
            && text_preimage == other_text_preimage
            && split_segment == other_split_segment
            && match (capture, other_capture) {
                (None, None) => true,
                (Some((left_buf, left_val)), Some((right_buf, right_val))) => {
                    Rc::ptr_eq(left_buf, right_buf)
                        && Rc::ptr_eq(&left_val.heap, &right_val.heap)
                        && Rc::ptr_eq(&left_val.value.node, &right_val.value.node)
                }
                _ => false,
            }
    }

    /// Whether the use serializes the whole of the source that `text` prints unchanged.
    pub(crate) fn is_serialized(&self, text: &Self) -> bool {
        self.kind == crate::ValueKind::YamlSerialized
            && !self.stringified
            && !self.digest
            && self.merged.is_none()
            && self.capture.is_none()
            && self.output_path.is_empty()
            && self.omitted_members.is_empty()
            && self.source == text.source
            && text.split_segment.is_none()
            && text
                .text_preimage
                .as_ref()
                .is_none_or(|relation| *relation == helm_schema_core::TextPreimage::default())
    }

    /// Where the source is a text.
    pub(crate) fn text_condition(&self) -> Predicate {
        Predicate::from(Guard::TypeIs {
            path: self.source.as_ref().clone(),
            schema_type: "string".to_owned(),
        })
    }

    /// Whether the use prints its source as the raw text of a scalar.
    pub(crate) fn prints_text(&self) -> bool {
        self.kind == crate::ValueKind::Scalar
            && !self.digest
            && self.merged.is_none()
            && self.capture.is_none()
            && self.output_path.is_empty()
    }

    /// The kind of the row for this use, printed as `kind`. A string that was changed before it
    /// is printed or serialized is not the input's own: what the destination demands of it says
    /// nothing about the input.
    pub(crate) fn row_kind(&self, kind: crate::ValueKind) -> crate::ValueKind {
        let changed_payload = self.kind == crate::ValueKind::YamlSerialized && self.stringified;
        if changed_payload || self.digest || self.kind == crate::ValueKind::Serialized {
            crate::ValueKind::Serialized
        } else {
            kind
        }
    }

    pub(crate) fn unchanged_condition(&self) -> Predicate {
        unchanged_condition_at(self.source.as_ref())
    }
    pub(crate) fn flow_condition(&self) -> Predicate {
        flow_condition_at(self.source.as_ref())
    }
    pub(crate) fn scalar_condition(&self) -> Predicate {
        Predicate::Or(
            ["object", "array"]
                .into_iter()
                .map(|schema_type| {
                    Predicate::from(Guard::TypeIs {
                        path: self.source.as_ref().clone(),
                        schema_type: schema_type.to_owned(),
                    })
                })
                .collect(),
        )
        .negated()
    }
}

pub(super) fn trimmed_placement_input(path: &ValuesPath) -> Predicate {
    trimmed_yaml(path, TrimmedYaml::Placement)
}

#[derive(Clone, Copy)]
enum TrimmedYaml {
    Placement,
    Decoded,
}

/// Go trims Unicode whitespace that YAML prints as ordinary content. The
/// first scalar or key can expose syntax. Only the last value can lose
/// trailing content, including blank lines of a literal block.
fn trimmed_yaml(path: &ValuesPath, need: TrimmedYaml) -> Predicate {
    use ValuePattern as P;
    // Containment already excludes NEL and the two Unicode line separators.
    let space = "\u{a0}\u{1680}\u{2000}-\u{200a}\u{202f}\u{205f}\u{3000}";
    let safe = |pattern| P::Not(Box::new(P::String { pattern }));
    let first = safe(format!("^[ \\t\\r\\n]*[{space}]"));
    let layer = |string, keys, member: P| {
        P::AnyOf(vec![
            P::Scalar,
            P::AllOf(vec![
                P::String {
                    pattern: String::new(),
                },
                string,
            ]),
            P::Object {
                keys: Box::new(keys),
                values: Box::new(member.clone()),
            },
            P::Array {
                prefix: Vec::new(),
                items: Some(Box::new(member)),
            },
        ])
    };
    let (last, members) = match need {
        TrimmedYaml::Placement => (safe(format!("[{space}][ \\t\\r\\n]*$")), P::Any),
        TrimmedYaml::Decoded => {
            // Beyond two containers the recursive flow alphabet suffices.
            let end = safe(format!("[\\n{space}]$"));
            let inner = layer(end.clone(), P::Any, P::YamlFlowStable);
            (end.clone(), layer(end, P::Any, inner))
        }
    };
    let pattern = layer(P::AllOf(vec![first.clone(), last]), first, members);
    Predicate::Or(vec![
        Predicate::from(Guard::Absent { path: path.clone() }),
        Predicate::from(Guard::MatchesValue {
            path: path.clone(),
            pattern: pattern.into(),
        }),
    ])
}

/// Where a serialization writes the input at `source` as itself inside its block: absent, or
/// contained ([`ValuePattern::Contained`]).
pub(super) fn unchanged_condition_at(source: &ValuesPath) -> Predicate {
    Predicate::Or(vec![
        Predicate::from(Guard::Absent {
            path: source.clone(),
        }),
        Predicate::from(Guard::MatchesValue {
            path: source.clone(),
            pattern: ValuePattern::Contained.into(),
        }),
    ])
}

/// Where every string and key of the input at `source` keeps its spelling in a YAML flow node.
pub(crate) fn flow_condition_at(source: &ValuesPath) -> Predicate {
    Predicate::Or(vec![
        Predicate::from(Guard::Absent {
            path: source.clone(),
        }),
        Predicate::from(Guard::MatchesValue {
            path: source.clone(),
            pattern: ValuePattern::YamlFlowStable.into(),
        }),
    ])
}

fn decoded_shape(
    value: &super::FrozenValue,
    decoder: Decoder,
    output_path: &[String],
    source: &ValuesPath,
) -> Option<Predicate> {
    let Some(schema_type) = decoder.schema_type() else {
        return Some(Predicate::True);
    };
    if let Some(path) = value.value.identity() {
        return Some(Predicate::from(Guard::TypeIs {
            path: path.clone(),
            schema_type: schema_type.to_owned(),
        }));
    }
    match value.value.node.as_ref() {
        super::ValueNode::Leaf(super::Leaf {
            datum: super::Datum::Map { view: _, target: _ },
            origin: _,
        }) if schema_type == "object" => Some(Predicate::True),
        super::ValueNode::Leaf(super::Leaf {
            datum: super::Datum::Sequence(_) | super::Datum::Strings(_),
            origin: _,
        }) if schema_type == "array" => Some(Predicate::True),
        _ if output_path.is_empty() => Some(Predicate::from(Guard::TypeIs {
            path: source.clone(),
            schema_type: schema_type.to_owned(),
        })),
        _ => None,
    }
}

fn capture_preimage(
    graph: &TextBuffer,
    source: &super::FrozenValue,
    remaining: &mut usize,
) -> Option<helm_schema_core::TextPreimage> {
    let mut relation = helm_schema_core::TextPreimage::default();
    let mut found = false;
    for node in &graph.parts {
        *remaining = remaining.checked_sub(1)?;
        let part = match node.content() {
            super::TextPart::Bytes(bytes) => Some(bytes.clone()),
            super::TextPart::Frozen(value) => {
                if std::ptr::eq(value, source) {
                    if found {
                        return None;
                    }
                    found = true;
                    continue;
                }
                if let super::ValueNode::Leaf(super::Leaf {
                    datum: super::Datum::Text(text),
                    origin: _,
                }) = value.value.node.as_ref()
                    && let TextTerm::Capture {
                        graph,
                        strip_marker: false,
                    } = text.term()
                    && let Some(inner) = capture_preimage(graph, source, remaining)
                {
                    if found {
                        return None;
                    }
                    relation.before.push_str(&inner.before);
                    relation.after.push_str(&inner.after);
                    found = true;
                    continue;
                }
                value.exact_text()
            }
            super::TextPart::Unknown(_)
            | super::TextPart::Repeat(_)
            | super::TextPart::Select {
                decision: _,
                yes: _,
                no: _,
            } => None,
        }?;
        if relation.before.len() + relation.after.len() + part.len() > 4096 {
            return None;
        }
        if found {
            relation.after.push_str(&part);
        } else {
            relation.before.push_str(&part);
        }
    }
    found.then_some(relation)
}

/// Whether every strictly inner step leaves the source string identical on its own guarded
/// subdomain, so an outer identity-subdomain guard evaluates against the same bytes as the input.
fn inner_steps_preserve_string_identity(steps: &[Preimage<'_>], source: &ValuesPath) -> bool {
    steps.iter().all(|step| match step {
        Preimage::Operation(edge) => match &edge.operation {
            ValueOperation::Copy => true,
            ValueOperation::Text(transform) => {
                transform.preimage().is_none()
                    && text_transform_identity_guard(transform, source).is_some()
            }
            ValueOperation::Capability { decision: _ }
            | ValueOperation::Length(_)
            | ValueOperation::Keys
            | ValueOperation::Decode(_)
            | ValueOperation::DecodeCapture {
                decoder: _,
                sealed: _,
            }
            | ValueOperation::Format(_)
            | ValueOperation::IntProgression { nonempty: _ }
            | ValueOperation::Substring
            | ValueOperation::StringParameter(_)
            | ValueOperation::SplitMap { separator: _ }
            | ValueOperation::SplitLiteral { separator: _ }
            | ValueOperation::SplitSegment(_)
            | ValueOperation::Join { separator: _ }
            | ValueOperation::DecodedMember(_)
            | ValueOperation::Trim
            | ValueOperation::Numeric(_)
            | ValueOperation::DecodedNumber
            | ValueOperation::Descriptor { kind_only: _ }
            | ValueOperation::Member(_)
            | ValueOperation::Item(_)
            | ValueOperation::Pick(_)
            | ValueOperation::SequenceParts(_)
            | ValueOperation::MergedParts { post_heap: _ }
            | ValueOperation::JoinedParts {
                join_id: _,
                unknown_writes: _,
                input_path: _,
                layers: _,
            }
            | ValueOperation::Summarized(_) => false,
        },
        Preimage::Text(text) => match text.term {
            TextTerm::Indent {
                value: _,
                width: 0,
                newline: false,
            }
            // The relationship's condition excludes the sources that `tpl` executes.
            | TextTerm::Tpl {
                source: _,
                result: _,
            } => true,
            TextTerm::Capture {
                graph: _,
                strip_marker: _,
            }
            | TextTerm::Indent {
                value: _,
                width: _,
                newline: _,
            }
            | TextTerm::Yaml {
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
            }
            | TextTerm::Resolved {
                term: _,
                literal: _,
            } => false,
        },
        Preimage::TemplateSource(_) => true,
        Preimage::Merged(_) => false,
    })
}

/// Returns a sufficient guard on `source` under which `transform(source) == source` identically
/// in Helm / Sprig (receipts: `transfer/helm-receipts/textcap-text-transform/`).
fn text_transform_identity_guard(
    transform: &TextTransform,
    source: &ValuesPath,
) -> Option<Predicate> {
    const MAX_IDENTITY_AFFIX_BYTES: usize = 256;
    let string_type = || {
        Predicate::from(Guard::TypeIs {
            path: source.clone(),
            schema_type: "string".to_owned(),
        })
    };
    let not_matching = |pattern: &str| -> Option<Predicate> {
        let ecma = helm_schema_core::re2_to_ecma_pattern(pattern)?;
        helm_schema_core::compiled_regex(&ecma)?;
        Some(Predicate::all(vec![
            string_type(),
            Predicate::from(Guard::NotMatchesPattern {
                path: source.clone(),
                pattern: ecma,
            }),
        ]))
    };
    match transform {
        TextTransform::Truncate(length) => {
            let width = usize::try_from(length.unsigned_abs()).ok()?;
            if width == 0 || width > MAX_IDENTITY_AFFIX_BYTES {
                return None;
            }
            // Sprig `trunc` slices UTF-8 bytes; ASCII strings of length <= |length| are unchanged.
            let pattern = format!(r"^[\x00-\x7f]{{0,{width}}}$");
            let ecma = helm_schema_core::re2_to_ecma_pattern(&pattern)?;
            helm_schema_core::compiled_regex(&ecma)?;
            Some(Predicate::all(vec![
                string_type(),
                Predicate::from(Guard::MatchesPattern {
                    path: source.clone(),
                    pattern: ecma,
                    templated: false,
                }),
            ]))
        }
        TextTransform::TrimSuffix(suffix) => {
            if suffix.is_empty() {
                Some(string_type())
            } else if suffix.len() <= MAX_IDENTITY_AFFIX_BYTES {
                not_matching(&format!(
                    "{}$",
                    helm_schema_core::escape_regex_literal(suffix)
                ))
            } else {
                None
            }
        }
        TextTransform::TrimPrefix(prefix) => {
            if prefix.is_empty() {
                Some(string_type())
            } else if prefix.len() <= MAX_IDENTITY_AFFIX_BYTES {
                not_matching(&format!(
                    "^{}",
                    helm_schema_core::escape_regex_literal(prefix)
                ))
            } else {
                None
            }
        }
        TextTransform::Replace { from, to } => {
            if from == to {
                Some(string_type())
            } else if !from.is_empty() && from.len() <= MAX_IDENTITY_AFFIX_BYTES {
                not_matching(&helm_schema_core::escape_regex_literal(from))
            } else {
                None
            }
        }
        TextTransform::Cut(separator) => {
            if !separator.is_empty() && separator.len() <= MAX_IDENTITY_AFFIX_BYTES {
                not_matching(&helm_schema_core::escape_regex_literal(separator))
            } else {
                None
            }
        }
        TextTransform::Upper
        | TextTransform::Lower
        | TextTransform::TrimAll(_)
        | TextTransform::PathBase
        | TextTransform::PathDir
        | TextTransform::CodecRoundTrip
        | TextTransform::RegexFind(_)
        | TextTransform::RegexReplace {
            pattern: _,
            replacement: _,
        } => None,
    }
}
