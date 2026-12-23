//! YAML ownership and lexical coverage sealed from the executed output graph.

mod locality;
mod repetition;
mod spelling;
use locality::LocalUnknownSpan;
pub(crate) use spelling::PayloadShape;
pub(crate) use spelling::SpellingTransfer;
use spelling::{Spellings, is_yaml_whitespace};

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use ahash::{AHashMap, AHashSet};
use helm_schema_core::{
    CollectionDomain, CollectionQuantifier, Guard, PlainScalarPlacement, Predicate, PredicateMemo,
    Validity, ValuesPath,
};
use helm_schema_syntax::{
    ScalarStyle, Skeleton, SkeletonSegment, Span, YamlNodeKind, YamlOwnership,
};

use super::guard::RuntimeGuard;
use super::merged::Bounds;
use super::output::FailureProof;
use super::quoted::{self, LexicalState, States};
use super::relationship::TextFormat;
use super::{
    Coverage, Datum, Exit, FileOutput, Flow, FrozenTest, FrozenValue, Leaf, ObservationId,
    OutputNode, TextBuffer, TextPart, ValueNode,
};
use crate::losses::lost;

// Helm 4.2.3 SplitManifests uses Go's ASCII Perl whitespace class.
static SPLITTER: std::sync::LazyLock<Result<regex::Regex, regex::Error>> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"(?:^|[ \t\r\n\x0c]*\n)---[ \t\r\n\x0c]*"));

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SerializerSpelling {
    shape: PayloadShape,
    flow_node: bool,
}

#[derive(Clone, Debug)]
struct NodeRef {
    buffer: Rc<TextBuffer>,
    index: usize,
    start: usize,
    indentation: usize,
    context: Rc<Vec<ObservationId>>,
    serializer: Option<SerializerSpelling>,
}

impl NodeRef {
    fn node(&self) -> Option<&OutputNode> {
        self.buffer.parts.get(self.index)
    }

    fn selected(&self, other: &Self, decision: &Rc<FrozenTest>) -> Option<Self> {
        let Self {
            buffer: _,
            index: _,
            start,
            indentation,
            context,
            serializer,
        } = self;
        let Self {
            buffer: _,
            index: _,
            start: other_start,
            indentation: other_indentation,
            context: other_context,
            serializer: other_shape,
        } = other;
        if start != other_start
            || indentation != other_indentation
            || context != other_context
            || serializer != other_shape
        {
            return None;
        }
        let yes = self.node()?;
        let no = other.node()?;
        // Keep the original frozen payloads while sharing their YAML ownership bytes.
        let selected = OutputNode {
            occurrences: yes
                .occurrences
                .iter()
                .chain(&no.occurrences)
                .copied()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect(),
            part: TextPart::Select {
                decision: Rc::clone(decision),
                yes: Rc::new(TextBuffer {
                    parts: vec![yes.clone()].into(),
                    ..TextBuffer::default()
                }),
                no: Rc::new(TextBuffer {
                    parts: vec![no.clone()].into(),
                    ..TextBuffer::default()
                }),
            },
        };
        Some(Self {
            buffer: Rc::new(TextBuffer {
                parts: vec![selected].into(),
                ..TextBuffer::default()
            }),
            index: 0,
            start: *start,
            indentation: *indentation,
            context: Rc::clone(context),
            serializer: *serializer,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SelectedSpan {
    range: Span,
    condition: Predicate,
    capability: Option<SelectedCapability>,
    local: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SelectedCapability {
    guard: helm_schema_core::CapabilityGuard,
    survival: bool,
}

impl SelectedSpan {
    fn overlaps(&self, span: Span) -> bool {
        self.range.start < span.end && span.start < self.range.end
    }

    fn in_document(&self, document: &DocumentLayout, source_mapped: bool) -> Option<Self> {
        let start = self.range.start.saturating_sub(document.offset);
        let end = self
            .range
            .end
            .min(document.scope.end)
            .saturating_sub(document.offset);
        if self.local && start >= end {
            return None;
        }
        let range = if source_mapped {
            Span::new(start, end)
        } else {
            Span::new(0, document.ownership.skeleton.text.len())
        };
        Some(Self {
            range,
            ..self.clone()
        })
    }

    fn is_proved(&self) -> bool {
        use helm_schema_core::{CapabilityGuard, PredicateKind};
        match self.capability.as_ref().map(|selection| &selection.guard) {
            Some(CapabilityGuard::Has { .. } | CapabilityGuard::NotHas { .. }) => true,
            Some(CapabilityGuard::Opaque { text: _ }) => false,
            None => {
                !self.condition.contains_approximation()
                    || matches!(
                        self.condition.kind(),
                        PredicateKind::Approximate { sound_subset: Some(proof), .. }
                            if *proof != Predicate::False && !proof.contains_approximation()
                    )
            }
        }
    }
}

#[derive(Debug)]
pub(super) struct Layout {
    pub(super) condition: Predicate,
    documents: Vec<DocumentLayout>,
    terms: Vec<NodeRef>,
    placeholders: usize,
    invalid: Vec<QuotedFailure>,
    local_unknown: Predicate,
    /// Whether skeleton offsets map back to template source.
    source_mapped: bool,
}

#[derive(Clone, Debug)]
struct QuotedFailure {
    key: Predicate,
    condition: Predicate,
}

#[derive(Clone, Debug)]
struct DocumentLayout {
    ownership: Rc<YamlOwnership>,
    node_index: Rc<std::cell::OnceCell<DocumentNodeIndex>>,
    offset: usize,
    scope: Span,
    trailing_content: bool,
    condition: Predicate,
    validity: Option<Validity>,
    boundaries: Vec<PrefixBoundary>,
    selections: Vec<SelectedSpan>,
    serializations: Vec<SerializationSite>,
    local_unknowns: Vec<LocalUnknownSpan>,
}

#[derive(Debug, Default)]
struct DocumentNodeIndex {
    nodes: Vec<IndexedNode>,
    flow_spans: AHashSet<Span>,
    block_values: AHashMap<Span, bool>,
}

impl DocumentLayout {
    fn block_value(&self, span: Span) -> bool {
        self.node_index().block_values.get(&span) == Some(&true)
    }

    fn node_index(&self) -> &DocumentNodeIndex {
        self.node_index.get_or_init(|| {
            let mut index = DocumentNodeIndex {
                nodes: std::iter::repeat_with(IndexedNode::default)
                    .take(self.ownership.nodes.len())
                    .collect(),
                ..DocumentNodeIndex::default()
            };
            for (position, node) in self.ownership.nodes.iter().enumerate() {
                if let Some(parent) = node.parent.and_then(|parent| index.nodes.get_mut(parent)) {
                    parent.children.push(NodeIx(position));
                }
                let mut parent = node.parent;
                while let Some(ancestor) =
                    parent.and_then(|parent| self.ownership.nodes.get(parent))
                {
                    if matches!(
                        ancestor.kind,
                        YamlNodeKind::FlowMapping | YamlNodeKind::FlowSequence
                    ) {
                        index.flow_spans.insert(node.span);
                        break;
                    }
                    parent = ancestor.parent;
                }
                if !node.key && node.kind == YamlNodeKind::Scalar(ScalarStyle::Plain) {
                    index.block_values.entry(node.span).or_insert_with(|| {
                        matches!(
                            block_parent(&self.ownership, node),
                            Some(YamlNodeKind::Pair | YamlNodeKind::Item)
                        )
                    });
                }
            }
            index
        })
    }
}

#[derive(Debug, Default)]
struct IndexedNode {
    children: Vec<NodeIx>,
    literal_key: std::cell::OnceCell<Option<String>>,
}

/// A node of a placed YAML document.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct NodeIx(usize);

/// A literal run or a hole of a placed scalar, in output order.
pub(crate) enum Piece<'a> {
    Literal(&'a str),
    Hole(PlacedTerm<'a>),
}

#[derive(Clone, Debug)]
struct PrefixBoundary {
    span: Span,
    preserved: Predicate,
    self_preserved: Predicate,
}

pub(crate) struct PlacedDocument<'a> {
    pub(crate) condition: Predicate,
    pub(crate) validity: Option<&'a Validity>,
    ownership: &'a YamlOwnership,
    layout: &'a Layout,
    document: &'a DocumentLayout,
}

pub(crate) struct PlacedTerm<'a> {
    range: Span,
    placeholder: bool,
    node: &'a NodeRef,
}

impl<'a> PlacedTerm<'a> {
    pub(crate) fn occurrences(&self) -> impl Iterator<Item = ObservationId> + '_ {
        self.node
            .node()
            .into_iter()
            .flat_map(|node| node.occurrences.iter().copied())
            .chain(self.context())
    }
    fn emitted_nodes(&self) -> Option<Vec<(Predicate, &'a OutputNode)>> {
        let mut pending = vec![(Predicate::True, self.node.node()?)];
        let mut values = Vec::new();
        let mut remaining = 128_usize;
        while let Some((condition, node)) = pending.pop() {
            remaining = remaining.checked_sub(1)?;
            match node.content() {
                TextPart::Frozen(_)
                | TextPart::Bytes(_)
                | TextPart::Unknown(_)
                | TextPart::Repeat(_) => {
                    values.push((condition, node));
                }
                TextPart::Select { decision, yes, no } => {
                    let FrozenTest {
                        id: _,
                        when_true,
                        when_false,
                        coverage,
                        capability: _,
                        runtime: _,
                        string_check: _,
                    } = decision.as_ref();
                    if *coverage != Coverage::Exact
                        || when_true.contains_approximation()
                        || when_false.contains_approximation()
                    {
                        return None;
                    }
                    for (branch, guard) in [(no, when_false), (yes, when_true)] {
                        let node = branch.parts.single()?;
                        pending
                            .push((Predicate::all(vec![condition.clone(), guard.clone()]), node));
                    }
                }
            }
        }
        Some(values)
    }

    pub(crate) fn frozen_alternatives(&self) -> Option<Vec<(Predicate, &'a FrozenValue)>> {
        self.emitted_nodes()?
            .into_iter()
            .map(|(guard, node)| match node.content() {
                TextPart::Frozen(value) => Some((guard, value)),
                TextPart::Bytes(_)
                | TextPart::Unknown(_)
                | TextPart::Repeat(_)
                | TextPart::Select {
                    decision: _,
                    yes: _,
                    no: _,
                } => None,
            })
            .collect()
    }

    pub(crate) fn occurrence_guard(&self, id: ObservationId) -> Option<Predicate> {
        let node = self.node.node()?;
        match node.content() {
            TextPart::Frozen(_)
            | TextPart::Bytes(_)
            | TextPart::Unknown(_)
            | TextPart::Repeat(_) => Some(Predicate::True),
            TextPart::Select {
                decision: _,
                yes: _,
                no: _,
            } => {
                let mut remaining = 128_usize;
                occurrence_guard_node(node, id, &mut remaining)
            }
        }
    }

    pub(crate) fn execution_guard(
        &self,
        execution: &super::DocumentExecution,
        memo: &PredicateMemo,
        remaining: &mut usize,
    ) -> Predicate {
        let unknown = || {
            Predicate::approximate_output_selection(
                format!(
                    "unobserved output {}:{} {:?}",
                    self.node.start, self.node.index, self.node.context
                ),
                self.inputs()
                    .into_iter()
                    .map(|path| path.encode())
                    .collect(),
                Predicate::False,
            )
        };
        let Some(node) = self.node.node() else {
            return unknown();
        };
        let mut nodes_remaining = 128_usize;
        execution_guard_node(node, execution, &mut nodes_remaining, remaining)
            .map_or_else(unknown, |guard| memo.normalize(guard))
    }

    pub(crate) fn context(&self) -> impl Iterator<Item = ObservationId> + '_ {
        self.node.context.iter().copied()
    }
    pub(crate) fn inputs(&self) -> BTreeSet<helm_schema_core::ValuesPath> {
        self.node
            .node()
            .map_or_else(BTreeSet::new, OutputNode::inputs)
    }
}

fn combine_select_guards(decision: &FrozenTest, yes: Predicate, no: Predicate) -> Predicate {
    if yes == no {
        return yes;
    }
    let FrozenTest {
        id: _,
        when_true,
        when_false,
        coverage,
        capability: _,
        runtime: _,
        string_check: _,
    } = decision;
    if *coverage == Coverage::Exact
        && !when_true.contains_approximation()
        && !when_false.contains_approximation()
    {
        return Predicate::Or(vec![
            Predicate::all(vec![when_true.clone(), yes]),
            Predicate::all(vec![when_false.clone(), no]),
        ]);
    }
    let mut guards = vec![Predicate::all(vec![yes.clone(), no.clone()])];
    if let Some([when_true, when_false]) = decision.certified_guards() {
        guards.push(Predicate::all(vec![when_true.clone(), yes]));
        guards.push(Predicate::all(vec![when_false.clone(), no]));
    }
    Predicate::Or(guards)
}

fn occurrence_guard_node(
    node: &OutputNode,
    id: ObservationId,
    remaining: &mut usize,
) -> Option<Predicate> {
    *remaining = remaining.checked_sub(1)?;
    match node.content() {
        TextPart::Frozen(_) | TextPart::Bytes(_) | TextPart::Unknown(_) | TextPart::Repeat(_) => {
            Some(if node.occurrences.contains(&id) {
                Predicate::True
            } else {
                Predicate::False
            })
        }
        TextPart::Select { decision, yes, no } => {
            let yes = yes.parts.single()?;
            let no = no.parts.single()?;
            let yes_guard = occurrence_guard_node(yes, id, remaining)?;
            let no_guard = occurrence_guard_node(no, id, remaining)?;
            Some(combine_select_guards(decision, yes_guard, no_guard))
        }
    }
}

fn execution_guard_node(
    node: &OutputNode,
    execution: &super::DocumentExecution,
    nodes_remaining: &mut usize,
    remaining: &mut usize,
) -> Option<Predicate> {
    *nodes_remaining = nodes_remaining.checked_sub(1)?;
    match node.content() {
        TextPart::Frozen(_) | TextPart::Bytes(_) | TextPart::Unknown(_) | TextPart::Repeat(_) => {
            if node.occurrences.is_empty() {
                return None;
            }
            let mut observations = Vec::new();
            for id in &node.occurrences {
                for observation in execution.observations(*id) {
                    *remaining = remaining.checked_sub(1)?;
                    observations.push(match observation {
                        super::Observation::Text(site) => site.condition().clone(),
                        super::Observation::Value(site) => site.condition(),
                    });
                }
            }
            if observations.is_empty() {
                return None;
            }
            Some(Predicate::Or(observations))
        }
        TextPart::Select { decision, yes, no } => {
            let yes = yes.parts.single()?;
            let no = no.parts.single()?;
            let yes_guard = execution_guard_node(yes, execution, nodes_remaining, remaining)?;
            let no_guard = execution_guard_node(no, execution, nodes_remaining, remaining)?;
            Some(combine_select_guards(decision, yes_guard, no_guard))
        }
    }
}

impl<'a> PlacedDocument<'a> {
    fn span(&self, node: NodeIx) -> Option<Span> {
        self.ownership.nodes.get(node.0).map(|node| node.span)
    }

    pub(crate) fn children(&self, node: NodeIx) -> &[NodeIx] {
        self.document
            .node_index()
            .nodes
            .get(node.0)
            .map_or(&[], |node| node.children.as_slice())
    }

    pub(crate) fn roots(&self) -> impl Iterator<Item = NodeIx> + '_ {
        self.ownership
            .nodes
            .iter()
            .enumerate()
            .filter_map(|(index, node)| node.parent.is_none().then_some(NodeIx(index)))
    }

    pub(crate) fn nodes(&self) -> impl Iterator<Item = NodeIx> + use<> {
        (0..self.ownership.nodes.len()).map(NodeIx)
    }

    pub(crate) fn parent(&self, node: NodeIx) -> Option<NodeIx> {
        self.ownership.nodes.get(node.0)?.parent.map(NodeIx)
    }

    pub(crate) fn kind(&self, node: NodeIx) -> Option<YamlNodeKind> {
        self.ownership.nodes.get(node.0).map(|node| node.kind)
    }

    pub(crate) fn is_key(&self, node: NodeIx) -> bool {
        self.ownership
            .nodes
            .get(node.0)
            .is_some_and(|node| node.key)
    }

    /// Whether any hole renders inside `node`.
    pub(crate) fn has_hole(&self, node: NodeIx) -> bool {
        self.span(node)
            .is_some_and(|span| self.terms(span).any(|term| term.placeholder))
    }

    /// The holes rendered inside `node`, in output order.
    pub(crate) fn holes(&self, node: NodeIx) -> Vec<PlacedTerm<'a>> {
        self.span(node).map_or_else(Vec::new, |span| {
            self.terms(span).filter(|term| term.placeholder).collect()
        })
    }

    /// The literal runs and holes of `node`'s source text, clipped to the node.
    pub(crate) fn pieces(&self, node: NodeIx) -> Option<Vec<Piece<'a>>> {
        let span = self.span(node)?;
        let mut pieces = Vec::new();
        for term in self.terms(span) {
            if term.placeholder {
                pieces.push(Piece::Hole(term));
            } else {
                let start = term.range.start.max(span.start);
                let end = term.range.end.min(span.end);
                pieces.push(Piece::Literal(
                    self.ownership.skeleton.text.get(start..end)?,
                ));
            }
        }
        Some(pieces)
    }

    /// Whether `term` renders exactly the whole of `node`.
    pub(crate) fn covers(&self, term: &PlacedTerm<'_>, node: NodeIx) -> bool {
        self.span(node) == Some(term.range)
    }

    /// The candidates that enclose `inner` most closely.
    pub(crate) fn innermost(&self, inner: NodeIx, candidates: &[NodeIx]) -> BTreeSet<NodeIx> {
        let Some(inner) = self.span(inner) else {
            return BTreeSet::new();
        };
        let enclosing = candidates
            .iter()
            .filter_map(|candidate| Some((*candidate, self.span(*candidate)?)))
            .filter(|(_, outer)| outer.start <= inner.start && inner.end <= outer.end)
            .collect::<Vec<_>>();
        let smallest = enclosing
            .iter()
            .map(|(_, outer)| outer.end.saturating_sub(outer.start))
            .min();
        enclosing
            .into_iter()
            .filter(|(_, outer)| Some(outer.end.saturating_sub(outer.start)) == smallest)
            .map(|(candidate, _)| candidate)
            .collect()
    }

    pub(crate) fn mapping_key(&self, pair: NodeIx) -> Option<NodeIx> {
        self.children(pair)
            .iter()
            .copied()
            .find(|node| self.is_key(*node))
    }

    /// Where the serialized payload spliced at `pair` writes its members into the mapping.
    pub(crate) fn splice_guard(
        &self,
        pair: NodeIx,
        execution: &super::DocumentExecution,
        memo: &PredicateMemo,
    ) -> Option<Predicate> {
        let placement = self.serialization(pair)?;
        let executed = placement
            .term
            .execution_guard(execution, memo, &mut { PLACEMENT_ALLOWANCE });
        Some(memo.normalize(Predicate::all(vec![
            self.condition.clone(),
            self.term_selection_guard(&placement.term),
            executed,
        ])))
    }

    /// Where the serialized payload spliced at `pair` provably has no member `key`.
    pub(crate) fn splice_member_absent(
        &self,
        pair: NodeIx,
        key: &str,
        query: &mut super::relationship::RelationshipQuery<'a, '_>,
        memo: &PredicateMemo,
    ) -> Predicate {
        let Some(alternatives) = self
            .serialization(pair)
            .and_then(|placement| placement.term.frozen_alternatives())
        else {
            return Predicate::False;
        };
        let guards = query.with_allowance(PLACEMENT_ALLOWANCE, |query| {
            alternatives
                .into_iter()
                .map(|(condition, value)| {
                    let view = query.member(value, &[key.to_owned()]);
                    Predicate::all(vec![condition, view.presence.absent])
                })
                .collect()
        });
        memo.normalize(Predicate::Or(guards))
    }

    pub(crate) fn mapping_survivors(
        &self,
        pairs: &[NodeIx],
        payloads: &BTreeMap<NodeIx, Predicate>,
        memo: &PredicateMemo,
        payload_member_absent: impl Fn(NodeIx, &str) -> Predicate,
    ) -> BTreeMap<NodeIx, Predicate> {
        let mut known = BTreeMap::<String, Predicate>::new();
        let mut unknown = Predicate::False;
        let mut any = Predicate::False;
        let mut later_payloads = Vec::new();
        let mut survivors = BTreeMap::new();
        for pair in pairs.iter().rev() {
            let active = self
                .mapping_key(*pair)
                .map_or(Predicate::False, |key| self.selection_guard(key));
            if let Some(payload) = payloads.get(pair) {
                later_payloads.push((*pair, payload));
            } else if let Some(key) = self
                .mapping_key(*pair)
                .and_then(|key| self.literal_key(key))
            {
                let previous = known.get(key).cloned().unwrap_or(Predicate::False);
                let mut guards = vec![unknown.negated(), previous.negated()];
                for (later, active) in &later_payloads {
                    let absent = payload_member_absent(*later, key);
                    guards.push(Predicate::Or(vec![active.negated(), absent]));
                }
                survivors.insert(*pair, memo.normalize(Predicate::all(guards)));
                known.insert(
                    key.to_owned(),
                    memo.normalize(Predicate::Or(vec![previous, active.clone()])),
                );
            } else {
                survivors.insert(*pair, any.negated());
                unknown = memo.normalize(Predicate::Or(vec![unknown, active.clone()]));
            }
            any = memo.normalize(Predicate::Or(vec![any, active]));
        }
        locality::apply_local_unknown_overwrites(self, pairs, &mut survivors, memo);
        survivors
    }

    pub(crate) fn literal_key(&self, node: NodeIx) -> Option<&str> {
        let index = node.0;
        let node = self.ownership.nodes.get(index)?;
        self.document
            .node_index()
            .nodes
            .get(index)?
            .literal_key
            .get_or_init(|| {
                if self.terms(node.span).any(|term| term.placeholder) {
                    return None;
                }
                let text = self
                    .ownership
                    .skeleton
                    .text
                    .get(node.span.start..node.span.end)?;
                if node.kind == YamlNodeKind::Scalar(ScalarStyle::DoubleQuoted) {
                    return helm_schema_syntax::decoded_yaml_value(&format!("{text}: null"))
                        .and_then(|mapping| mapping.as_object()?.keys().next().cloned());
                }
                helm_schema_syntax::parse_yaml_key(&format!("{text}:"))
            })
            .as_deref()
    }

    pub(crate) fn completion_guard(&self) -> Predicate {
        let end = self.ownership.skeleton.text.len();
        // `Span::new(end, end)` is an EOF sentinel, not a node inside a trailing optional block;
        // calling `span_selection_guard` here would falsely require any `SelectedSpan` ending at
        // `end` to be active for the whole document.
        self.prefix_guard(Span::new(end, end))
    }
    pub(crate) fn block_value(&self, node: NodeIx) -> bool {
        self.span(node)
            .is_some_and(|span| self.document.block_value(span))
    }

    pub(crate) fn flow_context(&self, node: NodeIx) -> bool {
        self.span(node)
            .is_some_and(|span| self.document.node_index().flow_spans.contains(&span))
    }

    fn terms(&self, span: Span) -> impl Iterator<Item = PlacedTerm<'a>> {
        let segments = &self.ownership.skeleton.segments;
        let start = segments.partition_point(|segment| segment.range.end <= span.start);
        segments
            .get(start..)
            .unwrap_or_default()
            .iter()
            .take_while(move |segment| segment.range.start < span.end)
            .filter_map(move |segment| {
                let SkeletonSegment {
                    range,
                    piece,
                    placeholder,
                } = *segment;
                if range.start >= span.end || span.start >= range.end {
                    return None;
                }
                let node = self.layout.terms.get(piece)?;
                Some(PlacedTerm {
                    range,
                    placeholder,
                    node,
                })
            })
    }

    #[tracing::instrument(
        skip_all,
        level = "debug",
        target = "helm_schema_ir::value::placement_queries"
    )]
    fn span_selection_guard(&self, span: Span) -> Predicate {
        selection_guard(&self.document.selections, span)
    }

    fn span_placement_guard(&self, span: Span) -> Predicate {
        Predicate::all(vec![
            self.span_selection_guard(span),
            self.prefix_guard(span),
        ])
    }

    pub(crate) fn header_capabilities(
        &self,
        kind: &[NodeIx],
        api_version: &[NodeIx],
    ) -> Option<Vec<helm_schema_core::CapabilityGuard>> {
        let literal_pair = matches!(
            (kind, api_version),
            ([kind], [version]) if self.literal_header(*kind) && self.literal_header(*version)
        );
        let fixed_literal = [kind, api_version].into_iter().any(|fields| {
            matches!(fields, [value] if self.literal_header(*value)
            && self.header_span(*value).is_some_and(|header| {
                !self.document.selections.iter().any(|span| span.local && span.overlaps(header))
            }))
        });
        kind.iter()
            .chain(api_version)
            .all(|value| {
                self.header_selection_known(
                    *value,
                    literal_pair,
                    fixed_literal && self.literal_header(*value),
                )
            })
            .then(|| self.capability_guards(literal_pair).collect())
    }

    fn literal_header(&self, value: NodeIx) -> bool {
        matches!(self.kind(value), Some(YamlNodeKind::Scalar(_))) && !self.has_hole(value)
    }

    fn header_span(&self, value: NodeIx) -> Option<Span> {
        self.parent(value).and_then(|pair| self.span(pair))
    }

    fn capability_guards(
        &self,
        literal_pair: bool,
    ) -> impl Iterator<Item = helm_schema_core::CapabilityGuard> + '_ {
        self.document.selections.iter().filter_map(move |span| {
            use helm_schema_core::CapabilityGuard;
            let SelectedCapability { guard, survival } = span.capability.as_ref()?;
            // A survival check cannot choose between two co-placed header literals.
            if literal_pair && *survival && matches!(guard, CapabilityGuard::Opaque { text: _ }) {
                return None;
            }
            Some(guard.clone())
        })
    }

    fn header_selection_known(
        &self,
        value: NodeIx,
        literal_pair: bool,
        literal_with_fixed_peer: bool,
    ) -> bool {
        let Some(header) = self.header_span(value) else {
            return false;
        };
        self.document.selections.iter().all(|span| {
            // Literal headers in one layout already co-occur unless local choices were merged.
            !span.overlaps(header)
                || (literal_pair && !span.local)
                || (literal_with_fixed_peer && span.capability.is_none())
                || span.is_proved()
        })
    }

    fn ancestor_selection_guard(&self, node: NodeIx) -> Predicate {
        if !self
            .document
            .selections
            .iter()
            .any(|selection| selection.local)
        {
            return Predicate::True;
        }
        let mut guards = Vec::new();
        for ancestor in std::iter::successors(self.parent(node), |current| self.parent(*current)) {
            match self.kind(ancestor) {
                Some(YamlNodeKind::Pair | YamlNodeKind::FlowPair) => {
                    if let Some(key) = self
                        .children(ancestor)
                        .iter()
                        .copied()
                        .find(|child| self.is_key(*child))
                        && let Some(span) = self.span(key)
                    {
                        guards.push(self.span_selection_guard(span));
                    }
                }
                Some(YamlNodeKind::Item) => {
                    if let Some(span) = self.span(ancestor)
                        && span.start < span.end
                    {
                        guards
                            .push(self.span_selection_guard(Span::new(span.start, span.start + 1)));
                    }
                }
                _ => {}
            }
        }
        Predicate::all(guards)
    }

    pub(crate) fn selection_guard(&self, node: NodeIx) -> Predicate {
        self.span(node).map_or(Predicate::False, |span| {
            let ancestor = self.ancestor_selection_guard(node);
            let local = self.span_selection_guard(span);
            if ancestor == Predicate::True {
                local
            } else if local == Predicate::True {
                ancestor
            } else {
                Predicate::all(vec![ancestor, local])
            }
        })
    }

    pub(crate) fn placement_guard(&self, node: NodeIx) -> Predicate {
        self.span(node).map_or(Predicate::False, |span| {
            Predicate::all(vec![
                self.ancestor_selection_guard(node),
                self.span_placement_guard(span),
            ])
        })
    }

    pub(crate) fn term_selection_guard(&self, term: &PlacedTerm<'_>) -> Predicate {
        self.span_selection_guard(term.range)
    }

    pub(crate) fn term_placement_guard(&self, node: NodeIx, term: &PlacedTerm<'_>) -> Predicate {
        let ancestors = self.ancestor_selection_guard(node);
        if term
            .node
            .serializer
            .is_some_and(|spelling| spelling.shape == PayloadShape::Mapping && !spelling.flow_node)
            && let Some(pair) = self.span(node)
        {
            let host_guard = Predicate::Or(
                sequence_hosts(
                    self.ownership,
                    node.0,
                    &self.layout.terms,
                    &self.document.selections,
                    SequenceHostMode::Possible,
                )
                .into_iter()
                .map(|(_, condition)| condition)
                .collect(),
            )
            .normalize_boolean();
            if host_guard != Predicate::False {
                // Where a preceding key may host this mapping spelling as an indentless sequence,
                // require this spelling's preservation proof before using its mapping destination.
                let span = Span::new(pair.start, term.range.end);
                let preserved = self
                    .document
                    .boundaries
                    .iter()
                    .find(|boundary| boundary.span == span)
                    .map_or(Predicate::False, |boundary| boundary.self_preserved.clone());
                let when_preserved = Predicate::all(vec![
                    ancestors.clone(),
                    self.span_selection_guard(span),
                    preserved,
                ]);
                if host_guard == Predicate::True {
                    return when_preserved;
                }
                return Predicate::Or(vec![
                    Predicate::all(vec![
                        host_guard.negated(),
                        ancestors,
                        self.span_placement_guard(term.range),
                    ]),
                    when_preserved,
                ]);
            }
        }
        Predicate::all(vec![ancestors, self.span_placement_guard(term.range)])
    }

    pub(crate) fn indentless_sequences(
        &self,
        mapping: NodeIx,
    ) -> BTreeMap<NodeIx, Vec<(NodeIx, Predicate)>> {
        let mut sequences = BTreeMap::<_, Vec<_>>::new();
        for site in &self.document.serializations {
            let node = NodeIx(site.node);
            if site.shape != PayloadShape::Mapping || self.parent(node) != Some(mapping) {
                continue;
            }
            for (host, condition) in sequence_hosts(
                self.ownership,
                site.node,
                &self.layout.terms,
                &self.document.selections,
                SequenceHostMode::Certain,
            ) {
                let start = site.range.start;
                let guard = Predicate::all(vec![
                    condition,
                    self.span_selection_guard(site.range),
                    self.prefix_guard(Span::new(start, start)),
                ]);
                sequences.entry(host).or_default().push((node, guard));
            }
        }
        sequences
    }

    #[tracing::instrument(
        skip_all,
        level = "debug",
        target = "helm_schema_ir::value::placement_queries"
    )]
    fn prefix_guard(&self, span: Span) -> Predicate {
        let mut consumed = 0;
        let mut last_zero_width = None;
        let mut guard = Predicate::True;
        for boundary in &self.document.boundaries {
            if boundary.span == span {
                return if self.ownership.nodes.iter().any(|node| {
                    node.span == span && node.kind == YamlNodeKind::Scalar(ScalarStyle::Plain)
                }) {
                    guard
                } else {
                    boundary.self_preserved.clone()
                };
            }
            if boundary.span.end > span.start {
                break;
            }
            consumed = boundary.span.end;
            if boundary.span.start == boundary.span.end {
                last_zero_width = Some(boundary.span.start);
            }
            guard = boundary.preserved.clone();
        }
        if self.ownership.skeleton.segments.iter().any(|segment| {
            segment.placeholder
                && consumed <= segment.range.start
                && (segment.range.start < span.start
                    || (segment.range.start == span.start && zero_width_hole(segment)))
                && !(zero_width_hole(segment) && last_zero_width == Some(segment.range.start))
        }) {
            Predicate::False
        } else {
            guard
        }
    }
}

#[derive(Debug)]
pub(crate) struct OutputPlacement {
    layouts: Vec<Layout>,
    unknown: Predicate,
    markers: MarkerProvenance,
}

#[derive(Debug, Default)]
struct MarkerProvenance {
    affected: BTreeSet<ObservationId>,
    incomplete: bool,
}

#[derive(Clone, Copy)]
struct PlacementSource<'a> {
    graph: &'a Rc<TextBuffer>,
    condition: &'a Predicate,
    decision_scope: u64,
}

impl OutputPlacement {
    fn new(
        graph: &Rc<TextBuffer>,
        condition: &Predicate,
        memo: &PredicateMemo,
        output: FileOutput,
        syntax: &mut SyntaxContexts,
        input_paths: &super::input_paths::InputPaths,
        input_objects: &BTreeMap<ValuesPath, super::InputBacking>,
    ) -> Self {
        let mut remaining = 2048;
        Self::bounded(
            PlacementSource {
                graph,
                condition,
                decision_scope: 0,
            },
            memo,
            output,
            syntax,
            input_paths,
            input_objects,
            &mut remaining,
        )
    }

    pub(crate) fn placed_documents(&self) -> impl Iterator<Item = PlacedDocument<'_>> {
        self.layouts.iter().flat_map(move |layout| {
            layout.documents.iter().map(move |document| PlacedDocument {
                condition: document.condition.clone(),
                validity: document.validity.as_ref(),
                ownership: &document.ownership,
                layout,
                document,
            })
        })
    }

    fn bounded(
        source: PlacementSource<'_>,
        memo: &PredicateMemo,
        output: FileOutput,
        syntax: &mut SyntaxContexts,
        input_paths: &super::input_paths::InputPaths,
        input_objects: &BTreeMap<ValuesPath, super::InputBacking>,
        remaining: &mut usize,
    ) -> Self {
        let PlacementSource {
            graph,
            condition,
            decision_scope,
        } = source;
        let limit = (*remaining).min(2048);
        let mut build = LayoutBuilder {
            layouts: Vec::new(),
            unknown: Vec::new(),
            lost: std::cell::RefCell::default(),
            remaining: limit,
            lexical: LexicalTransfers::new(input_paths, input_objects),
            root_condition: condition.clone(),
            output,
            decision_scope,
            markers: MarkerProvenance::default(),
            memo,
            syntax,
        };
        let lexical_limit = limit.min(1024).saturating_mul(4);
        build.lexical.remaining = lexical_limit;
        let LayoutContexts { known, unknown } = build.walk(
            WalkScope {
                graph,
                indentation: 0,
                tail: Continuation::End,
                enclosing: Enclosing::Root,
            },
            &Rc::new(Vec::new()),
            condition,
            LayoutContexts::empty_prefix(),
        );
        // Graph-local unknown coverage gains the file's path condition only at sealing.
        let unknown = memo.normalize(Predicate::all(vec![condition.clone(), unknown]));
        if unknown != Predicate::False {
            build.unknown.push(unknown);
        }
        // Each selected layout completes on an allowance of its own: one costly alternative
        // widens itself to unknown, never the alternatives completed after it (ADR 0072 §10).
        let mut cost = limit
            .saturating_sub(build.remaining)
            .saturating_add(lexical_limit.saturating_sub(build.lexical.remaining));
        for mut context in known {
            context.condition =
                memo.normalize(Predicate::all(vec![condition.clone(), context.condition]));
            if context.condition != Predicate::False {
                build.remaining = limit;
                build.lexical.remaining = lexical_limit;
                build.finish_layout(context);
                if build.remaining == 0 || build.lexical.remaining == 0 {
                    let _bound = tracing::debug_span!(
                        target: "helm_schema_ir::counters", "layout_completion_bound"
                    )
                    .entered();
                }
                cost = cost
                    .saturating_add(limit.saturating_sub(build.remaining))
                    .saturating_add(lexical_limit.saturating_sub(build.lexical.remaining));
            }
        }
        build.markers.incomplete |= !build.unknown.is_empty();
        *remaining = remaining.saturating_sub(cost);
        let unknown = memo.normalize(Predicate::Or(build.unknown));
        if unknown != Predicate::False {
            let lost = build.lost.into_inner();
            if !lost.is_empty() && crate::losses::enabled() {
                let inputs = graph.inputs();
                for lost in lost {
                    crate::losses::record(lost, &inputs);
                }
            }
        }
        Self {
            layouts: build.layouts,
            unknown,
            markers: build.markers,
        }
    }

    fn layout_overlaps(&self, memo: &PredicateMemo) -> (Vec<Vec<usize>>, bool) {
        let mut overlaps = vec![Vec::new(); self.layouts.len()];
        let mut disjoint = self.unknown == Predicate::False;
        for (left, left_layout) in self.layouts.iter().enumerate() {
            if let Some(slot) = overlaps.get_mut(left) {
                slot.push(left);
            }
            for (offset, right_layout) in self
                .layouts
                .get((left + 1)..)
                .unwrap_or_default()
                .iter()
                .enumerate()
            {
                let right = left + 1 + offset;
                if memo.may_be_true(Predicate::all(vec![
                    left_layout.condition.clone(),
                    right_layout.condition.clone(),
                ])) {
                    disjoint = false;
                    if let Some(slot) = overlaps.get_mut(left) {
                        slot.push(right);
                    }
                    if let Some(slot) = overlaps.get_mut(right) {
                        slot.push(left);
                    }
                }
            }
        }
        (overlaps, disjoint)
    }

    fn key_invalid_proof(
        &self,
        key: &Predicate,
        disjoint: bool,
        overlaps: &[Vec<usize>],
        memo: &PredicateMemo,
        needs_cross_key: &mut bool,
    ) -> Predicate {
        let mut failures = Vec::new();
        let mut per_layout_inv = Vec::with_capacity(self.layouts.len());
        let mut active_layouts = Vec::new();
        for (index, layout) in self.layouts.iter().enumerate() {
            let matched: Vec<Predicate> = layout
                .invalid
                .iter()
                .filter(|term| term.key == *key)
                .map(|term| term.condition.clone())
                .collect();
            let inv = if matched.is_empty() {
                Predicate::False
            } else {
                memo.normalize(Predicate::Or(matched))
            };
            if inv != Predicate::False {
                let active = memo.normalize(Predicate::all(vec![
                    layout.condition.clone(),
                    layout.local_unknown.negated(),
                    inv.clone(),
                ]));
                if active != Predicate::False {
                    active_layouts.push(index);
                    failures.push(active);
                }
            }
            per_layout_inv.push(inv);
        }
        if failures.is_empty() {
            return Predicate::False;
        }
        if disjoint {
            return memo.normalize(Predicate::Or(failures));
        }
        let mut overlaps_active = vec![false; self.layouts.len()];
        for &index in &active_layouts {
            for &other in overlaps.get(index).into_iter().flatten() {
                if let Some(flag) = overlaps_active.get_mut(other) {
                    *flag = true;
                }
            }
        }
        let mut survivors = Vec::new();
        if self.unknown != Predicate::False {
            survivors.push(self.unknown.clone());
        }
        for ((layout, inv), active_overlap) in
            self.layouts.iter().zip(per_layout_inv).zip(overlaps_active)
        {
            if active_overlap {
                if inv == Predicate::False && !layout.invalid.is_empty() {
                    *needs_cross_key = true;
                }
                survivors.push(Predicate::all(vec![
                    layout.condition.clone(),
                    Predicate::Or(vec![inv.negated(), layout.local_unknown.clone()]),
                ]));
            }
        }
        memo.normalize(Predicate::all(vec![
            Predicate::Or(failures),
            Predicate::Or(survivors).negated(),
        ]))
    }

    fn invalid_proofs(&self, memo: &PredicateMemo) -> Vec<Predicate> {
        let mut keys = BTreeSet::new();
        for layout in &self.layouts {
            for failure in &layout.invalid {
                keys.insert(failure.key.clone());
            }
        }
        if keys.is_empty() {
            return Vec::new();
        }
        let (overlaps, disjoint) = self.layout_overlaps(memo);
        let mut raw_proofs = Vec::with_capacity(keys.len());
        let mut needs_cross_key = false;
        for key in &keys {
            let proof =
                self.key_invalid_proof(key, disjoint, &overlaps, memo, &mut needs_cross_key);
            if proof != Predicate::False {
                raw_proofs.push(proof);
            }
        }
        if needs_cross_key && keys.len() <= 4 {
            let combined = self.invalid(memo);
            if combined != Predicate::False {
                raw_proofs.push(combined);
            }
        }
        pack_invalid_proofs(raw_proofs, memo)
    }

    fn invalid(&self, memo: &PredicateMemo) -> Predicate {
        let mut failures = Vec::new();
        let mut survivors = vec![self.unknown.clone()];
        for Layout {
            condition,
            documents: _,
            terms: _,
            placeholders: _,
            source_mapped: _,
            invalid,
            local_unknown,
        } in &self.layouts
        {
            let invalid = if invalid.is_empty() {
                Predicate::False
            } else {
                memo.normalize(Predicate::Or(
                    invalid.iter().map(|term| term.condition.clone()).collect(),
                ))
            };
            failures.push(Predicate::all(vec![
                condition.clone(),
                local_unknown.negated(),
                invalid.clone(),
            ]));
            survivors.push(Predicate::all(vec![
                condition.clone(),
                Predicate::Or(vec![invalid.negated(), local_unknown.clone()]),
            ]));
        }
        memo.normalize(Predicate::all(vec![
            Predicate::Or(failures),
            Predicate::Or(survivors).negated(),
        ]))
    }

    fn opaque_block_text(&self, site: &super::ExecutedSite, memo: &PredicateMemo) -> bool {
        let condition = site.condition();
        if !memo.exactly_implies(&condition, &self.unknown.negated()) {
            return false;
        }
        let id = ObservationId {
            program: site.program,
            ordinal: site.ordinal,
            span: site.span,
        };
        let mut found = false;
        for layout in &self.layouts {
            if memo.exactly_implies(&condition, &layout.condition.negated()) {
                continue;
            }
            if layout.local_unknown != Predicate::False {
                return false;
            }
            for document in &layout.documents {
                let owned = &document.ownership;
                for segment in &owned.skeleton.segments {
                    if !segment.placeholder
                        || !layout
                            .terms
                            .get(segment.piece)
                            .and_then(NodeRef::node)
                            .is_some_and(|node| node.occurrences.contains(&id))
                    {
                        continue;
                    }
                    if !owned.nodes.iter().any(|node| {
                        node.kind == YamlNodeKind::BlockScalar
                            && node.span.start <= segment.range.start
                            && segment.range.end <= node.span.end
                    }) {
                        return false;
                    }
                    found = true;
                }
            }
        }
        found
    }

    fn plain_placement(
        &self,
        site: &super::ExecutedSite,
        memo: &PredicateMemo,
    ) -> PlainScalarPlacement {
        let condition = site.condition();
        if !memo.exactly_implies(&condition, &self.unknown.negated()) {
            return PlainScalarPlacement::Unknown;
        }
        let id = ObservationId {
            program: site.program,
            ordinal: site.ordinal,
            span: site.span,
        };
        let mut found = false;
        for layout in &self.layouts {
            if memo.exactly_implies(&condition, &layout.condition.negated()) {
                continue;
            }
            if layout.placeholders != 1
                || layout.local_unknown != Predicate::False
                || !layout.block_value(id)
            {
                return PlainScalarPlacement::Unknown;
            }
            found = true;
        }
        if found {
            PlainScalarPlacement::BlockValue
        } else {
            PlainScalarPlacement::Unknown
        }
    }
}

impl Layout {
    fn block_value(&self, id: ObservationId) -> bool {
        for document in &self.documents {
            for segment in &document.ownership.skeleton.segments {
                if !segment.placeholder
                    || !self
                        .terms
                        .get(segment.piece)
                        .and_then(NodeRef::node)
                        .is_some_and(|node| node.occurrences.contains(&id))
                {
                    continue;
                }
                if document.block_value(segment.range) {
                    return true;
                }
            }
        }
        false
    }
}

fn block_parent(
    document: &YamlOwnership,
    node: &helm_schema_syntax::YamlNode,
) -> Option<YamlNodeKind> {
    let parent = node.parent.and_then(|parent| document.nodes.get(parent))?;
    let mut ancestor = Some(parent);
    while let Some(node) = ancestor {
        if matches!(
            node.kind,
            YamlNodeKind::FlowMapping | YamlNodeKind::FlowPair | YamlNodeKind::FlowSequence
        ) {
            return None;
        }
        ancestor = node.parent.and_then(|parent| document.nodes.get(parent));
    }
    Some(parent.kind)
}

#[derive(Debug)]
pub(super) struct FilePlacement {
    outputs: Vec<OutputPlacement>,
    pub(super) failures: Vec<FailureProof>,
}

impl FilePlacement {
    #[cfg(test)]
    pub(super) fn abort_predicate(&self) -> Predicate {
        Predicate::Or(
            self.failures
                .iter()
                .map(
                    |FailureProof {
                         condition,
                         validity,
                     }| {
                        super::validity::conjoin(condition.clone(), validity.as_ref())
                    },
                )
                .collect(),
        )
        .normalize_boolean()
    }

    pub(super) fn documents<'a>(
        &'a self,
        roots: &'a BTreeSet<u64>,
    ) -> impl Iterator<Item = PlacedDocument<'a>> {
        self.outputs.iter().flat_map(move |output| {
            output.placed_documents().filter(move |placed| {
                placed.layout.terms.iter().any(|term| {
                    term.context
                        .iter()
                        .chain(term.node().into_iter().flat_map(|node| &node.occurrences))
                        .any(|id| roots.contains(&id.program))
                })
            })
        })
    }

    #[tracing::instrument(skip_all)]
    pub(super) fn seal(exits: &[Exit], output: FileOutput) -> Self {
        let mut syntax = SyntaxContexts::default();
        let mut outputs = Vec::new();
        let mut failures = Vec::new();
        let mut survivors = Vec::new();
        let mut failures_by_validity = BTreeMap::<_, Vec<Predicate>>::new();
        let mut direct_proofs = Vec::new();
        let continuing: Vec<(usize, Predicate)> = exits
            .iter()
            .enumerate()
            .filter(|&(_, exit)| super::output::exit_may_continue(exit))
            .map(|(index, exit)| (index, exit.state.active.file_survival_predicate()))
            .collect();
        for (exit_index, exit) in exits.iter().enumerate() {
            // A document that failed an earlier check already aborts at that check's own exit.
            let reached = exit.state.path_predicate();
            let condition = exit.state.active.file_survival_predicate();
            let memo = &exit.state.heap.arena.predicate_memo;
            let placement = seal_exit_placement(exit, &reached, output, &mut syntax);
            if super::output::exit_may_continue(exit) {
                let reached_disjoint = continuing.len() == 1
                    || continuing.iter().all(|(other, other_cond)| {
                        *other == exit_index
                            || !memo.may_be_true(Predicate::all(vec![
                                reached.clone(),
                                other_cond.clone(),
                            ]))
                    });
                let condition_disjoint = !reached_disjoint
                    && continuing.iter().all(|(other, other_cond)| {
                        *other == exit_index
                            || !memo.may_be_true(Predicate::all(vec![
                                condition.clone(),
                                other_cond.clone(),
                            ]))
                    });
                if reached_disjoint || condition_disjoint {
                    for term in placement.invalid_proofs(memo) {
                        let proof = if reached_disjoint {
                            memo.normalize(Predicate::all(vec![reached.clone(), term]))
                        } else {
                            memo.normalize(Predicate::all(vec![
                                reached.clone(),
                                condition.clone(),
                                term,
                            ]))
                        };
                        if proof != Predicate::False {
                            let validity = exit.state.validity_reading(&proof, BTreeSet::new);
                            direct_proofs.push(FailureProof {
                                condition: proof,
                                validity,
                            });
                        }
                    }
                } else {
                    let invalid = placement.invalid(memo);
                    failures.push(Predicate::all(vec![reached, invalid.clone()]));
                    survivors.push(Predicate::all(vec![condition, invalid.negated()]));
                }
                // A partially covered abort still proves failure on any input subset certified
                // sufficient to take every exported branch link on its path.
                if matches!(exit.flow, Flow::Abort(_))
                    && let Some(sufficient) = exit.state.active.sufficient_exported_predicate()
                {
                    let validity = exit.state.validity_reading(&sufficient, BTreeSet::new);
                    failures_by_validity
                        .entry(validity)
                        .or_default()
                        .push(sufficient);
                }
            } else {
                // An exact terminal path proves an abort on its own. The validity of sibling
                // exits cannot affect that proof.
                let validity = exit.state.validity_reading(&reached, BTreeSet::new);
                failures_by_validity
                    .entry(validity)
                    .or_default()
                    .push(reached);
            }
            outputs.push(placement);
        }
        let failures = seal_failure_proofs(
            exits,
            failures,
            survivors,
            failures_by_validity,
            direct_proofs,
        );
        Self { outputs, failures }
    }

    pub(super) fn certify_sites(&self, exits: &mut [Exit]) {
        for (exit, placement) in exits.iter_mut().zip(&self.outputs) {
            if !matches!(exit.flow, Flow::Normal(_)) {
                continue;
            }
            let state = &mut exit.state;
            state.text_sites.update_each(|site| {
                if !site.rendered_unchanged {
                    return None;
                }
                let id = ObservationId {
                    program: site.program,
                    ordinal: site.ordinal,
                    span: site.span,
                };
                if placement.markers.affected.contains(&id)
                    || (placement.markers.incomplete && may_be_stripped(&site.bytes))
                {
                    let mut updated = site.clone();
                    updated.rendered_unchanged = false;
                    return Some(updated);
                }
                None
            });
            let opaque_sites = state
                .sites
                .iter()
                .filter(|site| {
                    !state.output_widened
                        && site.rendered
                        && site.rendered_unchanged
                        && site.coverage_exact()
                        && placement.opaque_block_text(site, &state.heap.arena.predicate_memo)
                })
                .cloned()
                .collect::<Vec<_>>();
            for site in opaque_sites {
                state.record_opaque_site(&site);
            }
            let output_widened = state.output_widened;
            let program = state.program;
            let predicate_memo = &state.heap.arena.predicate_memo;
            state.sites.update_each(|site| {
                let id = ObservationId {
                    program: site.program,
                    ordinal: site.ordinal,
                    span: site.span,
                };
                let strip = site.rendered_unchanged
                    && site.rendered
                    && (placement.markers.affected.contains(&id)
                        || (placement.markers.incomplete
                            && site
                                .value
                                .exact_text()
                                .is_none_or(|text| may_be_stripped(&text))));
                let plain_scalar_placement = if !output_widened
                    && site.program == program
                    && site.rendered
                    && site.coverage_exact()
                    && !site.condition().contains_approximation()
                {
                    placement.plain_placement(site, predicate_memo)
                } else {
                    PlainScalarPlacement::Unknown
                };
                if !strip && plain_scalar_placement == site.plain_scalar_placement {
                    return None;
                }
                let mut updated = site.clone();
                if strip {
                    updated.rendered_unchanged = false;
                }
                updated.plain_scalar_placement = plain_scalar_placement;
                Some(updated)
            });
        }
    }
}

fn pack_invalid_proofs(raw_proofs: Vec<Predicate>, memo: &PredicateMemo) -> Vec<Predicate> {
    // Pack small proofs together when their union stays compact in the BDD,
    // splitting only when combining independent sites would exhaust BDD work.
    let mut packed = Vec::with_capacity(raw_proofs.len());
    let mut current: Option<Predicate> = None;
    for proof in raw_proofs {
        if let Some(acc) = current.take() {
            let mut budget = 4_096_usize;
            if let Some(merged) =
                memo.normalize_bounded(Predicate::Or(vec![acc.clone(), proof.clone()]), &mut budget)
            {
                current = Some(merged);
            } else {
                packed.push(acc);
                current = Some(proof);
            }
        } else {
            current = Some(proof);
        }
    }
    if let Some(acc) = current {
        packed.push(acc);
    }
    packed
}

fn seal_exit_placement(
    exit: &Exit,
    reached: &Predicate,
    output: FileOutput,
    syntax: &mut SyntaxContexts,
) -> OutputPlacement {
    if !matches!(exit.flow, Flow::Normal(_)) {
        return OutputPlacement {
            layouts: Vec::new(),
            unknown: Predicate::True,
            markers: MarkerProvenance::default(),
        };
    }
    let memo = &exit.state.heap.arena.predicate_memo;
    let mut remaining = 2048;
    let mut placement = OutputPlacement::bounded(
        PlacementSource {
            graph: &Rc::new(exit.state.output.clone()),
            condition: reached,
            decision_scope: exit.state.heap.arena.decision_scope.get(),
        },
        memo,
        output,
        syntax,
        &exit.state.heap.arena.input_paths.borrow(),
        &exit.state.heap.arena.input_objects.borrow(),
        &mut remaining,
    );
    stamp_document_validities(exit, reached, &mut placement.layouts);
    // A surviving exit can own a header even when the opposite branch aborted.
    if !exit.state.active.coverage_exact() {
        let capabilities = exit
            .state
            .active
            .links()
            .into_iter()
            .filter_map(|link| {
                let super::DecisionEdge { test, taken } = link.edge();
                Some(SelectedCapability {
                    guard: test.placement_capability(*taken)?,
                    survival: link.kind().is_survival(),
                })
            })
            .collect::<Vec<_>>();
        for document in placement
            .layouts
            .iter_mut()
            .flat_map(|layout| &mut layout.documents)
        {
            document
                .selections
                .extend(capabilities.iter().cloned().map(|capability| SelectedSpan {
                    range: Span::new(0, document.ownership.skeleton.text.len()),
                    condition: Predicate::True,
                    capability: Some(capability),
                    local: false,
                }));
        }
    }
    placement
}

/// Stamps each placed document with validity scoped only to the chart instances that document's
/// reachable prefix, guards, and terms actually read (ADR 0072 §2).
fn stamp_document_validities(exit: &Exit, reached: &Predicate, layouts: &mut [Layout]) {
    if exit.state.validity.is_empty() {
        return;
    }
    if !exit.state.validity.has_instance_scopes() {
        let shared = exit
            .state
            .heap
            .arena
            .validity_of(&exit.state.validity, |_| true);
        for document in layouts
            .iter_mut()
            .flat_map(|layout| layout.documents.iter_mut())
        {
            document.validity.clone_from(&shared);
        }
        return;
    }
    let arena = &exit.state.heap.arena;
    let instance = super::operations::executing_values_path(&exit.state);
    let mut cache =
        super::validity::ScopeMaskCache::new(arena, &exit.state.validity, instance.as_ref());
    let reached_summary = cache.predicate_summary(reached);
    let output_parts_summary = cache.parts_summary(&exit.state.output.parts);
    for layout in layouts {
        let layout_summary = reached_summary
            .join(cache.predicate_summary(&layout.condition))
            .join(cache.predicate_summary(&layout.local_unknown));
        stamp_layout_validities(
            exit,
            reached,
            instance.as_ref(),
            layout,
            layout_summary,
            output_parts_summary,
            &mut cache,
        );
    }
}

fn stamp_layout_validities<'a>(
    exit: &'a Exit,
    reached: &Predicate,
    instance: Option<&ValuesPath>,
    layout: &mut Layout,
    layout_summary: super::validity::ScopeSummary,
    output_parts_summary: super::validity::ScopeSummary,
    cache: &mut super::validity::ScopeMaskCache<'a>,
) {
    let arena = &exit.state.heap.arena;
    let memo = &arena.predicate_memo;
    let next_starts: Vec<Option<usize>> = (0..layout.documents.len())
        .map(|index| layout.documents.get(index + 1).map(|next| next.scope.start))
        .collect();
    let doc_summaries: Vec<super::validity::ScopeSummary> = layout
        .documents
        .iter()
        .zip(next_starts.iter().copied())
        .map(|(document, next_start)| {
            document_scope_summary(
                layout,
                document,
                next_start,
                layout_summary,
                output_parts_summary,
                cache,
            )
        })
        .collect();
    for ((document, next_start), doc_summary) in layout
        .documents
        .iter_mut()
        .zip(next_starts)
        .zip(doc_summaries)
    {
        if !doc_summary.any_read {
            document.validity = arena.validity_for_zero_reads(&exit.state.validity);
            continue;
        }
        if !doc_summary.has_unselected_scope(cache.root_mask()) {
            document.validity = exit.state.validity.root().cloned();
            continue;
        }
        let doc_cond =
            if layout.condition == Predicate::True && document.condition == Predicate::True {
                reached.clone()
            } else {
                memo.normalize(Predicate::all(vec![
                    reached.clone(),
                    layout.condition.clone(),
                    document.condition.clone(),
                ]))
            };
        let uncond_summary =
            document_unconditional_summary(&doc_cond, &layout.local_unknown, document, cache);
        let shared_mask = cache.shared_global_mask();
        let uncond_mask = cache.root_mask() | uncond_summary.unconditional_mask(shared_mask);
        if !uncond_summary.overflow
            && !uncond_summary.has_conditional_shared_global(shared_mask)
            && !doc_summary.has_unselected_scope(uncond_mask)
        {
            document.validity = arena.validity_for_scope_mask(&exit.state.validity, uncond_mask);
            continue;
        }
        let refuter = arena.root_validity_refuter(&exit.state.validity);
        let mut collector =
            super::validity::ConditionalInputCollector::new(arena, &doc_cond, &refuter, cache);
        record_document_unconditional_predicates(
            &doc_cond,
            &layout.local_unknown,
            document,
            &mut collector,
        );
        collect_document_unknown_inputs(
            exit,
            layout.source_mapped,
            &layout.local_unknown,
            document,
            memo,
            &mut collector,
        );
        collect_document_term_inputs(
            layout.source_mapped,
            &layout.terms,
            document,
            next_start,
            &mut collector,
        );
        let reads = collector.finish();
        document.validity =
            arena.validity_reading_conditional(&exit.state.validity, &reads, instance);
    }
}

fn record_document_unconditional_predicates(
    doc_cond: &Predicate,
    layout_local_unknown: &Predicate,
    document: &DocumentLayout,
    collector: &mut super::validity::ConditionalInputCollector<'_, '_, '_>,
) {
    collector.record_unconditional_predicate(doc_cond);
    collector.record_unconditional_predicate(layout_local_unknown);
    for boundary in &document.boundaries {
        collector.record_unconditional_predicate(&boundary.preserved);
        collector.record_unconditional_predicate(&boundary.self_preserved);
    }
    for selection in &document.selections {
        collector.record_unconditional_predicate(&selection.condition);
    }
    for unknown in &document.local_unknowns {
        collector.record_unconditional_predicate(&unknown.condition);
    }
}

fn collect_document_term_inputs(
    source_mapped: bool,
    terms: &[NodeRef],
    document: &DocumentLayout,
    next_start: Option<usize>,
    collector: &mut super::validity::ConditionalInputCollector<'_, '_, '_>,
) {
    let has_local_selections = source_mapped
        && document
            .selections
            .iter()
            .any(|selection| selection.local && selection.capability.is_none());
    let mut piece_ranges: AHashMap<usize, Vec<Span>> = AHashMap::new();
    if has_local_selections {
        for segment in &document.ownership.skeleton.segments {
            piece_ranges
                .entry(segment.piece)
                .or_default()
                .push(segment.range);
        }
    }
    for (piece, term) in terms.iter().enumerate() {
        if source_mapped && next_start.is_some_and(|end| term.start >= end) {
            continue;
        }
        let Some(node) = term.node() else {
            continue;
        };
        let local_guard = if has_local_selections && term.start >= document.scope.start {
            piece_ranges.get(&piece).map_or(Predicate::True, |ranges| {
                local_piece_guard(&document.selections, ranges)
            })
        } else {
            Predicate::True
        };
        collector.collect_output_node(node, &local_guard);
    }
}

fn document_unconditional_summary(
    doc_cond: &Predicate,
    layout_local_unknown: &Predicate,
    document: &DocumentLayout,
    cache: &mut super::validity::ScopeMaskCache<'_>,
) -> super::validity::ScopeSummary {
    let mut acc = cache
        .predicate_summary(doc_cond)
        .join(cache.predicate_summary(layout_local_unknown));
    for boundary in &document.boundaries {
        acc = acc
            .join(cache.predicate_summary(&boundary.preserved))
            .join(cache.predicate_summary(&boundary.self_preserved));
    }
    for selection in &document.selections {
        acc = acc.join(cache.predicate_summary(&selection.condition));
    }
    for unknown in &document.local_unknowns {
        acc = acc.join(cache.predicate_summary(&unknown.condition));
    }
    acc
}

fn document_scope_summary(
    layout: &Layout,
    document: &DocumentLayout,
    next_start: Option<usize>,
    layout_summary: super::validity::ScopeSummary,
    output_parts_summary: super::validity::ScopeSummary,
    cache: &mut super::validity::ScopeMaskCache<'_>,
) -> super::validity::ScopeSummary {
    let mut acc = layout_summary.join(cache.predicate_summary(&document.condition));
    for boundary in &document.boundaries {
        acc = acc
            .join(cache.predicate_summary(&boundary.preserved))
            .join(cache.predicate_summary(&boundary.self_preserved));
    }
    for selection in &document.selections {
        acc = acc.join(cache.predicate_summary(&selection.condition));
    }
    for unknown in &document.local_unknowns {
        acc = acc.join(cache.predicate_summary(&unknown.condition));
    }
    if (layout.source_mapped && document.scope.start == 0 && !document.local_unknowns.is_empty())
        || (!(layout.source_mapped && document.scope.start == 0)
            && layout.local_unknown != Predicate::False)
    {
        acc = acc.join(output_parts_summary);
    }
    for term in &layout.terms {
        if layout.source_mapped && next_start.is_some_and(|end| term.start >= end) {
            continue;
        }
        let Some(node) = term.node() else {
            continue;
        };
        acc = acc.join(cache.output_node_summary(node));
    }
    acc
}

fn collect_document_unknown_inputs(
    exit: &Exit,
    source_mapped: bool,
    layout_local_unknown: &Predicate,
    document: &DocumentLayout,
    memo: &PredicateMemo,
    collector: &mut super::validity::ConditionalInputCollector<'_, '_, '_>,
) {
    if source_mapped && document.scope.start == 0 {
        let feasible: Vec<Predicate> = document
            .local_unknowns
            .iter()
            .filter_map(|unknown| collector.is_feasible_under_root(&unknown.condition))
            .collect();
        if !feasible.is_empty() {
            let combined = match feasible.as_slice() {
                [single] => single.clone(),
                _ => memo.normalize(Predicate::Or(feasible)),
            };
            collector.collect_parts(&exit.state.output.parts, &combined);
        }
    } else if *layout_local_unknown != Predicate::False
        && let Some(guard) = collector.is_feasible_under_root(layout_local_unknown)
    {
        collector.collect_parts(&exit.state.output.parts, &guard);
    }
}

/// The selection guard for one placed piece in `document`, returning `True` whenever any segment
/// is zero-width or uncovered by a capability-free local selection.
fn local_piece_guard(selections: &[SelectedSpan], ranges: &[Span]) -> Predicate {
    let mut guards = Vec::with_capacity(ranges.len());
    for &range in ranges {
        if range.start >= range.end {
            return Predicate::True;
        }
        let span_guard = Predicate::all(
            selections
                .iter()
                .filter(|selection| {
                    selection.local
                        && selection.capability.is_none()
                        && selection.range.start <= range.start
                        && range.end <= selection.range.end
                })
                .map(|selection| selection.condition.clone())
                .collect(),
        );
        if span_guard == Predicate::True {
            return Predicate::True;
        }
        guards.push(span_guard);
    }
    match guards.as_slice() {
        [] => Predicate::True,
        [single] => single.clone(),
        _ => Predicate::Or(guards),
    }
}

fn append_direct_proofs(
    arena: &super::Arena,
    direct_proofs: Vec<FailureProof>,
    proofs: &mut Vec<FailureProof>,
) {
    let abort_count = proofs.len();
    let mut direct: Vec<_> = direct_proofs
        .into_iter()
        .map(|proof| {
            let count = arena.validity_atom_count(proof.validity.as_ref());
            (count, proof)
        })
        .collect();
    direct.sort_by(|(left_count, left), (right_count, right)| {
        left_count
            .cmp(right_count)
            .then_with(|| left.validity.cmp(&right.validity))
            .then_with(|| left.condition.cmp(&right.condition))
    });
    for (
        _,
        FailureProof {
            condition,
            validity,
        },
    ) in direct
    {
        if condition == Predicate::False {
            continue;
        }
        let covered: Vec<Predicate> = proofs
            .get(..abort_count)
            .unwrap_or_default()
            .iter()
            .filter(|existing| {
                arena.validity_implies(validity.as_ref(), existing.validity.as_ref())
            })
            .map(|existing| existing.condition.clone())
            .collect();
        if !covered.is_empty()
            && arena
                .predicate_memo
                .exactly_implies(&condition, &Predicate::Or(covered))
        {
            continue;
        }
        if proofs
            .get(abort_count..)
            .unwrap_or_default()
            .iter()
            .any(|existing| {
                existing.condition == condition
                    && arena.validity_implies(validity.as_ref(), existing.validity.as_ref())
            })
        {
            continue;
        }
        proofs.push(FailureProof {
            condition,
            validity,
        });
    }
}

fn seal_failure_proofs(
    exits: &[Exit],
    failures: Vec<Predicate>,
    survivors: Vec<Predicate>,
    mut failures_by_validity: BTreeMap<Option<Validity>, Vec<Predicate>>,
    direct_proofs: Vec<FailureProof>,
) -> Vec<FailureProof> {
    let abort = Predicate::all(vec![
        Predicate::Or(failures),
        Predicate::Or(survivors).negated(),
    ]);
    let Some(exit) = exits.first() else {
        let mut proofs: Vec<FailureProof> = failures_by_validity
            .into_iter()
            .filter_map(|(validity, failures)| {
                let condition = Predicate::Or(failures).normalize_boolean();
                (condition != Predicate::False).then_some(FailureProof {
                    condition,
                    validity,
                })
            })
            .collect();
        proofs.extend(direct_proofs);
        return proofs;
    };
    let arena = &exit.state.heap.arena;
    let abort = arena.predicate_memo.normalize(abort);
    if abort != Predicate::False {
        let validity = arena.conjoined_validity(
            exits
                .iter()
                .map(|exit| exit.state.validity_reading(&abort, BTreeSet::new)),
        );
        failures_by_validity
            .entry(validity)
            .or_default()
            .push(abort);
    }
    certain_flow_abort(arena, exits, &mut failures_by_validity);
    // Order proofs from fewest validity atoms (`None` first) to most so any condition already
    // proved under a weaker (implied) validity is subtracted before emitting stronger proofs.
    let mut entries: Vec<_> = failures_by_validity
        .into_iter()
        .map(|(validity, failures)| {
            let count = arena.validity_atom_count(validity.as_ref());
            (count, validity, failures)
        })
        .collect();
    entries.sort_by(|(left_count, left_val, _), (right_count, right_val, _)| {
        left_count
            .cmp(right_count)
            .then_with(|| left_val.cmp(right_val))
    });
    let mut proofs: Vec<FailureProof> = Vec::with_capacity(entries.len() + direct_proofs.len());
    for (_, validity, failures) in entries {
        let condition = arena.predicate_memo.normalize(Predicate::Or(failures));
        if condition == Predicate::False {
            continue;
        }
        let covered: Vec<Predicate> = proofs
            .iter()
            .filter(|existing| {
                arena.validity_implies(validity.as_ref(), existing.validity.as_ref())
            })
            .map(|existing| existing.condition.clone())
            .collect();
        if !covered.is_empty()
            && arena
                .predicate_memo
                .exactly_implies(&condition, &Predicate::Or(covered))
        {
            continue;
        }
        proofs.push(FailureProof {
            condition,
            validity,
        });
    }
    append_direct_proofs(arena, direct_proofs, &mut proofs);
    proofs
}

/// Aborts can cover both arms of a decision that has no input predicate. Join
/// the runtime regions before projecting a sufficient predicate over input.
fn certain_flow_abort(
    arena: &super::Arena,
    exits: &[Exit],
    proofs: &mut BTreeMap<Option<Validity>, Vec<Predicate>>,
) {
    if !exits.iter().any(|exit| {
        matches!(exit.flow, Flow::Abort(_)) && !exit.state.active.exported_coverage_exact()
    }) {
        return;
    }
    let mut aborted = RuntimeGuard::False;
    let mut continued = RuntimeGuard::False;
    let mut abort_exits: Vec<&Exit> = Vec::new();
    let mut by_validity: BTreeMap<Option<Validity>, (RuntimeGuard, Vec<&Exit>)> = BTreeMap::new();
    for exit in exits {
        let active = &exit.state.active;
        if matches!(exit.flow, Flow::Abort(_)) {
            let guard = arena.exported_path_guard(active);
            aborted = arena.union_runtime_guards(&aborted, &guard);
            abort_exits.push(exit);
            let validity = exit
                .state
                .validity_reading(&active.exported_predicate(), BTreeSet::new);
            let (group_guard, group_exits) = by_validity
                .entry(validity)
                .or_insert_with(|| (RuntimeGuard::False, Vec::new()));
            *group_guard = arena.union_runtime_guards(group_guard, &guard);
            group_exits.push(exit);
        } else {
            continued = arena.union_runtime_guards(
                &continued,
                &arena.runtime_path(&active.file_survival_edges()),
            );
        }
    }
    let stopped = arena.complement_runtime_guard(&continued);
    let proof = |aborted: &RuntimeGuard| {
        let ended = arena.intersect_runtime_guards(aborted, &stopped);
        arena.budget_test(ended).when_true.clone()
    };
    let group_count = by_validity.len();
    // Every group excludes the same survivors. Independent proofs retain only their own abort
    // exits' validity (never polluted by a later `tpl` on a surviving `Normal` exit), while the
    // joint proof across multiple abort groups can also discharge complementary unknown choices.
    for (_, (guard, group_exits)) in by_validity {
        let condition = proof(&guard);
        if condition != Predicate::False {
            let validity = arena.conjoined_validity(
                group_exits
                    .iter()
                    .map(|exit| exit.state.validity_reading(&condition, BTreeSet::new)),
            );
            proofs.entry(validity).or_default().push(condition);
        }
    }
    if group_count > 1 {
        let joint = proof(&aborted);
        if joint != Predicate::False {
            let validity = arena.conjoined_validity(
                abort_exits
                    .iter()
                    .map(|exit| exit.state.validity_reading(&joint, BTreeSet::new)),
            );
            proofs.entry(validity).or_default().push(joint);
        }
    }
}

struct LayoutBuilder<'a> {
    layouts: Vec<Layout>,
    unknown: Vec<Predicate>,
    /// The losses behind `unknown`, for reporting only.
    lost: std::cell::RefCell<Vec<&'static crate::losses::Lost>>,
    remaining: usize,
    lexical: LexicalTransfers<'a>,
    root_condition: Predicate,
    output: FileOutput,
    decision_scope: u64,
    markers: MarkerProvenance,
    memo: &'a PredicateMemo,
    syntax: &'a mut SyntaxContexts,
}

#[derive(Clone)]
struct FrozenSpelling {
    text: Option<String>,
    independent: bool,
}

#[derive(Clone)]
struct LayoutContext {
    skeleton: Skeleton,
    terms: Vec<NodeRef>,
    selections: Vec<SelectedSpan>,
    local_unknowns: Vec<LocalUnknownSpan>,
    condition: Predicate,
}

#[derive(Clone)]
struct LayoutContexts {
    known: Vec<LayoutContext>,
    unknown: Predicate,
}

impl LayoutContexts {
    fn empty_prefix() -> Self {
        Self {
            known: vec![LayoutContext::empty()],
            unknown: Predicate::False,
        }
    }
}

#[derive(PartialEq, Eq)]
struct LayoutVariant {
    condition: Predicate,
    spelling: String,
    segments: Vec<SkeletonSegment>,
    serializers: Vec<Option<SerializerSpelling>>,
}

struct CompletedLayout {
    context: LayoutContext,
    documents: Option<ManifestChunks>,
    removed: Vec<Span>,
}

/// The manifest chunks Helm splits one skeleton into.
#[derive(Clone, Debug, Default)]
struct ManifestChunks {
    /// The chunks whose first document the pinned reader owns.
    owned: Vec<DocumentLayout>,
    /// The scopes of exact chunks Helm refuses to decode.
    rejected: Vec<Span>,
}

impl ManifestChunks {
    /// Whether a refused exact chunk aborts the render wherever its layout is selected.
    /// Chunk boundaries also depend on earlier rendered bytes, so merged local alternatives
    /// preceding a chunk leave its rejection undecided.
    fn refusal(&self, selections: &[SelectedSpan], removed: &[Span]) -> Predicate {
        decided(self.rejected.iter().any(|scope| {
            !selections.iter().any(|selection| {
                selection.local && (!removed.is_empty() || selection.range.start < scope.end)
            })
        }))
    }
}

struct CompletionCandidate {
    piece: usize,
    scalar_only: bool,
}

fn completion_candidates(
    context: &LayoutContext,
    documents: &[DocumentLayout],
    output: FileOutput,
) -> Vec<CompletionCandidate> {
    let trailing_limit = matches!(output, FileOutput::YamlDocument)
        .then(|| documents.first().map(|doc| doc.scope.end))
        .flatten();
    let flow_pieces = documents
        .iter()
        .flat_map(|document| serialization_sites(&document.ownership, &[], &context.terms))
        .filter(|site| site.position.flow.is_some())
        .map(|site| site.piece)
        .collect::<BTreeSet<_>>();
    let mut candidates = Vec::new();
    for (piece, reference) in context
        .terms
        .iter()
        .enumerate()
        .filter(|(_, term)| term.serializer.is_some())
    {
        let Some(segment) = context
            .skeleton
            .segments
            .iter()
            .find(|segment| segment.placeholder && segment.piece == piece)
        else {
            continue;
        };
        if trailing_limit.is_some_and(|end| segment.range.start >= end) {
            continue;
        }
        let owner = documents.iter().find(|document| {
            document.scope.start <= segment.range.start && segment.range.end <= document.scope.end
        });
        let flow_scalar = flow_pieces.contains(&piece)
            && reference.serializer.is_some_and(|spelling| {
                spelling.shape != PayloadShape::Scalar && !spelling.flow_node
            });
        if owner.is_none()
            && reference
                .serializer
                .is_some_and(|spelling| spelling.shape != PayloadShape::Mapping)
        {
            continue;
        }
        if owner.is_none() || flow_scalar {
            candidates.push(CompletionCandidate {
                piece,
                scalar_only: flow_scalar,
            });
        }
    }
    candidates
}

#[derive(Clone, Copy)]
enum Enclosing<'a> {
    Root,
    Layer {
        outer: &'a Enclosing<'a>,
        prefixes: &'a [LayoutContext],
    },
}

impl<'a> Enclosing<'a> {
    fn push(&'a self, prefixes: &'a [LayoutContext]) -> Self {
        if prefixes.is_empty()
            || prefixes
                .iter()
                .all(|layout| layout.skeleton.text.is_empty())
        {
            *self
        } else {
            Self::Layer {
                outer: self,
                prefixes,
            }
        }
    }

    fn ends_with_newline(self, prefixes: &[LayoutContext]) -> bool {
        if prefixes.is_empty() {
            return match self {
                Self::Root => false,
                Self::Layer { outer, prefixes } => outer.ends_with_newline(prefixes),
            };
        }
        prefixes.iter().all(|layout| {
            if layout.skeleton.text.is_empty() {
                match self {
                    Self::Root => false,
                    Self::Layer { outer, prefixes } => outer.ends_with_newline(prefixes),
                }
            } else {
                layout.skeleton.text.ends_with('\n')
            }
        })
    }
}

#[derive(Clone, Copy)]
struct WalkScope<'a> {
    graph: &'a Rc<TextBuffer>,
    indentation: usize,
    tail: Continuation,
    enclosing: Enclosing<'a>,
}

impl LayoutBuilder<'_> {
    #[tracing::instrument(skip_all, name = "walk_layouts")]
    fn walk(
        &mut self,
        scope: WalkScope<'_>,
        context: &Rc<Vec<ObservationId>>,
        ambient: &Predicate,
        mut contexts: LayoutContexts,
    ) -> LayoutContexts {
        let WalkScope {
            graph,
            indentation,
            tail,
            enclosing,
        } = scope;
        if !self.feasible(ambient, &Predicate::True) {
            return LayoutContexts {
                known: Vec::new(),
                unknown: contexts.unknown,
            };
        }
        let mut suffixes = None;
        let mut next_index = 0;
        for (index, output) in graph.parts.iter().enumerate() {
            if index < next_index {
                continue;
            }
            if contexts.known.is_empty() {
                break;
            }
            if !matches!(output.content(), TextPart::Bytes(_)) {
                if self.remaining == 0 {
                    if let Some(end) = self.degrade_locally(
                        scope,
                        index,
                        &mut suffixes,
                        &mut contexts,
                        &Predicate::True,
                        lost!(LayoutLocalDegradation, LayoutWork),
                    ) {
                        next_index = end;
                        continue;
                    }
                    self.lose(lost!(LayoutBudget, LayoutWork));
                    contexts.unknown = self.memo.normalize(Predicate::Or(
                        std::iter::once(contexts.unknown)
                            .chain(contexts.known.drain(..).map(|layout| layout.condition))
                            .collect(),
                    ));
                    break;
                }
                self.remaining -= 1;
            }
            let node = NodeRef {
                buffer: Rc::clone(graph),
                index,
                start: 0,
                indentation,
                context: Rc::clone(context),
                serializer: None,
            };
            match output.content() {
                TextPart::Select { decision, yes, no } => {
                    let following = self.following(&node, tail, &mut suffixes, &Predicate::True);
                    let active = self.active(&contexts, ambient);
                    let branch_enclosing = enclosing.push(&contexts.known);
                    let mut delta = self.choices(
                        decision,
                        [yes, no],
                        &node,
                        &active,
                        following,
                        branch_enclosing,
                    );
                    self.local_choices(&contexts, &mut delta, following, &node, tail, enclosing);
                    let (next, jumped) =
                        self.then_or_degrade(contexts, delta, ambient, scope, index, &mut suffixes);
                    contexts = next;
                    if let Some(end) = jumped {
                        next_index = end;
                    }
                }
                TextPart::Frozen(value) => {
                    let (next, jumped) =
                        self.walk_frozen(value, &node, ambient, contexts, scope, &mut suffixes);
                    contexts = next;
                    if let Some(end) = jumped {
                        next_index = end;
                    }
                }
                TextPart::Bytes(bytes) => self.append(&mut contexts, bytes, false, &node),
                TextPart::Unknown(_) | TextPart::Repeat(_) => {
                    self.append(&mut contexts, "00000000", true, &node);
                }
            }
        }
        contexts
    }

    fn walk_frozen(
        &mut self,
        value: &FrozenValue,
        node: &NodeRef,
        ambient: &Predicate,
        mut contexts: LayoutContexts,
        scope: WalkScope<'_>,
        suffixes: &mut Option<Vec<Continuation>>,
    ) -> (LayoutContexts, Option<usize>) {
        let WalkScope {
            graph: _,
            indentation,
            tail,
            enclosing,
        } = scope;
        let spelling = self.syntax.frozen_spelling(value);
        if let Some(text) = &spelling.text
            && spelling.independent
        {
            self.append(&mut contexts, text, false, node);
            return (contexts, None);
        }
        let following = self.following(node, tail, suffixes, &Predicate::True);
        let (payload, shape) =
            self.payload_for(value, &contexts.known, enclosing, following, indentation);
        if (payload.known.is_empty() || payload.unknown != Predicate::False)
            && let Some(capture) =
                captured_layout(value, following != Continuation::Opaque, &mut 128)
        {
            return (
                self.capture(&capture, node, ambient, following, contexts, enclosing),
                None,
            );
        }
        if !payload.known.is_empty() {
            let delta = self.payload_layouts(payload, shape, node);
            return self.then_or_degrade(contexts, delta, ambient, scope, node.index, suffixes);
        }
        let mut delta = if matches!(value.value.node.as_ref(), ValueNode::Select { .. })
            && let Some(output) = node.node()
            && let Some(selected) = line_start_choices(value, &output.occurrences, &mut 32)
        {
            let active = self.active(&contexts, ambient);
            self.walk(
                WalkScope {
                    graph: &selected,
                    indentation,
                    tail: following,
                    enclosing: enclosing.push(&contexts.known),
                },
                &node.context,
                &active,
                LayoutContexts::empty_prefix(),
            )
        } else {
            let text = spelling.text;
            self.append(
                &mut contexts,
                text.as_deref().unwrap_or("00000000"),
                text.is_none(),
                node,
            );
            return (contexts, None);
        };
        self.local_choices(&contexts, &mut delta, following, node, tail, enclosing);
        self.then_or_degrade(contexts, delta, ambient, scope, node.index, suffixes)
    }

    fn following(
        &mut self,
        node: &NodeRef,
        following: Continuation,
        suffixes: &mut Option<Vec<Continuation>>,
        condition: &Predicate,
    ) -> Continuation {
        if matches!(self.output, FileOutput::Text) {
            return Continuation::End;
        }
        let trailing = node.buffer.parts.len() - node.index - 1;
        suffixes
            .get_or_insert_with(|| {
                let mut remaining = self.remaining;
                let mut next = following;
                let mut continuations = vec![next];
                for part in node.buffer.parts.iter().rev().take(trailing) {
                    next = self.preceding(part, node.indentation, next, condition, &mut remaining);
                    continuations.push(next);
                }
                continuations
            })
            .get(trailing)
            .copied()
            .unwrap_or(Continuation::Opaque)
    }

    #[tracing::instrument(skip_all)]
    fn payload_layouts(
        &self,
        payload: Spellings,
        shape: PayloadShape,
        node: &NodeRef,
    ) -> LayoutContexts {
        let mut spellings = BTreeMap::<(String, bool), Vec<Predicate>>::new();
        for arm in payload.known {
            spellings
                .entry((arm.bytes, arm.flow_node))
                .or_default()
                .push(arm.condition);
        }
        let mut delta = LayoutContexts {
            known: Vec::new(),
            unknown: Predicate::False,
        };
        for ((spelling, flow_node), guards) in spellings {
            let mut layout = LayoutContext::empty();
            layout.condition = self.memo.normalize(Predicate::Or(guards));
            let mut node = node.clone();
            let ok = if is_yaml_whitespace(&spelling) {
                if layout.append(&spelling, false, node) {
                    layout.selections.push(SelectedSpan {
                        range: Span::new(0, layout.skeleton.text.len()),
                        local: false,
                        condition: layout.condition.clone(),
                        capability: None,
                    });
                    true
                } else {
                    false
                }
            } else {
                node.serializer = Some(SerializerSpelling { shape, flow_node });
                layout.append_selected(&spelling, node)
            };
            if ok {
                delta.known.push(layout);
            } else {
                self.lose(lost!(LayoutUnreadable));
                delta.unknown = Predicate::True;
            }
        }
        if payload.unknown != Predicate::False {
            let mut layout = LayoutContext::empty();
            layout.condition = payload.unknown;
            if layout.append_selected("00000000", node.clone()) {
                delta.known.push(layout);
            } else {
                self.lose(lost!(LayoutUnreadable));
                delta.unknown = Predicate::True;
            }
        }
        delta
    }

    fn capture(
        &mut self,
        capture: &CapturedLayout,
        node: &NodeRef,
        ambient: &Predicate,
        following: Continuation,
        mut contexts: LayoutContexts,
        enclosing: Enclosing<'_>,
    ) -> LayoutContexts {
        self.append(&mut contexts, &capture.prefix, false, node);
        let occurrences = node
            .node()
            .into_iter()
            .flat_map(|output| &output.occurrences);
        self.walk(
            WalkScope {
                graph: &capture.graph,
                indentation: node.indentation.saturating_add(capture.indentation),
                tail: following,
                enclosing,
            },
            &Rc::new(node.context.iter().chain(occurrences).copied().collect()),
            ambient,
            contexts,
        )
    }

    fn payload(&mut self, value: &FrozenValue) -> Spellings {
        // Each spelling probe uses a local allowance so one non-serializer expression
        // never drains the file's layout walk budget (ADR 0072 §10).
        let mut local = 256_usize;
        self.syntax
            .payload(value, PayloadShape::Mapping, &mut local)
    }

    fn payload_for(
        &mut self,
        value: &FrozenValue,
        prefixes: &[LayoutContext],
        enclosing: Enclosing<'_>,
        following: Continuation,
        indentation: usize,
    ) -> (Spellings, PayloadShape) {
        let mapping = self.payload(value);
        if matches!(self.output, FileOutput::Text) || prefixes.is_empty() {
            return (mapping, PayloadShape::Mapping);
        }
        let ends_with_newline = enclosing.ends_with_newline(prefixes);
        let Some(column) =
            locality::payload_leading_column(&mapping, indentation, ends_with_newline)
        else {
            return (mapping, PayloadShape::Mapping);
        };
        let sequence = BlockContribution {
            kind: YamlNodeKind::Sequence,
            indentation: column,
        };
        let aligned_mapping = BlockContribution {
            kind: YamlNodeKind::Mapping,
            indentation: column,
        };
        let mut sequence_host = false;
        let mut mapping_host = false;
        let following_is_sequence = following
            == Continuation::Block {
                indentation: column,
                kind: Some(YamlNodeKind::Sequence),
            };
        for prefix in prefixes {
            let Some(host) = self.host_with_enclosing(&prefix.skeleton, enclosing, sequence) else {
                if self.prefix_valid_with_enclosing(&prefix.skeleton, enclosing) {
                    return (mapping, PayloadShape::Mapping);
                }
                continue;
            };
            sequence_host |= host == ContributionDestination::Items || following_is_sequence;
            // An indentless sequence can end at this column and expose a sibling mapping key.
            // Its mapping spelling already models both placements through sequence_hosts.
            mapping_host |= self.host_with_enclosing(&prefix.skeleton, enclosing, aligned_mapping)
                == Some(ContributionDestination::Members);
        }
        if sequence_host && !mapping_host {
            let mut local = 256_usize;
            let sequence_payload = self
                .syntax
                .payload(value, PayloadShape::Sequence, &mut local);
            if !sequence_payload.known.is_empty() {
                return (sequence_payload, PayloadShape::Sequence);
            }
        }
        (mapping, PayloadShape::Mapping)
    }

    fn host_with_enclosing(
        &mut self,
        prefix: &Skeleton,
        enclosing: Enclosing<'_>,
        block: BlockContribution,
    ) -> Option<ContributionDestination> {
        if matches!(enclosing, Enclosing::Root) {
            return self.syntax.contribution_host(prefix, block, self.output);
        }
        let combined = collect_enclosing_skeletons(enclosing, prefix, 16, 64 * 1024)?;
        let mut destination = None;
        for full in &combined {
            let dest = self.syntax.contribution_host(full, block, self.output)?;
            if destination.is_some_and(|prev| prev != dest) {
                return None;
            }
            destination = Some(dest);
        }
        destination
    }

    fn prefix_valid_with_enclosing(&mut self, prefix: &Skeleton, enclosing: Enclosing<'_>) -> bool {
        if matches!(enclosing, Enclosing::Root) {
            return self.syntax.has_valid_document(prefix, self.output);
        }
        let Some(combined) = collect_enclosing_skeletons(enclosing, prefix, 16, 64 * 1024) else {
            return true;
        };
        combined
            .iter()
            .any(|full| self.syntax.has_valid_document(full, self.output))
    }

    fn feasible(&self, ambient: &Predicate, condition: &Predicate) -> bool {
        self.memo
            .may_be_true(Predicate::all(vec![ambient.clone(), condition.clone()]))
    }

    fn active(&self, contexts: &LayoutContexts, ambient: &Predicate) -> Predicate {
        self.memo.normalize(Predicate::all(vec![
            ambient.clone(),
            Predicate::Or(
                contexts
                    .known
                    .iter()
                    .map(|layout| layout.condition.clone())
                    .collect(),
            ),
        ]))
    }

    fn append(
        &self,
        contexts: &mut LayoutContexts,
        bytes: &str,
        placeholder: bool,
        node: &NodeRef,
    ) {
        let mut lost = Vec::new();
        contexts.known.retain_mut(|layout| {
            if layout.append(bytes, placeholder, node.clone()) {
                true
            } else {
                lost.push(layout.condition.clone());
                false
            }
        });
        if !lost.is_empty() {
            self.lose(lost!(LayoutUnreadable));
            contexts.unknown = self.memo.normalize(Predicate::Or(
                std::iter::once(contexts.unknown.clone())
                    .chain(lost)
                    .collect(),
            ));
        }
    }

    /// The bound that stops completing a layout: its work allowance, else the context bound.
    fn completion_bound(&self) -> &'static crate::losses::Lost {
        if self.remaining == 0 {
            lost!(LayoutBudget, LayoutWork)
        } else {
            lost!(LayoutOverflow, LayoutContexts)
        }
    }

    /// Notes the loss behind a layout that became unknown.
    fn lose(&self, lost: &'static crate::losses::Lost) {
        if !crate::losses::enabled() {
            return;
        }
        let mut known = self.lost.borrow_mut();
        if known.len() < 16 && !known.iter().any(|known| std::ptr::eq(*known, lost)) {
            known.push(lost);
        }
    }

    fn choices(
        &mut self,
        decision: &Rc<FrozenTest>,
        branches: [&Rc<TextBuffer>; 2],
        node: &NodeRef,
        ambient: &Predicate,
        following: Continuation,
        enclosing: Enclosing<'_>,
    ) -> LayoutContexts {
        let [yes_graph, no_graph] = branches;
        if Rc::ptr_eq(yes_graph, no_graph) {
            return self.walk(
                WalkScope {
                    graph: yes_graph,
                    indentation: node.indentation,
                    tail: following,
                    enclosing,
                },
                &node.context,
                ambient,
                LayoutContexts::empty_prefix(),
            );
        }
        let FrozenTest {
            id: _,
            when_true,
            when_false,
            coverage,
            capability: _,
            runtime: _,
            string_check: _,
        } = decision.as_ref();
        let exact = *coverage == Coverage::Exact
            && !when_true.contains_approximation()
            && !when_false.contains_approximation();
        // Reconverge each branch before appending the shared continuation.
        let mut branch = |graph, taken| {
            let active = self.memo.normalize(Predicate::all(vec![
                ambient.clone(),
                possible_layout_guard(decision, taken),
            ]));
            self.walk(
                WalkScope {
                    graph,
                    indentation: node.indentation,
                    tail: following,
                    enclosing,
                },
                &node.context,
                &active,
                LayoutContexts::empty_prefix(),
            )
        };
        let LayoutContexts {
            known: yes,
            unknown: yes_unknown,
        } = branch(yes_graph, true);
        let LayoutContexts {
            known: no,
            unknown: no_unknown,
        } = branch(no_graph, false);
        let can_zip_inexact = !exact
            && yes_unknown == Predicate::False
            && no_unknown == Predicate::False
            && decision.placement_capability(true).is_none()
            && decision.placement_capability(false).is_none();
        let mut result = LayoutContexts {
            known: Vec::new(),
            unknown: self.memo.normalize(Predicate::Or(vec![
                Predicate::all(vec![yes_unknown, possible_layout_guard(decision, true)]),
                Predicate::all(vec![no_unknown, possible_layout_guard(decision, false)]),
            ])),
        };
        if can_zip_inexact
            && let ([yes_only], [no_only]) = (yes.as_slice(), no.as_slice())
            && self.zip(decision, false, yes_only, no_only).is_none()
            && let Some(merged) = collapse_inexact_inline_scalar(
                decision,
                [yes_graph, no_graph],
                node,
                yes_only,
                no_only,
            )
        {
            if self.feasible(ambient, &merged.condition) {
                result.known.push(merged);
            }
            return result;
        }
        self.merge_choice_branches(
            decision,
            exact,
            can_zip_inexact,
            [yes, no],
            ambient,
            &mut result,
        );
        result
    }

    fn merge_choice_branches(
        &self,
        decision: &Rc<FrozenTest>,
        exact: bool,
        can_zip_inexact: bool,
        arms: [Vec<LayoutContext>; 2],
        ambient: &Predicate,
        result: &mut LayoutContexts,
    ) {
        let [yes, mut no] = arms;
        for candidate in yes {
            let allow_zip = exact
                || (can_zip_inexact
                    && !candidate.condition.contains_approximation()
                    && candidate
                        .selections
                        .iter()
                        .all(|selection| !selection.condition.contains_approximation())
                    && candidate.terms.iter().all(|term| term.serializer.is_none()));
            let merged = allow_zip
                .then(|| {
                    no.iter().enumerate().find_map(|(index, other)| {
                        self.zip(decision, exact, &candidate, other)
                            .map(|merged| (index, merged))
                    })
                })
                .flatten();
            if let Some((index, merged)) = merged {
                no.remove(index);
                if self.feasible(ambient, &merged.condition) {
                    result.known.push(merged);
                }
            } else {
                self.selected(result, candidate, decision, true, exact, ambient);
            }
        }
        for candidate in no {
            self.selected(result, candidate, decision, false, exact, ambient);
        }
    }

    fn preceding(
        &mut self,
        part: &OutputNode,
        indentation: usize,
        following: Continuation,
        condition: &Predicate,
        remaining: &mut usize,
    ) -> Continuation {
        let Some(next) = remaining.checked_sub(1) else {
            return Continuation::Opaque;
        };
        *remaining = next;
        match part.content() {
            TextPart::Bytes(bytes)
                if bytes
                    .chars()
                    .all(|ch| ch == ' ' || helm_schema_syntax::is_yaml_line_break(ch)) =>
            {
                if following == Continuation::Opaque && bytes.contains('\n') {
                    Continuation::LineBreak
                } else {
                    following
                }
            }
            TextPart::Bytes(bytes) => {
                if matches!(self.output, FileOutput::Manifest)
                    && indentation == 0
                    && bytes.starts_with('\n')
                    && SPLITTER
                        .as_ref()
                        .ok()
                        .and_then(|splitter| splitter.find(bytes))
                        .is_some_and(|marker| {
                            bytes
                                .get(..marker.start())
                                .is_some_and(|prefix| prefix.trim().is_empty())
                        })
                {
                    return Continuation::End;
                }
                if matches!(self.output, FileOutput::YamlDocument)
                    && indentation == 0
                    && starts_with_yaml_document_marker(bytes)
                {
                    return Continuation::DocumentBoundary;
                }
                let complete = bytes.ends_with(|ch| {
                    matches!(ch, ' ' | '\t') || helm_schema_syntax::is_yaml_line_break(ch)
                }) || !matches!(following, Continuation::Opaque);
                let text = indented_spelling(bytes, indentation);
                let text = text.trim_start_matches([' ', '\t']);
                if complete {
                    match self.syntax.block_fragment(text) {
                        BlockFragment::Trivia => {
                            return if following == Continuation::Opaque {
                                Continuation::LineBreak
                            } else {
                                following
                            };
                        }
                        BlockFragment::Block {
                            contribution,
                            open_slot: _,
                        } => {
                            return Continuation::Block {
                                indentation: contribution.indentation,
                                kind: Some(contribution.kind),
                            };
                        }
                        BlockFragment::Other => {}
                    }
                }
                if !text.starts_with(helm_schema_syntax::is_yaml_line_break)
                    || text.contains(REMOVED_MARKER)
                {
                    return Continuation::Opaque;
                }
                helm_schema_syntax::yaml_block_start(text, following != Continuation::Opaque)
                    .map_or(Continuation::LineBreak, |(kind, indentation)| {
                        Continuation::Block {
                            indentation,
                            kind: Some(kind),
                        }
                    })
            }
            TextPart::Select { decision, yes, no } => {
                let mut branch = |graph: &TextBuffer, taken| {
                    if *condition != Predicate::True
                        && !self.feasible(condition, &possible_layout_guard(decision, taken))
                    {
                        return Continuation::End;
                    }
                    graph.parts.iter().rev().fold(following, |tail, part| {
                        self.preceding(part, indentation, tail, condition, remaining)
                    })
                };
                let yes = branch(yes, true);
                if matches!(yes, Continuation::Opaque) {
                    yes
                } else {
                    yes.either(branch(no, false))
                }
            }
            TextPart::Frozen(value) => following.after_value(&value.value, indentation, remaining),
            TextPart::Unknown(_) | TextPart::Repeat(_) => Continuation::Opaque,
        }
    }

    fn local_choices(
        &mut self,
        prefixes: &LayoutContexts,
        delta: &mut LayoutContexts,
        following: Continuation,
        node: &NodeRef,
        tail: Continuation,
        enclosing: Enclosing<'_>,
    ) {
        if delta.unknown != Predicate::False
            || delta.known.len() < 2
            || delta.known.iter().any(|branch| {
                branch
                    .selections
                    .iter()
                    .any(|span| span.capability.is_some())
            })
        {
            return;
        }
        // A top-level branch spanning the entire file has no prefix before it and no
        // continuation after it: keep its layouts separate instead of wrapping the whole
        // document in a local selection or concatenating multiple root documents.
        if matches!(enclosing, Enclosing::Root)
            && following == Continuation::End
            && prefixes.known.len() == 1
            && prefixes
                .known
                .first()
                .is_some_and(|prefix| is_yaml_whitespace(&prefix.skeleton.text))
        {
            return;
        }
        let non_empty = delta
            .known
            .iter()
            .filter(|branch| !is_yaml_whitespace(&branch.skeleton.text))
            .count();
        let Some(contribution) = self.local_contribution(&delta.known, following, node, tail)
        else {
            return;
        };
        if !prefixes.known.iter().all(|prefix| {
            self.syntax
                .contribution_host(&prefix.skeleton, contribution, self.output)
                .is_some_and(|destination| {
                    non_empty <= 1
                        || !is_yaml_whitespace(&prefix.skeleton.text)
                        || destination != ContributionDestination::Node
                })
        }) {
            return;
        }
        let exclusive = delta.known.iter().enumerate().all(|(index, branch)| {
            delta.known.iter().skip(index + 1).all(|other| {
                self.memo.normalize(Predicate::all(vec![
                    branch.condition.clone(),
                    other.condition.clone(),
                ])) == Predicate::False
            })
        });
        if !exclusive
            && delta.known.iter().any(|branch| {
                branch
                    .skeleton
                    .segments
                    .iter()
                    .any(|segment| segment.placeholder)
            })
        {
            return;
        }
        let mut merged = LayoutContext::empty();
        let mut covered = Vec::new();
        for mut branch in delta.known.clone() {
            covered.push(branch.condition.clone());
            for unknown in &mut branch.local_unknowns {
                unknown.condition = self.memo.normalize(Predicate::all(vec![
                    unknown.condition.clone(),
                    branch.condition.clone(),
                ]));
            }
            // Keep local ownership and sufficient guards for inexact decisions.
            // Exact decisions inside this arm are already included in its guard.
            branch.selections.retain_mut(|selection| {
                selection.local = selection.local || selection.condition.contains_approximation();
                selection.local
            });
            branch.selections.push(SelectedSpan {
                range: Span::new(0, branch.skeleton.text.len()),
                condition: branch.condition.clone(),
                capability: None,
                local: true,
            });
            if !merged.extend(branch) {
                return;
            }
        }
        if !merged.local_selections_complete() {
            return;
        }
        merged.condition = self.memo.normalize(Predicate::Or(covered));
        delta.known = vec![merged];
    }

    fn local_contribution(
        &mut self,
        branches: &[LayoutContext],
        following: Continuation,
        node: &NodeRef,
        tail: Continuation,
    ) -> Option<BlockContribution> {
        let mut contribution = None;
        let mut non_empty = 0_usize;
        let mut any_open_slot = false;
        let mut needs_absent_boundary = false;
        for branch in branches {
            if is_yaml_whitespace(&branch.skeleton.text) {
                continue;
            }
            let BlockFragment::Block {
                contribution: found,
                open_slot,
            } = self.syntax.block_fragment(&branch.skeleton.text)
            else {
                return None;
            };
            if contribution.is_some_and(|previous| previous != found) {
                return None;
            }
            non_empty += 1;
            any_open_slot |= open_slot;
            needs_absent_boundary |= !following.allows_contribution(found, open_slot);
            contribution = Some(found);
        }
        if non_empty > 1 && any_open_slot {
            return None;
        }
        let contribution = contribution?;
        if needs_absent_boundary {
            // An optional contribution can own the deeper continuation if omitting it also
            // removes the continuation that would have used its YAML slot.
            let empty = branches
                .iter()
                .filter(|branch| branch.skeleton.text.is_empty());
            if empty.clone().count() + 1 != branches.len() {
                return None;
            }
            let absent = self.memo.normalize(Predicate::Or(
                empty.map(|branch| branch.condition.clone()).collect(),
            ));
            let following_absent = self.following(node, tail, &mut None, &absent);
            if !following_absent.allows_contribution(contribution, true) {
                return None;
            }
        }
        Some(contribution)
    }

    fn selected(
        &self,
        result: &mut LayoutContexts,
        layout: LayoutContext,
        decision: &FrozenTest,
        taken: bool,
        exact: bool,
        ambient: &Predicate,
    ) {
        let FrozenTest {
            id,
            when_true,
            when_false,
            coverage: _,
            capability: _,
            runtime: _,
            string_check: _,
        } = decision;
        let guard = if taken { when_true } else { when_false };
        let LayoutContext {
            skeleton,
            terms,
            mut selections,
            local_unknowns,
            condition,
        } = layout;
        let condition = self.memo.normalize(Predicate::all(vec![
            condition,
            possible_layout_guard(decision, taken),
        ]));
        if !self.feasible(ambient, &condition) {
            return;
        }
        if result.known.len() >= 32 {
            self.lose(lost!(LayoutOverflow, LayoutContexts));
            result.unknown = self
                .memo
                .normalize(Predicate::Or(vec![result.unknown.clone(), condition]));
            return;
        }
        let capability = decision.placement_capability(taken);
        selections.push(SelectedSpan {
            range: Span::new(0, skeleton.text.len()),
            capability: capability.clone().map(|guard| SelectedCapability {
                guard,
                survival: false,
            }),
            local: false,
            // An inexact branch still certainly renders where its decision proves this outcome.
            condition: if exact {
                guard.clone()
            } else if capability.is_none()
                && *when_true == Predicate::False
                && *when_false == Predicate::False
            {
                // Both outcomes refer to the same unexportable decision in this render arena.
                let choice = Predicate::Approximate(
                    format!("executed output choice {:016x}:{id}", self.decision_scope),
                    BTreeSet::new(),
                    helm_schema_core::ApproximationRole::OutputBranch,
                    None,
                );
                if taken { choice } else { choice.negated() }
            } else {
                Predicate::approximate_with_sound_predicate(
                    format!("executed output {:016x}:{id} {taken}", self.decision_scope),
                    BTreeSet::new(),
                    guard.clone(),
                )
            },
        });
        result.known.push(LayoutContext {
            skeleton,
            terms,
            selections,
            local_unknowns,
            condition,
        });
    }

    #[tracing::instrument(skip_all)]
    fn zip(
        &self,
        decision: &Rc<FrozenTest>,
        exact: bool,
        yes: &LayoutContext,
        no: &LayoutContext,
    ) -> Option<LayoutContext> {
        let LayoutContext {
            skeleton: yes_skeleton,
            terms: yes_terms,
            selections: yes_selections,
            local_unknowns: yes_local_unknowns,
            condition: yes_condition,
        } = yes;
        let LayoutContext {
            skeleton: no_skeleton,
            terms: no_terms,
            selections: no_selections,
            local_unknowns: no_local_unknowns,
            condition: no_condition,
        } = no;
        if yes_skeleton != no_skeleton
            || yes_condition != no_condition
            || yes_selections != no_selections
            || yes_local_unknowns != no_local_unknowns
            || yes_terms.len() != no_terms.len()
        {
            return None;
        }
        let terms = yes_terms
            .iter()
            .zip(no_terms)
            .map(|(yes, no)| yes.selected(no, decision))
            .collect::<Option<Vec<_>>>()?;
        let FrozenTest {
            id: _,
            when_true,
            when_false,
            coverage: _,
            capability: _,
            runtime: _,
            string_check: _,
        } = decision.as_ref();
        // Both arms emit the exact same YAML skeleton and zero unknown remainder. An exact
        // decision preserves its explicit coverage; an inexact runtime branch partitions all
        // executions reaching this join into `{yes, no}`, so the shared skeleton holds unconditionally.
        let covered = if exact {
            self.memo
                .normalize(Predicate::Or(vec![when_true.clone(), when_false.clone()]))
        } else {
            Predicate::True
        };
        let mut selections = yes_selections.clone();
        if covered != Predicate::True {
            selections.push(SelectedSpan {
                range: Span::new(0, yes_skeleton.text.len()),
                local: false,
                condition: covered.clone(),
                capability: None,
            });
        }
        Some(LayoutContext {
            skeleton: yes_skeleton.clone(),
            terms,
            selections,
            local_unknowns: yes_local_unknowns.clone(),
            condition: self
                .memo
                .normalize(Predicate::all(vec![yes_condition.clone(), covered])),
        })
    }

    fn then_or_degrade(
        &mut self,
        mut prefix: LayoutContexts,
        delta: LayoutContexts,
        ambient: &Predicate,
        scope: WalkScope<'_>,
        index: usize,
        suffixes: &mut Option<Vec<Continuation>>,
    ) -> (LayoutContexts, Option<usize>) {
        let overflows = prefix.known.len().saturating_mul(delta.known.len()) > 32;
        if delta.unknown == Predicate::False && !overflows {
            return (self.then(prefix, delta, ambient), None);
        }
        // Check whether feasible combinations actually overflow before degrading.
        let feasible_overflow = if overflows {
            let mut count = 0_usize;
            'pairs: for left in &prefix.known {
                for right in &delta.known {
                    let raw = Predicate::all(vec![
                        ambient.clone(),
                        left.condition.clone(),
                        right.condition.clone(),
                    ]);
                    let is_feasible = if self.memo.has_consistent_witness(&raw) {
                        true
                    } else if !self.memo.may_be_true(raw) {
                        false
                    } else {
                        let combined = self.memo.normalize(Predicate::all(vec![
                            left.condition.clone(),
                            right.condition.clone(),
                        ]));
                        self.feasible(ambient, &combined)
                    };
                    if is_feasible {
                        count += 1;
                        if count > 32 {
                            break 'pairs;
                        }
                    }
                }
            }
            count > 32
        } else {
            false
        };
        if !feasible_overflow && delta.unknown == Predicate::False {
            return (self.then(prefix, delta, ambient), None);
        }
        // On overflow or unresolved delta, degrade the smallest contained span locally
        // so sibling keys before and after keep exact placement.
        let condition = if !feasible_overflow && delta.known.is_empty() {
            &delta.unknown
        } else {
            &Predicate::True
        };
        let lost = if feasible_overflow {
            lost!(LayoutLocalDegradation, LayoutContexts)
        } else {
            lost!(LayoutLocalDegradation)
        };
        if let Some(end) =
            self.degrade_locally(scope, index, suffixes, &mut prefix, condition, lost)
        {
            return (prefix, Some(end));
        }
        (self.then(prefix, delta, ambient), None)
    }

    fn prepare_degrade_prefixes(
        &mut self,
        prefixes: &[LayoutContext],
        enclosing: Enclosing<'_>,
    ) -> Option<Vec<Vec<Skeleton>>> {
        let mut seen = ahash::AHashSet::new();
        let mut groups = Vec::new();
        for prefix in prefixes {
            if !seen.insert(&prefix.skeleton) {
                continue;
            }
            if matches!(enclosing, Enclosing::Root) {
                if self
                    .syntax
                    .has_valid_document(&prefix.skeleton, self.output)
                {
                    groups.push(vec![prefix.skeleton.clone()]);
                }
                continue;
            }
            let combined = collect_enclosing_skeletons(enclosing, &prefix.skeleton, 16, 64 * 1024)?;
            if combined
                .iter()
                .any(|full| self.syntax.has_valid_document(full, self.output))
            {
                groups.push(combined);
            }
        }
        Some(groups)
    }

    fn block_established_for_groups(
        &mut self,
        groups: &[Vec<Skeleton>],
        block: BlockContribution,
    ) -> bool {
        !groups.is_empty()
            && groups.iter().all(|group| {
                let mut destination = None;
                for full in group {
                    let Some(dest) = self.syntax.contribution_host(full, block, self.output) else {
                        return false;
                    };
                    if destination.is_some_and(|prev| prev != dest) {
                        return false;
                    }
                    destination = Some(dest);
                }
                matches!(
                    destination,
                    Some(ContributionDestination::Members | ContributionDestination::Items)
                )
            })
    }

    fn degrade_locally(
        &mut self,
        scope: WalkScope<'_>,
        start_index: usize,
        suffixes: &mut Option<Vec<Continuation>>,
        contexts: &mut LayoutContexts,
        condition: &Predicate,
        lost: &'static crate::losses::Lost,
    ) -> Option<usize> {
        let WalkScope {
            graph,
            indentation,
            tail,
            enclosing,
        } = scope;
        if matches!(self.output, FileOutput::Text) || contexts.known.is_empty() {
            return None;
        }
        // Populate suffix continuations for every part in `graph` once.
        let probe_node = NodeRef {
            buffer: Rc::clone(graph),
            index: start_index,
            start: 0,
            indentation,
            context: Rc::new(Vec::new()),
            serializer: None,
        };
        let _ = self.following(&probe_node, tail, suffixes, &Predicate::True);
        let continuations = suffixes.as_ref()?;
        let total = graph.parts.len();
        let mut budget = 256_usize;
        let max_end = total.min(start_index.saturating_add(64));
        // Prefix validity and enclosing skeletons are invariant across candidate `end` indices;
        // compute them lazily on the first block continuation and memoize each `(kind, column)`.
        let mut prepared: Option<Option<Vec<Vec<Skeleton>>>> = None;
        let mut block_established: Vec<(BlockContribution, bool)> = Vec::new();
        for end in (start_index + 1)..=max_end {
            let continuation = continuations
                .get(total - end)
                .copied()
                .unwrap_or(Continuation::Opaque);
            let established = match continuation {
                Continuation::End if end == total => true,
                Continuation::Block {
                    indentation: column,
                    kind: Some(kind),
                } if column >= 1 => {
                    let block = BlockContribution {
                        kind,
                        indentation: column,
                    };
                    if let Some((_, cached)) = block_established
                        .iter()
                        .find(|(candidate, _)| *candidate == block)
                    {
                        *cached
                    } else {
                        let valid_groups = prepared.get_or_insert_with(|| {
                            self.prepare_degrade_prefixes(&contexts.known, enclosing)
                        });
                        let result = valid_groups
                            .as_deref()
                            .is_some_and(|groups| self.block_established_for_groups(groups, block));
                        block_established.push((block, result));
                        result
                    }
                }
                _ => false,
            };
            if !established {
                continue;
            }
            // Verify every part in `start_index..end` is contained above `continuation`.
            let mut min_col = usize::MAX;
            let mut all_contained = true;
            for part in graph.parts.iter().skip(start_index).take(end - start_index) {
                let Some(part_col) = locality::part_contained_min_column(
                    part,
                    indentation,
                    continuation,
                    &mut budget,
                ) else {
                    all_contained = false;
                    break;
                };
                min_col = min_col.min(part_col);
            }
            if all_contained {
                if min_col != usize::MAX {
                    crate::losses::record_with(lost, || {
                        locality::skipped_inputs(
                            graph.parts.iter().skip(start_index).take(end - start_index),
                        )
                    });
                    for layout in &mut contexts.known {
                        layout.local_unknowns.push(LocalUnknownSpan {
                            at: layout.skeleton.text.len(),
                            min_column: min_col,
                            condition: condition.clone(),
                        });
                    }
                }
                return Some(end);
            }
        }
        None
    }

    #[tracing::instrument(skip_all, fields(prefixes = prefix.known.len(), suffixes = suffix.known.len()))]
    fn then(
        &self,
        prefix: LayoutContexts,
        suffix: LayoutContexts,
        ambient: &Predicate,
    ) -> LayoutContexts {
        let LayoutContexts {
            known: prefixes,
            unknown: prefix_unknown,
        } = prefix;
        let LayoutContexts {
            known: suffixes,
            unknown: suffix_unknown,
        } = suffix;
        let prefix_condition = Predicate::Or(
            prefixes
                .iter()
                .map(|layout| layout.condition.clone())
                .collect(),
        );
        let suffix_unknown = Predicate::all(vec![prefix_condition, suffix_unknown]);
        let mut unknown = vec![prefix_unknown, suffix_unknown];
        let mut result = LayoutContexts {
            known: Vec::new(),
            unknown: Predicate::False,
        };
        let mut append = |prefix: Cow<'_, LayoutContext>,
                          suffix: Cow<'_, LayoutContext>,
                          result: &mut LayoutContexts| {
            if !self.memo.may_be_true(Predicate::all(vec![
                ambient.clone(),
                prefix.condition.clone(),
                suffix.condition.clone(),
            ])) {
                return;
            }
            let condition = self.memo.normalize(Predicate::all(vec![
                prefix.condition.clone(),
                suffix.condition.clone(),
            ]));
            if !self.feasible(ambient, &condition) {
                return;
            }
            if result.known.len() >= 32 {
                self.lose(lost!(LayoutOverflow, LayoutContexts));
                unknown.push(condition);
                return;
            }
            let mut prefix = prefix.into_owned();
            if !prefix.extend(suffix.into_owned()) {
                self.lose(lost!(LayoutUnreadable));
                unknown.push(condition);
                return;
            }
            prefix.condition = condition;
            result.known.push(prefix);
        };
        // Copy only feasible combinations admitted below the structural-context bound.
        match suffixes.len() {
            1 => {
                if let Some(suffix) = suffixes.into_iter().next() {
                    let mut prefixes = prefixes.into_iter();
                    if let Some(last) = prefixes.next_back() {
                        for prefix in prefixes {
                            append(Cow::Owned(prefix), Cow::Borrowed(&suffix), &mut result);
                        }
                        append(Cow::Owned(last), Cow::Owned(suffix), &mut result);
                    }
                }
            }
            _ => {
                for prefix in prefixes {
                    let mut suffixes = suffixes.iter();
                    if let Some(last) = suffixes.next_back() {
                        for suffix in suffixes {
                            append(Cow::Borrowed(&prefix), Cow::Borrowed(suffix), &mut result);
                        }
                        append(Cow::Owned(prefix), Cow::Borrowed(last), &mut result);
                    }
                }
            }
        }
        result.unknown = self.memo.normalize(Predicate::Or(unknown));
        result
    }

    #[tracing::instrument(skip_all)]
    fn recover_multiline(
        &mut self,
        skeleton: &mut Skeleton,
        terms: &[NodeRef],
        removed: &mut Vec<Span>,
    ) -> Vec<DocumentLayout> {
        let mut text = String::new();
        let mut start = 0;
        for segment in &mut skeleton.segments {
            if !segment.placeholder
                && skeleton.text[segment.range.start..segment.range.end].contains('\n')
                && terms
                    .get(segment.piece)
                    .and_then(NodeRef::node)
                    .is_some_and(|node| matches!(node.content(), TextPart::Frozen(_)))
            {
                segment.placeholder = true;
                text.push_str(&skeleton.text[start..segment.range.start]);
                text.extend(std::iter::repeat_n(
                    '0',
                    segment.range.end - segment.range.start,
                ));
                start = segment.range.end;
            }
        }
        if start != 0 {
            text.push_str(&skeleton.text[start..]);
            skeleton.text = text;
            *removed = marker_ranges(&skeleton.text);
            return self
                .syntax
                .documents(skeleton, removed, self.output)
                .map(|chunks| chunks.owned)
                .unwrap_or_default();
        }
        Vec::new()
    }

    #[tracing::instrument(skip_all)]
    fn complete_layout(&mut self, initial: LayoutContext) -> Vec<CompletedLayout> {
        if initial.terms.iter().all(|term| term.serializer.is_none()) {
            if self.remaining == 0 {
                self.lose(lost!(LayoutBudget, LayoutWork));
                self.unknown.push(initial.condition);
                return Vec::new();
            }
            self.remaining -= 1;
            let removed = marker_ranges(&initial.skeleton.text);
            let documents = self
                .syntax
                .documents(&initial.skeleton, &removed, self.output);
            return vec![CompletedLayout {
                context: initial,
                documents,
                removed,
            }];
        }
        let mut pending = vec![initial];
        let mut seen = Vec::new();
        let mut complete = Vec::new();
        let mut unresolved = Vec::new();
        while let Some(context) = pending.pop() {
            if self.remaining == 0 || seen.len() >= 32 {
                self.lose(self.completion_bound());
                unresolved.push(context.condition);
                unresolved.extend(pending.into_iter().map(|context| context.condition));
                break;
            }
            self.remaining -= 1;
            let variant = LayoutVariant {
                condition: context.condition.clone(),
                spelling: context.skeleton.text.clone(),
                segments: context.skeleton.segments.clone(),
                serializers: context.terms.iter().map(|term| term.serializer).collect(),
            };
            if seen.contains(&variant) {
                continue;
            }
            seen.push(variant);
            let removed = marker_ranges(&context.skeleton.text);
            let documents = self
                .syntax
                .documents(&context.skeleton, &removed, self.output);
            let owned = documents
                .as_ref()
                .map_or(&[][..], |chunks| chunks.owned.as_slice());
            let candidates = completion_candidates(&context, owned, self.output);
            if candidates.is_empty() {
                let trailing_limit = matches!(self.output, FileOutput::YamlDocument)
                    .then(|| owned.first().map(|doc| doc.scope.end))
                    .flatten();
                let unowned = context.skeleton.segments.iter().any(|segment| {
                    segment.placeholder
                        && trailing_limit.is_none_or(|end| segment.range.start < end)
                        && context
                            .terms
                            .get(segment.piece)
                            .is_some_and(|term| term.serializer.is_some())
                        && !owned.iter().any(|document| {
                            document.scope.start <= segment.range.start
                                && segment.range.end <= document.scope.end
                        })
                });
                if unowned {
                    self.lose(lost!(LayoutUnresolved));
                    unresolved.push(context.condition);
                } else {
                    complete.push(CompletedLayout {
                        context,
                        documents,
                        removed,
                    });
                }
                continue;
            }
            let mut changed = false;
            for candidate in candidates.into_iter().rev() {
                let mut repairs = self.repair_spelling(&context, &candidate);
                changed |= !repairs.is_empty();
                for repaired in repairs.drain(..) {
                    if pending.len() + complete.len() < 32 {
                        pending.push(repaired);
                    } else {
                        self.lose(lost!(LayoutOverflow, LayoutContexts));
                        self.unknown.push(repaired.condition);
                    }
                }
            }
            if !changed {
                self.lose(lost!(LayoutUnresolved));
                unresolved.push(context.condition);
            }
        }
        self.record_unresolved_layouts(&complete, unresolved);
        complete
    }

    fn record_unresolved_layouts(
        &mut self,
        complete: &[CompletedLayout],
        unresolved: Vec<Predicate>,
    ) {
        if unresolved.is_empty() {
            return;
        }
        let covered = self.memo.normalize(Predicate::Or(
            complete
                .iter()
                .map(|completed| completed.context.condition.clone())
                .collect(),
        ));
        for condition in unresolved {
            let unknown = self
                .memo
                .normalize(Predicate::all(vec![condition, covered.negated()]));
            if unknown != Predicate::False {
                self.unknown.push(unknown);
            }
        }
    }

    #[tracing::instrument(skip_all)]
    fn repair_spelling(
        &mut self,
        context: &LayoutContext,
        candidate: &CompletionCandidate,
    ) -> Vec<LayoutContext> {
        let Some(reference) = context.terms.get(candidate.piece) else {
            return Vec::new();
        };
        let Some(segment) = context
            .skeleton
            .segments
            .iter()
            .find(|segment| segment.placeholder && segment.piece == candidate.piece)
        else {
            return Vec::new();
        };
        let term = PlacedTerm {
            range: segment.range,
            placeholder: true,
            node: reference,
        };
        let Some(alternatives) = term.frozen_alternatives() else {
            return Vec::new();
        };
        let mut repairs = Vec::new();
        for shape in [
            PayloadShape::Mapping,
            PayloadShape::Scalar,
            PayloadShape::Sequence,
        ] {
            if reference
                .serializer
                .is_some_and(|spelling| spelling.shape == shape)
                || candidate.scalar_only && shape != PayloadShape::Scalar
            {
                continue;
            }
            let mut query = SpellingTransfer::new(shape, self.remaining);
            for (guard, value) in &alternatives {
                for payload in query.value(value).known {
                    if candidate.scalar_only && payload.flow_node {
                        continue;
                    }
                    let condition = self.memo.normalize(Predicate::all(vec![
                        context.condition.clone(),
                        guard.clone(),
                        payload.condition,
                    ]));
                    if condition == Predicate::False {
                        continue;
                    }
                    let mut repaired = context.clone();
                    if repaired.replace_spelling(
                        candidate.piece,
                        &payload.bytes,
                        Some(SerializerSpelling {
                            shape,
                            flow_node: payload.flow_node,
                        }),
                    ) {
                        repaired.condition = condition;
                        repairs.push(repaired);
                    }
                }
            }
            self.remaining = self.remaining.saturating_sub(query.work());
        }
        repairs
    }

    #[tracing::instrument(skip_all, fields(manifest = matches!(self.output, FileOutput::Manifest)))]
    fn finish_layout(&mut self, mut context: LayoutContext) {
        if matches!(self.output, FileOutput::Text) {
            let removed = marker_ranges(&context.skeleton.text);
            self.seal_layout(
                CompletedLayout {
                    context,
                    documents: Some(ManifestChunks::default()),
                    removed,
                },
                &AHashMap::new(),
            );
            return;
        }
        let zero_width_guards = self.place_repetitions(&mut context);
        for context in self.complete_layout(context) {
            self.seal_layout(context, &zero_width_guards);
        }
    }

    fn seal_layout(
        &mut self,
        completed: CompletedLayout,
        zero_width_guards: &AHashMap<usize, Predicate>,
    ) {
        let CompletedLayout {
            context,
            documents,
            mut removed,
        } = completed;
        if !context.local_selections_complete() {
            self.lose(lost!(LayoutSelections));
            self.unknown.push(context.condition);
            return;
        }
        let LayoutContext {
            mut skeleton,
            terms,
            selections,
            local_unknowns,
            condition,
        } = context;
        let empty = skeleton.text.trim().is_empty();
        self.markers.record(&skeleton, &terms, &removed);
        let chunks = match self.output {
            FileOutput::Text => ManifestChunks::default(),
            FileOutput::Manifest | FileOutput::YamlDocument => {
                let Some(documents) = documents else {
                    self.lose(lost!(LayoutUnreadable));
                    self.unknown.push(condition);
                    return;
                };
                documents
            }
        };
        let mut failures = Vec::new();
        let refusal = chunks.refusal(&selections, &removed);
        if refusal != Predicate::False {
            failures.push(QuotedFailure {
                key: refusal.clone(),
                condition: refusal,
            });
        }
        if matches!(self.output, FileOutput::Manifest) {
            let constant = constant_arm_failure(&skeleton, &terms, &selections);
            if constant != Predicate::False {
                failures.push(QuotedFailure {
                    key: constant.clone(),
                    condition: constant,
                });
            }
        }
        let mut owned_documents = chunks.owned;
        let recovered = owned_documents.is_empty();
        // Recover multiline frozen text for unindented quoted continuations Helm accepts.
        // Its hole retains the complete lexical transfer, including every structural byte.
        if matches!(self.output, FileOutput::Manifest) && !empty && owned_documents.is_empty() {
            owned_documents = self.recover_multiline(&mut skeleton, &terms, &mut removed);
        }
        if !owned_documents.is_empty()
            && !removed.is_empty()
            && (selections.iter().any(|selection| selection.local) || !local_unknowns.is_empty())
        {
            self.lose(lost!(LayoutSelections));
            self.unknown.push(condition);
            return;
        }
        let empty_guards = AHashMap::new();
        let hole_guards = if removed.is_empty() {
            zero_width_guards
        } else {
            &empty_guards
        };
        let mut documents = Vec::new();
        for document in owned_documents {
            let (document, invalid) = self.seal_document(
                document,
                &terms,
                &selections,
                &local_unknowns,
                &removed,
                hole_guards,
            );
            failures.extend(invalid);
            // Recovery proves only irreversible lexical failure, not resource placement.
            if !recovered {
                documents.push(document);
            }
        }
        let local_unknown = self.memo.normalize(Predicate::Or(
            local_unknowns
                .iter()
                .map(|unknown| unknown.condition.clone())
                .collect(),
        ));
        self.layouts.push(Layout {
            condition,
            documents,
            placeholders: skeleton
                .segments
                .iter()
                .filter(|segment| segment.placeholder)
                .count(),
            invalid: failures,
            local_unknown,
            source_mapped: removed.is_empty(),
            terms,
        });
    }
    fn seal_document(
        &mut self,
        mut document: DocumentLayout,
        terms: &[NodeRef],
        selections: &[SelectedSpan],
        local_unknowns: &[LocalUnknownSpan],
        removed: &[Span],
        zero_width_guards: &AHashMap<usize, Predicate>,
    ) -> (DocumentLayout, Vec<QuotedFailure>) {
        let ambient = selections.iter().filter(|selection| {
            !selection.local
                && (!removed.is_empty()
                    || (selection.range.start <= document.scope.end
                        && document.scope.start <= selection.range.end))
        });
        document.condition = self.memo.normalize(Predicate::all(
            std::iter::once(self.root_condition.clone())
                .chain(ambient.clone().map(|span| span.condition.clone()))
                .collect(),
        ));
        document.local_unknowns = local_unknowns
            .iter()
            .filter(|unknown| {
                document.scope.start <= unknown.at && unknown.at <= document.scope.end
            })
            .map(|unknown| LocalUnknownSpan {
                at: unknown.at.saturating_sub(document.offset),
                min_column: unknown.min_column,
                condition: unknown.condition.clone(),
            })
            .collect();
        document.selections = selections
            .iter()
            .filter(|span| span.local)
            .chain(ambient.filter(|span| {
                span.condition.contains_approximation() || span.capability.is_some()
            }))
            .filter_map(|span| span.in_document(&document, removed.is_empty()))
            .collect();
        document.serializations =
            serialization_sites(&document.ownership, &document.selections, terms);
        let result = quoted_tokens(
            &document.ownership,
            &document.serializations,
            terms,
            &mut self.lexical,
            (
                &document.selections,
                zero_width_guards,
                self.memo,
                matches!(self.output, FileOutput::Manifest),
            ),
        );
        document.boundaries = result.boundaries;
        (document, result.invalid)
    }
}

impl LayoutContext {
    fn replace_spelling(
        &mut self,
        piece: usize,
        spelling: &str,
        class: Option<SerializerSpelling>,
    ) -> bool {
        let Some(range) = self
            .skeleton
            .segments
            .iter()
            .find(|segment| segment.piece == piece && segment.placeholder)
            .map(|segment| segment.range)
        else {
            return false;
        };
        let Ok(added) = isize::try_from(spelling.len()) else {
            return false;
        };
        let Ok(removed) = isize::try_from(range.end.saturating_sub(range.start)) else {
            return false;
        };
        let Some(size) = self.skeleton.text.len().checked_add_signed(added - removed) else {
            return false;
        };
        if size > 64 * 1024 || self.skeleton.text.get(range.start..range.end) == Some(spelling) {
            return false;
        }
        let translate = |position: usize| {
            if position <= range.start {
                Some(position)
            } else if position >= range.end {
                position.checked_add_signed(added - removed)
            } else {
                None
            }
        };
        let all_valid = self.selections.iter().all(|selection| {
            translate(selection.range.start).is_some() && translate(selection.range.end).is_some()
        }) && self.skeleton.segments.iter().all(|segment| {
            segment.piece == piece
                || (translate(segment.range.start).is_some()
                    && translate(segment.range.end).is_some())
        }) && self.terms.iter().enumerate().all(|(index, term)| {
            index == piece || term.start < range.end || translate(term.start).is_some()
        }) && self
            .local_unknowns
            .iter()
            .all(|unknown| translate(unknown.at).is_some());
        if !all_valid {
            return false;
        }
        for selection in &mut self.selections {
            if let (Some(start), Some(end)) = (
                translate(selection.range.start),
                translate(selection.range.end),
            ) {
                selection.range = Span::new(start, end);
            }
        }
        for segment in &mut self.skeleton.segments {
            if segment.piece == piece {
                segment.range = Span::new(range.start, range.start + spelling.len());
            } else if let (Some(start), Some(end)) =
                (translate(segment.range.start), translate(segment.range.end))
            {
                segment.range = Span::new(start, end);
            }
        }
        for (index, term) in self.terms.iter_mut().enumerate() {
            if index == piece {
                term.serializer = class;
            } else if term.start >= range.end
                && let Some(start) = translate(term.start)
            {
                term.start = start;
            }
        }
        for unknown in &mut self.local_unknowns {
            if let Some(at) = translate(unknown.at) {
                unknown.at = at;
            }
        }
        self.skeleton
            .text
            .replace_range(range.start..range.end, spelling);
        true
    }

    fn local_selections_complete(&self) -> bool {
        !self.selections.iter().any(|selection| {
            selection.local
                && self
                    .skeleton
                    .text
                    .get(selection.range.end..)
                    .is_some_and(|suffix| {
                        let suffix = suffix.trim_start_matches([' ', '\t']);
                        !suffix.is_empty()
                            && !suffix.starts_with('\n')
                            && !self
                                .skeleton
                                .text
                                .get(..selection.range.end)
                                .is_some_and(|prefix| prefix.ends_with('\n'))
                    })
        })
    }

    fn empty() -> Self {
        Self {
            skeleton: Skeleton {
                text: String::new(),
                segments: Vec::new(),
            },
            terms: Vec::new(),
            selections: Vec::new(),
            local_unknowns: Vec::new(),
            condition: Predicate::True,
        }
    }

    fn extend(&mut self, suffix: Self) -> bool {
        let Self {
            mut skeleton,
            terms: mut suffix_terms,
            mut selections,
            mut local_unknowns,
            condition: _,
        } = suffix;
        let bytes = self.skeleton.text.len();
        if bytes.saturating_add(skeleton.text.len()) > 64 * 1024 {
            return false;
        }
        let terms = self.terms.len();
        self.skeleton.text.push_str(&skeleton.text);
        for SkeletonSegment {
            range,
            piece,
            placeholder: _,
        } in &mut skeleton.segments
        {
            *range = Span::new(bytes + range.start, bytes + range.end);
            *piece += terms;
        }
        self.skeleton.segments.append(&mut skeleton.segments);
        for NodeRef {
            start,
            buffer: _,
            index: _,
            indentation: _,
            context: _,
            serializer: _,
        } in &mut suffix_terms
        {
            *start += bytes;
        }
        self.terms.append(&mut suffix_terms);
        for SelectedSpan {
            range,
            condition: _,
            capability: _,
            local: _,
        } in &mut selections
        {
            *range = Span::new(bytes + range.start, bytes + range.end);
        }
        self.selections.append(&mut selections);
        for LocalUnknownSpan {
            at,
            min_column: _,
            condition: _,
        } in &mut local_unknowns
        {
            *at += bytes;
        }
        self.local_unknowns.append(&mut local_unknowns);
        true
    }

    fn append_selected(&mut self, bytes: &str, node: NodeRef) -> bool {
        if !self.append(bytes, true, node) {
            return false;
        }
        self.selections.push(SelectedSpan {
            range: Span::new(0, self.skeleton.text.len()),
            local: false,
            condition: self.condition.clone(),
            capability: None,
        });
        true
    }

    fn append(&mut self, bytes: &str, placeholder: bool, mut node: NodeRef) -> bool {
        let start = self.skeleton.text.len();
        let expanded = bytes.len().saturating_add(
            bytes
                .bytes()
                .filter(|byte| *byte == b'\n')
                .count()
                .saturating_mul(node.indentation),
        );
        if start.saturating_add(expanded) > 64 * 1024 {
            return false;
        }
        let text = indented_spelling(bytes, node.indentation);
        self.skeleton.text.push_str(&text);
        self.skeleton.segments.push(SkeletonSegment {
            range: Span::new(start, self.skeleton.text.len()),
            piece: self.terms.len(),
            placeholder,
        });
        node.start = start;
        self.terms.push(node);
        true
    }
}

fn possible_layout_guard(decision: &FrozenTest, taken: bool) -> Predicate {
    if decision.certified_guards().is_some() {
        decision.possible_predicate(taken)
    } else {
        Predicate::True
    }
}

// Keep proved line starts when the selected text has no single serialization spelling.
fn line_start_choices(
    value: &FrozenValue,
    occurrences: &[ObservationId],
    remaining: &mut usize,
) -> Option<Rc<TextBuffer>> {
    *remaining = remaining.checked_sub(1)?;
    let part = match value.value.node.as_ref() {
        ValueNode::Select { decision, yes, no } => {
            let [yes, no] =
                [yes, no].map(|arm| FrozenValue::at(Rc::clone(&value.heap), arm.clone()));
            TextPart::Select {
                decision: Rc::clone(decision),
                yes: line_start_choices(&yes, occurrences, remaining)?,
                no: line_start_choices(&no, occurrences, remaining)?,
            }
        }
        ValueNode::Leaf(Leaf { datum, origin: _ }) => {
            let starts_line = matches!(
                value.value.constant(),
                Some(helm_schema_core::GuardValue::String(text)) if text.starts_with('\n')
            ) || matches!(
                datum,
                Datum::Text(text) if matches!(
                    text.0.as_ref(),
                    super::text::TextTerm::Indent { newline: true, value: _, width: _ }
                )
            );
            if !starts_line {
                return None;
            }
            TextPart::Frozen(value.clone())
        }
    };
    Some(Rc::new(TextBuffer::immutable_text(vec![OutputNode {
        part,
        occurrences: occurrences.to_vec(),
    }])))
}

struct CapturedLayout {
    graph: Rc<TextBuffer>,
    prefix: String,
    indentation: usize,
}

fn has_captured_yaml_block(value: &super::Value, boundary: bool, remaining: &mut usize) -> bool {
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
            has_captured_yaml_block(yes, boundary, remaining)
                || has_captured_yaml_block(no, boundary, remaining)
        }
        ValueNode::Leaf(Leaf {
            datum: Datum::Text(text),
            origin: _,
        }) => match text.term() {
            super::text::TextTerm::Capture {
                graph,
                strip_marker: false,
            } => starts_yaml_block(graph, boundary, remaining),
            super::text::TextTerm::Indent {
                value,
                width: _,
                newline: _,
            } => has_captured_yaml_block(&value.value, boundary, remaining),
            _ => false,
        },
        ValueNode::Leaf(_) => false,
    }
}

fn starts_yaml_block(graph: &TextBuffer, boundary: bool, remaining: &mut usize) -> bool {
    let mut parts = graph.parts.iter();
    while let Some(part) = parts.next() {
        let Some(next) = remaining.checked_sub(1) else {
            return false;
        };
        *remaining = next;
        if matches!(part.content(), TextPart::Bytes(bytes) if bytes.trim().is_empty()) {
            continue;
        }
        let boundary = parts
            .find_map(|part| leading_line_break(part, remaining))
            .unwrap_or(boundary);
        return match part.content() {
            TextPart::Bytes(bytes) => {
                let prefix = SPLITTER
                    .as_ref()
                    .ok()
                    .and_then(|splitter| {
                        splitter.split(bytes).find(|chunk| !chunk.trim().is_empty())
                    })
                    .unwrap_or(bytes);
                let delimiter = if boundary { "\n" } else { "" };
                helm_schema_syntax::yaml_block_start(&format!("{prefix}{delimiter}00000000"), true)
                    .is_some()
            }
            TextPart::Select {
                decision: _,
                yes,
                no,
            } => {
                starts_yaml_block(yes, boundary, remaining)
                    || starts_yaml_block(no, boundary, remaining)
            }
            TextPart::Frozen(value) => has_captured_yaml_block(&value.value, boundary, remaining),
            TextPart::Unknown(_) | TextPart::Repeat(_) => false,
        };
    }
    false
}

// None means the fragment can be empty, and every nonempty alternative starts with a line break.
fn leading_line_break(part: &OutputNode, remaining: &mut usize) -> Option<bool> {
    let Some(next) = remaining.checked_sub(1) else {
        return Some(false);
    };
    *remaining = next;
    match part.content() {
        TextPart::Bytes(bytes) => (!bytes.is_empty()).then(|| bytes.starts_with('\n')),
        TextPart::Frozen(value) => Some(
            Continuation::Opaque.after_value(&value.value, 0, remaining) == Continuation::LineBreak,
        ),
        TextPart::Select {
            decision: _,
            yes,
            no,
        } => {
            let arms = [yes, no].map(|arm| {
                arm.parts
                    .iter()
                    .find_map(|part| leading_line_break(part, remaining))
            });
            if arms.contains(&Some(false)) {
                Some(false)
            } else if arms.contains(&None) {
                None
            } else {
                Some(true)
            }
        }
        TextPart::Unknown(_) | TextPart::Repeat(_) => Some(false),
    }
}

fn captured_layout(
    value: &FrozenValue,
    boundary: bool,
    remaining: &mut usize,
) -> Option<CapturedLayout> {
    *remaining = remaining.checked_sub(1)?;
    let text = match value.value.node.as_ref() {
        ValueNode::Leaf(Leaf {
            datum: Datum::Text(text),
            origin: _,
        }) => text,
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
        }) => return None,
        ValueNode::Select { decision, yes, no } => {
            // A scalar capture retains its lexical transfer through the caller's hole.
            if !has_captured_yaml_block(yes, boundary, remaining)
                && !has_captured_yaml_block(no, boundary, remaining)
            {
                return None;
            }
            let [yes, no] = [yes, no].map(|branch| {
                let frozen = FrozenValue::at(Rc::clone(&value.heap), branch.clone());
                Rc::new(TextBuffer::immutable_text(vec![
                    TextPart::Frozen(frozen).into(),
                ]))
            });
            return Some(CapturedLayout {
                graph: Rc::new(TextBuffer::immutable_text(vec![
                    TextPart::Select {
                        decision: Rc::clone(decision),
                        yes,
                        no,
                    }
                    .into(),
                ])),
                prefix: String::new(),
                indentation: 0,
            });
        }
    };
    match text.0.as_ref() {
        super::text::TextTerm::Capture {
            graph,
            strip_marker: false,
        } => Some(CapturedLayout {
            graph: Rc::clone(graph),
            prefix: String::new(),
            indentation: 0,
        }),
        super::text::TextTerm::Indent {
            value,
            width,
            newline,
        } => {
            let mut capture = captured_layout(value, boundary, remaining)?;
            capture.prefix = super::text::indent(&capture.prefix, *width, *newline);
            capture.indentation = capture.indentation.checked_add(*width)?;
            (capture.prefix.len() <= 64 * 1024 && capture.indentation <= 64 * 1024)
                .then_some(capture)
        }
        super::text::TextTerm::Resolved {
            term: _,
            literal: _,
        }
        | super::text::TextTerm::Capture {
            graph: _,
            strip_marker: true,
        }
        | super::text::TextTerm::Tpl {
            source: _,
            result: _,
        }
        | super::text::TextTerm::Json {
            value: _,
            pretty: _,
            escape_html: _,
            literal: _,
        }
        | super::text::TextTerm::Quote { value: _ }
        | super::text::TextTerm::Yaml {
            value: _,
            pretty: _,
        }
        | super::text::TextTerm::Encoded {
            value: _,
            alphabet: _,
        } => None,
    }
}

#[derive(Default)]
struct SyntaxContexts {
    frozen: ahash::AHashMap<(*const super::HeapVersion, *const ValueNode), FrozenSpelling>,
    frozen_bytes: usize,
    spellings: ahash::AHashMap<
        (*const super::HeapVersion, *const ValueNode, PayloadShape),
        CachedSpelling,
    >,
    spelling_bytes: usize,
    entries: ahash::AHashMap<Skeleton, SyntaxContext>,
    bytes: usize,
    chunks: ahash::AHashMap<Skeleton, Option<Rc<YamlOwnership>>>,
    chunk_bytes: usize,
    contributions: ahash::AHashMap<String, BlockFragment>,
    contribution_bytes: usize,
}

struct CachedSpelling {
    result: Spellings,
    work: usize,
}

enum CachedDocuments {
    Uncomputed,
    Parsed(Option<ManifestChunks>),
}

struct SyntaxContext {
    documents: CachedDocuments,
    hosts: Vec<ContributionHost>,
}

struct ContributionHost {
    contribution: BlockContribution,
    destination: Option<ContributionDestination>,
}

impl SyntaxContexts {
    fn frozen_spelling(&mut self, value: &FrozenValue) -> FrozenSpelling {
        let key = (Rc::as_ptr(&value.heap), Rc::as_ptr(&value.value.node));
        if let Some(spelling) = self.frozen.get(&key) {
            return spelling.clone();
        }
        let text = value.exact_text();
        let dependent = match value.value.node.as_ref() {
            ValueNode::Leaf(Leaf { datum: _, origin }) => {
                origin.identity.is_some() || !origin.influences.is_empty()
            }
            ValueNode::Select {
                decision: _,
                yes: _,
                no: _,
            } => false,
        };
        let spelling = FrozenSpelling {
            independent: text.is_some() && !dependent && value.inputs().is_empty(),
            text,
        };
        let cost = spelling.text.as_ref().map_or(0, String::len);
        if self.frozen.len() < 1024 && self.frozen_bytes.saturating_add(cost) <= 1024 * 1024 {
            self.frozen_bytes += cost;
            self.frozen.insert(key, spelling.clone());
        }
        spelling
    }

    fn payload(
        &mut self,
        value: &FrozenValue,
        shape: PayloadShape,
        remaining: &mut usize,
    ) -> Spellings {
        let key = (
            Rc::as_ptr(&value.heap),
            Rc::as_ptr(&value.value.node),
            shape,
        );
        if let Some(cached) = self.spellings.get(&key)
            && *remaining > cached.work
        {
            *remaining -= cached.work;
            return cached.result.clone();
        }
        let mut query = SpellingTransfer::new(shape, *remaining);
        let result = query.value(value);
        let work = query.work();
        let cost = result
            .known
            .iter()
            .map(|arm| arm.bytes.len())
            .sum::<usize>();
        if work < *remaining
            && self.spellings.len() < 1024
            && self.spelling_bytes.saturating_add(cost) <= 1024 * 1024
        {
            self.spelling_bytes += cost;
            self.spellings.insert(
                key,
                CachedSpelling {
                    result: result.clone(),
                    work,
                },
            );
        }
        *remaining = remaining.saturating_sub(work);
        result
    }

    fn block_fragment(&mut self, text: &str) -> BlockFragment {
        if let Some(cached) = self.contributions.get(text) {
            return *cached;
        }
        let result = block_fragment(text);
        if self.contributions.len() < 256
            && self.contribution_bytes.saturating_add(text.len()) <= 256 * 1024
        {
            self.contribution_bytes += text.len();
            self.contributions.insert(text.to_owned(), result);
        }
        result
    }

    fn parse_chunk(&mut self, document: Skeleton) -> Option<Rc<YamlOwnership>> {
        if let Some(cached) = self.chunks.get(&document) {
            return cached.clone();
        }
        let parsed = helm_schema_syntax::first_document_ownership(document.clone())
            .ok()
            .map(Rc::new);
        let cost = document
            .text
            .len()
            .saturating_mul(2)
            .saturating_add(
                document
                    .segments
                    .len()
                    .saturating_mul(std::mem::size_of::<SkeletonSegment>()),
            )
            .saturating_add(parsed.as_ref().map_or(0, |ownership| {
                ownership
                    .nodes
                    .len()
                    .saturating_mul(std::mem::size_of::<helm_schema_syntax::YamlNode>())
            }));
        if self.chunks.len() < 4096 && self.chunk_bytes.saturating_add(cost) <= 16 * 1024 * 1024 {
            self.chunk_bytes += cost;
            self.chunks.insert(document, parsed.clone());
        }
        parsed
    }

    fn contribution_host(
        &mut self,
        skeleton: &Skeleton,
        contribution: BlockContribution,
        output: FileOutput,
    ) -> Option<ContributionDestination> {
        if skeleton.text.trim().is_empty() {
            return (contribution.indentation == 0).then_some(ContributionDestination::Node);
        }
        if let Some(entry) = self.entries.get(skeleton)
            && let Some(host) = entry
                .hosts
                .iter()
                .find(|host| host.contribution == contribution)
        {
            return host.destination;
        }
        let destination = if matches!(output, FileOutput::Manifest)
            && let Some(chunk) = indented_last_chunk(&skeleton.text)
        {
            self.parse_chunk(Skeleton {
                text: chunk.to_owned(),
                segments: Vec::new(),
            })
            .and_then(|owned| contribution_host(&owned, contribution))
        } else if let Some(CachedDocuments::Parsed(cached_documents)) =
            self.entries.get(skeleton).map(|entry| &entry.documents)
        {
            cached_documents.as_ref().and_then(|documents| {
                contribution_host(&documents.owned.last()?.ownership, contribution)
            })
        } else {
            self.last_owned_chunk(skeleton, output)
                .and_then(|owned| contribution_host(&owned, contribution))
        };
        if let Some(entry) = self.entries.get_mut(skeleton) {
            if entry.hosts.len() < 32 {
                entry.hosts.push(ContributionHost {
                    contribution,
                    destination,
                });
            }
        } else {
            let key_cost = skeleton_key_cost(skeleton);
            if self.entries.len() < 2048 && self.bytes.saturating_add(key_cost) <= 16 * 1024 * 1024
            {
                self.bytes += key_cost;
                self.entries.insert(
                    skeleton.clone(),
                    SyntaxContext {
                        documents: CachedDocuments::Uncomputed,
                        hosts: vec![ContributionHost {
                            contribution,
                            destination,
                        }],
                    },
                );
            }
        }
        destination
    }

    fn last_owned_chunk(
        &mut self,
        skeleton: &Skeleton,
        output: FileOutput,
    ) -> Option<Rc<YamlOwnership>> {
        if matches!(output, FileOutput::YamlDocument) {
            return (!skeleton.text.trim().is_empty())
                .then(|| self.parse_chunk(skeleton.clone()))
                .flatten();
        }
        let ranges = manifest_chunk_ranges(&skeleton.text)?;
        for Span { start, end } in ranges.into_iter().rev() {
            let Some((_, document)) = chunk_skeleton(skeleton, start, end) else {
                continue;
            };
            if let Some(owned) = self.parse_chunk(document) {
                return Some(owned);
            }
        }
        None
    }

    fn has_valid_document(&mut self, skeleton: &Skeleton, output: FileOutput) -> bool {
        if let Some(entry) = self.entries.get(skeleton)
            && let CachedDocuments::Parsed(cached) = &entry.documents
        {
            return cached
                .as_ref()
                .is_some_and(|chunks| !chunks.owned.is_empty());
        }
        if matches!(output, FileOutput::YamlDocument) {
            return !skeleton.text.trim().is_empty()
                && self.parse_chunk(skeleton.clone()).is_some();
        }
        let Some(ranges) = manifest_chunk_ranges(&skeleton.text) else {
            return false;
        };
        for Span { start, end } in ranges {
            let Some((_, document)) = chunk_skeleton(skeleton, start, end) else {
                continue;
            };
            if self.parse_chunk(document).is_some() {
                return true;
            }
        }
        false
    }

    #[tracing::instrument(skip_all, name = "syntax_context", fields(cache_hit = tracing::field::Empty))]
    fn documents(
        &mut self,
        skeleton: &Skeleton,
        removed: &[Span],
        output: FileOutput,
    ) -> Option<ManifestChunks> {
        let skeleton = if removed.is_empty() {
            Cow::Borrowed(skeleton)
        } else {
            Cow::Owned(stripped_skeleton(skeleton, removed))
        };
        if let Some(entry) = self.entries.get(skeleton.as_ref())
            && let CachedDocuments::Parsed(cached) = &entry.documents
        {
            tracing::Span::current().record("cache_hit", true);
            return cached.clone();
        }
        tracing::Span::current().record("cache_hit", false);
        let documents = self.parse_documents(&skeleton, output);
        let doc_cost = documents_cache_cost(documents.as_ref());
        // Cache only syntax; execution guards and lexical boundaries remain with each layout.
        if let Some(entry) = self.entries.get_mut(skeleton.as_ref()) {
            if self.bytes.saturating_add(doc_cost) <= 16 * 1024 * 1024 {
                self.bytes += doc_cost;
                entry.documents = CachedDocuments::Parsed(documents.clone());
            }
        } else {
            let cost = skeleton_key_cost(&skeleton).saturating_add(doc_cost);
            if self.entries.len() < 2048 && self.bytes.saturating_add(cost) <= 16 * 1024 * 1024 {
                self.bytes += cost;
                self.entries.insert(
                    skeleton.into_owned(),
                    SyntaxContext {
                        documents: CachedDocuments::Parsed(documents.clone()),
                        hosts: Vec::new(),
                    },
                );
            }
        }
        documents
    }

    #[tracing::instrument(skip_all)]
    fn parse_documents(
        &mut self,
        skeleton: &Skeleton,
        output: FileOutput,
    ) -> Option<ManifestChunks> {
        if matches!(output, FileOutput::YamlDocument) {
            let mut chunks = ManifestChunks::default();
            if skeleton.text.trim().is_empty() {
                return Some(chunks);
            }
            if let Some(ownership) = self.parse_chunk(skeleton.clone()) {
                let doc_end = ownership
                    .nodes
                    .first()
                    .map_or(skeleton.text.len(), |root| root.span.end);
                let trailing_content = has_trailing_yaml_tokens(&skeleton.text, doc_end);
                let (ownership, scope_end) = if trailing_content {
                    let Some(first_doc) = slice_skeleton_prefix(skeleton, doc_end) else {
                        return Some(chunks);
                    };
                    let Some(first_ownership) = self.parse_chunk(first_doc) else {
                        return Some(chunks);
                    };
                    (first_ownership, doc_end)
                } else {
                    (ownership, skeleton.text.len())
                };
                chunks.owned.push(DocumentLayout {
                    ownership,
                    node_index: Rc::default(),
                    offset: 0,
                    scope: Span::new(0, scope_end),
                    trailing_content,
                    condition: Predicate::True,
                    validity: None,
                    boundaries: Vec::new(),
                    selections: Vec::new(),
                    serializations: Vec::new(),
                    local_unknowns: Vec::new(),
                });
            }
            return Some(chunks);
        }
        let ranges = manifest_chunk_ranges(&skeleton.text)?;
        let mut chunks = ManifestChunks::default();
        for scope @ Span { start, end } in ranges {
            let Some((chunk_start, document)) = chunk_skeleton(skeleton, start, end) else {
                continue;
            };
            // A hole can change an earlier separator's greedy whitespace match and all later
            // boundaries, even when this chunk contains only literal bytes.
            let exact_prefix = skeleton
                .segments
                .iter()
                .all(|segment| !segment.placeholder || segment.range.start >= end);
            let Some(ownership) = self.parse_chunk(document) else {
                if exact_prefix
                    && let Some(text) = skeleton.text.get(chunk_start..end)
                    && helm_schema_syntax::manifest_chunk_rejection(text) == Some(true)
                {
                    chunks.rejected.push(scope);
                }
                continue;
            };
            chunks.owned.push(DocumentLayout {
                ownership,
                node_index: Rc::default(),
                offset: chunk_start,
                scope,
                trailing_content: false,
                condition: Predicate::True,
                validity: None,
                boundaries: Vec::new(),
                selections: Vec::new(),
                serializations: Vec::new(),
                local_unknowns: Vec::new(),
            });
        }
        Some(chunks)
    }
}

fn skeleton_key_cost(skeleton: &Skeleton) -> usize {
    skeleton.text.len().saturating_mul(3).saturating_add(
        skeleton
            .segments
            .len()
            .saturating_mul(std::mem::size_of::<SkeletonSegment>()),
    )
}

fn documents_cache_cost(documents: Option<&ManifestChunks>) -> usize {
    documents
        .map_or(0, |chunks| chunks.rejected.len())
        .saturating_mul(std::mem::size_of::<Span>())
        .saturating_add(
            documents
                .into_iter()
                .flat_map(|chunks| &chunks.owned)
                .map(|document| {
                    document.ownership.nodes.len().saturating_mul(
                        std::mem::size_of::<helm_schema_syntax::YamlNode>()
                            + std::mem::size_of::<IndexedNode>(),
                    )
                })
                .sum::<usize>(),
        )
}

fn has_trailing_yaml_tokens(text: &str, doc_end: usize) -> bool {
    let Some(rest) = text.get(doc_end..) else {
        return false;
    };
    rest.lines().any(|line| {
        let trimmed = line.trim();
        !trimmed.is_empty() && !trimmed.starts_with('#')
    })
}

fn slice_skeleton_prefix(skeleton: &Skeleton, end: usize) -> Option<Skeleton> {
    let text = skeleton.text.get(..end)?;
    if text.trim().is_empty() {
        return None;
    }
    let segments = skeleton
        .segments
        .iter()
        .filter_map(|segment| {
            let SkeletonSegment {
                range,
                piece,
                placeholder,
            } = *segment;
            let to = range.end.min(end);
            (range.start < to || (zero_width_hole(segment) && range.start <= end)).then(|| {
                SkeletonSegment {
                    range: Span::new(range.start, to),
                    piece,
                    placeholder,
                }
            })
        })
        .collect();
    Some(Skeleton {
        text: text.to_owned(),
        segments,
    })
}

fn manifest_chunk_ranges(text: &str) -> Option<Vec<Span>> {
    let Ok(splitter) = &*SPLITTER else {
        return None;
    };
    let mut ranges = Vec::new();
    let mut start = 0;
    let trimmed = text.trim_start_matches(char::is_whitespace);
    let trim = text.len() - trimmed.len();
    for separator in splitter.find_iter(trimmed) {
        ranges.push(Span::new(start, trim + separator.start()));
        start = trim + separator.end();
    }
    ranges.push(Span::new(start, text.len()));
    Some(ranges)
}

fn chunk_skeleton(skeleton: &Skeleton, start: usize, end: usize) -> Option<(usize, Skeleton)> {
    let text = skeleton
        .text
        .get(start..end)?
        .trim_start_matches(char::is_whitespace);
    let chunk_start = end - text.len();
    if text.is_empty() {
        return None;
    }
    let segments = skeleton
        .segments
        .iter()
        .filter_map(|segment| {
            let SkeletonSegment {
                range,
                piece,
                placeholder,
            } = *segment;
            let from = range.start.max(chunk_start);
            let to = range.end.min(end);
            (from < to || (zero_width_hole(segment) && (chunk_start..=end).contains(&range.start)))
                .then(|| SkeletonSegment {
                    range: Span::new(from - chunk_start, to - chunk_start),
                    piece,
                    placeholder,
                })
        })
        .collect();
    Some((
        chunk_start,
        Skeleton {
            text: text.to_owned(),
            segments,
        },
    ))
}

fn combined_skeleton(outer: &Skeleton, inner: &Skeleton) -> Skeleton {
    let shift = outer.text.len();
    let mut text = String::with_capacity(shift + inner.text.len());
    text.push_str(&outer.text);
    text.push_str(&inner.text);
    let mut segments = Vec::with_capacity(outer.segments.len() + inner.segments.len());
    segments.extend_from_slice(&outer.segments);
    segments.extend(inner.segments.iter().map(|segment| SkeletonSegment {
        range: Span::new(shift + segment.range.start, shift + segment.range.end),
        piece: segment.piece,
        placeholder: segment.placeholder,
    }));
    Skeleton { text, segments }
}

fn indented_last_chunk(text: &str) -> Option<&str> {
    let chunk = if let Ok(splitter) = &*SPLITTER {
        let trimmed = text.trim_start_matches(char::is_whitespace);
        let trim = text.len() - trimmed.len();
        let start = splitter
            .find_iter(trimmed)
            .last()
            .map_or(0, |separator| trim + separator.end());
        text.get(start..)?
    } else {
        text
    };
    let trimmed = chunk.trim_start_matches(char::is_whitespace);
    if trimmed.is_empty() {
        return None;
    }
    let offset = chunk.len() - trimmed.len();
    let line_indent = chunk[..offset]
        .rsplit(helm_schema_syntax::is_yaml_line_break)
        .next()
        .unwrap_or_default();
    (!line_indent.is_empty()).then_some(chunk)
}

fn collect_enclosing_skeletons(
    enclosing: Enclosing<'_>,
    suffix: &Skeleton,
    max_variants: usize,
    max_bytes: usize,
) -> Option<Vec<Skeleton>> {
    match enclosing {
        Enclosing::Root => Some(vec![suffix.clone()]),
        Enclosing::Layer { outer, prefixes } => {
            let mut layer = Vec::new();
            for prefix in prefixes {
                if prefix.skeleton.text.len().saturating_add(suffix.text.len()) > max_bytes {
                    return None;
                }
                let combined = if prefix.skeleton.text.is_empty() {
                    suffix.clone()
                } else if suffix.text.is_empty() {
                    prefix.skeleton.clone()
                } else {
                    combined_skeleton(&prefix.skeleton, suffix)
                };
                layer.push(combined);
                if layer.len() > max_variants {
                    return None;
                }
            }
            if matches!(outer, Enclosing::Root) {
                return Some(layer);
            }
            let mut all = Vec::new();
            for item in &layer {
                let nested = collect_enclosing_skeletons(*outer, item, max_variants, max_bytes)?;
                for full in nested {
                    all.push(full);
                    if all.len() > max_variants {
                        return None;
                    }
                }
            }
            Some(all)
        }
    }
}

const REMOVED_MARKER: &str = "<no value>";

fn marker_ranges(text: &str) -> Vec<Span> {
    text.match_indices(REMOVED_MARKER)
        .map(|(start, marker)| Span::new(start, start + marker.len()))
        .collect()
}

impl MarkerProvenance {
    fn record(&mut self, skeleton: &Skeleton, terms: &[NodeRef], removed: &[Span]) {
        let mut affected = BTreeSet::new();
        let mut mark = |span: Span| {
            let start = skeleton
                .segments
                .partition_point(|segment| segment.range.end <= span.start);
            affected.extend(
                skeleton
                    .segments
                    .get(start..)
                    .into_iter()
                    .flatten()
                    .take_while(|segment| segment.range.start < span.end)
                    .map(|segment| segment.piece),
            );
        };
        for span in removed {
            mark(*span);
        }
        for segment in skeleton
            .segments
            .iter()
            .filter(|segment| segment.placeholder)
        {
            mark(segment.range);
            let before = &skeleton.text[..segment.range.start];
            let after = &skeleton.text[segment.range.end..];
            for length in 1..REMOVED_MARKER.len() {
                if before.ends_with(&REMOVED_MARKER[..length]) {
                    mark(Span::new(segment.range.start - length, segment.range.start));
                }
                if after.starts_with(&REMOVED_MARKER[REMOVED_MARKER.len() - length..]) {
                    mark(Span::new(segment.range.end, segment.range.end + length));
                }
            }
        }
        for index in affected {
            let Some(term) = terms.get(index) else {
                self.incomplete = true;
                continue;
            };
            let ids = term
                .node()
                .into_iter()
                .flat_map(|node| node.occurrences.iter())
                .chain(term.context.iter())
                .copied()
                .collect::<Vec<_>>();
            self.incomplete |= ids.is_empty();
            self.affected.extend(ids);
        }
    }
}

fn may_be_stripped(text: &str) -> bool {
    text.contains(REMOVED_MARKER)
        || (!text.is_empty() && REMOVED_MARKER.contains(text))
        || (1..REMOVED_MARKER.len()).any(|length| {
            text.ends_with(&REMOVED_MARKER[..length])
                || text.starts_with(&REMOVED_MARKER[REMOVED_MARKER.len() - length..])
        })
}

fn stripped_skeleton(skeleton: &Skeleton, removed: &[Span]) -> Skeleton {
    let translate = |position: usize| {
        position
            - removed
                .iter()
                .map(|range| position.min(range.end).saturating_sub(range.start))
                .sum::<usize>()
    };
    let mut text = String::with_capacity(skeleton.text.len());
    let mut start = 0;
    for range in removed {
        text.push_str(&skeleton.text[start..range.start]);
        start = range.end;
    }
    text.push_str(&skeleton.text[start..]);
    Skeleton {
        text,
        segments: skeleton
            .segments
            .iter()
            .filter_map(|segment| {
                let SkeletonSegment {
                    range,
                    piece,
                    placeholder,
                } = *segment;
                let start = translate(range.start);
                let end = translate(range.end);
                (start < end || zero_width_hole(segment)).then_some(SkeletonSegment {
                    range: Span::new(start, end),
                    piece,
                    placeholder,
                })
            })
            .collect(),
    }
}

/// When an exhaustive inexact branch's two arms both expand into single-line dynamic plain
/// words (for example `printf "%s@%s"` vs `printf "%s:%s"`), both occupy one inline scalar
/// slot in the enclosing YAML document. Collapsing them to one placeholder carrying the
/// original `TextPart::Select` lets `LexicalTransfers::choice` certify their shared lexical
/// state without stamping an approximate `SelectedSpan` onto downstream manifest fields.
fn collapse_inexact_inline_scalar(
    decision: &Rc<FrozenTest>,
    branches: [&Rc<TextBuffer>; 2],
    node: &NodeRef,
    yes: &LayoutContext,
    no: &LayoutContext,
) -> Option<LayoutContext> {
    let [yes_graph, no_graph] = branches;
    if yes.condition != no.condition
        || yes.condition.contains_approximation()
        || !yes.selections.is_empty()
        || !no.selections.is_empty()
        || !yes.local_unknowns.is_empty()
        || !no.local_unknowns.is_empty()
        || yes.terms.is_empty()
        || no.terms.is_empty()
        || yes.terms.iter().any(|term| term.serializer.is_some())
        || no.terms.iter().any(|term| term.serializer.is_some())
        || !is_inline_plain_word(&yes.skeleton.text)
        || !is_inline_plain_word(&no.skeleton.text)
    {
        return None;
    }
    let yes_occurrences = single_whole_arm_occurrences(yes_graph)?;
    let no_occurrences = single_whole_arm_occurrences(no_graph)?;
    let occurrences = node
        .node()
        .into_iter()
        .flat_map(|output| output.occurrences.iter().copied())
        .chain(yes_occurrences)
        .chain(no_occurrences)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let selected = OutputNode {
        occurrences,
        part: TextPart::Select {
            decision: Rc::clone(decision),
            yes: Rc::clone(yes_graph),
            no: Rc::clone(no_graph),
        },
    };
    let collapsed = NodeRef {
        buffer: Rc::new(TextBuffer {
            parts: vec![selected].into(),
            ..TextBuffer::default()
        }),
        index: 0,
        start: 0,
        indentation: node.indentation,
        context: Rc::clone(&node.context),
        serializer: None,
    };
    let placeholder = "00000000";
    Some(LayoutContext {
        skeleton: Skeleton {
            text: placeholder.to_owned(),
            segments: vec![SkeletonSegment {
                range: Span::new(0, placeholder.len()),
                piece: 0,
                placeholder: true,
            }],
        },
        terms: vec![collapsed],
        selections: Vec::new(),
        local_unknowns: Vec::new(),
        condition: yes.condition.clone(),
    })
}

fn is_inline_plain_word(text: &str) -> bool {
    !text.is_empty()
        && !text.contains(['"', '\'', '\\', ' '])
        && text
            .chars()
            .try_fold(LexicalState::FlowPlainStart, LexicalState::step)
            == Some(LexicalState::FlowPlain)
}

fn single_whole_arm_occurrences(graph: &TextBuffer) -> Option<Vec<ObservationId>> {
    let mut non_empty = graph
        .parts
        .iter()
        .filter(|part| !matches!(part.content(), TextPart::Bytes(bytes) if bytes.is_empty()));
    match (non_empty.next(), non_empty.next()) {
        (Some(only), None) => Some(only.occurrences.clone()),
        _ => graph
            .parts
            .iter()
            .all(|part| part.occurrences.is_empty())
            .then(Vec::new),
    }
}

fn zero_width_hole(segment: &SkeletonSegment) -> bool {
    segment.placeholder && segment.range.start == segment.range.end
}

fn segments_in(skeleton: &Skeleton, span: Span) -> impl Iterator<Item = &SkeletonSegment> {
    let first = skeleton
        .segments
        .partition_point(|segment| segment.range.end <= span.start);
    skeleton
        .segments
        .get(first..)
        .unwrap_or_default()
        .iter()
        .take_while(move |segment| segment.range.start < span.end)
}

fn has_placeholder_start(skeleton: &Skeleton, span: Span) -> bool {
    let first = skeleton
        .segments
        .partition_point(|segment| segment.range.start < span.start);
    skeleton
        .segments
        .get(first..)
        .unwrap_or_default()
        .iter()
        .take_while(|segment| segment.range.start < span.end)
        .any(|segment| segment.placeholder)
}

fn has_non_zero_placeholder_start(skeleton: &Skeleton, span: Span) -> bool {
    let first = skeleton
        .segments
        .partition_point(|segment| segment.range.start < span.start);
    skeleton
        .segments
        .get(first..)
        .unwrap_or_default()
        .iter()
        .take_while(|segment| segment.range.start < span.end)
        .any(|segment| segment.placeholder && !zero_width_hole(segment))
}

fn next_non_zero_placeholder_start(skeleton: &Skeleton, from: usize) -> usize {
    let first = skeleton
        .segments
        .partition_point(|segment| segment.range.start < from);
    skeleton
        .segments
        .get(first..)
        .unwrap_or_default()
        .iter()
        .find(|segment| segment.placeholder && !zero_width_hole(segment))
        .map_or(usize::MAX, |segment| segment.range.start)
}

fn lexical_range_key(node: &ValueNode) -> Option<&ValuesPath> {
    let ValueNode::Leaf(Leaf {
        datum:
            Datum::Scalar {
                go_type: _,
                content: Some(super::scalar_value::ScalarContent::RangeKey(path)),
            },
        origin: _,
    }) = node
    else {
        return None;
    };
    Some(path)
}

fn guard_has_each_member(predicate: &Predicate) -> bool {
    predicate.value_paths().iter().any(|path| {
        path.segments()
            .any(helm_schema_core::Segment::is_each_member)
    })
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct BufferContext {
    graph: *const TextBuffer,
    state: LexicalState,
    transforms: Vec<super::relationship::TextTransform>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct TransformedValueContext {
    heap: *const super::HeapVersion,
    node: *const ValueNode,
    state: LexicalState,
    transforms: Vec<super::relationship::TextTransform>,
    leading_invalid: bool,
}

struct LexicalTransfers<'a> {
    /// Address-keyed, so each entry holds its key alive: a key never names a reused address
    /// (layouts build and drop temporary choice buffers while this cache lives).
    values: AHashMap<
        (*const super::HeapVersion, *const ValueNode, LexicalState),
        (FrozenValue, States),
    >,
    transformed_values: AHashMap<TransformedValueContext, (FrozenValue, States)>,
    buffers: AHashMap<BufferContext, (Rc<TextBuffer>, States)>,
    remaining: usize,
    input_paths: &'a super::input_paths::InputPaths,
    input_objects: &'a BTreeMap<ValuesPath, super::InputBacking>,
    map_depth: usize,
}

impl<'a> LexicalTransfers<'a> {
    fn new(
        input_paths: &'a super::input_paths::InputPaths,
        input_objects: &'a BTreeMap<ValuesPath, super::InputBacking>,
    ) -> Self {
        Self {
            values: AHashMap::new(),
            transformed_values: AHashMap::new(),
            buffers: AHashMap::new(),
            remaining: 4096,
            input_paths,
            input_objects,
            map_depth: 0,
        }
    }

    fn value(&mut self, value: &FrozenValue, state: LexicalState, memo: &PredicateMemo) -> States {
        let FrozenValue {
            heap,
            value: super::Value { node },
        } = value;
        let key = (Rc::as_ptr(heap), Rc::as_ptr(node), state);
        if let Some((_, result)) = self.values.get(&key) {
            return result.clone();
        }
        if self.remaining == 0 && !state.is_absorbing() {
            return States::new();
        }
        self.remaining = self.remaining.saturating_sub(1);
        let initial = BTreeMap::from([(state, Predicate::True)]);
        let result = if state.is_absorbing() {
            initial
        } else if let Some(helm_schema_core::GuardValue::String(text)) = value.literal() {
            quoted::literal(initial, text, memo)
        } else if let Some(path) = lexical_range_key(node) {
            quoted::range_key(state, path, &[])
        } else if let Some(states) = domain_states(value, state, &[]) {
            states
        } else if let Some(states) = scalar_type_states(node.as_ref(), state, &initial, memo) {
            states
        } else if let Some(derivation) = value.value.operation_preimage() {
            self.derived(derivation, state, memo)
        } else if let Some(path) = value.identity() {
            if value.go_type() == super::kinds::GoType::String {
                quoted::input(initial, path, memo)
            } else {
                quoted::formatted_input(initial, path, value.go_type(), memo)
            }
        } else if let Some(text) = value.exact_text() {
            quoted::literal(initial, &text, memo)
        } else {
            match value.value.node.as_ref() {
                ValueNode::Leaf(Leaf {
                    datum: Datum::Text(text),
                    origin: _,
                }) => self.text(text, state, memo),
                ValueNode::Select { decision, yes, no } => {
                    let branches = [yes, no].map(|branch| {
                        self.value(
                            &FrozenValue::at(Rc::clone(&value.heap), branch.clone()),
                            state,
                            memo,
                        )
                    });
                    Self::choice(decision, branches, memo)
                }
                ValueNode::Leaf(Leaf {
                    datum:
                        Datum::Map {
                            view: _,
                            target: Some(target),
                        },
                    origin: _,
                }) => self.map(value, target, state, memo),
                ValueNode::Leaf(Leaf {
                    datum:
                        Datum::Map {
                            view: _,
                            target: None,
                        },
                    origin: _,
                }) => quoted::literal(initial, "map[]", memo),
                ValueNode::Leaf(Leaf {
                    datum:
                        Datum::Scalar {
                            go_type: _,
                            content: _,
                        }
                        | Datum::Sequence(_)
                        | Datum::Strings(_)
                        | Datum::Slot {
                            backing: _,
                            index: _,
                        }
                        | Datum::Unknown(_),
                    origin: _,
                }) => States::new(),
            }
        };
        if self.remaining > 0 || state.is_absorbing() {
            self.values.insert(key, (value.clone(), result.clone()));
        }
        result
    }

    fn derived(
        &mut self,
        derivation: &super::relationship::Derivation,
        state: LexicalState,
        memo: &PredicateMemo,
    ) -> States {
        match &derivation.operation {
            super::relationship::ValueOperation::Text(transform) => self.transformed(
                &derivation.source,
                state,
                std::slice::from_ref(transform),
                memo,
            ),
            super::relationship::ValueOperation::Format(
                format @ (TextFormat::Value | TextFormat::String),
            ) => self.stringified(&derivation.source, *format, state, memo),
            super::relationship::ValueOperation::DecodedNumber => {
                if matches!(
                    state,
                    LexicalState::Double
                        | LexicalState::DoubleSafe
                        | LexicalState::Single
                        | LexicalState::SingleSafe
                        | LexicalState::PlainStart
                        | LexicalState::Plain
                        | LexicalState::PlainColon
                        | LexicalState::FlowPlainStart
                        | LexicalState::FlowPlain
                        | LexicalState::FlowPlainColon
                        | LexicalState::TruncatableWord
                        | LexicalState::FlowTruncatableWord
                ) {
                    quoted::literal(BTreeMap::from([(state, Predicate::True)]), "0", memo)
                } else {
                    States::new()
                }
            }
            super::relationship::ValueOperation::Trim => self.edited_value(
                &derivation.source,
                state,
                quoted::EditedOp::Trim,
                &[],
                &[],
                memo,
            ),
            super::relationship::ValueOperation::SplitSegment(_) => self.edited_value(
                &derivation.source,
                state,
                quoted::EditedOp::Substring,
                &[],
                &[],
                memo,
            ),
            super::relationship::ValueOperation::Decode(_)
            | super::relationship::ValueOperation::DecodeCapture {
                decoder: _,
                sealed: _,
            }
            | super::relationship::ValueOperation::Capability { decision: _ }
            | super::relationship::ValueOperation::Length { nonempty: _ }
            | super::relationship::ValueOperation::IntProgression { nonempty: _ }
            | super::relationship::ValueOperation::SplitLiteral { separator: _ }
            | super::relationship::ValueOperation::Join { separator: _ }
            | super::relationship::ValueOperation::DecodedMember(_)
            | super::relationship::ValueOperation::Numeric(_)
            | super::relationship::ValueOperation::Descriptor { kind_only: _ }
            | super::relationship::ValueOperation::Item(_)
            | super::relationship::ValueOperation::Member(_)
            | super::relationship::ValueOperation::Copy
            | super::relationship::ValueOperation::Pick(_)
            | super::relationship::ValueOperation::Merge { overwrite: _ }
            | super::relationship::ValueOperation::SequenceParts(_)
            | super::relationship::ValueOperation::MergedParts { post_heap: _ }
            | super::relationship::ValueOperation::JoinedParts {
                join_id: _,
                unknown_writes: _,
                input_path: _,
                layers: _,
            }
            | super::relationship::ValueOperation::LoopActionFree {
                guard: _,
                unknown_writes: _,
                preserved_collections: _,
                yaml_escape_free: _,
            } => States::new(),
        }
    }

    fn stringified(
        &mut self,
        source: &FrozenValue,
        format: TextFormat,
        state: LexicalState,
        memo: &PredicateMemo,
    ) -> States {
        if let ValueNode::Select { decision, yes, no } = source.value.node.as_ref() {
            if self.remaining == 0 {
                return States::new();
            }
            self.remaining -= 1;
            let branches = [yes, no].map(|branch| {
                self.stringified(
                    &FrozenValue::at(Rc::clone(&source.heap), branch.clone()),
                    format,
                    state,
                    memo,
                )
            });
            return Self::choice(decision, branches, memo);
        }
        let path = source.identity();
        let mut unchanged_guard = Predicate::True;
        if let Some(path) = path
            && matches!(
                source.go_type(),
                super::kinds::GoType::Map
                    | super::kinds::GoType::Slice
                    | super::kinds::GoType::Unknown
            )
        {
            let mut query = super::relationship::RelationshipQuery::new(
                self.input_objects,
                memo,
                self.remaining.min(1024),
            );
            let guard = query.original_unchanged_guard(path, &source.heap);
            self.remaining = self.remaining.saturating_sub(query.work());
            let Some(guard) = guard else {
                return States::new();
            };
            unchanged_guard = guard;
        }
        let mut states = self.value(source, state, memo);
        // `toString` / `printf "%v"` prints nil as `<nil>` (literal marker-free `<`).
        if let Some(path) = path {
            let nil = super::kinds::input_nil_predicate(path);
            for condition in states.values_mut() {
                let mut parts = vec![condition.clone(), nil.clone().negated()];
                if unchanged_guard != Predicate::True {
                    parts.push(unchanged_guard.clone());
                }
                *condition = memo.normalize(Predicate::all(parts));
            }
            if format == TextFormat::Value {
                let mut nil_parts = vec![nil];
                if unchanged_guard != Predicate::True {
                    nil_parts.push(unchanged_guard);
                }
                let nil_guard = memo.normalize(Predicate::all(nil_parts));
                for (end, guard) in
                    quoted::literal(BTreeMap::from([(state, nil_guard)]), "<nil>", memo)
                {
                    quoted::merge(&mut states, end, guard, memo);
                }
            }
        } else if unchanged_guard != Predicate::True {
            for condition in states.values_mut() {
                *condition = memo.normalize(Predicate::all(vec![
                    condition.clone(),
                    unchanged_guard.clone(),
                ]));
            }
        }
        states
    }

    fn transformed(
        &mut self,
        value: &FrozenValue,
        state: LexicalState,
        transforms: &[super::relationship::TextTransform],
        memo: &PredicateMemo,
    ) -> States {
        if transforms.len() > 32 {
            return States::new();
        }
        let key = TransformedValueContext {
            heap: Rc::as_ptr(&value.heap),
            node: Rc::as_ptr(&value.value.node),
            state,
            transforms: transforms.to_vec(),
            leading_invalid: false,
        };
        if let Some((_, result)) = self.transformed_values.get(&key) {
            return result.clone();
        }
        if self.remaining == 0 {
            return States::new();
        }
        self.remaining -= 1;
        let result = self.transformed_uncached(value, state, transforms, memo);
        if self.remaining > 0 {
            self.transformed_values
                .insert(key, (value.clone(), result.clone()));
        }
        result
    }

    fn edited_value(
        &mut self,
        value: &FrozenValue,
        state: LexicalState,
        op: quoted::EditedOp<'_>,
        before: &[super::relationship::TextTransform],
        after: &[super::relationship::TextTransform],
        memo: &PredicateMemo,
    ) -> States {
        let mut states = States::new();
        let plans = state.edited_plans(op, after);
        if plans.is_empty() {
            return states;
        }
        let mut inner = before.to_vec();
        inner.extend_from_slice(after);
        for plan in plans {
            if states.get(&plan.target_end) == Some(&Predicate::True) {
                continue;
            }
            let sub = if inner.is_empty() {
                if let Some(path) = value.identity() {
                    quoted::transformed_input(plan.source_start, path, &[], memo)
                } else {
                    self.value(value, plan.source_start, memo)
                }
            } else {
                self.transformed(value, plan.source_start, &inner, memo)
            };
            if let Some(guard) = sub.get(&plan.source_end)
                && !guard_has_each_member(guard)
            {
                quoted::merge(&mut states, plan.target_end, guard.clone(), memo);
            }
        }
        states
    }

    fn transformed_uncached(
        &mut self,
        value: &FrozenValue,
        state: LexicalState,
        transforms: &[super::relationship::TextTransform],
        memo: &PredicateMemo,
    ) -> States {
        // Closed sublanguages never transition into an absorbing failure state.
        if !state.is_closed_sublanguage() {
            let prefix = super::text_actions::prefix(value, transforms, &mut self.remaining);
            let proved = quoted::literal(BTreeMap::from([(state, Predicate::True)]), &prefix, memo);
            if proved.keys().any(|state| state.is_absorbing()) {
                return proved;
            }
        }
        if let Some(text) = value.exact_text() {
            let transformed = transforms
                .iter()
                .try_fold(text, |text, transform| transform.apply(&text, 4096));
            return transformed.map_or_else(States::new, |text| {
                quoted::literal(BTreeMap::from([(state, Predicate::True)]), &text, memo)
            });
        }
        if let Some(derivation) = value.value.operation_preimage()
            && let super::relationship::ValueOperation::Text(transform) = &derivation.operation
        {
            let mut composed = vec![transform.clone()];
            composed.extend_from_slice(transforms);
            return self.transformed(&derivation.source, state, &composed, memo);
        }
        if let ValueNode::Select { decision, yes, no } = value.value.node.as_ref() {
            let branches = [yes, no].map(|branch| {
                self.transformed(
                    &FrozenValue::at(Rc::clone(&value.heap), branch.clone()),
                    state,
                    transforms,
                    memo,
                )
            });
            return Self::choice(decision, branches, memo);
        }
        if let Some(split) = transforms
            .iter()
            .rposition(|transform| !transform.maps_characters())
            && let Some(edit) = transforms.get(split)
        {
            let before = transforms.get(..split).unwrap_or_default();
            let after = transforms.get(split + 1..).unwrap_or_default();
            let mut states = if !state.is_closed_sublanguage()
                && let ValueNode::Leaf(Leaf {
                    datum: Datum::Text(text),
                    origin: _,
                }) = value.value.node.as_ref()
                && let super::text::TextTerm::Capture {
                    graph,
                    strip_marker: false,
                } = text.term()
            {
                self.leading_buffer(graph, state, transforms, memo)
            } else {
                States::new()
            };
            for (end, guard) in self.edited_value(
                value,
                state,
                quoted::EditedOp::Text(edit),
                before,
                after,
                memo,
            ) {
                quoted::merge(&mut states, end, guard, memo);
            }
            return states;
        }
        if let Some(path) = lexical_range_key(&value.value.node) {
            return quoted::range_key(state, path, transforms);
        }
        if let Some(path) = value.identity() {
            return quoted::transformed_input(state, path, transforms, memo);
        }
        if let Some(states) = domain_states(value, state, transforms) {
            return states;
        }
        if let Some(derivation) = value.value.operation_preimage() {
            return self.transformed_derivation(derivation, state, transforms, memo);
        }
        match value.value.node.as_ref() {
            ValueNode::Leaf(Leaf {
                datum: Datum::Text(text),
                origin: _,
            }) => match text.term() {
                super::text::TextTerm::Capture {
                    graph,
                    strip_marker: false,
                } => self.transfer_buffer(graph, state, transforms, memo),
                _ => States::new(),
            },
            ValueNode::Select {
                decision: _,
                yes: _,
                no: _,
            }
            | ValueNode::Leaf(_) => States::new(),
        }
    }

    fn transformed_derivation(
        &mut self,
        derivation: &super::relationship::Derivation,
        state: LexicalState,
        transforms: &[super::relationship::TextTransform],
        memo: &PredicateMemo,
    ) -> States {
        match &derivation.operation {
            super::relationship::ValueOperation::Trim => self.edited_value(
                &derivation.source,
                state,
                quoted::EditedOp::Trim,
                &[],
                transforms,
                memo,
            ),
            super::relationship::ValueOperation::SplitSegment(_) => self.edited_value(
                &derivation.source,
                state,
                quoted::EditedOp::Substring,
                &[],
                transforms,
                memo,
            ),
            super::relationship::ValueOperation::Text(_)
            | super::relationship::ValueOperation::Format(_)
            | super::relationship::ValueOperation::DecodedNumber
            | super::relationship::ValueOperation::Decode(_)
            | super::relationship::ValueOperation::DecodeCapture {
                decoder: _,
                sealed: _,
            }
            | super::relationship::ValueOperation::Capability { decision: _ }
            | super::relationship::ValueOperation::Length { nonempty: _ }
            | super::relationship::ValueOperation::IntProgression { nonempty: _ }
            | super::relationship::ValueOperation::SplitLiteral { separator: _ }
            | super::relationship::ValueOperation::Join { separator: _ }
            | super::relationship::ValueOperation::DecodedMember(_)
            | super::relationship::ValueOperation::Numeric(_)
            | super::relationship::ValueOperation::Descriptor { kind_only: _ }
            | super::relationship::ValueOperation::Item(_)
            | super::relationship::ValueOperation::Member(_)
            | super::relationship::ValueOperation::Copy
            | super::relationship::ValueOperation::Pick(_)
            | super::relationship::ValueOperation::Merge { overwrite: _ }
            | super::relationship::ValueOperation::SequenceParts(_)
            | super::relationship::ValueOperation::MergedParts { post_heap: _ }
            | super::relationship::ValueOperation::JoinedParts {
                join_id: _,
                unknown_writes: _,
                input_path: _,
                layers: _,
            }
            | super::relationship::ValueOperation::LoopActionFree {
                guard: _,
                unknown_writes: _,
                preserved_collections: _,
                yaml_escape_free: _,
            } => States::new(),
        }
    }

    fn map(
        &mut self,
        value: &FrozenValue,
        target: &super::ObjectId,
        state: LexicalState,
        memo: &PredicateMemo,
    ) -> States {
        if self.map_depth == 32 {
            return States::new();
        }
        let storage = value.heap.object(target);
        let Some(super::ObjectVersion {
            revision: _,
            multiplicity,
            data,
        }) = storage.as_deref()
        else {
            return States::new();
        };
        match multiplicity {
            super::Multiplicity::Singleton => {}
            super::Multiplicity::Summary => return States::new(),
        }
        let (fields, remainder) = match data {
            super::ObjectData::Map { fields, remainder } => (fields, remainder),
            super::ObjectData::Strings(_)
            | super::ObjectData::Opaque { reachable: _ }
            | super::ObjectData::Widened {
                inputs: _,
                reachable: _,
            } => return States::new(),
        };
        let Some(guard) = self.map_guard(target, fields, remainder) else {
            return States::new();
        };
        self.map_depth += 1;
        let mut states = quoted::literal(BTreeMap::from([(state, guard)]), "map[", memo);
        let mut emitted = false;
        for (key, field) in fields.iter() {
            let child = match field {
                super::Field::Present(child) => child,
                super::Field::Absent => continue,
                super::Field::Select {
                    decision: _,
                    yes: _,
                    no: _,
                }
                | super::Field::Unknown => {
                    states.clear();
                    break;
                }
            };
            states = quoted::literal(
                states,
                &format!("{}{key}:", if emitted { " " } else { "" }),
                memo,
            );
            let child = FrozenValue::at(Rc::clone(&value.heap), child.clone());
            states = quoted::compose(states, |start| self.value(&child, start, memo), memo);
            emitted = true;
        }
        let result = quoted::literal(states, "]", memo);
        self.map_depth -= 1;
        result
    }

    fn map_guard(
        &self,
        target: &super::ObjectId,
        fields: &super::ObjectFields,
        remainder: &super::Remainder,
    ) -> Option<Predicate> {
        match remainder {
            super::Remainder::Closed => Some(Predicate::True),
            super::Remainder::Open
            | super::Remainder::Decoded {
                decoder: _,
                source: _,
            }
            | super::Remainder::Unknown { inputs: _ }
            | super::Remainder::Layered(_) => None,
            super::Remainder::Input => {
                let path = self.input_paths.get(target)?;
                let keys = fields
                    .keys()
                    .map(|key| helm_schema_core::escape_regex_literal(key))
                    .collect::<Vec<_>>()
                    .join("|");
                // Only overwritten or removed input members may remain in this projection.
                Some(Predicate::all(vec![
                    Predicate::from(Guard::TypeIs {
                        path: path.clone(),
                        schema_type: "object".to_owned(),
                    }),
                    Predicate::from(Guard::CollectionPattern {
                        path: path.clone(),
                        domain: CollectionDomain::ObjectKeys,
                        quantifier: CollectionQuantifier::All,
                        pattern: if fields.is_empty() {
                            r"\b\B".to_owned()
                        } else {
                            format!("^(?:{keys})$")
                        },
                    }),
                ]))
            }
        }
    }

    fn quote_text(value: &FrozenValue, state: LexicalState, memo: &PredicateMemo) -> States {
        // Sprig skips nil interfaces; typed nil maps and slices still print.
        if value.go_type() == super::kinds::GoType::Unknown
            && let Some(states) = value
                .identity()
                .and_then(|path| quoted::quoted_collection_member(path, state, memo))
        {
            return states;
        }
        let nil = super::text::quote_nil_condition(value);
        let mut result = States::new();
        if let Some(nil) = nil {
            quoted::merge(&mut result, state, nil.clone(), memo);
            if matches!(
                state,
                LexicalState::PlainStart | LexicalState::FlowPlainStart
            ) {
                quoted::merge(&mut result, LexicalState::Closed, nil.negated(), memo);
            }
        }
        result
    }

    fn encoded_text(
        alphabet: crate::function_semantics::OutputAlphabet,
        state: LexicalState,
        initial: States,
        memo: &PredicateMemo,
    ) -> States {
        match alphabet {
            crate::function_semantics::OutputAlphabet::Hexadecimal
            | crate::function_semantics::OutputAlphabet::Decimal => {
                if matches!(
                    state,
                    LexicalState::Double
                        | LexicalState::DoubleSafe
                        | LexicalState::Single
                        | LexicalState::SingleSafe
                        | LexicalState::PlainStart
                        | LexicalState::Plain
                        | LexicalState::PlainColon
                        | LexicalState::PlainDash
                        | LexicalState::PlainDashes
                        | LexicalState::FlowPlainStart
                        | LexicalState::FlowPlain
                        | LexicalState::FlowPlainColon
                        | LexicalState::FlowPlainDash
                        | LexicalState::FlowPlainDashes
                        | LexicalState::TruncatableStart
                        | LexicalState::TruncatableWord
                        | LexicalState::FlowTruncatableStart
                        | LexicalState::FlowTruncatableWord
                        | LexicalState::TrimPlainStart
                        | LexicalState::FlowTrimPlainStart
                        | LexicalState::SuffixWordStart
                        | LexicalState::SuffixWord
                ) {
                    quoted::literal(initial, "0", memo)
                } else {
                    States::new()
                }
            }
            crate::function_semantics::OutputAlphabet::Base64 => {
                if matches!(
                    state,
                    LexicalState::Double
                        | LexicalState::DoubleSafe
                        | LexicalState::Single
                        | LexicalState::SingleSafe
                        | LexicalState::TruncatableWord
                        | LexicalState::FlowTruncatableWord
                ) {
                    initial
                } else {
                    States::new()
                }
            }
        }
    }

    fn text(
        &mut self,
        text: &super::text::FrozenText,
        state: LexicalState,
        memo: &PredicateMemo,
    ) -> States {
        let initial = BTreeMap::from([(state, Predicate::True)]);
        match text.0.as_ref() {
            super::text::TextTerm::Resolved { term: _, literal } => {
                quoted::literal(initial, &literal.to_string(), memo)
            }
            super::text::TextTerm::Capture {
                graph,
                strip_marker: _,
            } => {
                // Retained paths contain no marker start before an irreparable invalid prefix.
                self.buffer(graph, state, memo)
            }
            super::text::TextTerm::Encoded { value: _, alphabet } => {
                Self::encoded_text(*alphabet, state, initial, memo)
            }
            super::text::TextTerm::Quote { value } => Self::quote_text(value, state, memo),
            super::text::TextTerm::Indent {
                value,
                width,
                newline,
            } => {
                let prefix = super::text::indent("", *width, *newline);
                let states = quoted::literal(initial, &prefix, memo);
                let mut states =
                    quoted::compose(states, |start| self.value(value, start, memo), memo);
                if *width > 0 {
                    // Indentation changes the starting column of each later line.
                    states.retain(|state, _| !state.depends_on_column_zero());
                }
                states
            }
            super::text::TextTerm::Tpl { source, result } => {
                let mut outcomes = self.value(result, state, memo);
                let action_free = super::text_actions::action_free(
                    source,
                    self.input_objects,
                    memo,
                    &mut self.remaining,
                );
                if action_free != Predicate::False {
                    for (end, condition) in self.value(source, state, memo) {
                        quoted::merge(
                            &mut outcomes,
                            end,
                            Predicate::all(vec![action_free.clone(), condition]),
                            memo,
                        );
                    }
                }
                outcomes
            }
            super::text::TextTerm::Yaml { value, pretty: _ }
            | super::text::TextTerm::Json {
                value,
                pretty: _,
                escape_html: _,
                literal: _,
            } => quoted::serialized_input(initial, value, memo),
        }
    }

    fn choice(decision: &FrozenTest, branches: [States; 2], memo: &PredicateMemo) -> States {
        let [yes, no] = branches;
        if yes == no {
            return yes;
        }
        let mut result = States::new();
        if let Some([when_true, when_false]) = decision.certified_guards() {
            for (end, condition) in &yes {
                if no.get(end) == Some(condition) {
                    quoted::merge(&mut result, *end, condition.clone(), memo);
                } else {
                    quoted::merge(
                        &mut result,
                        *end,
                        Predicate::all(vec![when_true.clone(), condition.clone()]),
                        memo,
                    );
                }
            }
            for (end, condition) in &no {
                if yes.get(end) != Some(condition) {
                    quoted::merge(
                        &mut result,
                        *end,
                        Predicate::all(vec![when_false.clone(), condition.clone()]),
                        memo,
                    );
                }
            }
            if decision.coverage == Coverage::Exact {
                return result;
            }
        }
        // A shared transition is proved independently of the unknown branch outcome.
        for (end, condition) in yes {
            if let Some(other) = no.get(&end) {
                let shared = if condition == *other {
                    condition
                } else {
                    Predicate::all(vec![condition, other.clone()])
                };
                quoted::merge(&mut result, end, shared, memo);
            }
        }
        result
    }

    fn token(
        &mut self,
        owned: &YamlOwnership,
        node: &helm_schema_syntax::YamlNode,
        terms: &[NodeRef],
        memo: &PredicateMemo,
    ) -> States {
        let style = match node.kind {
            YamlNodeKind::Scalar(style) => style,
            YamlNodeKind::Document
            | YamlNodeKind::DocumentEnd
            | YamlNodeKind::Mapping
            | YamlNodeKind::Pair
            | YamlNodeKind::Sequence
            | YamlNodeKind::Item
            | YamlNodeKind::FlowMapping
            | YamlNodeKind::FlowPair
            | YamlNodeKind::FlowSequence
            | YamlNodeKind::BlockScalar
            | YamlNodeKind::Comment => return States::new(),
        };
        let (state, skip) = match style {
            ScalarStyle::DoubleQuoted => (LexicalState::Double, 1),
            ScalarStyle::SingleQuoted => (LexicalState::Single, 1),
            ScalarStyle::Plain if flow_ancestor(owned, node).is_some() => {
                (LexicalState::FlowPlainStart, 0)
            }
            ScalarStyle::Plain => (LexicalState::PlainStart, 0),
        };
        self.range(
            owned,
            Span::new(node.span.start + skip, node.span.end),
            terms,
            BTreeMap::from([(state, Predicate::True)]),
            memo,
        )
    }

    fn flow_tail(
        &mut self,
        owned: &YamlOwnership,
        node: &helm_schema_syntax::YamlNode,
        terms: &[NodeRef],
        states: &States,
        memo: &PredicateMemo,
    ) -> Predicate {
        let mut parent = node.parent;
        while let Some(ancestor) = parent.and_then(|parent| owned.nodes.get(parent)) {
            if matches!(
                ancestor.kind,
                YamlNodeKind::FlowSequence | YamlNodeKind::FlowMapping
            ) {
                // Only irreversible failure survives this provisional container boundary.
                let mut states = self.range(
                    owned,
                    Span::new(node.span.end, ancestor.span.end),
                    terms,
                    states
                        .iter()
                        .filter(|(state, _)| state.is_unterminated())
                        .map(|(state, guard)| (*state, guard.clone()))
                        .collect(),
                    memo,
                );
                let invalid = invalid_states(owned, node, &mut states);
                return if ends_document(owned, ancestor.span) {
                    Predicate::Or(vec![invalid, unterminated_tokens(&states)])
                } else {
                    invalid
                };
            }
            parent = ancestor.parent;
        }
        Predicate::False
    }

    fn range(
        &mut self,
        owned: &YamlOwnership,
        range: Span,
        terms: &[NodeRef],
        mut states: States,
        memo: &PredicateMemo,
    ) -> States {
        for segment in segments_in(&owned.skeleton, range) {
            if states.is_empty() {
                break;
            }
            let start = segment.range.start.max(range.start);
            let end = segment.range.end.min(range.end);
            if start >= end {
                continue;
            }
            states = if segment.placeholder {
                match terms.get(segment.piece) {
                    Some(term) => self.apply(term, states, memo),
                    None => States::new(),
                }
            } else {
                match owned.skeleton.text.get(start..end) {
                    Some(text) => quoted::literal(states, text, memo),
                    None => States::new(),
                }
            };
        }
        states
    }

    fn apply(&mut self, term: &NodeRef, states: States, memo: &PredicateMemo) -> States {
        let Some(node) = term.node() else {
            return States::new();
        };
        quoted::compose(
            states,
            |start| {
                let mut ends = self.part(node.content(), start, &[], memo);
                if term.indentation > 0 && !start.is_absorbing() {
                    ends.retain(|state, _| !state.depends_on_column_zero());
                }
                ends
            },
            memo,
        )
    }

    fn buffer(
        &mut self,
        buffer: &Rc<TextBuffer>,
        state: LexicalState,
        memo: &PredicateMemo,
    ) -> States {
        self.transfer_buffer(buffer, state, &[], memo)
    }

    fn transfer_buffer(
        &mut self,
        buffer: &Rc<TextBuffer>,
        state: LexicalState,
        transforms: &[super::relationship::TextTransform],
        memo: &PredicateMemo,
    ) -> States {
        let key = BufferContext {
            graph: Rc::as_ptr(buffer),
            state,
            transforms: transforms.to_vec(),
        };
        if let Some((_, result)) = self.buffers.get(&key) {
            return result.clone();
        }
        let states = if let Some(split) = transforms
            .iter()
            .rposition(|transform| !transform.maps_characters())
            && let Some(edit) = transforms.get(split)
        {
            let before = transforms.get(..split).unwrap_or_default();
            let after = transforms.get(split + 1..).unwrap_or_default();
            let mut states = if state.is_closed_sublanguage() {
                States::new()
            } else {
                self.leading_buffer(buffer, state, transforms, memo)
            };
            let plans = state.edited_plans(quoted::EditedOp::Text(edit), after);
            if !plans.is_empty() {
                let mut inner = before.to_vec();
                inner.extend_from_slice(after);
                for plan in plans {
                    if states.get(&plan.target_end) == Some(&Predicate::True) {
                        continue;
                    }
                    let sub = self.transfer_buffer(buffer, plan.source_start, &inner, memo);
                    if let Some(guard) = sub.get(&plan.source_end)
                        && !guard_has_each_member(guard)
                    {
                        quoted::merge(&mut states, plan.target_end, guard.clone(), memo);
                    }
                }
            }
            states
        } else {
            let mut states = BTreeMap::from([(state, Predicate::True)]);
            for node in &buffer.parts {
                if self.remaining == 0 {
                    states.retain(|state, _| state.is_absorbing());
                    break;
                }
                self.remaining -= 1;
                states = quoted::compose(
                    states,
                    |start| self.part(node.content(), start, transforms, memo),
                    memo,
                );
            }
            states
        };
        if self.remaining > 0 {
            self.buffers
                .insert(key, (Rc::clone(buffer), states.clone()));
        }
        states
    }

    /// A whole-text edit (`trunc`, a trim) of a buffer: the whole text starts with the buffer's
    /// first part, so an invalid edited prefix of that unfinished part proves the token invalid;
    /// preservation is certified separately through the closed sublanguage in [`transfer_buffer`].
    fn leading_buffer(
        &mut self,
        buffer: &TextBuffer,
        state: LexicalState,
        transforms: &[super::relationship::TextTransform],
        memo: &PredicateMemo,
    ) -> States {
        if state.is_closed_sublanguage() {
            return States::new();
        }
        let Some(rest) = self.remaining.checked_sub(1) else {
            return States::new();
        };
        self.remaining = rest;
        let Some(node) = buffer.parts.iter().next() else {
            return States::new();
        };
        let mut states = match node.content() {
            TextPart::Bytes(text) => quoted::literal(
                BTreeMap::from([(state, Predicate::True)]),
                &super::text_actions::leading_literal_prefix(text, transforms),
                memo,
            ),
            TextPart::Frozen(value) => self.leading_invalid(value, state, transforms, memo),
            TextPart::Select { decision, yes, no } => {
                let branches =
                    [yes, no].map(|branch| self.transfer_buffer(branch, state, transforms, memo));
                Self::choice(decision, branches, memo)
            }
            TextPart::Unknown(_) | TextPart::Repeat(_) => States::new(),
        };
        states.retain(|state, _| state.is_absorbing());
        states
    }

    /// The whole edited text starts with `value` and continues after it: the edited prefix of an
    /// unfinished text can prove the token invalid, and nothing else is certified.
    fn leading_invalid(
        &mut self,
        value: &FrozenValue,
        state: LexicalState,
        transforms: &[super::relationship::TextTransform],
        memo: &PredicateMemo,
    ) -> States {
        if state.is_closed_sublanguage() {
            return States::new();
        }
        let key = TransformedValueContext {
            heap: Rc::as_ptr(&value.heap),
            node: Rc::as_ptr(&value.value.node),
            state,
            transforms: transforms.to_vec(),
            leading_invalid: true,
        };
        if let Some((_, result)) = self.transformed_values.get(&key) {
            return result.clone();
        }
        let states = if let ValueNode::Select { decision, yes, no } = value.value.node.as_ref() {
            let Some(rest) = self.remaining.checked_sub(1) else {
                return States::new();
            };
            self.remaining = rest;
            let branches = [yes, no].map(|branch| {
                let branch = FrozenValue::at(Rc::clone(&value.heap), branch.clone());
                self.leading_invalid(&branch, state, transforms, memo)
            });
            Self::choice(decision, branches, memo)
        } else {
            let prefix =
                super::text_actions::leading_prefix(value, transforms, &mut self.remaining);
            let mut states =
                quoted::literal(BTreeMap::from([(state, Predicate::True)]), &prefix, memo);
            states.retain(|state, _| state.is_absorbing());
            states
        };
        if self.remaining > 0 {
            self.transformed_values
                .insert(key, (value.clone(), states.clone()));
        }
        states
    }

    fn part(
        &mut self,
        part: &TextPart,
        state: LexicalState,
        transforms: &[super::relationship::TextTransform],
        memo: &PredicateMemo,
    ) -> States {
        if state.is_absorbing() {
            return BTreeMap::from([(state, Predicate::True)]);
        }
        match part {
            TextPart::Frozen(value) => {
                if transforms.is_empty() {
                    self.value(value, state, memo)
                } else if transforms
                    .iter()
                    .all(super::relationship::TextTransform::maps_characters)
                {
                    self.transformed(value, state, transforms, memo)
                } else {
                    // A whole-text edit applies to the whole buffer (`leading_buffer`), never to
                    // one part alone.
                    States::new()
                }
            }
            TextPart::Bytes(text) => {
                if transforms.is_empty() {
                    return quoted::literal(BTreeMap::from([(state, Predicate::True)]), text, memo);
                }
                quoted::mapped_text(text, transforms).map_or_else(States::new, |text| {
                    quoted::literal(BTreeMap::from([(state, Predicate::True)]), &text, memo)
                })
            }
            TextPart::Unknown(_) | TextPart::Repeat(_) => States::new(),
            TextPart::Select { decision, yes, no } => {
                let branches =
                    [yes, no].map(|branch| self.transfer_buffer(branch, state, transforms, memo));
                Self::choice(decision, branches, memo)
            }
        }
    }
}

/// The certified end of a value drawn from a string domain, or `None` when no end is certified.
fn scalar_type_states(
    node: &ValueNode,
    state: LexicalState,
    initial: &States,
    memo: &PredicateMemo,
) -> Option<States> {
    let ValueNode::Leaf(Leaf {
        datum: Datum::Scalar {
            go_type,
            content: _,
        },
        origin: _,
    }) = node
    else {
        return None;
    };
    let safe = match go_type {
        super::ScalarType::Uint8 | super::ScalarType::Uint64 | super::ScalarType::Bool => matches!(
            state,
            LexicalState::Double
                | LexicalState::DoubleSafe
                | LexicalState::Single
                | LexicalState::SingleSafe
                | LexicalState::PlainStart
                | LexicalState::Plain
                | LexicalState::PlainColon
                | LexicalState::PlainDash
                | LexicalState::PlainDashes
                | LexicalState::FlowPlainStart
                | LexicalState::FlowPlain
                | LexicalState::FlowPlainColon
                | LexicalState::FlowPlainDash
                | LexicalState::FlowPlainDashes
                | LexicalState::TruncatableStart
                | LexicalState::TruncatableWord
                | LexicalState::FlowTruncatableStart
                | LexicalState::FlowTruncatableWord
                | LexicalState::TrimPlainStart
                | LexicalState::FlowTrimPlainStart
                | LexicalState::SuffixWordStart
                | LexicalState::SuffixWord
        ),
        super::ScalarType::Int | super::ScalarType::Int64 => matches!(
            state,
            LexicalState::Double
                | LexicalState::DoubleSafe
                | LexicalState::Single
                | LexicalState::SingleSafe
                | LexicalState::PlainStart
                | LexicalState::Plain
                | LexicalState::PlainColon
                | LexicalState::FlowPlainStart
                | LexicalState::FlowPlain
                | LexicalState::FlowPlainColon
                | LexicalState::TruncatableWord
                | LexicalState::FlowTruncatableWord
        ),
        super::ScalarType::Invalid
        | super::ScalarType::Nil
        | super::ScalarType::String
        | super::ScalarType::Float64
        | super::ScalarType::Complex128 => return None,
    };
    safe.then(|| quoted::literal(initial.clone(), "0", memo))
}

fn domain_states(
    value: &FrozenValue,
    state: LexicalState,
    transforms: &[super::relationship::TextTransform],
) -> Option<States> {
    let ValueNode::Leaf(Leaf {
        datum:
            Datum::Scalar {
                go_type: _,
                content:
                    Some(super::scalar_value::ScalarContent::StringDomain {
                        pattern,
                        min_bytes: _,
                        max_bytes: _,
                    }),
            },
        origin: _,
    }) = value.value.node.as_ref()
    else {
        return None;
    };
    Some(quoted::domain(state, pattern, transforms)).filter(|states| !states.is_empty())
}

struct QuotedPrefix {
    invalid: Vec<QuotedFailure>,
    boundaries: Vec<PrefixBoundary>,
}

fn skip_consumed_segments(segments: &[SkeletonSegment], seg_idx: &mut usize, end: usize) {
    while let Some(segment) = segments.get(*seg_idx) {
        if !segment.placeholder
            || (segment.range.end <= end
                && !(zero_width_hole(segment) && segment.range.start == end))
        {
            *seg_idx += 1;
        } else {
            break;
        }
    }
}

fn advance_zero_width_holes(
    segments: &[SkeletonSegment],
    zero_width_guards: &AHashMap<usize, Predicate>,
    memo: &PredicateMemo,
    up_to: usize,
    cursor: &mut (usize, usize),
    prefix: &mut Predicate,
    boundaries: &mut Vec<PrefixBoundary>,
) -> bool {
    let (seg_idx, consumed) = cursor;
    while let Some(segment) = segments.get(*seg_idx) {
        if !zero_width_hole(segment) {
            if segment.range.start >= up_to {
                break;
            }
            *seg_idx += 1;
            continue;
        }
        if segment.range.start > up_to {
            break;
        }
        let preserved = zero_width_guards
            .get(&segment.piece)
            .cloned()
            .filter(|guard| !guard.contains_approximation())
            .unwrap_or(Predicate::False);
        *prefix = memo.normalize(Predicate::all(vec![prefix.clone(), preserved]));
        if let Some(last) = boundaries.last_mut()
            && last.span == segment.range
        {
            last.preserved = prefix.clone();
            last.self_preserved = prefix.clone();
        } else {
            boundaries.push(PrefixBoundary {
                span: segment.range,
                preserved: prefix.clone(),
                self_preserved: prefix.clone(),
            });
        }
        *consumed = (*consumed).max(segment.range.start);
        *seg_idx += 1;
        if *prefix == Predicate::False {
            return false;
        }
    }
    true
}

fn push_quoted_failure(
    failures: &mut Vec<QuotedFailure>,
    prefix: &Predicate,
    active: &Predicate,
    failure: Predicate,
    memo: &PredicateMemo,
) {
    if failure == Predicate::False {
        return;
    }
    let condition = memo.normalize(Predicate::all(vec![
        prefix.clone(),
        active.clone(),
        failure.clone(),
    ]));
    if condition != Predicate::False {
        failures.push(QuotedFailure {
            key: failure,
            condition,
        });
    }
}

type QuotedCursor = (usize, usize);
type QuotedState = (Predicate, Vec<PrefixBoundary>, Vec<QuotedFailure>);

fn prefix_implies(prefix: &Predicate, consequent: &Predicate, memo: &PredicateMemo) -> bool {
    if *consequent == Predicate::True || prefix == consequent {
        return true;
    }
    if *consequent == Predicate::False {
        return *prefix == Predicate::False;
    }
    let helm_schema_core::PredicateKind::And(parts) = prefix.kind() else {
        return memo.exactly_implies(prefix, consequent);
    };
    if parts.iter().any(|part| part == consequent) {
        return true;
    }
    let target_paths = consequent.value_paths();
    let relevant: Vec<Predicate> = parts
        .iter()
        .filter(|part| {
            part.value_paths()
                .iter()
                .any(|path| target_paths.contains(path))
        })
        .cloned()
        .collect();
    !relevant.is_empty() && memo.exactly_implies(&Predicate::all(relevant), consequent)
}

fn close_quoted_boundary(
    segments: &[SkeletonSegment],
    span: Span,
    active: &Predicate,
    preserved: Predicate,
    memo: &PredicateMemo,
    cursor: &mut QuotedCursor,
    state: &mut QuotedState,
) {
    let (seg_idx, consumed) = cursor;
    let (prefix, boundaries, _) = state;
    let self_preserved = if preserved != Predicate::True && *active != Predicate::False {
        let local = super::validity::under_approximate(&preserved);
        let inactive = active.negated();
        let skip_prefix =
            prefix_implies(prefix, &inactive, memo) || prefix_implies(prefix, &preserved, memo);
        let survival_raw = memo.normalize(Predicate::Or(vec![inactive, preserved]));
        if survival_raw == Predicate::True {
            prefix.clone()
        } else {
            let at_site = if prefix_implies(prefix, &local, memo) {
                prefix.clone()
            } else {
                memo.normalize(Predicate::all(vec![prefix.clone(), local]))
            };
            if !skip_prefix {
                let survival = super::validity::under_approximate(&survival_raw);
                if !prefix_implies(prefix, &survival, memo) {
                    *prefix = memo.normalize(Predicate::all(vec![prefix.clone(), survival]));
                }
            }
            at_site
        }
    } else {
        prefix.clone()
    };
    boundaries.push(PrefixBoundary {
        span,
        preserved: prefix.clone(),
        self_preserved,
    });
    *consumed = span.end;
    skip_consumed_segments(segments, seg_idx, *consumed);
}

fn process_quoted_scalar(
    owned: &YamlOwnership,
    node: &helm_schema_syntax::YamlNode,
    style: ScalarStyle,
    terms: &[NodeRef],
    lexical: &mut LexicalTransfers,
    context: (&[SelectedSpan], &PredicateMemo, bool),
    progress: (&mut QuotedCursor, &mut QuotedState),
) {
    let (selections, memo, collect_scalar_failures) = context;
    let (cursor, state) = progress;
    let closed = match style {
        ScalarStyle::DoubleQuoted => LexicalState::Closed,
        ScalarStyle::SingleQuoted => LexicalState::SingleEnd,
        ScalarStyle::Plain => LexicalState::Plain,
    };
    let active = selection_guard(selections, node.span);
    let mut states = lexical.token(owned, node, terms, memo);
    if collect_scalar_failures {
        let flow = lexical.flow_tail(owned, node, terms, &states, memo);
        let (prefix, _, failures) = state;
        push_quoted_failure(failures, prefix, &active, flow, memo);
        for failure in token_failures(owned, node, &mut states) {
            push_quoted_failure(failures, prefix, &active, failure, memo);
        }
    } else {
        // Still strip failure states (including implicit block-key PlainStart) before
        // extracting the disjoint preservation guard.
        let _ = token_failures(owned, node, &mut states);
    }
    let preserved = token_preservation(&mut states, style, closed);
    if crate::losses::enabled()
        && active != Predicate::False
        && memo.normalize(preserved.clone()) == Predicate::False
    {
        crate::losses::record_with(lost!(UnpreservedScalar), || {
            let mut inputs = BTreeSet::new();
            for segment in segments_in(&owned.skeleton, node.span) {
                if segment.placeholder
                    && let Some(term) = terms.get(segment.piece)
                    && let Some(output_node) = term.node()
                {
                    inputs.extend(output_node.inputs());
                }
            }
            inputs
        });
    }
    close_quoted_boundary(
        &owned.skeleton.segments,
        node.span,
        &active,
        preserved,
        memo,
        cursor,
        state,
    );
}

fn advance_quoted_holes(
    segments: &[SkeletonSegment],
    zero_width_guards: &AHashMap<usize, Predicate>,
    memo: &PredicateMemo,
    up_to: usize,
    cursor: &mut QuotedCursor,
    state: &mut QuotedState,
) -> bool {
    let (prefix, boundaries, _) = state;
    advance_zero_width_holes(
        segments,
        zero_width_guards,
        memo,
        up_to,
        cursor,
        prefix,
        boundaries,
    )
}

fn process_quoted_transfer(
    segments: &[SkeletonSegment],
    zero_width_guards: &AHashMap<usize, Predicate>,
    selections: &[SelectedSpan],
    memo: &PredicateMemo,
    transfer: SerializationTransfer,
    cursor: &mut QuotedCursor,
    state: &mut QuotedState,
) -> bool {
    if !advance_quoted_holes(
        segments,
        zero_width_guards,
        memo,
        transfer.span.start,
        cursor,
        state,
    ) {
        return false;
    }
    let active = selection_guard(selections, transfer.span);
    let (prefix, _, failures) = state;
    push_quoted_failure(failures, prefix, &active, transfer.invalid, memo);
    close_quoted_boundary(
        segments,
        transfer.span,
        &active,
        transfer.preserved,
        memo,
        cursor,
        state,
    );
    true
}

enum SerializationStep {
    Advanced,
    Stop,
    Unmatched,
}

#[derive(Clone, Copy)]
struct SerializationSiteContext<'a> {
    zero_width_guards: &'a AHashMap<usize, Predicate>,
    selections: &'a [SelectedSpan],
    memo: &'a PredicateMemo,
    is_manifest: bool,
}

fn process_serialization_site(
    owned: &YamlOwnership,
    node: &helm_schema_syntax::YamlNode,
    site: &SerializationSite,
    terms: &[NodeRef],
    lexical: &mut LexicalTransfers,
    context: SerializationSiteContext<'_>,
    progress: (&mut QuotedCursor, &mut QuotedState),
) -> SerializationStep {
    let SerializationSiteContext {
        zero_width_guards,
        selections,
        memo,
        is_manifest: _,
    } = context;
    let (cursor, state) = progress;
    let segments = &owned.skeleton.segments;
    if let Some(transfer) = serialization_transfer(owned, site, terms, context, lexical) {
        return if process_quoted_transfer(
            segments,
            zero_width_guards,
            selections,
            memo,
            transfer,
            cursor,
            state,
        ) {
            SerializationStep::Advanced
        } else {
            SerializationStep::Stop
        };
    }
    if token_style(node.kind).is_none() {
        let span = Span::new(node.span.start, site.range.end);
        let active = selection_guard(selections, span);
        let (_, consumed) = *cursor;
        if active != Predicate::True
            && !has_non_zero_placeholder_start(&owned.skeleton, Span::new(consumed, span.start))
        {
            if !advance_quoted_holes(segments, zero_width_guards, memo, span.start, cursor, state) {
                return SerializationStep::Stop;
            }
            close_quoted_boundary(
                segments,
                span,
                &active,
                Predicate::False,
                memo,
                cursor,
                state,
            );
            return SerializationStep::Advanced;
        }
    }
    SerializationStep::Unmatched
}

#[tracing::instrument(skip_all)]
fn quoted_tokens(
    owned: &YamlOwnership,
    serializations: &[SerializationSite],
    terms: &[NodeRef],
    lexical: &mut LexicalTransfers,
    context: (
        &[SelectedSpan],
        &AHashMap<usize, Predicate>,
        &PredicateMemo,
        bool,
    ),
) -> QuotedPrefix {
    let (selections, zero_width_guards, memo, collect_scalar_failures) = context;
    let segments = &owned.skeleton.segments;
    let mut cursor: QuotedCursor = (0, 0);
    let mut state: QuotedState = (Predicate::True, Vec::new(), Vec::new());
    for (index, node) in owned.nodes.iter().enumerate() {
        let (_, consumed) = cursor;
        if node.span.end <= consumed {
            continue;
        }
        if let Some(site) = serializations
            .binary_search_by_key(&index, |site| site.node)
            .ok()
            .and_then(|index| serializations.get(index))
        {
            match process_serialization_site(
                owned,
                node,
                site,
                terms,
                lexical,
                SerializationSiteContext {
                    zero_width_guards,
                    selections,
                    memo,
                    is_manifest: collect_scalar_failures,
                },
                (&mut cursor, &mut state),
            ) {
                SerializationStep::Advanced => continue,
                SerializationStep::Stop => break,
                SerializationStep::Unmatched => {}
            }
        }
        if node.kind == YamlNodeKind::BlockScalar {
            if !process_block_scalar_boundary(
                owned,
                node,
                terms,
                lexical,
                (selections, zero_width_guards, memo),
                (&mut cursor, &mut state),
            ) {
                break;
            }
            continue;
        }
        let Some(style) = token_style(node.kind) else {
            continue;
        };
        if !symbolic_token(owned, node, style) {
            continue;
        }
        if has_non_zero_placeholder_start(&owned.skeleton, Span::new(consumed, node.span.start))
            || !advance_quoted_holes(
                segments,
                zero_width_guards,
                memo,
                node.span.start,
                &mut cursor,
                &mut state,
            )
        {
            break;
        }
        process_quoted_scalar(
            owned,
            node,
            style,
            terms,
            lexical,
            (selections, memo, collect_scalar_failures),
            (&mut cursor, &mut state),
        );
    }
    let (prefix, _, _) = &state;
    if *prefix != Predicate::False {
        let (_, consumed) = cursor;
        let limit = next_non_zero_placeholder_start(&owned.skeleton, consumed);
        let _ = advance_quoted_holes(
            segments,
            zero_width_guards,
            memo,
            limit,
            &mut cursor,
            &mut state,
        );
    }
    let (_, boundaries, invalid) = state;
    QuotedPrefix {
        invalid,
        boundaries,
    }
}

fn process_block_scalar_boundary(
    owned: &YamlOwnership,
    node: &helm_schema_syntax::YamlNode,
    terms: &[NodeRef],
    lexical: &mut LexicalTransfers,
    context: (&[SelectedSpan], &AHashMap<usize, Predicate>, &PredicateMemo),
    progress: (&mut QuotedCursor, &mut QuotedState),
) -> bool {
    let (selections, zero_width_guards, memo) = context;
    let (cursor, state) = progress;
    let segments = &owned.skeleton.segments;
    if !advance_quoted_holes(
        segments,
        zero_width_guards,
        memo,
        node.span.start,
        cursor,
        state,
    ) {
        return false;
    }
    let guard = block_scalar_boundary(owned, node, terms, memo, &mut lexical.remaining);
    let active = selection_guard(selections, node.span);
    close_quoted_boundary(segments, node.span, &active, guard, memo, cursor, state);
    true
}

fn token_style(kind: YamlNodeKind) -> Option<ScalarStyle> {
    match kind {
        YamlNodeKind::Scalar(style) => Some(style),
        YamlNodeKind::Document
        | YamlNodeKind::DocumentEnd
        | YamlNodeKind::Mapping
        | YamlNodeKind::Pair
        | YamlNodeKind::Sequence
        | YamlNodeKind::Item
        | YamlNodeKind::FlowMapping
        | YamlNodeKind::FlowPair
        | YamlNodeKind::FlowSequence
        | YamlNodeKind::BlockScalar
        | YamlNodeKind::Comment => None,
    }
}

fn symbolic_token(
    owned: &YamlOwnership,
    node: &helm_schema_syntax::YamlNode,
    style: ScalarStyle,
) -> bool {
    style != ScalarStyle::Plain
        || segments_in(&owned.skeleton, node.span).any(|segment| segment.placeholder)
}

fn token_preservation(
    states: &mut BTreeMap<LexicalState, Predicate>,
    style: ScalarStyle,
    closed: LexicalState,
) -> Predicate {
    let mut preserved = vec![states.remove(&closed).unwrap_or(Predicate::False)];
    if style == ScalarStyle::Plain {
        // A token's start fixes its context, so only one plain family can appear.
        for end in [
            LexicalState::Closed,
            LexicalState::PlainStart,
            LexicalState::PlainColon,
            LexicalState::FlowPlain,
            LexicalState::FlowPlainStart,
            LexicalState::FlowPlainColon,
        ] {
            preserved.push(states.remove(&end).unwrap_or(Predicate::False));
        }
    }
    Predicate::Or(preserved)
}

fn block_scalar_boundary(
    owned: &YamlOwnership,
    node: &helm_schema_syntax::YamlNode,
    terms: &[NodeRef],
    memo: &PredicateMemo,
    remaining: &mut usize,
) -> Predicate {
    let Some(text) = owned.skeleton.text.get(node.span.start..node.span.end) else {
        return Predicate::False;
    };
    let Some(body) = text.split_once('\n').map(|(_, body)| body) else {
        return Predicate::True;
    };
    let Some(line) = body.lines().find(|line| !line.trim().is_empty()) else {
        return Predicate::True;
    };
    let indentation = line.len() - line.trim_start_matches(' ').len();
    let mut guards = Vec::new();
    for segment in owned.skeleton.segments.iter().filter(|segment| {
        segment.placeholder
            && segment.range.start < node.span.end
            && node.span.start < segment.range.end
    }) {
        let Some(reference) = terms.get(segment.piece) else {
            return Predicate::False;
        };
        if reference.indentation >= indentation {
            continue;
        }
        let Some(output_node) = reference.node() else {
            return Predicate::False;
        };
        guards.push(indented_node(
            output_node,
            indentation - reference.indentation,
            memo,
            remaining,
        ));
    }
    memo.normalize(Predicate::all(guards))
}

fn indented_node(
    node: &OutputNode,
    required: usize,
    memo: &PredicateMemo,
    remaining: &mut usize,
) -> Predicate {
    let Some(next) = remaining.checked_sub(1) else {
        return Predicate::False;
    };
    *remaining = next;
    match node.content() {
        TextPart::Frozen(value) => indented_value(value, required, memo, remaining),
        TextPart::Select { decision, yes, no } => {
            let Some(yes) = yes.parts.single() else {
                return Predicate::False;
            };
            let Some(no) = no.parts.single() else {
                return Predicate::False;
            };
            let yes = indented_node(yes, required, memo, remaining);
            let no = indented_node(no, required, memo, remaining);
            memo.normalize(combine_select_guards(decision, yes, no))
        }
        TextPart::Bytes(_) | TextPart::Unknown(_) | TextPart::Repeat(_) => Predicate::False,
    }
}

fn indented_value(
    value: &FrozenValue,
    required: usize,
    memo: &PredicateMemo,
    remaining: &mut usize,
) -> Predicate {
    let Some(next) = remaining.checked_sub(1) else {
        return Predicate::False;
    };
    *remaining = next;
    if required == 0 {
        return Predicate::True;
    }
    if let Some(helm_schema_core::GuardValue::String(text)) = value.value.constant() {
        return if text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .all(|line| line.bytes().take_while(|byte| *byte == b' ').count() >= required)
        {
            Predicate::True
        } else {
            Predicate::False
        };
    }
    match value.value.node.as_ref() {
        ValueNode::Select { decision, yes, no } => {
            let branches = [yes, no].map(|branch| {
                indented_value(
                    &FrozenValue::at(Rc::clone(&value.heap), branch.clone()),
                    required,
                    memo,
                    remaining,
                )
            });
            let [yes, no] = branches;
            memo.normalize(combine_select_guards(decision, yes, no))
        }
        ValueNode::Leaf(Leaf {
            datum: Datum::Text(text),
            origin: _,
        }) => indented_text(&text.0, required, memo, remaining),
        ValueNode::Leaf(_) => Predicate::False,
    }
}

fn indented_text(
    term: &super::text::TextTerm,
    required: usize,
    memo: &PredicateMemo,
    remaining: &mut usize,
) -> Predicate {
    use super::text::TextTerm;
    let Some(next) = remaining.checked_sub(1) else {
        return Predicate::False;
    };
    *remaining = next;
    match term {
        TextTerm::Resolved { term, literal: _ } => indented_text(term, required, memo, remaining),
        TextTerm::Indent {
            value,
            width,
            newline: _,
        } => indented_value(value, required.saturating_sub(*width), memo, remaining),
        TextTerm::Tpl { source: _, result } => indented_value(result, required, memo, remaining),
        TextTerm::Capture {
            graph,
            strip_marker: _,
        } => {
            let mut guards = Vec::new();
            for node in &graph.parts {
                match node.content() {
                    TextPart::Frozen(value) => {
                        guards.push(indented_value(value, required, memo, remaining));
                    }
                    TextPart::Bytes(text) if text.chars().all(char::is_whitespace) => {}
                    _ => return Predicate::False,
                }
            }
            if guards.is_empty() {
                Predicate::False
            } else {
                memo.normalize(Predicate::all(guards))
            }
        }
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
        } => Predicate::False,
    }
}

fn token_failures(
    owned: &YamlOwnership,
    node: &helm_schema_syntax::YamlNode,
    states: &mut States,
) -> Vec<Predicate> {
    let mut failures = vec![invalid_states(owned, node, states)];
    let at_end = ends_document(owned, node.span);
    if node.key && implicit_block_key(owned, node) {
        for end in [LexicalState::PlainStart, LexicalState::FlowEnd] {
            failures.push(states.remove(&end).unwrap_or(Predicate::False));
        }
    }
    if !node.key && block_parent(owned, node) == Some(YamlNodeKind::Pair) {
        failures.push(
            states
                .remove(&LexicalState::LineInvalid)
                .unwrap_or(Predicate::False),
        );
        let next_line = owned
            .skeleton
            .text
            .get(node.span.end..)
            .is_some_and(|tail| tail.starts_with(helm_schema_syntax::is_yaml_line_break));
        if at_end || next_line {
            failures.push(
                states
                    .remove(&LexicalState::LineWord)
                    .unwrap_or(Predicate::False),
            );
        }
    }
    if at_end {
        failures.push(unterminated_tokens(states));
    }
    failures
}

fn unterminated_tokens(states: &States) -> Predicate {
    Predicate::Or(
        states
            .iter()
            .filter(|(state, _)| state.is_unterminated())
            .map(|(_, condition)| condition.clone())
            .collect(),
    )
}

fn selection_guard(selections: &[SelectedSpan], span: Span) -> Predicate {
    Predicate::all(
        selections
            .iter()
            .filter(|selection| {
                selection.local
                    && selection.range.start <= span.start
                    && span.end <= selection.range.end
            })
            .map(|selection| selection.condition.clone())
            .collect(),
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Continuation {
    End,
    // The deepest possible first block determines whether a preceding contribution closes.
    Block {
        indentation: usize,
        kind: Option<YamlNodeKind>,
    },
    // The first LF is known even when the YAML that follows it is opaque.
    LineBreak,
    // A real `---` / `...` document marker in `FileOutput::YamlDocument`: separates documents
    // so an earlier optional block must split layouts instead of localizing across it.
    DocumentBoundary,
    Opaque,
}

fn starts_with_yaml_document_marker(bytes: &str) -> bool {
    if !bytes.starts_with(helm_schema_syntax::is_yaml_line_break) {
        return false;
    }
    let Some(line) = bytes
        .split(helm_schema_syntax::is_yaml_line_break)
        .skip(1)
        .find(|line| {
            let trimmed = line.trim();
            !trimmed.is_empty() && !trimmed.starts_with('#')
        })
    else {
        return false;
    };
    line.strip_prefix("---")
        .or_else(|| line.strip_prefix("..."))
        .is_some_and(|tail| tail.is_empty() || tail.starts_with([' ', '\t']))
}

impl Continuation {
    fn after_value(self, value: &super::Value, indentation: usize, remaining: &mut usize) -> Self {
        use super::text::TextTerm;
        if matches!(value.constant(), Some(helm_schema_core::GuardValue::String(text)) if text.starts_with('\n'))
        {
            return Self::LineBreak;
        }
        if let ValueNode::Select {
            decision: _,
            yes,
            no,
        } = value.node.as_ref()
        {
            let Some(next) = remaining.checked_sub(1) else {
                return Self::Opaque;
            };
            *remaining = next;
            let yes = self.after_value(yes, indentation, remaining);
            return if yes == Self::Opaque {
                yes
            } else {
                yes.either(self.after_value(no, indentation, remaining))
            };
        }
        let ValueNode::Leaf(Leaf {
            datum: Datum::Text(text),
            origin: _,
        }) = value.node.as_ref()
        else {
            return Self::Opaque;
        };
        let TextTerm::Indent {
            value,
            width,
            newline: true,
        } = text.0.as_ref()
        else {
            return Self::Opaque;
        };
        if let ValueNode::Leaf(Leaf {
            datum: Datum::Text(payload),
            origin: _,
        }) = value.value.node.as_ref()
            && matches!(
                payload.0.as_ref(),
                TextTerm::Yaml {
                    value: _,
                    pretty: false
                }
            )
        {
            // The serializer opens its root at column zero. An empty serialization leaves the
            // subsequent continuation in charge.
            match (Self::Block {
                indentation: indentation.saturating_add(*width),
                kind: None,
            })
            .either(self)
            {
                Self::Opaque => Self::LineBreak,
                continuation => continuation,
            }
        } else {
            Self::LineBreak
        }
    }

    fn either(self, other: Self) -> Self {
        match (self, other) {
            (Self::Opaque, _) | (_, Self::Opaque) => Self::Opaque,
            (Self::DocumentBoundary, _) | (_, Self::DocumentBoundary) => Self::DocumentBoundary,
            (Self::End, continuation) | (continuation, Self::End) => continuation,
            (Self::LineBreak, _) | (_, Self::LineBreak) => Self::LineBreak,
            (
                Self::Block { indentation, kind },
                Self::Block {
                    indentation: other_indentation,
                    kind: other_kind,
                },
            ) => match indentation.cmp(&other_indentation) {
                std::cmp::Ordering::Less => other,
                std::cmp::Ordering::Greater => self,
                std::cmp::Ordering::Equal => Self::Block {
                    indentation,
                    kind: kind.filter(|kind| Some(*kind) == other_kind),
                },
            },
        }
    }

    fn allows_contribution(self, block: BlockContribution, open_slot: bool) -> bool {
        match self {
            Self::End => true,
            Self::LineBreak => !open_slot,
            Self::Block { indentation, kind } => {
                indentation < block.indentation
                    || indentation == block.indentation
                        && (block.kind == YamlNodeKind::Sequence || kind == Some(block.kind))
            }
            Self::DocumentBoundary | Self::Opaque => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BlockContribution {
    kind: YamlNodeKind,
    indentation: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContributionDestination {
    Node,
    Members,
    Items,
}

#[tracing::instrument(skip_all)]
fn contribution_host(
    owned: &YamlOwnership,
    contribution: BlockContribution,
) -> Option<ContributionDestination> {
    let mut current = owned
        .nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| {
            matches!(
                node.kind,
                YamlNodeKind::Scalar(_) | YamlNodeKind::BlockScalar
            )
        })
        .max_by_key(|(_, node)| node.span.end)
        .map(|(index, _)| index);
    while let Some(index) = current {
        let node = owned.nodes.get(index)?;
        let column = owned
            .skeleton
            .text
            .get(..node.span.start)
            .map(|text| text.rsplit('\n').next().unwrap_or_default().len());
        if node.kind == contribution.kind && column == Some(contribution.indentation) {
            return Some(if node.kind == YamlNodeKind::Sequence {
                ContributionDestination::Items
            } else {
                ContributionDestination::Members
            });
        }
        if node.kind == YamlNodeKind::Pair
            && owned
                .nodes
                .iter()
                .filter(|child| child.parent == Some(index))
                .all(|child| child.key)
            && column.is_some_and(|column| {
                contribution.indentation > column
                    || contribution.kind == YamlNodeKind::Sequence
                        && contribution.indentation == column
            })
        {
            return Some(ContributionDestination::Node);
        }
        current = node.parent;
    }
    None
}

#[derive(Clone, Copy)]
enum BlockFragment {
    Trivia,
    Block {
        contribution: BlockContribution,
        open_slot: bool,
    },
    Other,
}

#[tracing::instrument(skip_all)]
fn block_fragment(text: &str) -> BlockFragment {
    if !text.starts_with(helm_schema_syntax::is_yaml_line_break)
        || SPLITTER
            .as_ref()
            .map_or(true, |splitter| splitter.is_match(text))
    {
        return BlockFragment::Other;
    }
    let Ok(owned) = helm_schema_syntax::skeleton_ownership(Skeleton {
        text: text.to_owned(),
        segments: Vec::new(),
    }) else {
        return BlockFragment::Other;
    };
    let mut nodes = owned
        .nodes
        .iter()
        .filter(|node| node.kind != YamlNodeKind::Comment);
    let Some(document) = nodes.next() else {
        return BlockFragment::Trivia;
    };
    let Some(root) = nodes.next() else {
        return BlockFragment::Other;
    };
    if document.kind != YamlNodeKind::Document
        || !matches!(root.kind, YamlNodeKind::Mapping | YamlNodeKind::Sequence)
        || nodes.clone().any(|node| {
            matches!(
                node.kind,
                YamlNodeKind::Document | YamlNodeKind::DocumentEnd
            )
        })
    {
        return BlockFragment::Other;
    }
    let Some(prefix) = text.get(..root.span.start) else {
        return BlockFragment::Other;
    };
    let indentation = prefix
        .rsplit(helm_schema_syntax::is_yaml_line_break)
        .next()
        .unwrap_or_default()
        .chars()
        .count();
    let last = nodes.next_back().unwrap_or(root);
    BlockFragment::Block {
        contribution: BlockContribution {
            kind: root.kind,
            indentation,
        },
        // The reader emits no value node for an implicit null.
        open_slot: last.key || last.kind == YamlNodeKind::Item,
    }
}

fn ends_document(owned: &YamlOwnership, span: Span) -> bool {
    let document_end = owned
        .nodes
        .iter()
        .find(|end| end.kind == YamlNodeKind::DocumentEnd && span.end <= end.span.start)
        .map_or(owned.skeleton.text.len(), |end| end.span.start);
    owned
        .skeleton
        .text
        .get(span.end..document_end)
        .is_some_and(|tail| tail.trim().is_empty())
        && !owned.skeleton.segments.iter().any(|segment| {
            zero_width_hole(segment) && (span.end..=document_end).contains(&segment.range.start)
        })
}

/// The innermost flow collection enclosing `node`.
fn flow_ancestor(
    owned: &YamlOwnership,
    node: &helm_schema_syntax::YamlNode,
) -> Option<YamlNodeKind> {
    let mut parent = node.parent;
    while let Some(ancestor) = parent.and_then(|parent| owned.nodes.get(parent)) {
        if matches!(
            ancestor.kind,
            YamlNodeKind::FlowMapping | YamlNodeKind::FlowSequence
        ) {
            return Some(ancestor.kind);
        }
        parent = ancestor.parent;
    }
    None
}

/// Whether `node` is a block pair's value starting on its key's line.
fn inline_pair_value(owned: &YamlOwnership, node: &helm_schema_syntax::YamlNode) -> bool {
    node.parent
        .and_then(|parent| owned.nodes.get(parent))
        .is_some_and(|parent| {
            parent.kind == YamlNodeKind::Pair
                && owned
                    .skeleton
                    .text
                    .get(parent.span.start..node.span.start)
                    .is_some_and(|text| !text.contains(helm_schema_syntax::is_yaml_line_break))
        })
}

fn implicit_block_key(owned: &YamlOwnership, node: &helm_schema_syntax::YamlNode) -> bool {
    node.parent
        .and_then(|parent| owned.nodes.get(parent))
        .is_some_and(|parent| {
            parent.kind == YamlNodeKind::Pair && parent.span.start == node.span.start
        })
}

fn invalid_states(
    owned: &YamlOwnership,
    node: &helm_schema_syntax::YamlNode,
    states: &mut States,
) -> Predicate {
    let mut failures = vec![
        states
            .remove(&LexicalState::Invalid)
            .unwrap_or(Predicate::False),
    ];
    if !node.key
        && matches!(
            block_parent(owned, node),
            Some(YamlNodeKind::Pair | YamlNodeKind::Item)
        )
    {
        failures.push(
            states
                .remove(&LexicalState::DirectiveInvalid)
                .unwrap_or(Predicate::False),
        );
    }
    if !node.key && block_parent(owned, node) == Some(YamlNodeKind::Pair) {
        // `: ` opens a nested mapping where the value starts on a later line; Helm refuses it
        // only on the key's own line.
        if inline_pair_value(owned, node) {
            failures.push(
                states
                    .remove(&LexicalState::BlockInvalid)
                    .unwrap_or(Predicate::False),
            );
        }
        failures.push(
            states
                .remove(&LexicalState::ClosedCollection)
                .unwrap_or(Predicate::False),
        );
    }
    // Helm may stop decoding after a root flow collection, ignoring a later token.
    // An enclosing block container still needs completion on this line.
    let mut parent = node.parent;
    while let Some(ancestor) = parent.and_then(|parent| owned.nodes.get(parent)) {
        if matches!(
            ancestor.kind,
            YamlNodeKind::Mapping | YamlNodeKind::Sequence
        ) {
            failures.push(
                states
                    .remove(&LexicalState::CollectionInvalid)
                    .unwrap_or(Predicate::False),
            );
            break;
        }
        parent = ancestor.parent;
    }
    Predicate::Or(failures)
}

#[cfg(test)]
#[path = "../tests/runtime_output_layout.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/placed_document_support.rs"]
pub(crate) mod placed_document_support;

#[derive(Clone, Copy, Debug)]
enum SerializedDecoding {
    Annotations,
    String,
    Document,
}

/// Work one placement's relationship and guard queries may spend; each placement has its own.
pub(crate) const PLACEMENT_ALLOWANCE: usize = 1024;

#[derive(Clone, Copy, Debug)]
struct SerializedPosition {
    decoding: Option<SerializedDecoding>,
    flow: Option<YamlNodeKind>,
    inline: bool,
    sequence: bool,
}

impl SerializedPosition {
    fn new(owned: &YamlOwnership, index: usize, node: &helm_schema_syntax::YamlNode) -> Self {
        let decoding = match mapping_path(owned, index).as_deref() {
            Some([metadata, field])
                if metadata == "metadata" && matches!(field.as_str(), "annotations" | "labels") =>
            {
                Some(SerializedDecoding::Annotations)
            }
            Some([field]) if matches!(field.as_str(), "apiVersion" | "kind") => {
                Some(SerializedDecoding::String)
            }
            Some([metadata, field]) if metadata == "metadata" && field == "name" => {
                Some(SerializedDecoding::String)
            }
            _ if owned
                .nodes
                .get(index)
                .and_then(|target| target.parent)
                .and_then(|parent| owned.nodes.get(parent))
                .is_some_and(|parent| parent.kind == YamlNodeKind::Document) =>
            {
                Some(SerializedDecoding::Document)
            }
            _ => None,
        };
        Self {
            decoding,
            flow: flow_ancestor(owned, node),
            inline: inline_pair_value(owned, node),
            sequence: node.kind == YamlNodeKind::Item,
        }
    }

    /// `hosted` payloads become the value of a preceding sibling key, not this node's value.
    fn invalid(self, payload: &impl PayloadFacts, hosted: Bounds) -> Bounds {
        if let Some(decoding) = self.decoding {
            let accepted = match decoding {
                SerializedDecoding::Annotations => payload.string_map(),
                SerializedDecoding::String => payload.type_is("string"),
                SerializedDecoding::Document => {
                    Bounds::any(vec![payload.type_is("object"), hosted])
                }
            };
            return !Bounds::any(vec![payload.absent(), payload.type_is("null"), accepted]);
        }
        let nonempty = |schema_type: &str, bound| {
            Bounds::all(vec![
                payload.type_is(schema_type),
                if schema_type == "array" {
                    payload.truthy()
                } else {
                    payload.min_members(bound)
                },
            ])
        };
        if self.sequence {
            return !nonempty("array", 1);
        }
        let mut invalid = vec![
            nonempty("array", 1),
            nonempty(
                "object",
                if self.flow == Some(YamlNodeKind::FlowSequence) {
                    2
                } else {
                    1
                },
            ),
        ];
        if self.flow.is_some() {
            invalid.push(payload.line_break());
        }
        Bounds::any(invalid)
    }
}

/// What a serialization site's rules ask of one payload arm: guards over the input region it
/// serializes, the decided facts of a constant arm's exact value, or bounds on a merged map.
trait PayloadFacts {
    fn type_is(&self, schema_type: &str) -> Bounds;
    fn min_members(&self, bound: i64) -> Bounds;
    fn truthy(&self) -> Bounds;
    fn absent(&self) -> Bounds;
    fn string_map(&self) -> Bounds;
    fn line_break(&self) -> Bounds;
    fn scalar(&self) -> Bounds;
    fn flow_stable(&self) -> Bounds;
    fn unchanged(&self) -> Bounds;
    fn flow_node(&self) -> bool;
}

impl PayloadFacts for super::use_policy::RelationshipUse<'_> {
    fn type_is(&self, schema_type: &str) -> Bounds {
        Bounds::exact(Predicate::from(Guard::TypeIs {
            path: self.source.as_ref().clone(),
            schema_type: schema_type.to_owned(),
        }))
    }
    fn min_members(&self, bound: i64) -> Bounds {
        Bounds::exact(Predicate::from(Guard::MinMembers {
            path: self.source.as_ref().clone(),
            bound,
        }))
    }
    fn truthy(&self) -> Bounds {
        Bounds::exact(Predicate::truthy_path(self.source.encode()))
    }
    fn absent(&self) -> Bounds {
        Bounds::exact(Predicate::from(Guard::Absent {
            path: self.source.as_ref().clone(),
        }))
    }
    fn string_map(&self) -> Bounds {
        Bounds::exact(Predicate::from(Guard::MatchesValue {
            path: self.source.as_ref().clone(),
            pattern: helm_schema_core::ValuePattern::StringMap.into(),
        }))
    }
    fn line_break(&self) -> Bounds {
        Bounds::exact(Predicate::from(Guard::MatchesPattern {
            path: self.source.as_ref().clone(),
            pattern: "\n".to_owned(),
            templated: false,
        }))
    }
    fn scalar(&self) -> Bounds {
        Bounds::exact(self.scalar_condition())
    }
    fn flow_stable(&self) -> Bounds {
        Bounds::exact(self.flow_condition())
    }
    fn unchanged(&self) -> Bounds {
        Bounds::exact(self.unchanged_condition())
    }
    fn flow_node(&self) -> bool {
        self.flow_node
    }
}

/// A merged map judged as a whole: every layer arm of one merge answers through it.
struct MergedPayload<'p, 'a> {
    merged: &'p super::merged::MergedMember,
    arm: &'p super::use_policy::RelationshipUse<'a>,
}

impl MergedPayload<'_, '_> {
    /// Some member is present in the merged map.
    fn nonempty(&self) -> Bounds {
        self.merged
            .some(|member| member.is_in(super::merged::Classes::PRESENT))
    }

    /// A property every layer has; members and deep merges of such maps keep it.
    fn every_layer(&self, condition: impl Fn(&ValuesPath) -> Predicate) -> Bounds {
        Bounds {
            must: Predicate::all(self.merged.layer_paths().map(condition).collect()),
            may: Predicate::True,
        }
    }
}

impl PayloadFacts for MergedPayload<'_, '_> {
    fn type_is(&self, schema_type: &str) -> Bounds {
        Bounds::decided(schema_type == "object")
    }
    fn min_members(&self, bound: i64) -> Bounds {
        match bound {
            ..=0 => Bounds::decided(true),
            1 => self.nonempty(),
            // Counting members across layers needs the same-key relation no schema states.
            _ => Bounds::unknown(),
        }
    }
    fn truthy(&self) -> Bounds {
        self.nonempty()
    }
    fn absent(&self) -> Bounds {
        Bounds::decided(false)
    }
    fn string_map(&self) -> Bounds {
        self.merged
            .every(|member| member.is_in(super::merged::Classes::STRING_OR_NULL))
    }
    fn line_break(&self) -> Bounds {
        Bounds::decided(false)
    }
    fn scalar(&self) -> Bounds {
        Bounds::decided(false)
    }
    fn flow_stable(&self) -> Bounds {
        self.every_layer(super::use_policy::flow_condition_at)
    }
    fn unchanged(&self) -> Bounds {
        self.every_layer(super::use_policy::unchanged_condition_at)
    }
    fn flow_node(&self) -> bool {
        self.arm.flow_node
    }
}

/// A payload arm whose exact text is known, judged by the value that text decodes to. It has no
/// input region, so the guard selecting it is the only fact about inputs it carries.
struct ConstantArm {
    value: serde_json::Value,
    flow_node: bool,
}

impl PayloadFacts for ConstantArm {
    fn type_is(&self, schema_type: &str) -> Bounds {
        Bounds::decided(match schema_type {
            "object" => self.value.is_object(),
            "array" => self.value.is_array(),
            "string" => self.value.is_string(),
            "null" => self.value.is_null(),
            "boolean" => self.value.is_boolean(),
            "number" => self.value.is_number(),
            "integer" => self.value.is_i64() || self.value.is_u64(),
            // No JSON value has another schema type.
            _ => false,
        })
    }
    fn min_members(&self, bound: i64) -> Bounds {
        Bounds::decided(self.value.as_object().is_some_and(|fields| {
            usize::try_from(bound).map_or(true, |bound| fields.len() >= bound)
        }))
    }
    fn truthy(&self) -> Bounds {
        Bounds::decided(match &self.value {
            serde_json::Value::Null => false,
            serde_json::Value::Bool(value) => *value,
            serde_json::Value::Number(number) => {
                number.as_f64().is_some_and(|number| number.abs() > 0.0)
            }
            serde_json::Value::String(text) => !text.is_empty(),
            serde_json::Value::Array(items) => !items.is_empty(),
            serde_json::Value::Object(fields) => !fields.is_empty(),
        })
    }
    fn absent(&self) -> Bounds {
        Bounds::decided(false)
    }
    fn string_map(&self) -> Bounds {
        Bounds::decided(
            helm_schema_core::ValuePattern::StringMap.matches(&self.value) == Some(true),
        )
    }
    fn line_break(&self) -> Bounds {
        Bounds::decided(self.value.as_str().is_some_and(|text| text.contains('\n')))
    }
    fn scalar(&self) -> Bounds {
        Bounds::decided(!self.value.is_object() && !self.value.is_array())
    }
    fn flow_stable(&self) -> Bounds {
        Bounds::decided(
            helm_schema_core::ValuePattern::YamlFlowStable.matches(&self.value) == Some(true),
        )
    }
    fn unchanged(&self) -> Bounds {
        Bounds::decided(true)
    }
    fn flow_node(&self) -> bool {
        self.flow_node
    }
}

fn decided(holds: bool) -> Predicate {
    if holds {
        Predicate::True
    } else {
        Predicate::False
    }
}

/// The exact text of a resolved term, without resolving anything.
fn resolved_literal(term: &super::text::TextTerm) -> Option<&str> {
    match term {
        super::text::TextTerm::Resolved {
            term: _,
            literal: helm_schema_core::GuardValue::String(exact),
        }
        | super::text::TextTerm::Json {
            value: _,
            pretty: _,
            escape_html: _,
            literal: Some(helm_schema_core::GuardValue::String(exact)),
        } => Some(exact),
        super::text::TextTerm::Resolved {
            term: _,
            literal: _,
        }
        | super::text::TextTerm::Json {
            value: _,
            pretty: _,
            escape_html: _,
            literal: _,
        }
        | super::text::TextTerm::Encoded {
            value: _,
            alphabet: _,
        }
        | super::text::TextTerm::Capture {
            graph: _,
            strip_marker: _,
        }
        | super::text::TextTerm::Quote { value: _ }
        | super::text::TextTerm::Yaml {
            value: _,
            pretty: _,
        }
        | super::text::TextTerm::Tpl {
            source: _,
            result: _,
        }
        | super::text::TextTerm::Indent {
            value: _,
            width: _,
            newline: _,
        } => None,
    }
}

/// Work for resolving the constant arms of one site's payload. An exhausted resolution judges
/// no further constant arm of that site.
const CONSTANT_ARM_WORK: usize = 256;

/// The exact texts `value` renders, each under the guard that selects it. An arm whose text
/// depends on an input's content stays with the payload relationships.
fn exact_arms(
    value: &FrozenValue,
    budget: &mut super::work::WorkBudget,
) -> Vec<(Predicate, String)> {
    let mut arms = Vec::new();
    collect_exact_arms(
        &value.heap,
        &value.value,
        Predicate::True,
        true,
        budget,
        &mut arms,
    );
    arms
}

fn collect_exact_arms(
    heap: &Rc<super::HeapVersion>,
    value: &super::Value,
    guard: Predicate,
    project: bool,
    budget: &mut super::work::WorkBudget,
    arms: &mut Vec<(Predicate, String)>,
) {
    if !budget.charge(1) {
        return;
    }
    match value.node.as_ref() {
        ValueNode::Select { decision, yes, no } => {
            let FrozenTest {
                id: _,
                when_true,
                when_false,
                coverage,
                capability: _,
                runtime: _,
                string_check: _,
            } = decision.as_ref();
            if *coverage != Coverage::Exact
                || when_true.contains_approximation()
                || when_false.contains_approximation()
            {
                return;
            }
            for (branch, taken) in [(yes, when_true), (no, when_false)] {
                collect_exact_arms(
                    heap,
                    branch,
                    Predicate::all(vec![guard.clone(), taken.clone()]),
                    project,
                    budget,
                    arms,
                );
            }
        }
        ValueNode::Leaf(Leaf {
            datum: Datum::Text(text),
            origin: _,
        }) => {
            // Each decision the text's resolution needs becomes a choice of resolved arms.
            let projected = if project {
                text.projected_with_budget(value, &|_| None, budget)
            } else {
                None
            };
            match projected {
                Some(projected) if !Rc::ptr_eq(&projected.node, &value.node) => {
                    collect_exact_arms(heap, &projected, guard, false, budget, arms);
                }
                Some(_) | None => {
                    if let Some(exact) = resolved_literal(text.term()) {
                        arms.push((guard, exact.to_owned()));
                    }
                }
            }
        }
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
            let frozen = FrozenValue {
                heap: Rc::clone(heap),
                value: value.clone(),
            };
            if let Some(text) = frozen.exact_text() {
                arms.push((guard, text));
            }
        }
    }
}

struct SerializationTransfer {
    span: Span,
    preserved: Predicate,
    invalid: Predicate,
}

#[derive(Clone, Debug)]
struct SerializationSite {
    node: usize,
    range: Span,
    piece: usize,
    shape: PayloadShape,
    position: SerializedPosition,
    peers: Predicate,
    member_splice: bool,
    block_node: bool,
}

fn serialization_sites(
    owned: &YamlOwnership,
    selections: &[SelectedSpan],
    terms: &[NodeRef],
) -> Vec<SerializationSite> {
    use PayloadShape;
    let mut result = Vec::new();
    for segment in owned.skeleton.segments.iter().filter(|segment| {
        segment.placeholder
            && terms
                .get(segment.piece)
                .is_some_and(|term| term.serializer.is_some())
    }) {
        let start = owned
            .nodes
            .partition_point(|node| node.span.start < segment.range.start);
        for (index, node) in owned
            .nodes
            .iter()
            .enumerate()
            .skip(start)
            .take_while(|(_, node)| node.span.start < segment.range.end)
        {
            let shape = match node.kind {
                YamlNodeKind::Mapping | YamlNodeKind::Pair | YamlNodeKind::FlowMapping => {
                    PayloadShape::Mapping
                }
                YamlNodeKind::Item => PayloadShape::Sequence,
                YamlNodeKind::Scalar(ScalarStyle::Plain) if !node.key => PayloadShape::Scalar,
                _ => continue,
            };
            if node.span.end > segment.range.end
                || owned
                    .skeleton
                    .text
                    .get(segment.range.start..segment.range.end)
                    .zip(owned.skeleton.text.get(node.span.start..node.span.end))
                    .is_none_or(|(term, node)| term.trim() != node.trim())
            {
                continue;
            }
            let target = if node.kind == YamlNodeKind::Pair {
                node.parent.unwrap_or(index)
            } else {
                index
            };
            let position = SerializedPosition::new(owned, target, node);
            let member_splice = matches!(node.kind, YamlNodeKind::Pair | YamlNodeKind::Item);
            let peers = if member_splice {
                Predicate::Or(
                    structural_peers(owned, index)
                        .map(|(_, span)| selection_guard(selections, span))
                        .collect(),
                )
            } else {
                Predicate::False
            };
            let block_node = block_parent(owned, node).is_some();
            result.push(SerializationSite {
                node: index,
                range: segment.range,
                piece: segment.piece,
                shape,
                position,
                peers,
                member_splice,
                block_node,
            });
            break;
        }
    }
    result
}

pub(crate) struct PlacedSerialization<'a> {
    pub(crate) term: PlacedTerm<'a>,
    pub(crate) shape: PayloadShape,
    pub(crate) peers: &'a Predicate,
    pub(crate) sequence: bool,
}

impl<'a> PlacedDocument<'a> {
    #[tracing::instrument(
        skip_all,
        level = "debug",
        target = "helm_schema_ir::value::placement_queries"
    )]
    pub(crate) fn serialization(&self, node: NodeIx) -> Option<PlacedSerialization<'a>> {
        let span = self.span(node)?;
        let site = self.document.serializations.iter().find(|site| {
            self.ownership
                .nodes
                .get(site.node)
                .is_some_and(|node| node.span == span)
        })?;
        Some(PlacedSerialization {
            term: PlacedTerm {
                range: site.range,
                placeholder: true,
                node: self.layout.terms.get(site.piece)?,
            },
            shape: site.shape,
            peers: &site.peers,
            sequence: site.position.sequence,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SequenceHostMode {
    /// Over-approximates which preceding pairs can host the splice as an indentless sequence.
    Possible,
    /// Under-approximates which preceding pairs certainly host the splice as an indentless sequence.
    Certain,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ValuePresenceMode {
    /// Under-approximates presence (so `!present` over-approximates empty values).
    Must,
    /// Over-approximates presence (so `!present` under-approximates empty values).
    May,
}

fn sequence_hosts(
    owned: &YamlOwnership,
    index: usize,
    terms: &[NodeRef],
    selections: &[SelectedSpan],
    mode: SequenceHostMode,
) -> Vec<(NodeIx, Predicate)> {
    let Some(node) = owned.nodes.get(index) else {
        return Vec::new();
    };
    let Some(preceding) = owned.nodes.get(..index) else {
        return Vec::new();
    };
    if node.kind != YamlNodeKind::Pair {
        return Vec::new();
    }
    let column = |start| {
        owned
            .skeleton
            .text
            .get(..start)?
            .rsplit('\n')
            .next()
            .map(str::len)
    };
    let Some(splice_column) = column(node.span.start) else {
        return Vec::new();
    };
    let guard_at = |start| selection_guard(selections, Span::new(start, start + 1));
    let mut skipped = Predicate::True;
    let mut hosts = Vec::new();
    let mut end = index;
    let (continue_mode, empty_key_mode) = match mode {
        SequenceHostMode::Possible => (ValuePresenceMode::May, ValuePresenceMode::Must),
        SequenceHostMode::Certain => (ValuePresenceMode::Must, ValuePresenceMode::May),
    };
    for (previous, pair) in
        preceding.iter().enumerate().rev().filter(|(_, sibling)| {
            sibling.parent == node.parent && sibling.kind == YamlNodeKind::Pair
        })
    {
        let active = guard_at(pair.span.start);
        let value = preceding.get(previous + 1..end).and_then(|children| {
            children
                .iter()
                .position(|child| {
                    child.parent == Some(previous)
                        && !child.key
                        && child.kind != YamlNodeKind::Comment
                })
                .map(|offset| previous + 1 + offset)
        });
        // The splice continues a sequence value at its own column wherever that sequence renders,
        // and becomes the value of a key at its column wherever the key's value renders empty.
        let value_node = value.and_then(|value| Some((value, owned.nodes.get(value)?)));
        let mut host = Vec::new();
        if let Some((value_index, value)) = value_node
            && value.kind == YamlNodeKind::Sequence
            && column(value.span.start) == Some(splice_column)
        {
            host.push(value_presence(
                owned,
                value_index,
                terms,
                &guard_at,
                continue_mode,
            ));
        }
        if column(pair.span.start) == Some(splice_column) {
            let present = value_node.map_or(Predicate::False, |(value_index, _)| {
                value_presence(owned, value_index, terms, &guard_at, empty_key_mode)
            });
            host.push(present.negated());
        }
        let host = Predicate::Or(host).normalize_boolean();
        if host != Predicate::False {
            hosts.push((
                NodeIx(previous),
                Predicate::all(vec![skipped.clone(), active.clone(), host]),
            ));
        }
        // Only an omitted sibling can expose another preceding pair.
        if active == Predicate::True {
            break;
        }
        skipped = Predicate::all(vec![skipped, active.negated()]);
        end = previous;
    }
    hosts
}

/// Where the value node at `index` renders non-whitespace bytes, with polarity selected by `mode`:
/// `Must` under-approximates presence (only static literals and provably non-whitespace
/// placeholders count), while `May` over-approximates presence (never claiming an empty key when
/// a hole may render bytes).
fn value_presence(
    owned: &YamlOwnership,
    index: usize,
    terms: &[NodeRef],
    guard_at: &impl Fn(usize) -> Predicate,
    mode: ValuePresenceMode,
) -> Predicate {
    let Some(value) = owned.nodes.get(index) else {
        return match mode {
            ValuePresenceMode::Must => Predicate::False,
            ValuePresenceMode::May => Predicate::True,
        };
    };
    let entry = match value.kind {
        YamlNodeKind::Sequence => YamlNodeKind::Item,
        YamlNodeKind::Mapping => YamlNodeKind::Pair,
        YamlNodeKind::Document
        | YamlNodeKind::DocumentEnd
        | YamlNodeKind::Pair
        | YamlNodeKind::Item
        | YamlNodeKind::FlowMapping
        | YamlNodeKind::FlowPair
        | YamlNodeKind::FlowSequence
        | YamlNodeKind::Scalar(_)
        | YamlNodeKind::BlockScalar
        | YamlNodeKind::Comment => {
            return match mode {
                ValuePresenceMode::May => Predicate::True,
                ValuePresenceMode::Must => span_non_whitespace(owned, value.span, terms, guard_at),
            };
        }
    };
    Predicate::Or(
        owned
            .nodes
            .iter()
            .skip(index + 1)
            .filter(|child| child.parent == Some(index) && child.kind == entry)
            .map(|child| match mode {
                ValuePresenceMode::May => guard_at(child.span.start),
                ValuePresenceMode::Must => span_non_whitespace(owned, child.span, terms, guard_at),
            })
            .collect(),
    )
    .normalize_boolean()
}

fn has_non_whitespace_after_marker(text: &str) -> bool {
    text.replace(REMOVED_MARKER, "")
        .bytes()
        .any(|byte| !byte.is_ascii_whitespace())
}

fn has_unstrippable_non_whitespace(text: &str) -> bool {
    text.bytes()
        .any(|byte| !byte.is_ascii_whitespace() && !REMOVED_MARKER.as_bytes().contains(&byte))
}

fn span_non_whitespace(
    owned: &YamlOwnership,
    span: Span,
    terms: &[NodeRef],
    guard_at: &impl Fn(usize) -> Predicate,
) -> Predicate {
    let segments: Vec<_> = segments_in(&owned.skeleton, span).collect();
    let multi_segment = segments.len() > 1;
    let mut guards = Vec::new();
    for segment in &segments {
        if !segment.placeholder {
            let start = segment.range.start.max(span.start);
            let end = segment.range.end.min(span.end);
            let Some(text) = owned.skeleton.text.get(start..end) else {
                continue;
            };
            let ok = if multi_segment {
                has_unstrippable_non_whitespace(text)
            } else {
                has_non_whitespace_after_marker(text)
            };
            if ok {
                guards.push(guard_at(start));
            }
            continue;
        }
        // A splice may carry the line breaks around the node it spells.
        let blank = |start, end| {
            start >= end
                || owned
                    .skeleton
                    .text
                    .get(start..end)
                    .is_some_and(|text| text.trim().is_empty())
        };
        if !blank(segment.range.start, span.start) || !blank(span.end, segment.range.end) {
            continue;
        }
        let Some(node) = terms.get(segment.piece).and_then(NodeRef::node) else {
            continue;
        };
        let seg_guard = guard_at(segment.range.start);
        let marker_risk = segments.iter().any(|other| {
            other.range != segment.range
                && Predicate::all(vec![seg_guard.clone(), guard_at(other.range.start)])
                    .normalize_boolean()
                    != Predicate::False
                && (other.placeholder
                    || owned
                        .skeleton
                        .text
                        .get(other.range.start.max(span.start)..other.range.end.min(span.end))
                        .is_none_or(|text| text.contains('<') || text.contains('>')))
        });
        let present = part_non_whitespace(&node.part, marker_risk, 0);
        if present != Predicate::False {
            guards.push(Predicate::all(vec![seg_guard, present]));
        }
    }
    Predicate::Or(guards).normalize_boolean()
}

fn drop_each_member_predicate(predicate: Predicate) -> Predicate {
    if predicate.value_paths().iter().any(|path| {
        path.segments()
            .any(helm_schema_core::Segment::is_each_member)
    }) {
        Predicate::False
    } else {
        predicate
    }
}

fn select_non_whitespace(decision: &FrozenTest, yes: Predicate, no: Predicate) -> Predicate {
    if yes == no {
        return yes;
    }
    let when_true =
        drop_each_member_predicate(super::validity::under_approximate(&decision.when_true));
    let when_false =
        drop_each_member_predicate(super::validity::under_approximate(&decision.when_false));
    Predicate::Or(vec![
        Predicate::all(vec![yes.clone(), no.clone()]),
        Predicate::all(vec![when_true, yes]),
        Predicate::all(vec![when_false, no]),
    ])
    .normalize_boolean()
}

fn part_non_whitespace(part: &TextPart, marker_risk: bool, depth: usize) -> Predicate {
    if depth >= 64 {
        return Predicate::False;
    }
    match part {
        TextPart::Bytes(text) => {
            let ok = if marker_risk {
                has_unstrippable_non_whitespace(text)
            } else {
                has_non_whitespace_after_marker(text)
            };
            if ok {
                Predicate::True
            } else {
                Predicate::False
            }
        }
        TextPart::Frozen(frozen) => value_non_whitespace(&frozen.value, marker_risk, depth + 1),
        TextPart::Select { decision, yes, no } => select_non_whitespace(
            decision,
            buffer_non_whitespace(yes, marker_risk, depth + 1),
            buffer_non_whitespace(no, marker_risk, depth + 1),
        ),
        TextPart::Repeat(_) | TextPart::Unknown(_) => Predicate::False,
    }
}

fn buffer_non_whitespace(graph: &TextBuffer, outer_risk: bool, depth: usize) -> Predicate {
    if depth >= 64 {
        return Predicate::False;
    }
    if let Some(text) = graph.exact_text() {
        let ok = if outer_risk {
            has_unstrippable_non_whitespace(&text)
        } else {
            has_non_whitespace_after_marker(&text)
        };
        return if ok {
            Predicate::True
        } else {
            Predicate::False
        };
    }
    let mut dynamic_count = 0_usize;
    let mut any_bytes_angle = false;
    for node in &graph.parts {
        match node.content() {
            TextPart::Bytes(text) => {
                any_bytes_angle |= text.contains('<') || text.contains('>');
            }
            TextPart::Frozen(_)
            | TextPart::Select {
                decision: _,
                yes: _,
                no: _,
            }
            | TextPart::Repeat(_)
            | TextPart::Unknown(_) => dynamic_count += 1,
        }
    }
    let mut guards = Vec::new();
    for node in &graph.parts {
        let part_risk = outer_risk
            || any_bytes_angle
            || dynamic_count > 1
            || (dynamic_count == 1 && matches!(node.content(), TextPart::Bytes(_)));
        let present = part_non_whitespace(node.content(), part_risk, depth + 1);
        if present == Predicate::True {
            return Predicate::True;
        }
        if present != Predicate::False {
            guards.push(present);
        }
    }
    Predicate::Or(guards).normalize_boolean()
}

fn value_non_whitespace(value: &super::Value, marker_risk: bool, depth: usize) -> Predicate {
    if depth >= 64 {
        return Predicate::False;
    }
    if let ValueNode::Select { decision, yes, no } = value.node.as_ref() {
        return select_non_whitespace(
            decision,
            value_non_whitespace(yes, marker_risk, depth + 1),
            value_non_whitespace(no, marker_risk, depth + 1),
        );
    }
    let proved = leaf_non_whitespace(value, marker_risk, depth);
    match value.identity() {
        Some(path) if proved == Predicate::False => input_starts_content(path, marker_risk),
        _ => proved,
    }
}

fn leaf_non_whitespace(value: &super::Value, marker_risk: bool, depth: usize) -> Predicate {
    use super::ScalarType;
    use super::relationship::{TextTransform, ValueOperation};
    use super::scalar_value::ScalarContent;

    let ValueNode::Leaf(Leaf { datum, origin }) = value.node.as_ref() else {
        return Predicate::False;
    };
    match datum {
        Datum::Scalar {
            go_type:
                ScalarType::Bool
                | ScalarType::Int
                | ScalarType::Int64
                | ScalarType::Uint8
                | ScalarType::Uint64
                | ScalarType::Float64
                | ScalarType::Complex128,
            content: _,
        } => Predicate::True,
        Datum::Scalar {
            go_type: ScalarType::String,
            content,
        } => match content {
            Some(ScalarContent::Literal(helm_schema_core::GuardValue::String(text))) => {
                let ok = if marker_risk {
                    has_unstrippable_non_whitespace(text)
                } else {
                    has_non_whitespace_after_marker(text)
                };
                if ok {
                    Predicate::True
                } else {
                    Predicate::False
                }
            }
            Some(ScalarContent::StringDomain {
                pattern,
                min_bytes,
                max_bytes: _,
            }) if *min_bytes > 0 => {
                let ok = if marker_risk {
                    super::text_actions::hir_excludes(pattern, b" \t\r\n<no value>", false)
                        || (*min_bytes >= REMOVED_MARKER.len()
                            && super::text_actions::hir_excludes(pattern, b" \t\r\n<>", false))
                } else {
                    super::text_actions::hir_excludes(pattern, b" \t\r\n<>", false)
                };
                if ok {
                    Predicate::True
                } else {
                    Predicate::False
                }
            }
            _ => match origin
                .derivation
                .as_deref()
                .map(|d| (&d.operation, &d.source))
            {
                Some((
                    ValueOperation::Numeric(_)
                    | ValueOperation::DecodedNumber
                    | ValueOperation::Descriptor { kind_only: _ },
                    _,
                )) => Predicate::True,
                Some((
                    ValueOperation::Copy
                    | ValueOperation::Format(TextFormat::Value | TextFormat::String)
                    | ValueOperation::Text(TextTransform::Upper),
                    source,
                )) => value_non_whitespace(&source.value, marker_risk, depth + 1),
                Some((
                    ValueOperation::Text(TextTransform::Truncate(_) | TextTransform::TrimSuffix(_)),
                    _,
                )) if !marker_risk => value_first_byte_excludes(value, b" \t\r\n<>", depth + 1),
                _ => Predicate::False,
            },
        },
        Datum::Text(text) => text_term_non_whitespace(text.term(), marker_risk, depth + 1),
        Datum::Scalar {
            go_type: ScalarType::Invalid | ScalarType::Nil,
            content: _,
        }
        | Datum::Map { target: _, view: _ }
        | Datum::Sequence(_)
        | Datum::Strings(_)
        | Datum::Slot {
            backing: _,
            index: _,
        }
        | Datum::Unknown(_) => Predicate::False,
    }
}

/// Where a printed input certainly starts content: a boolean, a number, or a printable string
/// that starts neither a comment nor a YAML construct whose extent later lines can change.
fn input_starts_content(path: &ValuesPath, marker_risk: bool) -> Predicate {
    let is = |schema_type: &str| {
        Predicate::from(Guard::TypeIs {
            path: path.clone(),
            schema_type: schema_type.to_owned(),
        })
    };
    let mut present = vec![is("boolean"), is("number")];
    if !marker_risk {
        present.push(Predicate::from(Guard::MatchesPattern {
            path: path.clone(),
            pattern: r"^[0-9A-Za-z_./][\x20-\x7e]*$".to_owned(),
            templated: false,
        }));
    }
    drop_each_member_predicate(Predicate::Or(present))
}

/// Where `toYaml` certainly prints content: only a string can print nothing but a removed marker.
fn yaml_non_whitespace(value: &super::Value, depth: usize) -> Predicate {
    if depth >= 64 {
        return Predicate::False;
    }
    if let ValueNode::Select { decision, yes, no } = value.node.as_ref() {
        return select_non_whitespace(
            decision,
            yaml_non_whitespace(yes, depth + 1),
            yaml_non_whitespace(no, depth + 1),
        );
    }
    if let Some(path) = value.identity() {
        return drop_each_member_predicate(
            Predicate::from(Guard::TypeIs {
                path: path.clone(),
                schema_type: "string".to_owned(),
            })
            .negated(),
        );
    }
    decided(matches!(
        value.node.as_ref(),
        ValueNode::Leaf(Leaf {
            datum: Datum::Map { target: _, view: _ } | Datum::Sequence(_) | Datum::Strings(_),
            origin: _,
        })
    ))
}

/// Proves that `value` renders at least one byte and its very first byte is not in `forbidden`.
/// When `forbidden` contains `b" \t\r\n<>"` and no preceding part can supply `'<'`, byte 0 can
/// neither be whitespace nor be removed by `<no value>` stripping.
fn value_first_byte_excludes(value: &super::Value, forbidden: &[u8], depth: usize) -> Predicate {
    use super::ScalarType;
    use super::relationship::{TextTransform, ValueOperation};
    use super::scalar_value::ScalarContent;

    if depth >= 64 {
        return Predicate::False;
    }
    let (datum, origin) = match value.node.as_ref() {
        ValueNode::Select { decision, yes, no } => {
            return select_non_whitespace(
                decision,
                value_first_byte_excludes(yes, forbidden, depth + 1),
                value_first_byte_excludes(no, forbidden, depth + 1),
            );
        }
        ValueNode::Leaf(Leaf { datum, origin }) => (datum, origin),
    };
    match datum {
        Datum::Scalar {
            go_type: ScalarType::String,
            content: Some(ScalarContent::Literal(helm_schema_core::GuardValue::String(text))),
        } => {
            if text
                .as_bytes()
                .first()
                .is_some_and(|byte| !forbidden.contains(byte))
            {
                Predicate::True
            } else {
                Predicate::False
            }
        }
        Datum::Scalar {
            go_type: ScalarType::String,
            content:
                Some(ScalarContent::StringDomain {
                    pattern,
                    min_bytes,
                    max_bytes: _,
                }),
        } if *min_bytes > 0 => {
            if super::text_actions::hir_first_char_excludes(pattern, forbidden) {
                Predicate::True
            } else {
                Predicate::False
            }
        }
        Datum::Scalar {
            go_type: ScalarType::String,
            content: _,
        } => match origin
            .derivation
            .as_deref()
            .map(|d| (&d.operation, &d.source))
        {
            Some((ValueOperation::Text(TextTransform::Truncate(len)), source)) if *len > 0 => {
                value_first_byte_excludes(&source.value, forbidden, depth + 1)
            }
            Some((ValueOperation::Text(TextTransform::TrimSuffix(suffix)), source)) => {
                if let Some(&first) = suffix.as_bytes().first() {
                    let mut extended = forbidden.to_vec();
                    if !extended.contains(&first) {
                        extended.push(first);
                    }
                    value_first_byte_excludes(&source.value, &extended, depth + 1)
                } else {
                    value_first_byte_excludes(&source.value, forbidden, depth + 1)
                }
            }
            Some((
                ValueOperation::Copy
                | ValueOperation::Format(TextFormat::Value | TextFormat::String),
                source,
            )) => value_first_byte_excludes(&source.value, forbidden, depth + 1),
            _ => Predicate::False,
        },
        Datum::Text(text) => text_term_first_byte_excludes(text.term(), forbidden, depth + 1),
        Datum::Scalar {
            go_type: _,
            content: _,
        }
        | Datum::Map { target: _, view: _ }
        | Datum::Sequence(_)
        | Datum::Strings(_)
        | Datum::Slot {
            backing: _,
            index: _,
        }
        | Datum::Unknown(_) => Predicate::False,
    }
}

fn text_term_first_byte_excludes(
    term: &super::text::TextTerm,
    forbidden: &[u8],
    depth: usize,
) -> Predicate {
    use super::text::TextTerm;

    if depth >= 64 {
        return Predicate::False;
    }
    match term {
        TextTerm::Resolved {
            term: _,
            literal: helm_schema_core::GuardValue::String(literal),
        } => {
            if literal
                .as_bytes()
                .first()
                .is_some_and(|byte| !forbidden.contains(byte))
            {
                Predicate::True
            } else {
                Predicate::False
            }
        }
        TextTerm::Resolved { term, literal: _ } => {
            text_term_first_byte_excludes(term, forbidden, depth + 1)
        }
        TextTerm::Encoded {
            value: _,
            alphabet: crate::function_semantics::OutputAlphabet::Hexadecimal,
        } => {
            if b"0123456789abcdef"
                .iter()
                .all(|byte| !forbidden.contains(byte))
            {
                Predicate::True
            } else {
                Predicate::False
            }
        }
        TextTerm::Encoded {
            value: _,
            alphabet: crate::function_semantics::OutputAlphabet::Decimal,
        } => {
            if b"0123456789".iter().all(|byte| !forbidden.contains(byte)) {
                Predicate::True
            } else {
                Predicate::False
            }
        }
        TextTerm::Capture {
            graph,
            strip_marker: _,
        } => buffer_first_byte_excludes(graph, forbidden, depth + 1),
        TextTerm::Tpl { source: _, result } => {
            value_first_byte_excludes(&result.value, forbidden, depth + 1)
        }
        TextTerm::Encoded {
            value: _,
            alphabet: crate::function_semantics::OutputAlphabet::Base64,
        }
        | TextTerm::Quote { value: _ }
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
        | TextTerm::Indent {
            value: _,
            width: _,
            newline: _,
        } => Predicate::False,
    }
}

fn buffer_first_byte_excludes(graph: &TextBuffer, forbidden: &[u8], depth: usize) -> Predicate {
    if depth >= 64 {
        return Predicate::False;
    }
    for node in &graph.parts {
        match node.content() {
            TextPart::Bytes(bytes) if bytes.is_empty() => {}
            TextPart::Bytes(bytes) => {
                return if bytes
                    .as_bytes()
                    .first()
                    .is_some_and(|byte| !forbidden.contains(byte))
                {
                    Predicate::True
                } else {
                    Predicate::False
                };
            }
            TextPart::Frozen(frozen) => {
                return value_first_byte_excludes(&frozen.value, forbidden, depth + 1);
            }
            TextPart::Select { decision, yes, no } => {
                return select_non_whitespace(
                    decision,
                    buffer_first_byte_excludes(yes, forbidden, depth + 1),
                    buffer_first_byte_excludes(no, forbidden, depth + 1),
                );
            }
            TextPart::Repeat(_) | TextPart::Unknown(_) => return Predicate::False,
        }
    }
    Predicate::False
}

fn text_term_non_whitespace(
    term: &super::text::TextTerm,
    marker_risk: bool,
    depth: usize,
) -> Predicate {
    use super::text::TextTerm;

    if depth >= 64 {
        return Predicate::False;
    }
    match term {
        TextTerm::Resolved {
            term: _,
            literal: helm_schema_core::GuardValue::String(text),
        } => {
            let ok = if marker_risk {
                has_unstrippable_non_whitespace(text)
            } else {
                has_non_whitespace_after_marker(text)
            };
            if ok {
                Predicate::True
            } else {
                Predicate::False
            }
        }
        TextTerm::Resolved { term, literal: _ } => {
            text_term_non_whitespace(term, marker_risk, depth + 1)
        }
        TextTerm::Encoded {
            value: _,
            alphabet:
                crate::function_semantics::OutputAlphabet::Hexadecimal
                | crate::function_semantics::OutputAlphabet::Decimal,
        } => Predicate::True,
        TextTerm::Quote { value } => {
            if super::text::quote_nil_condition(value) == Some(Predicate::False) {
                Predicate::True
            } else {
                Predicate::False
            }
        }
        TextTerm::Indent {
            value,
            width: _,
            newline: _,
        } => value_non_whitespace(&value.value, marker_risk, depth + 1),
        TextTerm::Capture {
            graph,
            strip_marker: _,
        } => buffer_non_whitespace(graph, marker_risk, depth + 1),
        TextTerm::Tpl { source: _, result } => {
            value_non_whitespace(&result.value, marker_risk, depth + 1)
        }
        TextTerm::Encoded {
            value: _,
            alphabet: crate::function_semantics::OutputAlphabet::Base64,
        }
        | TextTerm::Json {
            value: _,
            pretty: _,
            escape_html: _,
            literal: _,
        } => Predicate::False,
        TextTerm::Yaml { value, pretty: _ } => yaml_non_whitespace(&value.value, depth + 1),
    }
}

fn structural_peers(
    owned: &YamlOwnership,
    index: usize,
) -> impl Iterator<Item = (usize, Span)> + '_ {
    let parent = owned.nodes.get(index).map(|node| node.parent);
    owned
        .nodes
        .iter()
        .enumerate()
        .filter(move |(other, sibling)| *other != index && Some(sibling.parent) == parent)
        .filter_map(|(other, sibling)| {
            let span = match sibling.kind {
                YamlNodeKind::Pair => {
                    owned
                        .nodes
                        .iter()
                        .find(|key| key.parent == Some(other) && key.key)?
                        .span
                }
                YamlNodeKind::Item => Span::new(sibling.span.start, sibling.span.start + 1),
                _ => return None,
            };
            let text = owned.skeleton.text.get(span.start..span.end)?;
            (!text.contains('<')
                && !segments_in(&owned.skeleton, span).any(|segment| segment.placeholder))
            .then_some((other, span))
        })
}

fn scalar_conflict(
    owned: &YamlOwnership,
    item: usize,
    selections: &[SelectedSpan],
) -> Option<Predicate> {
    let span = owned.nodes.get(item)?.span;
    let text = owned.skeleton.text.get(span.start..span.end)?;
    let mut state = LexicalState::Plain;
    for (offset, character) in text.char_indices() {
        if helm_schema_syntax::is_yaml_line_break(character) {
            return None;
        }
        state = state.step(character)?;
        if state == LexicalState::BlockInvalid {
            let prefix = Span::new(span.start, span.start + offset + character.len_utf8());
            if has_placeholder_start(&owned.skeleton, prefix)
                || segments_in(&owned.skeleton, prefix).any(|segment| segment.placeholder)
            {
                return None;
            }
            return Some(Predicate::all(
                selections
                    .iter()
                    .filter(|selection| {
                        selection.local
                            && selection.range.start < prefix.end
                            && prefix.start < selection.range.end
                    })
                    .map(|selection| selection.condition.clone())
                    .collect(),
            ));
        }
    }
    None
}

fn serialization_conflicts(
    owned: &YamlOwnership,
    site: &SerializationSite,
    terms: &[NodeRef],
    selections: &[SelectedSpan],
) -> (Predicate, Predicate) {
    let sequence_continuation = Predicate::Or(
        sequence_hosts(
            owned,
            site.node,
            terms,
            selections,
            SequenceHostMode::Possible,
        )
        .into_iter()
        .map(|(_, condition)| condition)
        .collect(),
    );
    let scalar_conflicts = if site.position.sequence {
        Predicate::Or(
            structural_peers(owned, site.node)
                .filter_map(|(other, span)| {
                    if other < site.node {
                        Some(selection_guard(selections, span))
                    } else {
                        scalar_conflict(owned, other, selections)
                    }
                })
                .collect(),
        )
    } else {
        Predicate::False
    };
    (sequence_continuation, scalar_conflicts)
}

fn untemplated_site_for_transfer(
    owned: &YamlOwnership,
    site: &SerializationSite,
    node: &helm_schema_syntax::YamlNode,
    indentation: usize,
    flow_node: bool,
    is_manifest: bool,
    sequence_continuation: &Predicate,
) -> Option<(UntemplatedSite, Predicate)> {
    if !site.member_splice && (flow_node || site.block_node && !site.position.inline) {
        return untemplated_site_bounds(owned, site.range.start, node, indentation, flow_node).map(
            |(starts_line, required)| {
                (
                    UntemplatedSite {
                        flow_node,
                        starts_line,
                        required,
                        exact_column: None,
                        indentation,
                    },
                    Predicate::True,
                )
            },
        );
    }
    if is_manifest
        && site.member_splice
        && !site.position.sequence
        && site.block_node
        && !site.position.inline
        && node.kind == YamlNodeKind::Pair
    {
        return untemplated_mapping_splice_bounds(owned, site.range.start, node, indentation).map(
            |(starts_line, required, site_column, has_parent_entry)| {
                let extra_guard = if has_parent_entry {
                    sequence_continuation.negated()
                } else {
                    Predicate::all(vec![site.peers.clone(), sequence_continuation.negated()])
                };
                (
                    UntemplatedSite {
                        flow_node: false,
                        starts_line,
                        required,
                        exact_column: Some(site_column),
                        indentation,
                    },
                    extra_guard,
                )
            },
        );
    }
    None
}

#[tracing::instrument(skip_all)]
fn serialization_transfer(
    owned: &YamlOwnership,
    site: &SerializationSite,
    terms: &[NodeRef],
    context: SerializationSiteContext<'_>,
    lexical: &mut LexicalTransfers,
) -> Option<SerializationTransfer> {
    let SerializationSiteContext {
        zero_width_guards: _,
        selections,
        memo,
        is_manifest,
    } = context;
    let node = owned.nodes.get(site.node)?;
    let term = PlacedTerm {
        range: site.range,
        placeholder: true,
        node: terms.get(site.piece)?,
    };
    let alternatives = term.frozen_alternatives()?;
    let (sequence_continuation, scalar_conflicts) =
        serialization_conflicts(owned, site, terms, selections);
    let flow_node = term
        .node
        .serializer
        .is_some_and(|spelling| spelling.flow_node);
    let untemplated = untemplated_site_for_transfer(
        owned,
        site,
        node,
        term.node.indentation,
        flow_node,
        is_manifest,
        &sequence_continuation,
    );
    let mut query =
        super::relationship::RelationshipQuery::new(lexical.input_objects, memo, lexical.remaining);
    // Constant arms resolve under their own bound, so their work never widens other facts.
    let mut arms = super::work::WorkBudget::new(CONSTANT_ARM_WORK);
    let mut judged = Judged::default();
    for (guard, value) in alternatives {
        for payload in query
            .value(value, &[])
            .known
            .into_iter()
            .filter_map(|arm| arm.destination().ok())
        {
            if payload.capture.is_some()
                || !payload.output_path.is_empty()
                || payload.kind != crate::ValueKind::YamlSerialized
            {
                continue;
            }
            let coverage = Predicate::all(vec![guard.clone(), payload.condition.clone()]);
            site.judge_arm(
                &payload,
                coverage,
                &sequence_continuation,
                &scalar_conflicts,
                &mut judged,
            );
        }
        // Payload facts prove lexical preservation; aborts require the completed output
        // stream, judged before its chunks are split and their syntax is recovered.
        judge_constant_arms(site, value, &guard, flow_node, &mut arms, &mut judged);
        if let Some((untemplated_site, extra_guard)) = &untemplated
            && *extra_guard != Predicate::False
        {
            let preserved = untemplated_serializer_preservation(
                value,
                *untemplated_site,
                &mut UntemplatedQuery {
                    inputs: lexical.input_objects,
                    memo,
                    remaining: &mut lexical.remaining,
                },
                0,
            );
            if preserved != Predicate::False {
                judged.preserved.push(Predicate::all(vec![
                    guard.clone(),
                    extra_guard.clone(),
                    preserved,
                ]));
            }
        }
    }
    lexical.remaining = lexical.remaining.saturating_sub(query.work());
    let Judged {
        preserved,
        invalid,
        merged: _,
    } = judged;
    if preserved.is_empty() {
        return None;
    }
    Some(SerializationTransfer {
        span: Span::new(node.span.start, site.range.end),
        preserved: memo.normalize(Predicate::Or(preserved)),
        invalid: memo.normalize(Predicate::Or(invalid)),
    })
}

fn judge_constant_arms(
    site: &SerializationSite,
    value: &FrozenValue,
    guard: &Predicate,
    flow_node: bool,
    arms: &mut super::work::WorkBudget,
    judged: &mut Judged,
) {
    for (arm, text) in exact_arms(value, arms) {
        if text.contains(REMOVED_MARKER)
            || text.contains('\r')
            || text
                .chars()
                .any(helm_schema_core::ValuePattern::is_contained_forbidden_char)
            || (!flow_node && text_has_explicit_block_scalar_header(&text))
        {
            continue;
        }
        let Some(value) = helm_schema_syntax::decoded_yaml_value(&text) else {
            continue;
        };
        let coverage = Predicate::all(vec![guard.clone(), arm]);
        judged.preserved.push(Predicate::all(vec![
            coverage,
            site.preservation(&ConstantArm { value, flow_node }).must,
        ]));
    }
}

fn indented_spelling(bytes: &str, indentation: usize) -> Cow<'_, str> {
    if indentation == 0 {
        Cow::Borrowed(bytes)
    } else {
        Cow::Owned(bytes.replace('\n', &format!("\n{}", " ".repeat(indentation))))
    }
}

/// A constant arm proves an abort only when it completes the entire output stream.
/// Other holes and merged local alternatives can change chunk boundaries or replace fields.
fn constant_arm_failure(
    skeleton: &Skeleton,
    terms: &[NodeRef],
    selections: &[SelectedSpan],
) -> Predicate {
    if selections.iter().any(|selection| selection.local) {
        return Predicate::False;
    }
    let mut holes = skeleton
        .segments
        .iter()
        .filter(|segment| segment.placeholder);
    let Some(segment) = holes.next() else {
        return Predicate::False;
    };
    if holes.next().is_some() {
        return Predicate::False;
    }
    let Some(node) = terms
        .get(segment.piece)
        .filter(|node| node.serializer.is_some())
    else {
        return Predicate::False;
    };
    let term = PlacedTerm {
        range: segment.range,
        placeholder: true,
        node,
    };
    let Some(alternatives) = term.frozen_alternatives() else {
        return Predicate::False;
    };
    let Some(prefix) = skeleton.text.get(..segment.range.start) else {
        return Predicate::False;
    };
    let Some(suffix) = skeleton.text.get(segment.range.end..) else {
        return Predicate::False;
    };
    let Ok(splitter) = &*SPLITTER else {
        return Predicate::False;
    };
    let mut budget = super::work::WorkBudget::new(CONSTANT_ARM_WORK);
    let mut failures = Vec::new();
    for (guard, value) in alternatives {
        for (arm, text) in exact_arms(value, &mut budget) {
            let mut completed = prefix.to_owned();
            completed.push_str(&indented_spelling(&text, node.indentation));
            completed.push_str(suffix);
            let rendered = completed.replace(REMOVED_MARKER, "");
            if splitter
                .split(rendered.trim_start_matches(char::is_whitespace))
                .map(|chunk| chunk.trim_start_matches(char::is_whitespace))
                .any(|chunk| {
                    !chunk.is_empty()
                        && helm_schema_syntax::manifest_chunk_rejection(chunk) == Some(true)
                })
            {
                failures.push(Predicate::all(vec![guard.clone(), arm]));
            }
        }
    }
    Predicate::Or(failures)
}

/// Where a site's payload arms keep the lexical state, and where they break the document.
#[derive(Default)]
struct Judged {
    preserved: Vec<Predicate>,
    invalid: Vec<Predicate>,
    /// The merged maps already judged, with their coverage.
    merged: Vec<(*const super::merged::MergedMember, Predicate)>,
}

impl SerializationSite {
    /// Judges one relationship arm. Every layer arm of one merge answers for the same merged map,
    /// which is judged once as a whole.
    fn judge_arm(
        &self,
        payload: &super::use_policy::RelationshipUse<'_>,
        coverage: Predicate,
        sequence_continuation: &Predicate,
        scalar_conflicts: &Predicate,
        judged: &mut Judged,
    ) {
        let Some(merged) = &payload.merged else {
            self.judge(
                payload,
                coverage,
                !payload.omitted_members.is_empty(),
                sequence_continuation,
                scalar_conflicts,
                judged,
            );
            return;
        };
        let key = (Rc::as_ptr(merged), coverage);
        if judged.merged.contains(&key) {
            return;
        }
        let coverage = key.1.clone();
        judged.merged.push(key);
        self.judge(
            &MergedPayload {
                merged,
                arm: payload,
            },
            coverage,
            false,
            sequence_continuation,
            scalar_conflicts,
            judged,
        );
    }

    /// Judges one payload arm placed under `coverage`. Both the preserved and the invalid claim
    /// are acted on, so each takes its lower bound.
    fn judge(
        &self,
        payload: &impl PayloadFacts,
        coverage: Predicate,
        omitted_members: bool,
        sequence_continuation: &Predicate,
        scalar_conflicts: &Predicate,
        judged: &mut Judged,
    ) {
        let unchanged = payload.unchanged();
        let boundary = self.preservation(payload);
        judged
            .preserved
            .push(Predicate::all(vec![coverage.clone(), boundary.must]));
        if omitted_members {
            return;
        }
        // A block sequence may start at the column of its key, where this mapping spelling starts
        // a sibling key.
        let hosted = if payload.flow_node() {
            Bounds::decided(false)
        } else {
            Bounds::all(vec![
                Bounds::exact(sequence_continuation.clone()),
                payload.type_is("array"),
                payload.truthy(),
            ])
        };
        let bad_node = if self.position.decoding.is_some()
            || !payload.flow_node() && (self.position.inline || self.position.flow.is_some())
        {
            self.position.invalid(payload, hosted.clone())
        } else {
            Bounds::decided(false)
        };
        judged.invalid.push(Predicate::all(vec![
            coverage.clone(),
            Bounds::all(vec![unchanged.clone(), bad_node]).must,
        ]));
        if self.member_splice {
            let incompatible_peers = if self.position.sequence {
                // A following item can fold into a scalar until its bytes force a YAML error.
                Bounds::any(vec![
                    Bounds::exact(scalar_conflicts.clone()),
                    Bounds::all(vec![Bounds::exact(self.peers.clone()), !payload.scalar()]),
                ])
            } else {
                Bounds::exact(self.peers.clone())
            };
            judged.invalid.push(Predicate::all(vec![
                coverage,
                Bounds::all(vec![
                    unchanged,
                    incompatible_peers,
                    if payload.flow_node() {
                        Bounds::decided(true)
                    } else {
                        !Bounds::any(vec![self.structural(payload), hosted])
                    },
                ])
                .must,
            ]));
        }
    }

    fn structural(&self, payload: &impl PayloadFacts) -> Bounds {
        Bounds::all(vec![
            payload.type_is(if self.position.sequence {
                "array"
            } else {
                "object"
            }),
            if self.position.sequence {
                payload.truthy()
            } else {
                payload.min_members(1)
            },
        ])
    }

    fn preservation(&self, payload: &impl PayloadFacts) -> Bounds {
        let unchanged = payload.unchanged();
        let structural = self.structural(payload);
        let whole = if payload.flow_node() || self.block_node && !self.position.inline {
            // Later siblings stay where the skeleton has them only where the payload's text
            // stays inside its block.
            unchanged.clone()
        } else {
            Bounds::all(vec![payload.scalar(), payload.flow_stable()])
        };
        if self.member_splice {
            Bounds::any(vec![
                Bounds::all(vec![Bounds::exact(self.peers.negated()), whole]),
                Bounds::all(vec![
                    Bounds::exact(self.peers.clone()),
                    structural,
                    unchanged,
                ]),
            ])
        } else {
            whole
        }
    }
}

fn mapping_path(owned: &YamlOwnership, mut index: usize) -> Option<Vec<String>> {
    let mut path = Vec::new();
    let mut remaining = 128_usize;
    while let Some(node) = owned.nodes.get(index) {
        remaining = remaining.checked_sub(1)?;
        if matches!(node.kind, YamlNodeKind::Pair | YamlNodeKind::FlowPair) {
            let key = owned
                .nodes
                .iter()
                .find(|key| key.parent == Some(index) && key.key)?;
            if owned.skeleton.segments.iter().any(|segment| {
                segment.placeholder
                    && segment.range.start < key.span.end
                    && key.span.start < segment.range.end
            }) {
                return None;
            }
            let text = owned.skeleton.text.get(key.span.start..key.span.end)?;
            path.push(helm_schema_syntax::parse_yaml_key(&format!("{text}:"))?);
        }
        if matches!(node.kind, YamlNodeKind::Item) {
            path.push("[*]".to_owned());
        }
        let Some(parent) = node.parent else {
            break;
        };
        index = parent;
    }
    path.reverse();
    Some(path)
}

impl super::DocumentExecution {
    #[tracing::instrument(skip_all)]
    pub(crate) fn place_capture(
        &self,
        graph: &Rc<TextBuffer>,
        condition: &Predicate,
        remaining: &mut usize,
    ) -> Option<OutputPlacement> {
        let exit = self.exits.first()?;
        if *remaining == 0 {
            return None;
        }
        let placement = OutputPlacement::bounded(
            PlacementSource {
                graph,
                condition,
                decision_scope: exit.state.heap.arena.decision_scope.get(),
            },
            &exit.state.heap.arena.predicate_memo,
            FileOutput::Manifest,
            &mut SyntaxContexts::default(),
            &exit.state.heap.arena.input_paths.borrow(),
            &exit.state.heap.arena.input_objects.borrow(),
            remaining,
        );
        if *remaining == 0 {
            let _bound = tracing::debug_span!(
                target: "helm_schema_ir::counters", "capture_placement_bound"
            )
            .entered();
        }
        Some(placement)
    }
}

pub(super) struct DecodeLayout<'a> {
    pub(super) condition: &'a Predicate,
    pub(super) invalid: Predicate,
    pub(super) local_unknown: &'a Predicate,
    pub(super) source_mapped: bool,
    pub(super) documents: Vec<PlacedDocument<'a>>,
}

impl<'a> PlacedTerm<'a> {
    pub(super) fn emitted_node(&self) -> Option<&'a OutputNode> {
        self.node.node()
    }
}

impl<'a> PlacedDocument<'a> {
    pub(super) fn node_text(&self, node: NodeIx) -> Option<&'a str> {
        let span = self.span(node)?;
        self.ownership.skeleton.text.get(span.start..span.end)
    }

    pub(super) fn node_column(&self, node: NodeIx) -> Option<usize> {
        let span = self.span(node)?;
        let prefix = self.ownership.skeleton.text.get(..span.start)?;
        Some(prefix.rsplit('\n').next().map_or(0, str::len))
    }

    pub(super) fn has_trailing_content(&self) -> bool {
        self.document.trailing_content
    }

    pub(super) fn has_local_uncertainty(&self) -> bool {
        !self.document.selections.is_empty() || !self.document.local_unknowns.is_empty()
    }
}

impl OutputPlacement {
    pub(super) fn for_decode(
        graph: &Rc<TextBuffer>,
        condition: &Predicate,
        state: &super::State,
        remaining: &mut usize,
    ) -> Self {
        Self::bounded(
            PlacementSource {
                graph,
                condition,
                decision_scope: state.heap.arena.decision_scope.get(),
            },
            &state.heap.arena.predicate_memo,
            FileOutput::YamlDocument,
            &mut SyntaxContexts::default(),
            &state.heap.arena.input_paths.borrow(),
            &state.heap.arena.input_objects.borrow(),
            remaining,
        )
    }

    pub(super) fn decode_layouts(&self) -> Vec<DecodeLayout<'_>> {
        self.layouts
            .iter()
            .map(|layout| DecodeLayout {
                condition: &layout.condition,
                invalid: if layout.invalid.is_empty() {
                    Predicate::False
                } else {
                    Predicate::Or(
                        layout
                            .invalid
                            .iter()
                            .map(|term| term.condition.clone())
                            .collect(),
                    )
                },
                local_unknown: &layout.local_unknown,
                source_mapped: layout.source_mapped,
                documents: layout
                    .documents
                    .iter()
                    .map(|document| PlacedDocument {
                        condition: document.condition.clone(),
                        validity: document.validity.as_ref(),
                        ownership: &document.ownership,
                        layout,
                        document,
                    })
                    .collect(),
            })
            .collect()
    }

    pub(super) fn unknown_predicate(&self) -> &Predicate {
        &self.unknown
    }
}

/// Where an untemplated serializer site sits: in a flow node, at a line start, how deep a
/// block payload must stay to remain the site's value, and (for a manifest mapping member splice)
/// the exact column its entries must start at.
#[derive(Clone, Copy)]
struct UntemplatedSite {
    flow_node: bool,
    starts_line: bool,
    required: usize,
    exact_column: Option<usize>,
    indentation: usize,
}

/// What an untemplated site's judgement asks of the analysis: input objects, predicate
/// normalization, and the site's work allowance.
struct UntemplatedQuery<'q> {
    inputs: &'q BTreeMap<helm_schema_core::ValuesPath, super::InputBacking>,
    memo: &'q PredicateMemo,
    remaining: &'q mut usize,
}

fn untemplated_serializer_preservation(
    value: &FrozenValue,
    site: UntemplatedSite,
    query: &mut UntemplatedQuery<'_>,
    depth: usize,
) -> Predicate {
    if depth >= 16 {
        return Predicate::False;
    }
    let Some(next) = query.remaining.checked_sub(1) else {
        return Predicate::False;
    };
    *query.remaining = next;
    match value.value.node.as_ref() {
        ValueNode::Select {
            decision: _,
            yes: _,
            no: _,
        } if let Some(text) = super::text::shared_capture_serialization(&value.value) => {
            untemplated_serializer_term_preservation(text.term(), site, query, depth + 1)
        }
        ValueNode::Select { decision, yes, no } => {
            let yes_val = FrozenValue::at(Rc::clone(&value.heap), yes.clone());
            let no_val = FrozenValue::at(Rc::clone(&value.heap), no.clone());
            let yes_guard = untemplated_serializer_preservation(&yes_val, site, query, depth + 1);
            let no_guard = untemplated_serializer_preservation(&no_val, site, query, depth + 1);
            query
                .memo
                .normalize(combine_select_guards(decision, yes_guard, no_guard))
        }
        ValueNode::Leaf(Leaf {
            datum: Datum::Text(text),
            origin: _,
        }) => untemplated_serializer_term_preservation(text.term(), site, query, depth + 1),
        ValueNode::Leaf(_) => {
            let Some(helm_schema_core::GuardValue::String(text)) = value.value.constant() else {
                return Predicate::False;
            };
            let UntemplatedSite {
                flow_node,
                starts_line,
                required,
                exact_column,
                indentation,
            } = site;
            if text.contains('\r')
                || (!flow_node && text_has_explicit_block_scalar_header(text))
                || !helm_schema_core::ValuePattern::is_contained_string(text)
            {
                return Predicate::False;
            }
            let Some(decoded) = helm_schema_syntax::decoded_yaml_value(text) else {
                return Predicate::False;
            };
            if flow_node {
                if text.contains('\n') {
                    Predicate::False
                } else {
                    Predicate::True
                }
            } else if !starts_line && text.contains('\n') {
                Predicate::False
            } else if let Some(column) = exact_column {
                let mut non_empty = text.lines().filter(|line| !line.trim().is_empty());
                if let Some(first) = non_empty.next() {
                    let first_ok = indentation
                        .saturating_add(first.bytes().take_while(|byte| *byte == b' ').count())
                        == column;
                    let rest_ok = non_empty.all(|line| {
                        indentation
                            .saturating_add(line.bytes().take_while(|byte| *byte == b' ').count())
                            >= column
                    });
                    let mapping = decoded.as_object().is_some_and(|map| !map.is_empty());
                    decided(starts_line && first_ok && rest_ok && mapping)
                } else {
                    decided(starts_line && text.bytes().all(|byte| matches!(byte, b' ' | b'\n')))
                }
            } else if required == 0
                || text
                    .lines()
                    .filter(|line| !line.trim().is_empty())
                    .all(|line| line.bytes().take_while(|byte| *byte == b' ').count() >= required)
            {
                Predicate::True
            } else {
                Predicate::False
            }
        }
    }
}

fn untemplated_site_bounds(
    owned: &YamlOwnership,
    site_start: usize,
    node: &helm_schema_syntax::YamlNode,
    indentation: usize,
    flow_node: bool,
) -> Option<(bool, usize)> {
    let starts_line = owned
        .skeleton
        .text
        .get(..site_start)
        .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('\n'));
    let required = if flow_node {
        0
    } else {
        node.parent
            .and_then(|parent| owned.nodes.get(parent))
            .filter(|parent| matches!(parent.kind, YamlNodeKind::Pair | YamlNodeKind::Item))
            .and_then(|parent| owned.skeleton.text.get(..parent.span.start))
            .map(|prefix| {
                prefix
                    .rsplit('\n')
                    .next()
                    .map_or(0, str::len)
                    .saturating_add(1)
                    .saturating_sub(indentation)
            })?
    };
    Some((starts_line, required))
}

fn untemplated_mapping_splice_bounds(
    owned: &YamlOwnership,
    site_start: usize,
    node: &helm_schema_syntax::YamlNode,
    indentation: usize,
) -> Option<(bool, usize, usize, bool)> {
    let starts_line = owned
        .skeleton
        .text
        .get(..site_start)
        .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('\n'));
    let site_column = owned
        .skeleton
        .text
        .get(..node.span.start)?
        .rsplit('\n')
        .next()
        .map_or(0, str::len);
    let mapping = node.parent.and_then(|parent| owned.nodes.get(parent))?;
    if mapping.kind != YamlNodeKind::Mapping {
        return None;
    }
    let parent_entry = mapping
        .parent
        .and_then(|parent| owned.nodes.get(parent))
        .filter(|parent| matches!(parent.kind, YamlNodeKind::Pair | YamlNodeKind::Item));
    if let Some(parent) = parent_entry {
        let parent_col = owned
            .skeleton
            .text
            .get(..parent.span.start)?
            .rsplit('\n')
            .next()
            .map_or(0, str::len);
        if site_column <= parent_col {
            return None;
        }
    }
    let required = site_column.saturating_sub(indentation);
    Some((starts_line, required, site_column, parent_entry.is_some()))
}

fn untemplated_serializer_term_preservation(
    term: &super::text::TextTerm,
    site: UntemplatedSite,
    query: &mut UntemplatedQuery<'_>,
    depth: usize,
) -> Predicate {
    use super::text::TextTerm;
    if depth >= 16 {
        return Predicate::False;
    }
    let UntemplatedSite {
        flow_node,
        starts_line,
        required,
        exact_column,
        indentation,
    } = site;
    match term {
        // `toYaml` keeps a block payload inside its block only where the value is contained.
        TextTerm::Yaml {
            value,
            pretty: false,
        } if flow_node
            || (starts_line
                && required == 0
                && exact_column.is_none_or(|column| indentation == column)) =>
        {
            super::text_actions::serialized_contained(
                value,
                query.inputs,
                query.memo,
                query.remaining,
            )
        }
        TextTerm::Json {
            value,
            pretty: false,
            escape_html: _,
            literal: _,
        } if flow_node || (required == 0 && exact_column.is_none()) => {
            super::text_actions::serialized_contained(
                value,
                query.inputs,
                query.memo,
                query.remaining,
            )
        }
        TextTerm::Resolved { term, literal: _ } => {
            untemplated_serializer_term_preservation(term, site, query, depth + 1)
        }
        TextTerm::Indent {
            value,
            width,
            newline,
        } if !flow_node || (!*newline && *width == 0) => untemplated_serializer_preservation(
            value,
            UntemplatedSite {
                flow_node,
                starts_line: starts_line || *newline,
                required: required.saturating_sub(*width),
                exact_column,
                indentation: indentation.saturating_add(*width),
            },
            query,
            depth + 1,
        ),
        TextTerm::Capture {
            graph,
            strip_marker: _,
        } => untemplated_serializer_buffer_preservation(graph, site, query, depth + 1),
        TextTerm::Tpl { source, result } => {
            untemplated_tpl_preservation(source, result, site, query, depth)
        }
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
        | TextTerm::Indent {
            value: _,
            width: _,
            newline: _,
        }
        | TextTerm::Encoded {
            value: _,
            alphabet: _,
        }
        | TextTerm::Quote { value: _ } => Predicate::False,
    }
}

fn untemplated_tpl_preservation(
    source: &FrozenValue,
    result: &FrozenValue,
    site: UntemplatedSite,
    query: &mut UntemplatedQuery<'_>,
    depth: usize,
) -> Predicate {
    let from_result = untemplated_serializer_preservation(result, site, query, depth + 1);
    let action_free =
        super::text_actions::action_free(source, query.inputs, query.memo, query.remaining);
    let from_source = if action_free == Predicate::False {
        Predicate::False
    } else {
        let contained = untemplated_serializer_preservation(source, site, query, depth + 1);
        Predicate::all(vec![action_free, contained])
    };
    query
        .memo
        .normalize(Predicate::Or(vec![from_result, from_source]))
}

fn untemplated_serializer_buffer_preservation(
    graph: &TextBuffer,
    site: UntemplatedSite,
    query: &mut UntemplatedQuery<'_>,
    depth: usize,
) -> Predicate {
    if depth >= 16 {
        return Predicate::False;
    }
    let Some(next) = query.remaining.checked_sub(1) else {
        return Predicate::False;
    };
    *query.remaining = next;
    let orig_starts_line = site.starts_line;
    let mut starts_line = site.starts_line;
    let mut has_tab = false;
    let mut single: Option<&TextPart> = None;
    for part in &graph.parts {
        match part.content() {
            TextPart::Bytes(bytes)
                if bytes
                    .bytes()
                    .all(|byte| matches!(byte, b' ' | b'\t' | b'\n')) =>
            {
                has_tab |= bytes.as_bytes().contains(&b'\t');
                if single.is_none() {
                    if bytes.ends_with('\n') {
                        starts_line = true;
                    } else if !bytes.is_empty() {
                        starts_line = false;
                    }
                }
            }
            content @ (TextPart::Frozen(_) | TextPart::Select { .. }) if single.is_none() => {
                single = Some(content);
            }
            TextPart::Bytes(_)
            | TextPart::Frozen(_)
            | TextPart::Unknown(_)
            | TextPart::Select {
                decision: _,
                yes: _,
                no: _,
            }
            | TextPart::Repeat(_) => return Predicate::False,
        }
    }
    if has_tab {
        return Predicate::False;
    }
    let site = UntemplatedSite {
        starts_line,
        ..site
    };
    match single {
        None => decided(!site.flow_node && (site.exact_column.is_none() || orig_starts_line)),
        Some(TextPart::Frozen(inner)) => {
            untemplated_serializer_preservation(inner, site, query, depth + 1)
        }
        Some(TextPart::Select { decision, yes, no }) => {
            let yes_guard = untemplated_serializer_buffer_preservation(yes, site, query, depth + 1);
            let no_guard = untemplated_serializer_buffer_preservation(no, site, query, depth + 1);
            query
                .memo
                .normalize(combine_select_guards(decision, yes_guard, no_guard))
        }
        _ => Predicate::False,
    }
}

fn line_has_explicit_block_scalar_header(line: &str) -> bool {
    let bytes = line.as_bytes();
    let mut end = bytes.len();
    for (idx, &byte) in bytes.iter().enumerate() {
        if byte == b'#' && (idx == 0 || matches!(bytes.get(idx - 1), Some(b' ' | b'\t'))) {
            end = idx;
            break;
        }
    }
    let code = line.get(..end).unwrap_or("").trim_end_matches([' ', '\t']);
    let token_start = code.rfind([' ', '\t', ':', '-']).map_or(0, |idx| idx + 1);
    let mut header = code.get(token_start..).unwrap_or("");
    if !header.starts_with(['|', '>'])
        && token_start > 0
        && code.as_bytes().get(token_start - 1) == Some(&b'-')
    {
        let before = code.get(..token_start - 1).unwrap_or("");
        let prev_start = before.rfind([' ', '\t', ':', '-']).map_or(0, |idx| idx + 1);
        header = code.get(prev_start..).unwrap_or("");
    }
    let Some(rest) = header.strip_prefix(['|', '>']) else {
        return false;
    };
    matches!(
        rest.as_bytes(),
        [b'1'..=b'9'] | [b'1'..=b'9', b'-' | b'+'] | [b'-' | b'+', b'1'..=b'9']
    )
}

fn text_has_explicit_block_scalar_header(text: &str) -> bool {
    text.split('\n').any(line_has_explicit_block_scalar_header)
}
