//! YAML ownership and lexical coverage sealed from the executed output graph.

mod blame;
mod prefix;
mod spelling;
mod superpose;
mod token;
pub(crate) use spelling::PayloadShape;
#[cfg(test)]
pub(crate) use spelling::{DetectedSerializer, detect_serializer};

use std::borrow::Cow;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use ahash::{AHashMap, AHashSet};
use helm_schema_core::{
    CollectionDomain, CollectionQuantifier, Guard, GuardDnf, PlainScalarPlacement, Predicate,
    PredicateMemo, Validity, ValuesPath,
};
use helm_schema_syntax::{
    HelmYamlKeyKind, HelmYamlMappingKey, ScalarStyle, Skeleton, SkeletonSegment, Span,
    YamlNodeKind, YamlOwnership, helm_yaml_mapping_key,
};

use super::guard::RuntimeGuard;
use super::merged::{Bounds, combine_select_guards, select_facts};
use super::output::FailureProof;
use super::quoted::{self, LexicalState, States};
use super::relationship::{Item, TextFormat, ValueOperation};
use super::text::{
    REMOVED_MARKER, ends_with_marker_prefix, starts_with_marker_suffix, strip_marker_text,
};
use super::{
    Coverage, Datum, Exit, FileOutput, Flow, FrozenTest, FrozenValue, Leaf, ObservationId,
    OutputNode, TextBuffer, TextPart, ValueNode,
};
use crate::losses::lost;

#[derive(Clone, Copy, Debug)]
struct SerializerSpelling {
    shape: PayloadShape,
    flow_node: bool,
    indent_width: usize,
}

impl SerializerSpelling {
    fn new(shape: PayloadShape, detected: &spelling::DetectedSerializer) -> Self {
        Self {
            shape,
            flow_node: detected.flow_node,
            indent_width: detected.indent_width,
        }
    }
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
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SelectedSpan {
    range: Span,
    condition: Predicate,
    capability: Option<helm_schema_core::CapabilityGuard>,
    local: bool,
    repeat: bool,
    /// Text that a template decoded and printed again. One token that cannot be read takes all of
    /// it away, and Helm goes on without it.
    decoded: bool,
}

impl SelectedSpan {
    fn covers_document(&self, offset: usize, owned: &YamlOwnership) -> bool {
        self.range.start <= offset
            && offset + owned.skeleton.text.trim_end().len() <= self.range.end
    }

    fn covers(&self, span: Span) -> bool {
        self.range.start <= span.start && span.end <= self.range.end
    }

    fn overlaps(&self, span: Span) -> bool {
        self.range.start < span.end && span.start < self.range.end
    }

    fn in_document(&self, document: &DocumentLayout) -> Option<Self> {
        let start = self.range.start.saturating_sub(document.offset);
        let end = self
            .range
            .end
            .min(document.scope.end)
            .saturating_sub(document.offset);
        if self.local && start >= end {
            return None;
        }
        Some(Self {
            range: Span::new(start, end),
            ..self.clone()
        })
    }

    fn is_proved(&self) -> bool {
        use helm_schema_core::CapabilityGuard;
        match &self.capability {
            Some(CapabilityGuard::Has { .. } | CapabilityGuard::NotHas { .. }) => true,
            Some(CapabilityGuard::Opaque { text: _ }) => false,
            None => is_proved_predicate(&self.condition),
        }
    }
}

fn is_proved_predicate(predicate: &Predicate) -> bool {
    use helm_schema_core::PredicateKind;
    if !predicate.contains_approximation() {
        return true;
    }
    match predicate.kind() {
        PredicateKind::Approximate {
            sound_subset: Some(proof),
            ..
        } => *proof != Predicate::False && !proof.contains_approximation(),
        PredicateKind::And(parts) => parts.iter().all(is_proved_predicate),
        _ => false,
    }
}

#[derive(Debug)]
pub(super) struct Layout {
    pub(super) condition: Predicate,
    documents: Vec<DocumentLayout>,
    terms: Vec<NodeRef>,
    placeholders: usize,
    invalid: Vec<QuotedFailure>,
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
    slots: BTreeMap<usize, NestedSlot>,
}

#[derive(Debug, Default)]
struct DocumentNodeIndex {
    nodes: Vec<IndexedNode>,
    flow_spans: AHashSet<Span>,
    block_values: AHashMap<Span, bool>,
}

/// Where a raw alternative can change the value of an enclosing block key.
/// The assumption needed to use its serialized placement never selects which tokens print.
#[derive(Clone, Debug)]
struct NestedSlot {
    node: usize,
    shape: PayloadShape,
    scope: Span,
    condition: Predicate,
}

impl DocumentLayout {
    fn assumptions(&self) -> impl Iterator<Item = &Predicate> {
        self.selections
            .iter()
            .map(|sel| &sel.condition)
            .chain(self.slots.values().map(|slot| &slot.condition))
    }

    fn selected(&self, span: Span, except: Option<usize>) -> Predicate {
        let active = selection_guard(&self.selections, span);
        if self.slots.is_empty() {
            return active;
        }
        let placed = self
            .slots
            .iter()
            .filter(|(piece, slot)| {
                Some(**piece) != except
                    && slot.scope.start <= span.start
                    && span.end <= slot.scope.end
            })
            .map(|(_, slot)| slot.condition.clone());
        Predicate::all(std::iter::once(active).chain(placed).collect())
    }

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
    literal_key: std::cell::OnceCell<HelmYamlMappingKey>,
}

/// A node of a placed YAML document.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct NodeIx(usize);

/// The same frozen alternatives answer every earlier key in this mapping.
struct MappingSplice<'a> {
    active: Predicate,
    site: Span,
    alternatives: Option<Vec<(Predicate, &'a FrozenValue)>>,
}

impl<'a> MappingSplice<'a> {
    fn member_absent(
        &self,
        key: &str,
        query: &mut super::relationship::RelationshipQuery<'a, '_>,
        memo: &PredicateMemo,
    ) -> Predicate {
        let Some(alternatives) = &self.alternatives else {
            return Predicate::False;
        };
        let member = [key.to_owned()];
        let guards = query.with_allowance(PLACEMENT_ALLOWANCE, |query| {
            alternatives
                .iter()
                .map(|(condition, value)| {
                    let presence = query.member_presence(value, &member);
                    if presence.unknown != Predicate::False {
                        crate::losses::record_with(lost!(UnknownField), || value.inputs());
                    }
                    Predicate::all(vec![condition.clone(), presence.absent])
                })
                .collect()
        });
        memo.normalize(Predicate::Or(guards))
    }
}

/// Writes in document order, including splices that yield no input claims.
#[derive(Default)]
pub(crate) struct PlacedMapping<'a> {
    pub(crate) entries: Vec<(NodeIx, MappingEntry<'a>)>,
}

pub(crate) enum MappingEntry<'a> {
    Field(PlacedField<'a>),
    /// The bytes that a serializer prints as members, and when.
    Splice {
        active: Predicate,
        site: Span,
    },
}

pub(crate) struct PlacedField<'a> {
    pub(crate) key: NodeIx,
    pub(crate) name: Option<Cow<'a, str>>,
    key_kind: Option<HelmYamlKeyKind>,
    /// Where the key spells this name.
    named: Predicate,
    pub(crate) written: Predicate,
    pub(crate) survives: Predicate,
}

pub(crate) struct SpliceMembers<'a> {
    pub(crate) exclusive: Predicate,
    pub(crate) required: BTreeMap<&'a str, GuardDnf>,
    pub(crate) retained: BTreeMap<&'a str, GuardDnf>,
}

impl PlacedDocument<'_> {
    /// A sibling on either side supplies a required key. Only later writes replace its value.
    /// The rows of the splice hold only where it prints, so a proof about a sibling does not repeat
    /// the choices that print both: equal writes in two copies of the mapping stay equal.
    pub(crate) fn splice_members<'m>(
        &self,
        mapping: &'m PlacedMapping<'_>,
        splice: NodeIx,
        (active, site): (&Predicate, Span),
        memo: &PredicateMemo,
    ) -> SpliceMembers<'m> {
        let mut inactive = Vec::new();
        let mut required = BTreeMap::new();
        let mut retained = BTreeMap::new();
        for (other, entry) in &mapping.entries {
            if *other == splice {
                continue;
            }
            let field = match entry {
                MappingEntry::Splice { active, site: _ } => {
                    inactive.push(active.negated());
                    continue;
                }
                MappingEntry::Field(field) => field,
            };
            let Some(name) = field.name.as_deref() else {
                inactive.push(field.written.negated());
                continue;
            };
            let selected = self.span(field.key).map_or(Predicate::True, |key| {
                guard_beside(&self.document.selections, site, key)
            });
            let written = memo.normalize(Predicate::all(vec![selected, field.named.clone()]));
            if written != Predicate::True
                && !memo.may_be_true(Predicate::all(vec![active.clone(), written.clone()]))
            {
                continue;
            }
            let absent = GuardDnf::from_conjunction([super::validity::under_approximate(
                &written.negated(),
            )]);
            for map in
                std::iter::once(&mut required).chain((*other > splice).then_some(&mut retained))
            {
                map.entry(name)
                    .and_modify(|proof: &mut GuardDnf| *proof = proof.conjoined(&absent))
                    .or_insert_with(|| absent.clone());
            }
        }
        let unique = memo.normalize(Predicate::all(inactive));
        SpliceMembers {
            exclusive: memo.normalize(super::validity::under_approximate(&unique)),
            required,
            retained,
        }
    }
}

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

/// One piece of an exact emitted text alternative carried by a [`PlacedTerm`].
pub(crate) enum EmittedPiece<'a> {
    Bytes(&'a str),
    Frozen(&'a FrozenValue),
}

impl<'a> PlacedTerm<'a> {
    pub(crate) fn occurrences(&self) -> impl Iterator<Item = ObservationId> + '_ {
        self.node
            .node()
            .into_iter()
            .flat_map(|node| node.occurrences.iter().copied())
            .chain(self.context())
    }
    pub(crate) fn emitted_text_alternatives(
        &self,
    ) -> Option<Vec<(Predicate, Vec<EmittedPiece<'a>>)>> {
        let mut remaining = 128_usize;
        emitted_text_node(self.node.node()?, &mut remaining)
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

    /// Whether every branch inside this term that emits `id` emits it as its sole non-empty part
    /// (never concatenated with sibling parts inside the same branch).
    pub(crate) fn occurrence_is_whole(&self, id: ObservationId) -> bool {
        let Some(node) = self.node.node() else {
            return false;
        };
        let mut remaining = 128_usize;
        occurrence_is_whole_node(node, id, &mut remaining)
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

fn emitted_text_node<'a>(
    node: &'a OutputNode,
    remaining: &mut usize,
) -> Option<Vec<(Predicate, Vec<EmittedPiece<'a>>)>> {
    *remaining = remaining.checked_sub(1)?;
    match node.content() {
        TextPart::Bytes(bytes) => {
            let pieces = if bytes.is_empty() {
                Vec::new()
            } else {
                vec![EmittedPiece::Bytes(bytes.as_str())]
            };
            Some(vec![(Predicate::True, pieces)])
        }
        TextPart::Frozen(value) => Some(vec![(Predicate::True, vec![EmittedPiece::Frozen(value)])]),
        TextPart::Unknown(_) | TextPart::Repeat(_) => None,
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
            let mut result = Vec::new();
            for (branch, guard) in [(yes, when_true), (no, when_false)] {
                for (branch_guard, pieces) in emitted_text_buffer(branch, remaining)? {
                    if result.len() >= 32 {
                        return None;
                    }
                    result.push((Predicate::all(vec![guard.clone(), branch_guard]), pieces));
                }
            }
            Some(result)
        }
    }
}

fn emitted_text_buffer<'a>(
    buffer: &'a TextBuffer,
    remaining: &mut usize,
) -> Option<Vec<(Predicate, Vec<EmittedPiece<'a>>)>> {
    let mut acc = vec![(Predicate::True, Vec::new())];
    for part in &buffer.parts {
        let next = emitted_text_node(part, remaining)?;
        let mut combined = Vec::new();
        for (left_guard, left_pieces) in &acc {
            for (right_guard, right_pieces) in &next {
                if combined.len() >= 32 {
                    return None;
                }
                let mut pieces = Vec::with_capacity(left_pieces.len() + right_pieces.len());
                for piece in left_pieces.iter().chain(right_pieces) {
                    pieces.push(match piece {
                        EmittedPiece::Bytes(bytes) => EmittedPiece::Bytes(bytes),
                        EmittedPiece::Frozen(value) => EmittedPiece::Frozen(value),
                    });
                }
                combined.push((
                    Predicate::all(vec![left_guard.clone(), right_guard.clone()]),
                    pieces,
                ));
            }
        }
        acc = combined;
    }
    Some(acc)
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
            let yes_guard = occurrence_guard_buffer(yes, id, remaining)?;
            let no_guard = occurrence_guard_buffer(no, id, remaining)?;
            Some(combine_select_guards(decision, yes_guard, no_guard))
        }
    }
}

fn occurrence_guard_buffer(
    buffer: &TextBuffer,
    id: ObservationId,
    remaining: &mut usize,
) -> Option<Predicate> {
    let mut guards = Vec::new();
    for part in &buffer.parts {
        let guard = occurrence_guard_node(part, id, remaining)?;
        if guard == Predicate::True {
            return Some(Predicate::True);
        }
        if guard != Predicate::False {
            guards.push(guard);
        }
    }
    Some(if guards.is_empty() {
        Predicate::False
    } else {
        Predicate::Or(guards)
    })
}

fn occurrence_is_whole_node(node: &OutputNode, id: ObservationId, remaining: &mut usize) -> bool {
    let Some(next) = remaining.checked_sub(1) else {
        return false;
    };
    *remaining = next;
    match node.content() {
        TextPart::Frozen(_) | TextPart::Bytes(_) | TextPart::Unknown(_) | TextPart::Repeat(_) => {
            true
        }
        TextPart::Select {
            decision: _,
            yes,
            no,
        } => {
            occurrence_is_whole_buffer(yes, id, remaining)
                && occurrence_is_whole_buffer(no, id, remaining)
        }
    }
}

fn occurrence_is_whole_buffer(
    buffer: &TextBuffer,
    id: ObservationId,
    remaining: &mut usize,
) -> bool {
    let mut non_empty_count = 0_usize;
    let mut matching_part = None;
    for part in &buffer.parts {
        if matches!(part.content(), TextPart::Bytes(bytes) if bytes.is_empty()) {
            continue;
        }
        non_empty_count += 1;
        if part.occurrences.contains(&id)
            || matches!(
                part.content(),
                TextPart::Select {
                    decision: _,
                    yes: _,
                    no: _,
                }
            )
        {
            matching_part = Some(part);
        }
    }
    if non_empty_count <= 1 {
        matching_part.is_none_or(|part| occurrence_is_whole_node(part, id, remaining))
    } else {
        // Multi-part branch: `id` is whole only if it does not occur in this branch at all.
        let mut check = *remaining;
        let present = occurrence_guard_buffer(buffer, id, &mut check)
            .is_none_or(|guard| guard != Predicate::False);
        !present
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
            let yes_guard = execution_guard_buffer(yes, execution, nodes_remaining, remaining)?;
            let no_guard = execution_guard_buffer(no, execution, nodes_remaining, remaining)?;
            Some(combine_select_guards(decision, yes_guard, no_guard))
        }
    }
}

fn execution_guard_buffer(
    buffer: &TextBuffer,
    execution: &super::DocumentExecution,
    nodes_remaining: &mut usize,
    remaining: &mut usize,
) -> Option<Predicate> {
    let mut guards = Vec::new();
    for part in &buffer.parts {
        guards.push(execution_guard_node(
            part,
            execution,
            nodes_remaining,
            remaining,
        )?);
    }
    Some(Predicate::all(guards))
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

    /// The captured text that prints all of `node` and nothing beside it, with its first hole.
    pub(crate) fn printed_text(&self, node: NodeIx) -> Option<(ObservationId, PlacedTerm<'a>)> {
        let span = self.span(node)?;
        let hole = self.terms(span).find(|part| part.placeholder)?;
        let prints =
            |part: PlacedTerm<'_>, id: ObservationId| part.context().any(|other| other == id);
        let before = Span::new(span.start.saturating_sub(1), span.start);
        let after = Span::new(span.end, span.end + 1);
        let id = hole.context().find(|id| {
            self.terms(span).all(|part| prints(part, *id))
                && ![before, after]
                    .into_iter()
                    .flat_map(|beside| self.terms(beside))
                    .any(|part| prints(part, *id))
        })?;
        Some((id, hole))
    }

    /// The text of `node` as one graph.
    pub(crate) fn printed(&self, node: NodeIx) -> Option<TextBuffer> {
        let parts = self
            .pieces(node)?
            .into_iter()
            .map(|piece| match piece {
                Piece::Literal(text) => Some(TextPart::Bytes(text.to_owned()).into()),
                Piece::Hole(term) => term.node.node().cloned(),
            })
            .collect::<Option<Vec<_>>>()?;
        Some(TextBuffer::immutable_text(parts))
    }

    /// Expands the exact selected spellings of a scalar, including choices inside holes.
    pub(crate) fn expanded_pieces(
        &self,
        node: NodeIx,
        memo: &PredicateMemo,
    ) -> Option<Vec<(Predicate, Vec<EmittedPiece<'a>>)>> {
        let mut alternatives = vec![(Predicate::True, Vec::<EmittedPiece<'a>>::new())];
        for piece in self.pieces(node)? {
            match piece {
                Piece::Literal(text) => {
                    if !text.is_empty() {
                        for (_, seq) in &mut alternatives {
                            seq.push(EmittedPiece::Bytes(text));
                        }
                    }
                }
                Piece::Hole(term) => {
                    let expanded = term.emitted_text_alternatives()?;
                    let mut combined = Vec::new();
                    for (left_guard, left_seq) in &alternatives {
                        for (right_guard, right_seq) in &expanded {
                            let guard = memo.normalize(Predicate::all(vec![
                                left_guard.clone(),
                                right_guard.clone(),
                            ]));
                            if guard == Predicate::False {
                                continue;
                            }
                            if combined.len() >= 32 {
                                return None;
                            }
                            let mut seq = Vec::with_capacity(left_seq.len() + right_seq.len());
                            for item in left_seq.iter().chain(right_seq) {
                                seq.push(match item {
                                    EmittedPiece::Bytes(bytes) => EmittedPiece::Bytes(bytes),
                                    EmittedPiece::Frozen(value) => EmittedPiece::Frozen(value),
                                });
                            }
                            combined.push((guard, seq));
                        }
                    }
                    alternatives = combined;
                }
            }
        }
        Some(alternatives)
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

    pub(crate) fn pair_value(&self, pair: NodeIx) -> Option<NodeIx> {
        self.document.ownership.pair_value(pair.0).map(NodeIx)
    }

    fn mapping_splice(
        &self,
        pair: NodeIx,
        execution: &super::DocumentExecution,
        memo: &PredicateMemo,
    ) -> Option<MappingSplice<'a>> {
        let slot = self.serialization_site(pair)?;
        let site = site_span(slot.range, self.span(pair)?);
        let term = self.serialized_term(slot)?;
        let executed = term.execution_guard(execution, memo, &mut { PLACEMENT_ALLOWANCE });
        // An indentless list adds no key even when its spelling occupies a mapping pair.
        let active = memo.normalize(Predicate::all(vec![
            self.condition.clone(),
            self.term_selection_guard(&term),
            executed,
            super::validity::under_approximate(&slot.list.must).negated(),
        ]));
        let alternatives = term.frozen_alternatives();
        if alternatives.is_none() {
            crate::losses::record_with(lost!(LayoutUnresolved), || term.inputs());
        }
        Some(MappingSplice {
            active,
            site,
            alternatives,
        })
    }

    pub(crate) fn mapping(
        &self,
        index: NodeIx,
        execution: &super::DocumentExecution,
        memo: &PredicateMemo,
        query: &mut super::relationship::RelationshipQuery<'a, '_>,
    ) -> PlacedMapping<'_> {
        let mut known = BTreeMap::new();
        let mut kind_guards: BTreeMap<Cow<'_, str>, Vec<(HelmYamlKeyKind, Predicate)>> =
            BTreeMap::new();
        let mut unknown = Predicate::False;
        let mut any = Predicate::False;
        let mut later_splices = Vec::new();
        let mut entries = Vec::new();
        for &pair in self.children(index).iter().rev() {
            if let Some(splice) = self.mapping_splice(pair, execution, memo) {
                let active = splice.active.clone();
                any = memo.normalize(Predicate::Or(vec![any, active.clone()]));
                let site = splice.site;
                entries.push((pair, MappingEntry::Splice { active, site }));
                later_splices.push(splice);
                continue;
            }
            let Some(key) = self.mapping_key(pair) else {
                continue;
            };
            let selected = self.selection_guard(key);
            for (name, key_kind, guard) in self.key_names(key, memo) {
                let written = memo.normalize(Predicate::all(vec![selected.clone(), guard.clone()]));
                if written == Predicate::False {
                    continue;
                }
                let mut guards = Vec::new();
                if let Some(name) = &name {
                    let later = known.entry(name.clone()).or_insert(Predicate::False);
                    guards.extend([unknown.negated(), later.negated()]);
                    for splice in &later_splices {
                        let absent = splice.member_absent(name, query, memo);
                        guards.push(Predicate::Or(vec![splice.active.negated(), absent]));
                    }
                    *later = memo.normalize(Predicate::Or(vec![later.clone(), written.clone()]));
                    if let Some(kind) = key_kind {
                        kind_guards
                            .entry(name.clone())
                            .or_default()
                            .push((kind, written.clone()));
                    }
                } else {
                    unknown = memo.normalize(Predicate::Or(vec![unknown, written.clone()]));
                    guards.push(any.negated());
                }
                let survives = memo.normalize(Predicate::all(vec![
                    written.clone(),
                    super::validity::under_approximate(&memo.normalize(Predicate::all(guards))),
                ]));
                let field = PlacedField {
                    key,
                    name,
                    key_kind,
                    named: guard,
                    written,
                    survives,
                };
                entries.push((pair, MappingEntry::Field(field)));
            }
            any = memo.normalize(Predicate::Or(vec![any, selected]));
        }
        for (_, entry) in &mut entries {
            if let MappingEntry::Field(field) = entry
                && let Some(kinds) = field.name.as_ref().and_then(|name| kind_guards.get(name))
            {
                let others: Vec<_> = kinds
                    .iter()
                    .filter(|&(kind, _)| Some(*kind) != field.key_kind)
                    .map(|(_, guard)| guard.clone())
                    .collect();
                if !others.is_empty() {
                    let other = memo.normalize(Predicate::Or(others));
                    field.survives = memo.normalize(Predicate::all(vec![
                        field.survives.clone(),
                        other.negated(),
                    ]));
                }
            }
        }
        entries.reverse();
        PlacedMapping { entries }
    }

    fn key_names(
        &self,
        key: NodeIx,
        memo: &PredicateMemo,
    ) -> Vec<(Option<Cow<'_, str>>, Option<HelmYamlKeyKind>, Predicate)> {
        if let Some((name, kind)) = self.literal_key_entry(key) {
            return vec![(Some(Cow::Borrowed(name)), Some(kind), Predicate::True)];
        }
        let mut names = BTreeMap::new();
        let mut budget = super::work::WorkBudget::new(PLACEMENT_ALLOWANCE);
        if let Some(pieces) = self.pieces(key)
            && let Some(parts) = pieces
                .into_iter()
                .map(|piece| match piece {
                    Piece::Literal(bytes) => {
                        Some(OutputNode::from(TextPart::Bytes(bytes.to_owned())))
                    }
                    Piece::Hole(term) => term.node.node().cloned(),
                })
                .collect::<Option<Vec<_>>>()
        {
            let text = TextBuffer::immutable_text(parts);
            for (guard, spelling) in super::text::buffer_arms(&text, &mut budget) {
                if let HelmYamlMappingKey::Key { name, kind } = helm_yaml_mapping_key(&spelling) {
                    let written = names
                        .entry((Some(Cow::Owned(name)), Some(kind)))
                        .or_insert(Predicate::False);
                    *written = memo.normalize(Predicate::Or(vec![written.clone(), guard]));
                }
            }
        }
        let unknown = memo.normalize(Predicate::Or(names.values().cloned().collect()).negated());
        if unknown != Predicate::False {
            crate::losses::record_with(lost!(LayoutUnresolved), || {
                self.holes(key)
                    .iter()
                    .flat_map(PlacedTerm::inputs)
                    .collect()
            });
            names.insert((None, None), unknown);
        }
        names
            .into_iter()
            .map(|((name, kind), guard)| (name, kind, guard))
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn literal_key(&self, node: NodeIx) -> Option<&str> {
        self.literal_key_entry(node).map(|(name, _)| name)
    }

    fn literal_key_entry(&self, node: NodeIx) -> Option<(&str, HelmYamlKeyKind)> {
        let index = node.0;
        let node = self.ownership.nodes.get(index)?;
        let cell = &self.document.node_index().nodes.get(index)?.literal_key;
        let decoded = cell.get_or_init(|| {
            if self.terms(node.span).any(|term| term.placeholder) {
                return HelmYamlMappingKey::Unknown;
            }
            self.ownership
                .skeleton
                .text
                .get(node.span.start..node.span.end)
                .map_or(HelmYamlMappingKey::Unknown, helm_yaml_mapping_key)
        });
        match decoded {
            HelmYamlMappingKey::Key { name, kind } => Some((name.as_str(), *kind)),
            HelmYamlMappingKey::Merge | HelmYamlMappingKey::Unknown => None,
        }
    }

    pub(crate) fn completion_guard(&self) -> Predicate {
        let end = self.ownership.skeleton.text.len();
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
        self.document.selected(span, None)
    }

    fn span_placement_guard(&self, span: Span) -> Predicate {
        let prefix = self.prefix_guard(span);
        let inputs = self
            .terms(span)
            .filter(|term| term.placeholder)
            .flat_map(|term| term.inputs())
            .collect();
        let mut parts = vec![self.span_selection_guard(span)];
        parts.extend(prefix::chained_about(&prefix, &inputs));
        parts.push(prefix);
        Predicate::all(parts)
    }

    pub(crate) fn header_capabilities(
        &self,
        mapping: NodeIx,
        kind: &[(NodeIx, Predicate)],
        api_version: &[(NodeIx, Predicate)],
    ) -> Option<Vec<helm_schema_core::CapabilityGuard>> {
        let literal_pair = matches!(
            (kind, api_version),
            ([(kind, _)], [(version, _)]) if self.literal_header(*kind) && self.literal_header(*version)
        );
        let fixed_literal = [kind, api_version].into_iter().any(|fields| {
            matches!(fields, [(value, _)] if self.literal_header(*value)
            && self.header_span(*value).is_some_and(|header| {
                !self.document.selections.iter().any(|span| span.local && span.overlaps(header))
            }))
        });
        let known = kind.iter().chain(api_version).all(|(value, _)| {
            self.header_selection_known(
                *value,
                literal_pair,
                fixed_literal && self.literal_header(*value),
            )
        });
        if !known {
            crate::losses::record_with(lost!(LayoutUnresolved), || {
                self.holes(mapping)
                    .iter()
                    .flat_map(PlacedTerm::inputs)
                    .collect()
            });
            return None;
        }
        Some(
            self.document
                .selections
                .iter()
                .filter_map(|span| span.capability.clone())
                .collect(),
        )
    }

    fn literal_header(&self, value: NodeIx) -> bool {
        matches!(self.kind(value), Some(YamlNodeKind::Scalar(_))) && !self.has_hole(value)
    }

    fn header_span(&self, value: NodeIx) -> Option<Span> {
        self.parent(value).and_then(|pair| self.span(pair))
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
            // A whole-document choice selects both literals together. Only choices
            // inside that document can change which kind goes with which version.
            !span.overlaps(header)
                || (literal_pair && (!span.local || span.covers_document(0, self.ownership)))
                || (literal_with_fixed_peer && span.capability.is_none())
                || span.is_proved()
        })
    }

    fn ancestor_selection_guard(&self, node: NodeIx) -> Predicate {
        if self.document.slots.is_empty()
            && !self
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

    pub(crate) fn in_repeat(&self, node: NodeIx) -> bool {
        self.span(node).is_some_and(|span| {
            self.document.selections.iter().any(|selection| {
                selection.repeat
                    && selection.local
                    && selection.range.start <= span.start
                    && span.end <= selection.range.end
            })
        })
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

    /// Where the text before the slot at `node` is read as laid out although the slot prints a raw
    /// text. `None` where nothing is known of such a text.
    pub(crate) fn slot_text_guard(&self, node: NodeIx) -> Option<Predicate> {
        let site = self.serialization_site(node)?;
        let span = self.span(node)?;
        if site.member_splice || !self.document.slots.contains_key(&site.piece) {
            return None;
        }
        Some(Predicate::all(vec![
            self.ancestor_selection_guard(node),
            self.prefix_guard(Span::new(site.range.start, site.range.start)),
            self.document.selected(span, Some(site.piece)),
        ]))
    }

    pub(crate) fn term_selection_guard(&self, term: &PlacedTerm<'_>) -> Predicate {
        self.span_selection_guard(term.range)
    }

    pub(crate) fn term_placement_guard(&self, node: NodeIx, term: &PlacedTerm<'_>) -> Predicate {
        let ancestors = self.ancestor_selection_guard(node);
        let ancestors = match self.serialization_site(node) {
            Some(site) if site.aligned != Predicate::True => {
                Predicate::all(vec![ancestors, site.aligned.clone()])
            }
            _ => ancestors,
        };
        if term
            .node
            .serializer
            .as_ref()
            .is_some_and(|spelling| spelling.shape == PayloadShape::Mapping && !spelling.flow_node)
            && let Some(pair) = self.span(node)
        {
            let slot = self.serialization_site(node);
            let host_guard = slot
                .map_or(Predicate::False, |slot| slot.continued_list().may)
                .normalize_boolean();
            if host_guard != Predicate::False {
                // Over-approximate `host_guard` (equivalently under-approximate its negation) so
                // an approximate repeat inside a preceding sibling cannot leak into the mapping
                // splice's guard when that preceding sibling is provably absent. The same holds for
                // the list the splice prints.
                let not_host =
                    super::validity::under_approximate(&host_guard.negated()).normalize_boolean();
                if not_host == Predicate::True {
                    return Predicate::all(vec![ancestors, self.span_placement_guard(term.range)]);
                }
                // Where a preceding key may host this mapping spelling as an indentless sequence,
                // require this spelling's preservation proof before using its mapping destination.
                let span = Span::new(pair.start, term.range.end);
                let preserved = self
                    .document
                    .boundaries
                    .iter()
                    .find(|boundary| boundary.span == span)
                    .map_or(Predicate::False, |boundary| boundary.self_preserved.clone());
                let no_list = slot.map_or(Predicate::True, |slot| {
                    super::validity::under_approximate(&slot.list.may.negated())
                });
                let when_preserved = Predicate::all(vec![
                    ancestors.clone(),
                    self.span_selection_guard(span),
                    preserved,
                    no_list,
                ]);
                if not_host == Predicate::False {
                    return when_preserved;
                }
                return Predicate::Or(vec![
                    Predicate::all(vec![
                        not_host,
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
            for (host, hosted) in &site.hosts {
                if hosted.must == Predicate::False {
                    continue;
                }
                let start = site.range.start;
                let guard = Predicate::all(vec![
                    hosted.must.clone(),
                    self.span_selection_guard(site.range),
                    self.prefix_guard(Span::new(start, start)),
                ]);
                sequences.entry(*host).or_default().push((node, guard));
            }
        }
        sequences
    }

    /// Where `span` is read at its place: every token before it was, and so was the rest of a decoded
    /// text that holds it.
    #[tracing::instrument(
        skip_all,
        level = "debug",
        target = "helm_schema_ir::value::placement_queries"
    )]
    fn prefix_guard(&self, span: Span) -> Predicate {
        let texts = self
            .document
            .selections
            .iter()
            .filter(|selection| selection.decoded && selection.covers(span))
            .map(|text| self.running_prefix(Span::new(text.range.end, text.range.end)));
        texts.fold(self.running_prefix(span), |prefix, text| {
            prefix::both(&prefix, &text)
        })
    }

    fn running_prefix(&self, span: Span) -> Predicate {
        let mut consumed = 0;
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
            guard = boundary.preserved.clone();
        }
        if has_placeholder_start(&self.ownership.skeleton, Span::new(consumed, span.start)) {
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

/// The steps the layouts of one rendered file may take.
const LAYOUT_WORK: usize = 8192;

#[derive(Clone, Copy)]
struct PlacementSource<'a> {
    graph: &'a Rc<TextBuffer>,
    condition: &'a Predicate,
    decision_scope: u64,
    /// Where the output's running prefixes are stated once. A decoded capture has none: its
    /// conditions decide values, which validity never enters (ADR 0072 §2).
    chain: Option<&'a super::Arena>,
}

impl OutputPlacement {
    #[cfg(test)]
    fn new(
        graph: &Rc<TextBuffer>,
        condition: &Predicate,
        memo: &PredicateMemo,
        output: FileOutput,
        syntax: &mut SyntaxContexts,
        input_paths: &super::input_paths::InputPaths,
        input_objects: &BTreeMap<ValuesPath, super::InputBacking>,
    ) -> Self {
        Self::bounded(
            PlacementSource {
                graph,
                condition,
                decision_scope: 0,
                chain: None,
            },
            memo,
            output,
            syntax,
            input_paths,
            input_objects,
            LAYOUT_WORK,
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
        layout_work: usize,
    ) -> Self {
        let PlacementSource {
            graph,
            condition,
            decision_scope,
            chain,
        } = source;
        let mut build = LayoutBuilder {
            layouts: Vec::new(),
            unknown: Vec::new(),
            lost: std::cell::RefCell::default(),
            remaining: layout_work,
            lexical: LexicalTransfers::new(output, input_paths, input_objects),
            root_condition: condition.clone(),
            output,
            decision_scope,
            chain,
            markers: MarkerProvenance::default(),
            memo,
            syntax,
        };
        build.build_superposed(graph, condition);
        build.markers.incomplete |= !build.unknown.is_empty();
        let unknown = memo.normalize(Predicate::Or(build.unknown));
        let lost = build.lost.into_inner();
        if !lost.is_empty() && crate::losses::enabled() {
            let inputs = graph.inputs();
            for lost in lost {
                crate::losses::record(lost, &inputs);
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
        let mut disjoint = true;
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
                let active =
                    memo.normalize(Predicate::all(vec![layout.condition.clone(), inv.clone()]));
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
        for ((layout, inv), active_overlap) in
            self.layouts.iter().zip(per_layout_inv).zip(overlaps_active)
        {
            if active_overlap {
                if inv == Predicate::False && !layout.invalid.is_empty() {
                    *needs_cross_key = true;
                }
                survivors.push(Predicate::all(vec![
                    layout.condition.clone(),
                    inv.negated(),
                ]));
            }
        }
        let proof = memo.normalize(Predicate::all(vec![
            Predicate::Or(failures),
            Predicate::Or(survivors).negated(),
        ]));
        if proof.contains_approximation() {
            memo.normalize(super::validity::under_approximate(&proof))
        } else {
            proof
        }
    }

    /// The proofs that the document fails on `exit`, which `premises` select.
    ///
    /// They hold where a layout of the text is known. That is one assumption about the file, so
    /// the validity chain states it once and each proof it does not follow from refers to it.
    fn failure_proofs(&self, exit: &Exit, premises: &[Predicate]) -> Vec<FailureProof> {
        let arena = &exit.state.heap.arena;
        let memo = &arena.predicate_memo;
        let laid_out = memo.normalize(super::validity::under_approximate_unbound_wildcards(
            &self.unknown.negated(),
            &BTreeSet::new(),
        ));
        let under_premises =
            |term: Predicate| Predicate::all(premises.iter().cloned().chain([term]).collect());
        let where_laid_out = |validity: Option<Validity>| {
            if laid_out == Predicate::True {
                return validity;
            }
            Some(arena.state_conditions(validity.as_ref(), std::slice::from_ref(&laid_out)))
        };
        let mut proofs = Vec::new();
        for term in self.invalid_proofs(memo) {
            let condition = memo.normalize(under_premises(term));
            if condition == Predicate::False {
                continue;
            }
            let mut validity = exit.state.validity_reading(&condition, BTreeSet::new);
            if memo.may_be_true(Predicate::all(vec![
                condition.clone(),
                self.unknown.clone(),
            ])) {
                if laid_out == Predicate::False {
                    continue;
                }
                validity = where_laid_out(validity);
            }
            proofs.push(FailureProof {
                condition,
                validity,
            });
        }
        proofs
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

    pub(crate) fn invalid(&self, memo: &PredicateMemo) -> Predicate {
        let mut failures = Vec::new();
        let mut survivors = vec![self.unknown.clone()];
        for Layout {
            condition,
            documents: _,
            terms: _,
            placeholders: _,
            invalid,
        } in &self.layouts
        {
            let invalid = if invalid.is_empty() {
                Predicate::False
            } else {
                memo.normalize(Predicate::Or(
                    invalid.iter().map(|term| term.condition.clone()).collect(),
                ))
            };
            failures.push(Predicate::all(vec![condition.clone(), invalid.clone()]));
            survivors.push(Predicate::all(vec![condition.clone(), invalid.negated()]));
        }
        let proof = memo.normalize(Predicate::all(vec![
            Predicate::Or(failures),
            Predicate::Or(survivors).negated(),
        ]));
        // A failure shared across layouts has no current range member.
        memo.normalize(super::validity::under_approximate_unbound_wildcards(
            &proof,
            &BTreeSet::new(),
        ))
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
                        matches!(node.kind, YamlNodeKind::BlockScalar { indent: _ })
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
            if layout.placeholders != 1 || !layout.block_value(id, &condition, memo) {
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
    fn block_value(&self, id: ObservationId, condition: &Predicate, memo: &PredicateMemo) -> bool {
        let mut guards = Vec::new();
        for document in &self.documents {
            for segment in &document.ownership.skeleton.segments {
                if !segment.placeholder {
                    continue;
                }
                let Some(node) = self.terms.get(segment.piece).and_then(NodeRef::node) else {
                    continue;
                };
                if !node.occurrences.contains(&id) {
                    continue;
                }
                if !document.block_value(segment.range)
                    || !occurrence_is_whole_node(node, id, &mut 128)
                {
                    return false;
                }
                let Some(occ_guard) = occurrence_guard_node(node, id, &mut 128) else {
                    return false;
                };
                guards.push(Predicate::all(vec![
                    selection_guard(&document.selections, segment.range),
                    occ_guard,
                ]));
            }
        }
        !guards.is_empty()
            && memo.exactly_implies(
                &Predicate::all(vec![condition.clone(), self.condition.clone()]),
                &Predicate::Or(guards),
            )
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
            .filter(|(_, exit)| !matches!(exit.flow, Flow::Abort(_)))
            .map(|(index, exit)| (index, exit.state.active.file_survival_predicate()))
            .collect();
        for (exit_index, exit) in exits.iter().enumerate() {
            // A document that failed an earlier check already aborts at that check's own exit.
            let reached = exit.state.path_predicate();
            let condition = exit.state.active.file_survival_predicate();
            let memo = &exit.state.heap.arena.predicate_memo;
            let placement = seal_exit_placement(exit, &reached, output, &mut syntax);
            if matches!(exit.flow, Flow::Abort(_)) {
                // An exact path proves the abort on its own, a partial one on the inputs certified
                // to take it. The other outcome of a partial test has its own exit, so an abort is
                // never a survivor. The validity of sibling exits cannot affect either proof.
                let proven = if exit.state.active.exported_coverage_exact() {
                    Some(reached)
                } else {
                    exit.state.active.sufficient_exported_predicate()
                };
                if let Some(proven) = proven {
                    let validity = exit.state.validity_reading(&proven, BTreeSet::new);
                    failures_by_validity
                        .entry(validity)
                        .or_default()
                        .push(proven);
                }
            } else {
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
                if reached_disjoint {
                    direct_proofs.extend(placement.failure_proofs(exit, &[reached]));
                } else if condition_disjoint {
                    direct_proofs.extend(placement.failure_proofs(exit, &[reached, condition]));
                } else {
                    let invalid = placement.invalid(memo);
                    failures.push(Predicate::all(vec![reached, invalid.clone()]));
                    survivors.push(Predicate::all(vec![condition, invalid.negated()]));
                }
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

/// Joins proofs into fewer clauses. A condition over a range member has no document-level form in
/// general, and a clause is stated only when every arm has one, so those proofs never share a
/// clause with the others.
fn pack_invalid_proofs(raw_proofs: Vec<Predicate>, memo: &PredicateMemo) -> Vec<Predicate> {
    let (of_members, of_document) = raw_proofs
        .into_iter()
        .partition(super::validity::predicate_about_one_round);
    let mut packed = join_compact_proofs(of_document, memo);
    packed.extend(join_compact_proofs(of_members, memo));
    packed
}

fn join_compact_proofs(raw_proofs: Vec<Predicate>, memo: &PredicateMemo) -> Vec<Predicate> {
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
    let mut placement = OutputPlacement::bounded(
        PlacementSource {
            graph: &Rc::new(exit.state.output.clone()),
            condition: reached,
            decision_scope: exit.state.heap.arena.decision_scope.get(),
            chain: matches!(output, FileOutput::Manifest).then_some(&*exit.state.heap.arena),
        },
        memo,
        output,
        syntax,
        &exit.state.heap.arena.input_paths.borrow(),
        &exit.state.heap.arena.input_objects.borrow(),
        LAYOUT_WORK,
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
                // A passed check only removes documents: one that names no capability neither
                // selects a header nor weakens what the header demands.
                test.placement_capability(*taken).filter(|guard| {
                    !link.kind().is_survival()
                        || !matches!(guard, helm_schema_core::CapabilityGuard::Opaque { text: _ })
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
                    repeat: false,
                    decoded: false,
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
    for layout in layouts {
        let layout_summary = reached_summary.join(cache.predicate_summary(&layout.condition));
        stamp_layout_validities(
            exit,
            reached,
            instance.as_ref(),
            layout,
            layout_summary,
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
            document_scope_summary(layout, document, next_start, layout_summary, cache)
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
        let uncond_summary = document_unconditional_summary(&doc_cond, document, cache);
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
        record_document_unconditional_predicates(&doc_cond, document, &mut collector);
        collect_document_term_inputs(&layout.terms, document, next_start, &mut collector);
        let reads = collector.finish();
        document.validity =
            arena.validity_reading_conditional(&exit.state.validity, &reads, instance);
    }
}

/// Every condition the document's boundaries state in a chain. The last one extends all others.
fn chained_conditions(document: &DocumentLayout) -> impl Iterator<Item = &Predicate> {
    document
        .boundaries
        .last()
        .into_iter()
        .flat_map(|boundary| prefix::chained(&boundary.preserved))
        .map(|(condition, _)| condition)
}

fn record_document_unconditional_predicates(
    doc_cond: &Predicate,
    document: &DocumentLayout,
    collector: &mut super::validity::ConditionalInputCollector<'_, '_, '_>,
) {
    collector.record_unconditional_predicate(doc_cond);
    for boundary in &document.boundaries {
        collector.record_unconditional_predicate(&boundary.preserved);
        collector.record_unconditional_predicate(&boundary.self_preserved);
    }
    for condition in chained_conditions(document) {
        collector.record_unconditional_predicate(condition);
    }
    for condition in document.assumptions() {
        collector.record_unconditional_predicate(condition);
    }
}

fn collect_document_term_inputs(
    terms: &[NodeRef],
    document: &DocumentLayout,
    next_start: Option<usize>,
    collector: &mut super::validity::ConditionalInputCollector<'_, '_, '_>,
) {
    let has_local_selections = document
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
        if next_start.is_some_and(|end| term.start >= end) {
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
    document: &DocumentLayout,
    cache: &mut super::validity::ScopeMaskCache<'_>,
) -> super::validity::ScopeSummary {
    let mut acc = cache.predicate_summary(doc_cond);
    for boundary in &document.boundaries {
        acc = acc
            .join(cache.predicate_summary(&boundary.preserved))
            .join(cache.predicate_summary(&boundary.self_preserved));
    }
    for condition in chained_conditions(document) {
        acc = acc.join(cache.predicate_summary(condition));
    }
    for condition in document.assumptions() {
        acc = acc.join(cache.predicate_summary(condition));
    }
    acc
}

fn document_scope_summary(
    layout: &Layout,
    document: &DocumentLayout,
    next_start: Option<usize>,
    layout_summary: super::validity::ScopeSummary,
    cache: &mut super::validity::ScopeMaskCache<'_>,
) -> super::validity::ScopeSummary {
    let mut acc = layout_summary.join(cache.predicate_summary(&document.condition));
    for boundary in &document.boundaries {
        acc = acc
            .join(cache.predicate_summary(&boundary.preserved))
            .join(cache.predicate_summary(&boundary.self_preserved));
    }
    for condition in chained_conditions(document) {
        acc = acc.join(cache.predicate_summary(condition));
    }
    for condition in document.assumptions() {
        acc = acc.join(cache.predicate_summary(condition));
    }
    for term in &layout.terms {
        if next_start.is_some_and(|end| term.start >= end) {
            continue;
        }
        let Some(node) = term.node() else {
            continue;
        };
        acc = acc.join(cache.output_node_summary(node));
    }
    acc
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
    // A condition about one member has no document-level form in general, so it never shares a
    // clause with the others.
    let mut entries: Vec<_> = failures_by_validity
        .into_iter()
        .flat_map(|(validity, failures)| {
            let (of_members, of_document): (Vec<_>, Vec<_>) = failures
                .into_iter()
                .partition(super::validity::predicate_about_one_round);
            [(validity.clone(), of_document), (validity, of_members)]
        })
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
    chain: Option<&'a super::Arena>,
    markers: MarkerProvenance,
    memo: &'a PredicateMemo,
    syntax: &'a mut SyntaxContexts,
}

/// What one frozen value spells, decided once however many layouts place it.
struct FrozenSpelling {
    text: Option<String>,
    independent: bool,
    serializer: OnceCell<Option<spelling::DetectedSerializer>>,
}

impl FrozenSpelling {
    /// The serializer envelope `value` renders; `value` is the one this spelling was read from.
    fn serializer(&self, value: &FrozenValue) -> Option<&spelling::DetectedSerializer> {
        self.serializer
            .get_or_init(|| spelling::detect_serializer(value))
            .as_ref()
    }
}

#[derive(Clone)]
struct LayoutContext {
    skeleton: Skeleton,
    terms: Vec<NodeRef>,
    /// The nodes that print `<no value>`, which Helm deletes from a rendered file.
    without_marker: Vec<NodeRef>,
    selections: Vec<SelectedSpan>,
    condition: Predicate,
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
    fn refusal(&self, selections: &[SelectedSpan]) -> Predicate {
        decided(self.rejected.iter().any(|scope| {
            !selections
                .iter()
                .any(|selection| selection.local && selection.range.start < scope.end)
        }))
    }
}

#[derive(Clone, Debug)]
struct ChunkParseError {
    scope: Span,
    offset: usize,
    line: Option<usize>,
    /// The first byte the reader could not accept.
    problem: usize,
    exact_rejection: bool,
}

#[derive(Clone, Debug, Default)]
struct ParsedDocuments {
    chunks: ManifestChunks,
    errors: Vec<ChunkParseError>,
}

impl ParsedDocuments {
    /// Whether the reader refused the chunk that holds `span`: nothing in it is placed.
    fn refused(&self, span: Span) -> bool {
        self.errors
            .iter()
            .any(|err| err.scope.start <= span.start && span.end <= err.scope.end)
    }
}

impl LayoutBuilder<'_> {
    fn feasible(&self, ambient: &Predicate, condition: &Predicate) -> bool {
        self.memo
            .may_be_true(Predicate::all(vec![ambient.clone(), condition.clone()]))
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

    #[tracing::instrument(skip_all)]
    fn recover_multiline(
        &mut self,
        skeleton: &mut Skeleton,
        terms: &[NodeRef],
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
            return self
                .syntax
                .documents(skeleton, self.output)
                .map(|parsed| parsed.chunks.owned)
                .unwrap_or_default();
        }
        Vec::new()
    }

    fn seal_layout(&mut self, context: LayoutContext, chunks: ManifestChunks) {
        let LayoutContext {
            mut skeleton,
            terms,
            without_marker,
            selections,
            condition,
        } = context;
        let empty = skeleton.text.trim().is_empty();
        self.markers.record(&skeleton, &terms, &selections);
        self.markers.record_nodes(&without_marker);
        let mut failures = Vec::new();
        let refusal = chunks.refusal(&selections);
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
        if matches!(self.output, FileOutput::Manifest)
            && !empty
            && owned_documents.is_empty()
            && !selections.iter().any(|selection| selection.local)
        {
            owned_documents = self.recover_multiline(&mut skeleton, &terms);
        }
        let mut documents = Vec::new();
        for document in owned_documents {
            let (document, invalid) = self.seal_document(document, &terms, &selections);
            failures.extend(invalid);
            // Recovery proves only irreversible lexical failure, not resource placement.
            if !recovered {
                documents.push(document);
            }
        }
        self.layouts.push(Layout {
            condition,
            documents,
            placeholders: skeleton
                .segments
                .iter()
                .filter(|segment| segment.placeholder)
                .count(),
            invalid: failures,
            terms,
        });
    }
    fn seal_document(
        &mut self,
        mut document: DocumentLayout,
        terms: &[NodeRef],
        selections: &[SelectedSpan],
    ) -> (DocumentLayout, Vec<QuotedFailure>) {
        let ambient = selections.iter().filter(|selection| {
            !selection.local
                && selection.range.start <= document.scope.end
                && document.scope.start <= selection.range.end
        });
        document.condition = self.memo.normalize(Predicate::all(
            std::iter::once(self.root_condition.clone())
                .chain(ambient.clone().map(|span| span.condition.clone()))
                .collect(),
        ));
        document.selections = selections
            .iter()
            .filter(|span| span.local)
            .chain(ambient.filter(|span| {
                span.condition.contains_approximation() || span.capability.is_some()
            }))
            .filter_map(|span| span.in_document(&document))
            .collect();
        document.serializations = serialization_sites(
            &document,
            terms,
            &mut self.lexical,
            self.memo,
            matches!(self.output, FileOutput::Manifest),
        );
        let doc_bound_ranges = super::validity::positive_range_collections(&document.condition);
        let result = quoted_tokens(
            &document,
            terms,
            &mut self.lexical,
            &doc_bound_ranges,
            self.memo,
            self.chain,
        );
        document.boundaries = result.boundaries;
        (document, result.invalid)
    }
}

impl LayoutContext {
    fn empty() -> Self {
        Self {
            skeleton: Skeleton {
                text: String::new(),
                segments: Vec::new(),
            },
            terms: Vec::new(),
            without_marker: Vec::new(),
            selections: Vec::new(),
            condition: Predicate::True,
        }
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
        if start.saturating_add(expanded) > superpose::MAX_SKELETON_BYTES {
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

type FrozenKey = (*const super::HeapVersion, *const ValueNode);

#[derive(Default)]
struct SyntaxContexts {
    /// Holds the `FrozenValue` alongside its spelling so its `Rc<HeapVersion>` and `Rc<ValueNode>`
    /// allocations cannot be freed and reallocated at the same address while cached.
    frozen: RefCell<ahash::AHashMap<FrozenKey, (FrozenValue, Rc<FrozenSpelling>)>>,
    frozen_bytes: Cell<usize>,
    entries: ahash::AHashMap<(Skeleton, FileOutput), Option<ParsedDocuments>>,
    bytes: usize,
    chunks:
        ahash::AHashMap<Skeleton, Result<Rc<YamlOwnership>, helm_schema_syntax::OwnershipError>>,
    chunk_bytes: usize,
}

impl SyntaxContexts {
    fn frozen_spelling(&self, value: &FrozenValue) -> Rc<FrozenSpelling> {
        let key = (Rc::as_ptr(&value.heap), Rc::as_ptr(&value.value.node));
        if let Some((_, spelling)) = self.frozen.borrow().get(&key) {
            return Rc::clone(spelling);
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
        let spelling = Rc::new(FrozenSpelling {
            independent: text.is_some() && !dependent && value.inputs().is_empty(),
            text,
            serializer: OnceCell::new(),
        });
        let cost = spelling.text.as_ref().map_or(0, String::len);
        let bytes = self.frozen_bytes.get().saturating_add(cost);
        let mut frozen = self.frozen.borrow_mut();
        if frozen.len() < 1024 && bytes <= 1024 * 1024 {
            self.frozen_bytes.set(bytes);
            frozen.insert(key, (value.clone(), Rc::clone(&spelling)));
        }
        spelling
    }

    fn parse_chunk(
        &mut self,
        document: Skeleton,
    ) -> Result<Rc<YamlOwnership>, helm_schema_syntax::OwnershipError> {
        if let Some(cached) = self.chunks.get(&document) {
            return cached.clone();
        }
        let parsed = helm_schema_syntax::first_document_ownership_with_error_line(document.clone())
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

    #[tracing::instrument(skip_all, name = "syntax_context", fields(cache_hit = tracing::field::Empty))]
    fn documents(&mut self, skeleton: &Skeleton, output: FileOutput) -> Option<ParsedDocuments> {
        let cache_key = (skeleton.clone(), output);
        if let Some(cached) = self.entries.get(&cache_key) {
            tracing::Span::current().record("cache_hit", true);
            return cached.clone();
        }
        tracing::Span::current().record("cache_hit", false);
        let documents = self.parse_documents(&cache_key.0, output);
        let doc_cost = documents_cache_cost(documents.as_ref().map(|parsed| &parsed.chunks));
        // Cache only syntax; execution guards and lexical boundaries remain with each layout.
        let cost = skeleton_key_cost(&cache_key.0).saturating_add(doc_cost);
        if self.entries.len() < 2048 && self.bytes.saturating_add(cost) <= 16 * 1024 * 1024 {
            self.bytes += cost;
            self.entries.insert(cache_key, documents.clone());
        }
        documents
    }

    #[tracing::instrument(skip_all)]
    fn parse_documents(
        &mut self,
        skeleton: &Skeleton,
        output: FileOutput,
    ) -> Option<ParsedDocuments> {
        if matches!(output, FileOutput::YamlDocument) {
            let mut parsed = ParsedDocuments::default();
            if skeleton.text.trim().is_empty() {
                return Some(parsed);
            }
            match self.parse_chunk(skeleton.clone()) {
                Ok(ownership) => {
                    let doc_end = ownership
                        .nodes
                        .first()
                        .map_or(skeleton.text.len(), |root| root.span.end);
                    let trailing_content = has_trailing_yaml_tokens(&skeleton.text, doc_end);
                    let (ownership, scope_end) = if trailing_content {
                        let Some(first_doc) = slice_skeleton_prefix(skeleton, doc_end) else {
                            return Some(parsed);
                        };
                        let Ok(first_ownership) = self.parse_chunk(first_doc) else {
                            return Some(parsed);
                        };
                        (first_ownership, doc_end)
                    } else {
                        (ownership, skeleton.text.len())
                    };
                    parsed.chunks.owned.push(DocumentLayout {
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
                        slots: BTreeMap::new(),
                    });
                }
                Err(err) => {
                    parsed.errors.push(ChunkParseError {
                        scope: Span::new(0, skeleton.text.len()),
                        offset: 0,
                        line: err.line,
                        problem: err.offset.unwrap_or(0),
                        exact_rejection: false,
                    });
                }
            }
            return Some(parsed);
        }
        let ranges = helm_schema_syntax::split_manifest_ranges(&skeleton.text);
        let mut parsed = ParsedDocuments::default();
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
            match self.parse_chunk(document) {
                Ok(ownership) => {
                    parsed.chunks.owned.push(DocumentLayout {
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
                        slots: BTreeMap::new(),
                    });
                }
                Err(err) => {
                    let exact_rejection = exact_prefix
                        && skeleton.text.get(chunk_start..end).is_some_and(|text| {
                            helm_schema_syntax::manifest_chunk_rejection(text) == Some(true)
                        });
                    if exact_rejection {
                        parsed.chunks.rejected.push(scope);
                    }
                    parsed.errors.push(ChunkParseError {
                        scope,
                        offset: chunk_start,
                        line: err.line,
                        problem: chunk_start + err.offset.unwrap_or(0),
                        exact_rejection,
                    });
                }
            }
        }
        Some(parsed)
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
            (range.start < to).then(|| SkeletonSegment {
                range: Span::new(range.start, to),
                piece,
                placeholder,
            })
        })
        .collect();
    Some(Skeleton {
        text: text.to_owned(),
        segments,
    })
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
            (from < to).then(|| SkeletonSegment {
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

fn marker_ranges(text: &str) -> Vec<Span> {
    text.match_indices(REMOVED_MARKER)
        .map(|(start, marker)| Span::new(start, start + marker.len()))
        .collect()
}

impl MarkerProvenance {
    fn record(&mut self, skeleton: &Skeleton, terms: &[NodeRef], selections: &[SelectedSpan]) {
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
        for span in marker_ranges(&skeleton.text) {
            mark(span);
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
        // Omitting or duplicating a local span can abut its edges into `<no value>`.
        for sel in selections
            .iter()
            .filter(|sel| sel.local && sel.range.start < sel.range.end)
        {
            let Span { start: a, end: b } = sel.range;
            for (left, right) in [(a, b), (b, a)] {
                if let (Some(before), Some(after)) =
                    (skeleton.text.get(..left), skeleton.text.get(right..))
                {
                    for length in 1..REMOVED_MARKER.len() {
                        if before.ends_with(&REMOVED_MARKER[..length])
                            && after.starts_with(&REMOVED_MARKER[length..])
                        {
                            mark(Span::new(left - length, left));
                            mark(Span::new(right, right + REMOVED_MARKER.len() - length));
                        }
                    }
                }
            }
        }
        for index in affected {
            let Some(term) = terms.get(index) else {
                self.incomplete = true;
                continue;
            };
            self.record_nodes(std::slice::from_ref(term));
        }
    }

    fn record_nodes(&mut self, nodes: &[NodeRef]) {
        for reference in nodes {
            let ids: Vec<_> = reference
                .node()
                .into_iter()
                .flat_map(|node| node.occurrences.iter())
                .chain(reference.context.iter())
                .copied()
                .collect();
            self.incomplete |= ids.is_empty();
            self.affected.extend(ids);
        }
    }
}

fn may_be_stripped(text: &str) -> bool {
    text.contains(REMOVED_MARKER)
        || (!text.is_empty() && REMOVED_MARKER.contains(text))
        || ends_with_marker_prefix(text)
        || starts_with_marker_suffix(text)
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
    output: FileOutput,
    input_paths: &'a super::input_paths::InputPaths,
    input_objects: &'a BTreeMap<ValuesPath, super::InputBacking>,
    map_depth: usize,
}

impl<'a> LexicalTransfers<'a> {
    fn new(
        output: FileOutput,
        input_paths: &'a super::input_paths::InputPaths,
        input_objects: &'a BTreeMap<ValuesPath, super::InputBacking>,
    ) -> Self {
        Self {
            output,
            values: AHashMap::new(),
            transformed_values: AHashMap::new(),
            buffers: AHashMap::new(),
            remaining: TOKEN_WORK,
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
            self.known_text(state, text, memo)
        } else if let Some(path) = lexical_range_key(node) {
            quoted::range_key(state, path, &[])
        } else if let Some(states) = domain_states(value, state, &[]) {
            states
        } else if let Some(states) = scalar_type_states(node.as_ref(), state, &initial, memo) {
            states
        } else if let Some(derivation) = value.value.operation_preimage() {
            self.derived(derivation, state, memo)
        } else if let Some(path) = value.identity() {
            quoted::printed_input(state, path, value.go_type(), &[], memo)
        } else if let Some(text) = value.exact_text() {
            self.known_text(state, &text, memo)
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
                    select_facts(decision, branches, |guard| memo.normalize(guard))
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

    /// The states behind a text that is known.
    ///
    /// Helm deletes each whole `<no value>` from a rendered file, so a missing value leaves the
    /// reader where it was.
    /// An edit or a decoder still sees it.
    fn known_text(&self, state: LexicalState, text: &str, memo: &PredicateMemo) -> States {
        let initial = States::from([(state, Predicate::True)]);
        if !matches!(self.output, FileOutput::Manifest) || state.is_closed_sublanguage() {
            return quoted::literal(initial, text, memo);
        }
        text.split(REMOVED_MARKER).fold(initial, |states, piece| {
            quoted::literal(states, piece, memo)
        })
    }

    fn derived(
        &mut self,
        derivation: &super::relationship::Derivation,
        state: LexicalState,
        memo: &PredicateMemo,
    ) -> States {
        if let Some((text, before)) = derivation.substring_source() {
            let piece = quoted::EditedOp::Substring;
            return self.edited_value(text, state, piece, before.as_slice(), &[], memo);
        }
        match &derivation.operation {
            ValueOperation::Item(Item::MergedKey(merged)) => {
                quoted::merged_range_key(state, merged)
            }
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
                        | LexicalState::BlockLine
                        | LexicalState::PlainStart
                        | LexicalState::Plain
                        | LexicalState::PlainColon
                        | LexicalState::FlowPlainStart
                        | LexicalState::FlowPlain
                        | LexicalState::FlowPlainColon
                        | LexicalState::TruncatableWord
                        | LexicalState::FlowTruncatableWord
                        | LexicalState::Inline
                        | LexicalState::OptionalScalar
                        | LexicalState::TrimInlineStart
                        | LexicalState::TrimInline
                ) {
                    quoted::literal(BTreeMap::from([(state, Predicate::True)]), "0", memo)
                } else {
                    States::new()
                }
            }
            super::relationship::ValueOperation::Join { separator } => {
                self.joined(&derivation.source, separator, state, memo)
            }
            super::relationship::ValueOperation::Trim => self.edited_value(
                &derivation.source,
                state,
                quoted::EditedOp::Trim,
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
            | super::relationship::ValueOperation::Length(_)
            | super::relationship::ValueOperation::Keys
            | super::relationship::ValueOperation::IntProgression { nonempty: _ }
            | super::relationship::ValueOperation::Substring
            | super::relationship::ValueOperation::StringParameter(_)
            | super::relationship::ValueOperation::SplitMap { separator: _ }
            | super::relationship::ValueOperation::SplitLiteral { separator: _ }
            | super::relationship::ValueOperation::SplitSegment(_)
            | super::relationship::ValueOperation::DecodedMember(_)
            | super::relationship::ValueOperation::Numeric(_)
            | super::relationship::ValueOperation::Descriptor { kind_only: _ }
            | super::relationship::ValueOperation::Item(_)
            | super::relationship::ValueOperation::Member(_)
            | super::relationship::ValueOperation::Copy
            | super::relationship::ValueOperation::Pick(_)
            | super::relationship::ValueOperation::SequenceParts(_)
            | super::relationship::ValueOperation::MergedParts { post_heap: _ }
            | super::relationship::ValueOperation::JoinedParts {
                join_id: _,
                unknown_writes: _,
                input_path: _,
                layers: _,
            }
            | super::relationship::ValueOperation::Summarized(_) => States::new(),
        }
    }

    /// Where a container read from the input still holds what the document gave it.
    fn unchanged_guard(&mut self, source: &FrozenValue, memo: &PredicateMemo) -> Option<Predicate> {
        let Some(path) = source.identity().filter(|_| {
            matches!(
                source.go_type(),
                super::kinds::GoType::Map
                    | super::kinds::GoType::Slice
                    | super::kinds::GoType::Unknown
            )
        }) else {
            return Some(Predicate::True);
        };
        let mut query = super::relationship::RelationshipQuery::new(
            self.input_objects,
            memo,
            self.remaining.min(1024),
        );
        let guard = query.original_unchanged_guard(path, &source.heap);
        self.remaining = self.remaining.saturating_sub(query.work());
        guard
    }

    fn joined(
        &mut self,
        source: &FrozenValue,
        separator: &str,
        state: LexicalState,
        memo: &PredicateMemo,
    ) -> States {
        if let ValueNode::Select { decision, yes, no } = source.value.node.as_ref() {
            let Some(remaining) = self.remaining.checked_sub(1) else {
                return States::new();
            };
            self.remaining = remaining;
            let branches = [yes, no].map(|branch| {
                let branch = FrozenValue::at(Rc::clone(&source.heap), branch.clone());
                self.joined(&branch, separator, state, memo)
            });
            return select_facts(decision, branches, |guard| memo.normalize(guard));
        }
        let Some(path) = source.identity().filter(|path| {
            !path
                .segments()
                .any(helm_schema_core::Segment::is_each_member)
        }) else {
            return States::new();
        };
        let Some(unchanged) = self.unchanged_guard(source, memo) else {
            return States::new();
        };
        let mut states = quoted::joined_input(state, path, separator, memo);
        for condition in states.values_mut() {
            *condition = memo.normalize(Predicate::all(vec![condition.clone(), unchanged.clone()]));
        }
        states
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
            return select_facts(decision, branches, |guard| memo.normalize(guard));
        }
        let path = source.identity();
        let Some(unchanged_guard) = self.unchanged_guard(source, memo) else {
            return States::new();
        };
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
                && !super::validity::predicate_about_one_round(guard)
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
        // An edit that is not executed here still has a known source for its plan.
        if let Some(text) = value.exact_text()
            && let Some(text) = transforms
                .iter()
                .try_fold(text, |text, transform| transform.apply(&text, 4096))
        {
            return quoted::literal(BTreeMap::from([(state, Predicate::True)]), &text, memo);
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
            return select_facts(decision, branches, |guard| memo.normalize(guard));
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
            return quoted::printed_input(state, path, value.go_type(), transforms, memo);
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
        if let Some((text, before)) = derivation.substring_source() {
            let piece = quoted::EditedOp::Substring;
            return self.edited_value(text, state, piece, before.as_slice(), transforms, memo);
        }
        match &derivation.operation {
            super::relationship::ValueOperation::Trim => self.edited_value(
                &derivation.source,
                state,
                quoted::EditedOp::Trim,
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
            | super::relationship::ValueOperation::Length(_)
            | super::relationship::ValueOperation::Keys
            | super::relationship::ValueOperation::IntProgression { nonempty: _ }
            | super::relationship::ValueOperation::Substring
            | super::relationship::ValueOperation::StringParameter(_)
            | super::relationship::ValueOperation::SplitMap { separator: _ }
            | super::relationship::ValueOperation::SplitLiteral { separator: _ }
            | super::relationship::ValueOperation::SplitSegment(_)
            | super::relationship::ValueOperation::Join { separator: _ }
            | super::relationship::ValueOperation::DecodedMember(_)
            | super::relationship::ValueOperation::Numeric(_)
            | super::relationship::ValueOperation::Descriptor { kind_only: _ }
            | super::relationship::ValueOperation::Item(_)
            | super::relationship::ValueOperation::Member(_)
            | super::relationship::ValueOperation::Copy
            | super::relationship::ValueOperation::Pick(_)
            | super::relationship::ValueOperation::SequenceParts(_)
            | super::relationship::ValueOperation::MergedParts { post_heap: _ }
            | super::relationship::ValueOperation::JoinedParts {
                join_id: _,
                unknown_writes: _,
                input_path: _,
                layers: _,
            }
            | super::relationship::ValueOperation::Summarized(_) => States::new(),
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
            strings: _,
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

    fn quote_text(
        &mut self,
        value: &FrozenValue,
        state: LexicalState,
        memo: &PredicateMemo,
    ) -> States {
        // Go's %q escapes line breaks, and a skipped nil prints nothing.
        if state == LexicalState::BlockLine || state.is_absorbing() {
            return States::from([(state, Predicate::True)]);
        }
        // Sprig skips nil interfaces; typed nil maps and slices still print.
        let nil = match value.value.operation_preimage().map(|d| &d.operation) {
            Some(ValueOperation::Item(Item::MergedValue(merged))) => Some(merged.nil_at_entry()),
            _ if value.go_type() == super::kinds::GoType::Unknown => {
                value.identity().and_then(quoted::member_nil)
            }
            _ => None,
        }
        .or_else(|| super::text::quote_nil_condition(value).map(Bounds::exact));
        let Bounds { must, may } = nil.unwrap_or_else(Bounds::unknown);
        let mut result = States::new();
        if state == LexicalState::PlainStart && must != may {
            // It prints nothing or one closed scalar, and either stays on its line.
            let undecided = Predicate::all(vec![may.clone(), must.negated()]);
            quoted::merge(&mut result, LexicalState::OptionalScalar, undecided, memo);
        }
        quoted::merge(&mut result, state, must, memo);
        // Go quoting adds double quotes and escapes, but leaves apostrophes alone.
        if state == LexicalState::Single
            && let Some(safe) = self
                .value(value, LexicalState::SingleSafe, memo)
                .remove(&LexicalState::SingleSafe)
        {
            quoted::merge(&mut result, state, safe, memo);
        }
        if matches!(
            state,
            LexicalState::PlainStart | LexicalState::FlowPlainStart
        ) {
            quoted::merge(&mut result, LexicalState::Closed, may.negated(), memo);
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
                        | LexicalState::BlockLine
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
                        | LexicalState::Inline
                        | LexicalState::OptionalScalar
                        | LexicalState::TrimInlineStart
                        | LexicalState::TrimInline
                ) {
                    quoted::literal(initial, "0", memo)
                } else {
                    States::new()
                }
            }
            crate::function_semantics::OutputAlphabet::Base64 => match state {
                LexicalState::Double
                | LexicalState::DoubleSafe
                | LexicalState::Single
                | LexicalState::SingleSafe
                | LexicalState::BlockLine
                | LexicalState::Plain
                | LexicalState::TruncatableWord
                | LexicalState::FlowTruncatableWord
                | LexicalState::Inline
                | LexicalState::OptionalScalar
                | LexicalState::TrimInlineStart
                | LexicalState::TrimInline => {
                    let end = state.behind_a_word().into_iter();
                    end.map(|end| (end, Predicate::True)).collect()
                }
                // Its first character may be `+`, `/` or `=`, and an empty text prints nothing.
                LexicalState::PlainStart => {
                    States::from([(LexicalState::OptionalScalar, Predicate::True)])
                }
                LexicalState::PlainDash | LexicalState::PlainDashes | LexicalState::PlainColon => {
                    States::from([(LexicalState::Inline, Predicate::True)])
                }
                _ => States::new(),
            },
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
            super::text::TextTerm::Quote { value } => self.quote_text(value, state, memo),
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
            | YamlNodeKind::BlockScalar { indent: _ }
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
                        && !super::validity::predicate_about_one_round(guard)
                    {
                        quoted::merge(&mut states, plan.target_end, guard.clone(), memo);
                    }
                }
            }
            states
        } else {
            self.transfer_parts(buffer, state, transforms, memo)
        };
        if self.remaining > 0 {
            self.buffers
                .insert(key, (Rc::clone(buffer), states.clone()));
        }
        states
    }

    fn transfer_parts(
        &mut self,
        buffer: &TextBuffer,
        state: LexicalState,
        transforms: &[super::relationship::TextTransform],
        memo: &PredicateMemo,
    ) -> States {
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
                select_facts(decision, branches, |guard| memo.normalize(guard))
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
            select_facts(decision, branches, |guard| memo.normalize(guard))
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
                    return self.known_text(state, text, memo);
                }
                quoted::mapped_text(text, transforms).map_or_else(States::new, |text| {
                    quoted::literal(BTreeMap::from([(state, Predicate::True)]), &text, memo)
                })
            }
            TextPart::Unknown(_) => States::new(),
            TextPart::Repeat(repeat) => {
                // Zero copies leave the reader where it started. Each possible
                // iteration, including one ending in break, must do the same.
                let mut guards = Vec::new();
                for body in repeat.bodies.iter().chain(&repeat.breaks) {
                    let mut ends = self.transfer_parts(body, state, transforms, memo);
                    let Some(guard) = ends.remove(&state) else {
                        return States::new();
                    };
                    let guard = super::validity::under_approximate_unbound_wildcards(
                        &guard,
                        &BTreeSet::new(),
                    );
                    if guard == Predicate::False {
                        return States::new();
                    }
                    guards.push(guard);
                }
                States::from([(state, memo.normalize(Predicate::all(guards)))])
            }
            TextPart::Select { decision, yes, no } => {
                let branches =
                    [yes, no].map(|branch| self.transfer_buffer(branch, state, transforms, memo));
                select_facts(decision, branches, |guard| memo.normalize(guard))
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
                | LexicalState::BlockLine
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
                | LexicalState::Inline
                | LexicalState::OptionalScalar
                | LexicalState::TrimInlineStart
                | LexicalState::TrimInline
        ),
        super::ScalarType::Int | super::ScalarType::Int64 | super::ScalarType::Float64 => matches!(
            state,
            LexicalState::Double
                | LexicalState::DoubleSafe
                | LexicalState::Single
                | LexicalState::SingleSafe
                | LexicalState::BlockLine
                | LexicalState::PlainStart
                | LexicalState::Plain
                | LexicalState::PlainColon
                | LexicalState::FlowPlainStart
                | LexicalState::FlowPlain
                | LexicalState::FlowPlainColon
                | LexicalState::TruncatableWord
                | LexicalState::FlowTruncatableWord
                | LexicalState::Inline
                | LexicalState::OptionalScalar
                | LexicalState::TrimInlineStart
                | LexicalState::TrimInline
        ),
        super::ScalarType::Invalid | super::ScalarType::Nil | super::ScalarType::String => {
            return None;
        }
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
    // Most later uses of an input fail only where an earlier use already did.
    let claim = Predicate::all(vec![active.clone(), failure.clone()]);
    let mut stated = prefix::chained_about(prefix, &claim.value_paths());
    if !stated.is_empty() {
        stated.push(claim);
        if memo.normalize(Predicate::all(stated)) == Predicate::False {
            return;
        }
    }
    let condition = memo.normalize(Predicate::all(vec![
        prefix.clone(),
        active.clone(),
        failure.clone(),
    ]));
    let condition = memo.normalize(super::validity::under_approximate(&condition));
    if condition != Predicate::False {
        failures.push(QuotedFailure {
            key: failure,
            condition,
        });
    }
}

struct QuotedState<'a> {
    /// The document's running prefix, stated in `chain` where one is given.
    prefix: Predicate,
    chain: Option<&'a super::Arena>,
    /// The innermost local range being read, with the prefix its members add to.
    repeat: Option<(Span, Predicate)>,
    boundaries: Vec<PrefixBoundary>,
    invalid: Vec<QuotedFailure>,
}

fn enclosing_local_range(selections: &[SelectedSpan], span: Span) -> Option<Span> {
    selections
        .iter()
        .filter(|selection| {
            selection.local
                && (selection.repeat
                    || !super::validity::positive_range_collections(&selection.condition)
                        .is_empty())
                && selection.range.start <= span.start
                && span.end <= selection.range.end
        })
        .max_by_key(|selection| selection.range.end.saturating_sub(selection.range.start))
        .map(|selection| selection.range)
}

fn enclosing_item_span(owned: &YamlOwnership, span: Span) -> Option<Span> {
    owned
        .nodes
        .iter()
        .filter(|node| {
            node.kind == YamlNodeKind::Item
                && node.span.start <= span.start
                && span.end <= node.span.end
        })
        .min_by_key(|node| node.span.end.saturating_sub(node.span.start))
        .map(|node| node.span)
}

fn sync_repeat_scope(
    state: &mut QuotedState<'_>,
    owned: &YamlOwnership,
    selections: &[SelectedSpan],
    span: Span,
    allow_item_scope: bool,
) {
    let target = enclosing_local_range(selections, span)
        .or_else(|| {
            state
                .repeat
                .as_ref()
                .map(|(old_span, _)| *old_span)
                .filter(|old_span| old_span.start <= span.start && span.end <= old_span.end)
        })
        .or_else(|| {
            allow_item_scope
                .then(|| enclosing_item_span(owned, span))
                .flatten()
        });
    let QuotedState {
        prefix: doc_prefix,
        chain: _,
        repeat: repeat_scope,
        boundaries,
        invalid: _,
    } = state;
    if let Some((old_span, _)) = *repeat_scope
        && target != Some(old_span)
    {
        *repeat_scope = None;
        boundaries.push(PrefixBoundary {
            span: Span::new(old_span.end, old_span.end),
            preserved: doc_prefix.clone(),
            self_preserved: doc_prefix.clone(),
        });
    }
    if let Some(new_span) = target
        && repeat_scope.is_none()
    {
        *repeat_scope = Some((new_span, doc_prefix.clone()));
    }
}

fn flush_repeat_scope(state: &mut QuotedState<'_>) {
    let QuotedState {
        prefix: doc_prefix,
        chain: _,
        repeat: repeat_scope,
        boundaries,
        invalid: _,
    } = state;
    if let Some((old_span, _)) = repeat_scope.take() {
        boundaries.push(PrefixBoundary {
            span: Span::new(old_span.end, old_span.end),
            preserved: doc_prefix.clone(),
            self_preserved: doc_prefix.clone(),
        });
    }
}

fn active_prefix<'s>(state: &'s QuotedState<'_>) -> &'s Predicate {
    state
        .repeat
        .as_ref()
        .map_or(&state.prefix, |(_, repeat_prefix)| repeat_prefix)
}

fn close_quoted_boundary(
    context: (
        &YamlOwnership,
        &[SelectedSpan],
        &BTreeSet<ValuesPath>,
        &PredicateMemo,
    ),
    span: Span,
    active: &Predicate,
    preserved: &Predicate,
    consumed: &mut usize,
    state: &mut QuotedState<'_>,
) {
    let (owned, selections, doc_bound_ranges, memo) = context;
    sync_repeat_scope(
        state,
        owned,
        selections,
        span,
        super::validity::predicate_about_one_round(preserved),
    );
    let QuotedState {
        prefix: doc_prefix,
        chain,
        repeat: repeat_scope,
        boundaries,
        invalid: _,
    } = state;
    let current = repeat_scope
        .as_ref()
        .map_or(&*doc_prefix, |(_, repeat_prefix)| repeat_prefix);
    let self_preserved = if *preserved != Predicate::True && *active != Predicate::False {
        let local = if repeat_scope.is_some() {
            super::validity::under_approximate(preserved)
        } else {
            super::validity::under_approximate_unbound_wildcards(preserved, doc_bound_ranges)
        };
        let inner_active = inner_selection_guard(selections, span, &owned.skeleton.text);
        let inactive = inner_active.negated();
        let survival_raw = memo.normalize(Predicate::Or(vec![inactive.clone(), preserved.clone()]));
        if survival_raw == Predicate::True {
            current.clone()
        } else {
            let at_site = if prefix::implies(current, &local, memo) {
                current.clone()
            } else {
                memo.normalize(Predicate::all(vec![current.clone(), local]))
            };
            if let Some((_, repeat_prefix)) = repeat_scope.as_mut() {
                // Sibling fields inside the same local `range` share its `EachMember` binder,
                // so keep same-loop wildcards inside `repeat_prefix`.
                let inactive_inner = super::validity::under_approximate(&inactive);
                let preserved_inner = super::validity::under_approximate(preserved);
                let skip_inner = prefix::implies(repeat_prefix, &inactive_inner, memo)
                    || prefix::implies(repeat_prefix, &preserved_inner, memo);
                if !skip_inner {
                    let survival_inner = super::validity::under_approximate(&survival_raw);
                    if !prefix::implies(repeat_prefix, &survival_inner, memo) {
                        *repeat_prefix = memo
                            .normalize(Predicate::all(vec![repeat_prefix.clone(), survival_inner]));
                    }
                }
            }
            // `doc_prefix` guards later document siblings outside any local `range` (including
            // ranges embedded inside block scalars): strip any `EachMember` wildcard whose
            // collection is not bound across the entire document.
            let inactive_doc =
                super::validity::under_approximate_unbound_wildcards(&inactive, doc_bound_ranges);
            let preserved_doc =
                super::validity::under_approximate_unbound_wildcards(preserved, doc_bound_ranges);
            let survival_doc = super::validity::under_approximate_unbound_wildcards(
                &survival_raw,
                doc_bound_ranges,
            );
            let skip_doc = prefix::implies(doc_prefix, &inactive_doc, memo)
                || prefix::implies(doc_prefix, &preserved_doc, memo);
            if !skip_doc && !prefix::implies(doc_prefix, &survival_doc, memo) {
                *doc_prefix = prefix::extend(doc_prefix, survival_doc, *chain, memo);
            }
            at_site
        }
    } else {
        current.clone()
    };
    let next_prefix = repeat_scope
        .as_ref()
        .map_or(&*doc_prefix, |(_, repeat_prefix)| repeat_prefix)
        .clone();
    boundaries.push(PrefixBoundary {
        span,
        preserved: next_prefix,
        self_preserved,
    });
    *consumed = span.end;
}

fn process_quoted_scalar(
    owned: &YamlOwnership,
    node: &helm_schema_syntax::YamlNode,
    style: ScalarStyle,
    terms: &[NodeRef],
    lexical: &mut LexicalTransfers,
    context: (&[SelectedSpan], &BTreeSet<ValuesPath>, &PredicateMemo, bool),
    progress: (&mut usize, &mut QuotedState<'_>),
) -> Predicate {
    let (selections, doc_bound_ranges, memo, collect_scalar_failures) = context;
    let collect_scalar_failures =
        collect_scalar_failures && !in_decoded_text(selections, node.span);
    let (consumed, state) = progress;
    sync_repeat_scope(state, owned, selections, node.span, false);
    let closed = match style {
        ScalarStyle::DoubleQuoted => LexicalState::Closed,
        ScalarStyle::SingleQuoted => LexicalState::SingleEnd,
        ScalarStyle::Plain => LexicalState::Plain,
    };
    let active = selection_guard(selections, node.span);
    let mut states = token_query(lexical, owned, terms, node.span.start, |lexical| {
        lexical.token(owned, node, terms, memo)
    });
    if collect_scalar_failures {
        let flow = token_query(lexical, owned, terms, node.span.start, |lexical| {
            lexical.flow_tail(owned, node, terms, &states, memo)
        });
        let prefix = active_prefix(state).clone();
        push_quoted_failure(&mut state.invalid, &prefix, &active, flow, memo);
        for failure in token_failures(owned, node, &mut states) {
            push_quoted_failure(&mut state.invalid, &prefix, &active, failure, memo);
        }
    } else {
        // Still strip failure states (including implicit block-key PlainStart) before
        // extracting the disjoint preservation guard.
        let _ = token_failures(owned, node, &mut states);
    }
    // A key or a whole document that reads as something else moves the lines behind it.
    if node.key || block_parent(owned, node).is_none_or(|parent| parent == YamlNodeKind::Document) {
        states.remove(&LexicalState::Inline);
        states.remove(&LexicalState::OptionalScalar);
    }
    // Helm stops at a mistake in a file, but a decoder returns an error in place of every field.
    if lexical.output == FileOutput::YamlDocument || in_decoded_text(selections, node.span) {
        for end in [
            LexicalState::Inline,
            LexicalState::PlainColon,
            LexicalState::FlowPlainColon,
        ] {
            states.remove(&end);
        }
    }
    let closed_quote = if node.key {
        Predicate::False
    } else {
        Predicate::all(vec![
            active.clone(),
            Predicate::Or(
                [LexicalState::SingleEnd, LexicalState::Closed]
                    .iter()
                    .filter_map(|end| states.get(end).cloned())
                    .collect(),
            ),
        ])
    };
    // What every member of a loop passes has to be seen before the loop forgets which one it read.
    let preserved = memo.normalize(token_preservation(&mut states, style, closed));
    record_unpreserved_scalar(owned, node.span, terms, &active, &preserved, memo);
    close_quoted_boundary(
        (owned, selections, doc_bound_ranges, memo),
        node.span,
        &active,
        &preserved,
        consumed,
        state,
    );
    closed_quote
}

fn process_quoted_transfer(
    context: SerializationSiteContext<'_>,
    transfer: &SerializationTransfer,
    placement: Option<&NestedSlot>,
    consumed: &mut usize,
    state: &mut QuotedState<'_>,
) {
    let SerializationSiteContext {
        document,
        doc_bound_ranges,
        memo,
        closed,
    } = context;
    let owned = &document.ownership;
    let selections = &document.selections;
    sync_repeat_scope(state, owned, selections, transfer.span, false);
    let active = selection_guard(selections, transfer.span);
    if !in_decoded_text(selections, transfer.span) {
        let prefix = active_prefix(state).clone();
        if placement.is_some() {
            for (guard, path) in &transfer.lines {
                let starts = States::from([
                    (LexicalState::LineStart, Predicate::True),
                    (LexicalState::AfterQuote, closed.clone()),
                ]);
                let mut ends = quoted::input(starts, path, memo);
                if let Some(word) = ends.remove(&LexicalState::LineWord) {
                    push_quoted_failure(
                        &mut state.invalid,
                        &prefix,
                        &active,
                        Predicate::all(vec![guard.clone(), word]),
                        memo,
                    );
                }
            }
        }
        push_quoted_failure(
            &mut state.invalid,
            &prefix,
            &active,
            transfer.invalid.clone(),
            memo,
        );
    }
    let preserved = placement.map_or_else(
        || transfer.preserved.clone(),
        |slot| {
            memo.normalize(Predicate::all(vec![
                slot.condition.clone(),
                transfer.preserved.clone(),
            ]))
        },
    );
    close_quoted_boundary(
        (owned, selections, doc_bound_ranges, memo),
        transfer.span,
        &active,
        &preserved,
        consumed,
        state,
    );
}

#[derive(Clone, Copy)]
struct SerializationSiteContext<'a> {
    closed: &'a Predicate,
    document: &'a DocumentLayout,
    doc_bound_ranges: &'a BTreeSet<ValuesPath>,
    memo: &'a PredicateMemo,
}

fn process_serialization_site(
    node: &helm_schema_syntax::YamlNode,
    site: &SerializationSite,
    context: SerializationSiteContext<'_>,
    progress: (&mut usize, &mut QuotedState<'_>),
) -> bool {
    let SerializationSiteContext {
        document,
        doc_bound_ranges,
        memo,
        closed: _,
    } = context;
    let owned = &document.ownership;
    let selections = &document.selections;
    let (consumed, state) = progress;
    if let Some(transfer) = &site.transfer {
        process_quoted_transfer(
            context,
            transfer,
            document.slots.get(&site.piece),
            consumed,
            state,
        );
        return true;
    }
    if token_style(node.kind).is_none() {
        let span = Span::new(node.span.start, site.range.end);
        let boundary_start = span.start.min(site.range.start);
        let active = selection_guard(selections, span);
        if active != Predicate::True
            && !has_placeholder_start(&owned.skeleton, Span::new(*consumed, boundary_start))
        {
            close_quoted_boundary(
                (owned, selections, doc_bound_ranges, memo),
                span,
                &active,
                &Predicate::False,
                consumed,
                state,
            );
            return true;
        }
    }
    false
}

/// The work one query about one token may spend. A document has no total: what a token needs does
/// not depend on the tokens before it, and one that runs out loses the condition of every later
/// slot, so a total would silently end the constraints of a long file.
const TOKEN_WORK: usize = 2048;

/// Runs one query about the token at `start` under its own allowance. One that runs out is lost
/// for every input from there on.
fn token_query<R>(
    lexical: &mut LexicalTransfers<'_>,
    owned: &YamlOwnership,
    terms: &[NodeRef],
    start: usize,
    query: impl FnOnce(&mut LexicalTransfers<'_>) -> R,
) -> R {
    lexical.remaining = TOKEN_WORK;
    let result = query(lexical);
    if lexical.remaining == 0 {
        crate::losses::record_with(lost!(TokenBudget, TokenWork), || {
            token_inputs(owned, terms, Span::new(start, owned.skeleton.text.len()))
        });
    }
    result
}

#[tracing::instrument(skip_all)]
fn quoted_tokens(
    document: &DocumentLayout,
    terms: &[NodeRef],
    lexical: &mut LexicalTransfers,
    doc_bound_ranges: &BTreeSet<ValuesPath>,
    memo: &PredicateMemo,
    chain: Option<&super::Arena>,
) -> QuotedPrefix {
    let owned = &document.ownership;
    let selections = &document.selections;
    let serializations = &document.serializations;
    let collect_scalar_failures = lexical.output == FileOutput::Manifest;
    let mut consumed = 0_usize;
    let mut state = QuotedState {
        prefix: Predicate::True,
        chain,
        repeat: None,
        boundaries: Vec::new(),
        invalid: Vec::new(),
    };
    let mut closed = Predicate::False;
    for (index, node) in owned.nodes.iter().enumerate() {
        if node.span.end <= consumed {
            continue;
        }
        let token_start = segments_in(&owned.skeleton, node.span)
            .next()
            .map_or(node.span.start, |seg| seg.range.start)
            .min(node.span.start);
        if has_placeholder_start(&owned.skeleton, Span::new(consumed, token_start)) {
            break;
        }
        let previous = std::mem::replace(&mut closed, Predicate::False);
        if let Some(site) = serializations
            .binary_search_by_key(&index, |site| site.node)
            .ok()
            .and_then(|index| serializations.get(index))
            && process_serialization_site(
                node,
                site,
                SerializationSiteContext {
                    closed: &previous,
                    document,
                    doc_bound_ranges,
                    memo,
                },
                (&mut consumed, &mut state),
            )
        {
            continue;
        }
        if matches!(
            node.kind,
            YamlNodeKind::BlockScalar { .. } | YamlNodeKind::Comment
        ) {
            let guard = token_query(lexical, owned, terms, node.span.start, |lexical| {
                line_boundary(owned, node, terms, (selections, memo), lexical)
            });
            let active = selection_guard(selections, node.span);
            record_unpreserved_scalar(owned, node.span, terms, &active, &guard, memo);
            close_quoted_boundary(
                (owned, selections, doc_bound_ranges, memo),
                node.span,
                &active,
                &guard,
                &mut consumed,
                &mut state,
            );
            continue;
        }
        let Some(style) = token_style(node.kind) else {
            continue;
        };
        if !symbolic_token(owned, node, style) {
            continue;
        }
        closed = process_quoted_scalar(
            owned,
            node,
            style,
            terms,
            lexical,
            (selections, doc_bound_ranges, memo, collect_scalar_failures),
            (&mut consumed, &mut state),
        );
    }
    flush_repeat_scope(&mut state);
    let QuotedState {
        prefix: _,
        chain: _,
        repeat: _,
        boundaries,
        invalid,
    } = state;
    record_unpreserved_prefix(owned, terms, &boundaries, consumed);
    QuotedPrefix {
        invalid,
        boundaries,
    }
}

fn record_unpreserved_prefix(
    owned: &YamlOwnership,
    terms: &[NodeRef],
    boundaries: &[PrefixBoundary],
    consumed: usize,
) {
    if crate::losses::enabled() {
        // A blocked parent can stop descent before a placement query sees its children.
        // Each boundary governs the next token, until a local range restores the outer prefix.
        let mut lost = token_inputs(owned, terms, Span::new(consumed, owned.skeleton.text.len()));
        for (previous, next) in boundaries.iter().zip(boundaries.iter().skip(1)) {
            if previous.preserved == Predicate::False && previous.span.end < next.span.end {
                lost.extend(token_inputs(
                    owned,
                    terms,
                    Span::new(previous.span.end, next.span.end),
                ));
            }
        }
        if !lost.is_empty() {
            crate::losses::record(lost!(UnpreservedPrefix), &lost);
        }
    }
}

fn token_inputs(owned: &YamlOwnership, terms: &[NodeRef], span: Span) -> BTreeSet<ValuesPath> {
    segments_in(&owned.skeleton, span)
        .filter(|segment| segment.placeholder)
        .filter_map(|segment| terms.get(segment.piece)?.node())
        .flat_map(OutputNode::inputs)
        .collect()
}

fn record_unpreserved_scalar(
    owned: &YamlOwnership,
    span: Span,
    terms: &[NodeRef],
    active: &Predicate,
    preserved: &Predicate,
    memo: &PredicateMemo,
) {
    if crate::losses::enabled()
        && *active != Predicate::False
        && memo.normalize(preserved.clone()) == Predicate::False
    {
        crate::losses::record_with(lost!(UnpreservedScalar), || {
            token_inputs(owned, terms, span)
        });
    }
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
        | YamlNodeKind::BlockScalar { indent: _ }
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
            LexicalState::Inline,
            LexicalState::OptionalScalar,
            LexicalState::FlowPlain,
            LexicalState::FlowPlainStart,
            LexicalState::FlowPlainColon,
        ] {
            preserved.push(states.remove(&end).unwrap_or(Predicate::False));
        }
    }
    Predicate::Or(preserved)
}

/// The line must keep its indentation whenever this part prints. A loop
/// that crosses lines has to print the spaces again for each copy.
fn behind_block_margin(
    skeleton: &Skeleton,
    selections: &[SelectedSpan],
    piece: Span,
    indent: usize,
) -> bool {
    let Some(before) = skeleton.text.get(..piece.start) else {
        return false;
    };
    let Some((_, line)) = before.rsplit_once(helm_schema_syntax::is_yaml_line_break) else {
        return false;
    };
    let start = before.len() - line.len();
    let margin = Span::new(start, start + indent);
    line.as_bytes()
        .get(..indent)
        .is_some_and(|spaces| spaces.iter().all(|b| *b == b' '))
        && !segments_in(skeleton, margin).any(|segment| segment.placeholder)
        && selections.iter().filter(|s| s.local).all(|selection| {
            if !selection.covers(piece) {
                return !selection.overlaps(margin);
            }
            !selection.repeat
                || selection.covers(margin)
                || skeleton
                    .text
                    .get(selection.range.start..selection.range.end)
                    .is_some_and(|body| !body.contains(helm_schema_syntax::is_yaml_line_break))
        })
}

fn line_boundary(
    owned: &YamlOwnership,
    token: &helm_schema_syntax::YamlNode,
    terms: &[NodeRef],
    context: (&[SelectedSpan], &PredicateMemo),
    lexical: &mut LexicalTransfers<'_>,
) -> Predicate {
    let span = token.span;
    let (selections, memo) = context;
    let mut guards = Vec::new();
    for segment in segments_in(&owned.skeleton, span).filter(|s| s.placeholder) {
        let Some(reference) = terms.get(segment.piece) else {
            return Predicate::False;
        };
        let Some(node) = reference.node() else {
            return Predicate::False;
        };
        let stays = if let YamlNodeKind::BlockScalar { indent } = token.kind {
            let first = if behind_block_margin(&owned.skeleton, selections, segment.range, indent) {
                0
            } else {
                indent
            };
            let needed = BlockIndent {
                first,
                after_lf: indent.saturating_sub(reference.indentation),
            };
            lexical.block_part(node.content(), needed, memo)
        } else {
            // A comment ends at the first line break, even if the next line is indented.
            lexical
                .part(node.content(), LexicalState::BlockLine, &[], memo)
                .remove(&LexicalState::BlockLine)
                .unwrap_or(Predicate::False)
        };
        if stays == Predicate::True {
            continue;
        }
        let printed = Predicate::all(
            selections
                .iter()
                .filter(|s| s.local && span.start <= s.range.start && s.covers(segment.range))
                .map(|s| s.condition.clone())
                .collect(),
        );
        guards.push(Predicate::Or(vec![printed.negated(), stays]));
    }
    memo.normalize(Predicate::all(guards))
}

/// Spaces still needed on the first line and after each LF. Sprig pads
/// those positions only. A bare CR, NEL, LS or PS leaves the column unknown.
#[derive(Clone, Copy)]
struct BlockIndent {
    first: usize,
    after_lf: usize,
}

impl LexicalTransfers<'_> {
    fn block_part(
        &mut self,
        part: &TextPart,
        indent: BlockIndent,
        memo: &PredicateMemo,
    ) -> Predicate {
        let Some(next) = self.remaining.checked_sub(1) else {
            return Predicate::False;
        };
        self.remaining = next;
        match part {
            TextPart::Frozen(value) => self.block_value(value, indent, memo),
            TextPart::Bytes(text) => decided(
                text.bytes().take_while(|b| *b == b' ').count() >= indent.first
                    && text
                        .match_indices(helm_schema_syntax::is_yaml_line_break)
                        .all(|(at, end)| {
                            let Some(tail) = text.get(at + end.len()..) else {
                                return false;
                            };
                            match end {
                                "\r" => tail.starts_with('\n'),
                                "\n" => {
                                    tail.bytes().take_while(|b| *b == b' ').count()
                                        >= indent.after_lf
                                }
                                _ => false,
                            }
                        }),
            ),
            TextPart::Select { decision, yes, no } => {
                let yes = self.block_buffer(yes, indent, memo);
                let no = self.block_buffer(no, indent, memo);
                memo.normalize(combine_select_guards(decision, yes, no))
            }
            TextPart::Repeat(repeat) => decided(
                indent.first == 0
                    && repeat
                        .bodies
                        .iter()
                        .chain(&repeat.breaks)
                        .all(|body| self.block_buffer(body, indent, memo) == Predicate::True),
            ),
            TextPart::Unknown(_) => Predicate::False,
        }
    }

    fn block_buffer(
        &mut self,
        buffer: &TextBuffer,
        mut indent: BlockIndent,
        memo: &PredicateMemo,
    ) -> Predicate {
        let mut guards = Vec::new();
        for part in &buffer.parts {
            let guard = self.block_part(part.content(), indent, memo);
            if guard == Predicate::False {
                return Predicate::False;
            }
            guards.push(guard);
            indent.first = 0;
        }
        if indent.first > 0 {
            return Predicate::False;
        }
        memo.normalize(Predicate::all(guards))
    }

    fn block_value(
        &mut self,
        value: &FrozenValue,
        indent: BlockIndent,
        memo: &PredicateMemo,
    ) -> Predicate {
        use super::text::TextTerm;
        let Some(next) = self.remaining.checked_sub(1) else {
            return Predicate::False;
        };
        self.remaining = next;
        match value.value.node.as_ref() {
            ValueNode::Select { decision, yes, no } => {
                let [yes, no] = [yes, no].map(|branch| {
                    self.block_value(
                        &FrozenValue::at(Rc::clone(&value.heap), branch.clone()),
                        indent,
                        memo,
                    )
                });
                return memo.normalize(combine_select_guards(decision, yes, no));
            }
            ValueNode::Leaf(Leaf {
                datum: Datum::Text(text),
                origin: _,
            }) => match text.term() {
                TextTerm::Indent {
                    value,
                    width,
                    newline,
                } => {
                    let first = if *newline {
                        indent.after_lf
                    } else {
                        indent.first
                    };
                    return self.block_value(
                        value,
                        BlockIndent {
                            first: first.saturating_sub(*width),
                            after_lf: indent.after_lf.saturating_sub(*width),
                        },
                        memo,
                    );
                }
                TextTerm::Yaml {
                    value: source,
                    pretty: _,
                }
                | TextTerm::Json {
                    value: source,
                    pretty: _,
                    escape_html: _,
                    literal: _,
                } if indent.first == 0
                    && indent.after_lf == 0
                    && source.value.operation_preimage().is_none()
                    && let Some(path) = source.identity() =>
                {
                    let pattern = if matches!(text.term(), TextTerm::Json { .. }) {
                        helm_schema_core::ValuePattern::JsonStringsOnOneLine
                    } else {
                        helm_schema_core::ValuePattern::Contained
                    };
                    return Predicate::all(vec![
                        self.unchanged_guard(source, memo)
                            .unwrap_or(Predicate::False),
                        Predicate::from(Guard::MatchesValue {
                            path: path.clone(),
                            pattern: pattern.into(),
                        }),
                    ]);
                }
                TextTerm::Capture {
                    graph,
                    strip_marker: _,
                } => return self.block_buffer(graph, indent, memo),
                _ => {}
            },
            ValueNode::Leaf(_) => {}
        }
        if indent.first > 0 {
            return Predicate::False;
        }
        if let Some(derivation) = value.value.operation_preimage() {
            if matches!(
                derivation.operation,
                super::relationship::ValueOperation::Format(TextFormat::Value)
                    | super::relationship::ValueOperation::Trim
            ) {
                return self.block_value(&derivation.source, indent, memo);
            }
        } else if let Some(path) = value.identity() {
            let unchanged = self
                .unchanged_guard(value, memo)
                .unwrap_or(Predicate::False);
            return memo.normalize(Predicate::all(vec![
                unchanged,
                block_input(path, indent.after_lf),
            ]));
        }
        self.value(value, LexicalState::BlockLine, memo)
            .remove(&LexicalState::BlockLine)
            .unwrap_or(Predicate::False)
    }
}

/// Go prints a map's keys and values and a slice's elements without escaping
/// line breaks. The last line needs its spaces too, since another print may follow.
fn block_input(path: &ValuesPath, after_lf: usize) -> Predicate {
    use helm_schema_core::ValuePattern as Pattern;

    let text = Pattern::AllOf(vec![
        Pattern::String {
            pattern: format!("^[^\r\n]*(?:\r?\n {{{after_lf}}}[^\r\n]*)*$"),
        },
        Pattern::Not(Box::new(Pattern::String {
            pattern: "[\u{85}\u{2028}\u{2029}]".to_owned(),
        })),
    ]);
    let member = Pattern::AnyOf(vec![Pattern::Scalar, text.clone()]);
    let pattern = Pattern::AnyOf(vec![
        member.clone(),
        Pattern::Array {
            prefix: Vec::new(),
            items: Some(Box::new(member.clone())),
        },
        Pattern::Object {
            keys: Box::new(text),
            values: Box::new(member),
        },
    ]);
    Predicate::Or(vec![
        Predicate::from(Guard::Absent { path: path.clone() }),
        Predicate::from(Guard::MatchesValue {
            path: path.clone(),
            pattern: pattern.into(),
        }),
    ])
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

/// Whether what cannot be read at `span` reaches only a decoder, which returns an error as a map.
fn in_decoded_text(selections: &[SelectedSpan], span: Span) -> bool {
    selections
        .iter()
        .any(|selection| selection.decoded && selection.covers(span))
}

fn selection_guard(selections: &[SelectedSpan], span: Span) -> Predicate {
    Predicate::all(
        selections
            .iter()
            .filter(|selection| selection.local && selection.covers(span))
            .map(|selection| selection.condition.clone())
            .collect(),
    )
}

/// What selects `span` beyond the choices that already enclose the serializer `site`. Every use
/// is conjoined with the site's own [`selection_guard`], and `S ∧ f(S ∧ L) ≡ S ∧ f(L)`, so a
/// sibling restates none of the choices the two share.
fn guard_beside(selections: &[SelectedSpan], site: Span, span: Span) -> Predicate {
    Predicate::all(
        selections
            .iter()
            .filter(|selection| {
                selection.local && selection.covers(span) && !selection.covers(site)
            })
            .map(|selection| selection.condition.clone())
            .collect(),
    )
}

/// The span of a serializer slot and of the node its spelling parsed to.
fn site_span(slot: Span, node: Span) -> Span {
    Span::new(slot.start.min(node.start), slot.end.max(node.end))
}

/// Only an execution choice can omit a token. The whole document is already assumed here.
fn inner_selection_guard(selections: &[SelectedSpan], span: Span, text: &str) -> Predicate {
    let doc_start = text.bytes().take_while(u8::is_ascii_whitespace).count();
    let doc_end = text.len().saturating_sub(
        text.bytes()
            .rev()
            .take_while(u8::is_ascii_whitespace)
            .count(),
    );
    Predicate::all(
        selections
            .iter()
            .filter(|selection| {
                selection.local
                    && selection.range.start <= span.start
                    && span.end <= selection.range.end
                    && !(selection.range.start <= doc_start && doc_end <= selection.range.end)
            })
            .map(|selection| selection.condition.clone())
            .collect(),
    )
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
    /// The last key of a block mapping may open an indentless sequence.
    fn may_end_in_list(&self) -> Predicate {
        Predicate::True
    }
}

impl PayloadFacts for super::use_policy::RelationshipUse<'_> {
    fn may_end_in_list(&self) -> Predicate {
        use helm_schema_core::ValuePattern;
        let nonempty = ValuePattern::Array {
            prefix: vec![ValuePattern::Any],
            items: Some(Box::new(ValuePattern::Any)),
        };
        // Any key might sort last. Exclude only maps where no key could host the dash.
        Predicate::from(Guard::MatchesValue {
            path: self.source.as_ref().clone(),
            pattern: ValuePattern::Object {
                keys: Box::new(ValuePattern::Any),
                values: Box::new(ValuePattern::Not(Box::new(nonempty))),
            }
            .into(),
        })
        .negated()
    }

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
        self.merged.some(&self.arm.omitted_members, |member| {
            member.is_in(super::merged::Classes::PRESENT)
        })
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
        self.merged.every(&self.arm.omitted_members, |member| {
            member.is_in(super::merged::Classes::STRING_OR_NULL)
        })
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

/// A list that the template built from its arguments (`list`, `concat`, `append`, `prepend`),
/// printed by `toYaml`.
struct BuiltList {
    filled: Bounds,
    contained: Predicate,
}

impl PayloadFacts for BuiltList {
    fn type_is(&self, schema_type: &str) -> Bounds {
        // An empty join may be a nil slice, which Helm writes as `null`.
        match schema_type {
            "array" => Bounds {
                must: self.filled.must.clone(),
                may: Predicate::True,
            },
            "null" => Bounds {
                must: Predicate::False,
                may: self.filled.must.negated(),
            },
            _ => Bounds::decided(false),
        }
    }
    fn min_members(&self, _bound: i64) -> Bounds {
        Bounds::unknown()
    }
    fn truthy(&self) -> Bounds {
        self.filled.clone()
    }
    fn absent(&self) -> Bounds {
        Bounds::decided(false)
    }
    fn string_map(&self) -> Bounds {
        Bounds::decided(false)
    }
    fn line_break(&self) -> Bounds {
        Bounds::unknown()
    }
    fn scalar(&self) -> Bounds {
        Bounds::all(vec![!self.filled.clone(), Bounds::unknown()])
    }
    fn flow_stable(&self) -> Bounds {
        Bounds::unknown()
    }
    fn unchanged(&self) -> Bounds {
        Bounds {
            must: self.contained.clone(),
            may: Predicate::True,
        }
    }
    fn flow_node(&self) -> bool {
        false
    }
}

fn decided(holds: bool) -> Predicate {
    if holds {
        Predicate::True
    } else {
        Predicate::False
    }
}

/// Work for resolving the constant arms of one site's payload. An exhausted resolution judges
/// no further constant arm of that site.
const CONSTANT_ARM_WORK: usize = 256;

#[derive(Clone, Debug)]
struct SerializationTransfer {
    lines: Vec<(Predicate, ValuesPath)>,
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
    /// At the key's own column a mapping closes the sequence. A following
    /// dash may belong to a sequence opened by its last key.
    following_dash: Option<Predicate>,
    /// Where the payload can be used as the value of the sequence key.
    whole_value: Predicate,
    /// The first line's column also holds for every subsequent entry.
    aligned: Predicate,
    transfer: Option<SerializationTransfer>,
    entries: Vec<PrintedEntry>,
    member_splice: bool,
    block_node: bool,
    /// Earlier keys that can host an indentless list at this column.
    hosts: Vec<(NodeIx, Bounds)>,
    /// A block list adds no key and stays open for the next splice.
    list: Bounds,
    /// Where an entry beside an item of a list may become a part of it.
    scalar_conflicts: Predicate,
}

fn serialization_sites(
    document: &DocumentLayout,
    terms: &[NodeRef],
    lexical: &mut LexicalTransfers,
    memo: &PredicateMemo,
    is_manifest: bool,
) -> Vec<SerializationSite> {
    let owned = &document.ownership;
    let selections = &document.selections;
    // Only sibling lookups share these answers. Warming the analysis memo here
    // changes how much work later bounded proofs consume.
    let siblings = PredicateMemo::new();
    let mut result = Vec::new();
    for segment in owned.skeleton.segments.iter().filter(|segment| {
        segment.placeholder
            && terms
                .get(segment.piece)
                .is_some_and(|term| term.serializer.is_some())
    }) {
        let placed = document
            .slots
            .get(&segment.piece)
            .map(|slot| (slot.node, slot.shape));
        if let Some((index, shape)) = placed.or_else(|| serialization_node(owned, segment.range)) {
            let Some(node) = owned.nodes.get(index) else {
                continue;
            };
            let target = if node.kind == YamlNodeKind::Pair {
                node.parent.unwrap_or(index)
            } else {
                index
            };
            let position = SerializedPosition::new(owned, target, node);
            let member_splice = matches!(node.kind, YamlNodeKind::Pair | YamlNodeKind::Item);
            let site = site_span(segment.range, node.span);
            let peers = if member_splice {
                Predicate::Or(
                    structural_peers(owned, index)
                        .map(|(_, span)| guard_beside(selections, site, span))
                        .collect(),
                )
            } else {
                Predicate::False
            };
            let following_dash =
                indentless_mapping_continuation(owned, index, node, site, selections);
            let block_node = block_parent(owned, node).is_some();
            let (hosts, first) = sequence_hosts(
                owned,
                &result,
                (index, segment.range),
                terms,
                selections,
                &siblings,
            );
            let Some(term) = terms.get(segment.piece) else {
                continue;
            };
            let Some(spelling) = &term.serializer else {
                continue;
            };
            let aligned = serializer_is_aligned(owned, node.span.start, term, spelling, &position);
            let scalar_conflicts = if position.sequence {
                serialization_scalar_conflicts(owned, index, site, selections)
            } else {
                Predicate::False
            };
            let mut slot = SerializationSite {
                node: index,
                range: segment.range,
                piece: segment.piece,
                shape,
                position,
                peers,
                following_dash,
                whole_value: Predicate::False,
                aligned: if aligned {
                    Predicate::True
                } else {
                    Predicate::False
                },
                transfer: None,
                entries: Vec::new(),
                member_splice,
                block_node,
                hosts,
                list: Bounds::unknown(),
                scalar_conflicts,
            };
            slot.transfer = token_query(lexical, owned, terms, node.span.start, |lexical| {
                serialization_transfer(owned, &mut slot, term, first, memo, is_manifest, lexical)
            });
            result.push(slot);
        }
    }
    result
}

/// Block collections can include the final newline. Compare the bytes occupied by the
/// spelling so that ownership is the same at EOF and before another field.
fn serialization_node(owned: &YamlOwnership, range: Span) -> Option<(usize, PayloadShape)> {
    let text = &owned.skeleton.text;
    let term = text.get(range.start..range.end)?;
    let start = range.end - term.trim_start().len();
    let end = range.start + term.trim_end().len();
    let first = owned.nodes.partition_point(|node| node.span.start < start);
    owned
        .nodes
        .iter()
        .enumerate()
        .skip(first)
        .take_while(|(_, n)| n.span.start == start)
        .find_map(|(index, node)| {
            let shape = match node.kind {
                YamlNodeKind::Mapping | YamlNodeKind::Pair | YamlNodeKind::FlowMapping => {
                    PayloadShape::Mapping
                }
                YamlNodeKind::Item => PayloadShape::Sequence,
                YamlNodeKind::Scalar(ScalarStyle::Plain) if !node.key => PayloadShape::Scalar,
                _ => return None,
            };
            text.get(end..node.span.end)?
                .trim_matches([' ', '\n', '\r'])
                .is_empty()
                .then_some((index, shape))
        })
}

fn serializer_is_aligned(
    owned: &YamlOwnership,
    node_start: usize,
    term: &NodeRef,
    spelling: &SerializerSpelling,
    position: &SerializedPosition,
) -> bool {
    spelling.flow_node
        || position.inline
        || position.flow.is_some()
        || owned
            .skeleton
            .text
            .get(..node_start)
            .and_then(|prefix| prefix.rsplit('\n').next())
            .is_some_and(|line| {
                line.len() == term.indentation.saturating_add(spelling.indent_width)
            })
}

fn serialization_scalar_conflicts(
    owned: &YamlOwnership,
    index: usize,
    site: Span,
    selections: &[SelectedSpan],
) -> Predicate {
    Predicate::Or(
        structural_peers(owned, index)
            .filter_map(|(other, span)| {
                if other < index {
                    Some(guard_beside(selections, site, span))
                } else {
                    scalar_conflict(owned, other, site, selections)
                }
            })
            .collect(),
    )
}

/// One input supplying items to the sequence at this site.
#[derive(Clone, Debug)]
pub(crate) struct PrintedEntry {
    pub(crate) path: ValuesPath,
    pub(crate) condition: Predicate,
}

pub(crate) struct PlacedSerialization<'a> {
    pub(crate) term: PlacedTerm<'a>,
    pub(crate) shape: PayloadShape,
    pub(crate) whole_value: &'a Predicate,
    pub(crate) entries: &'a [PrintedEntry],
    pub(crate) whole: bool,
    pub(crate) sequence: bool,
}

impl<'a> PlacedDocument<'a> {
    #[tracing::instrument(
        skip_all,
        level = "debug",
        target = "helm_schema_ir::value::placement_queries"
    )]
    pub(crate) fn serialization(&self, node: NodeIx) -> Option<PlacedSerialization<'a>> {
        let site = self.serialization_site(node)?;
        Some(PlacedSerialization {
            term: self.serialized_term(site)?,
            shape: site.shape,
            whole_value: &site.whole_value,
            entries: &site.entries,
            whole: !site.member_splice
                && site.block_node
                && !site.position.inline
                && site.position.flow.is_none(),
            sequence: site.position.sequence,
        })
    }

    fn serialized_term(&self, site: &SerializationSite) -> Option<PlacedTerm<'a>> {
        Some(PlacedTerm {
            range: site.range,
            placeholder: true,
            node: self.layout.terms.get(site.piece)?,
        })
    }

    fn serialization_site(&self, node: NodeIx) -> Option<&'a SerializationSite> {
        let span = self.span(node)?;
        self.document.serializations.iter().find(|site| {
            self.ownership
                .nodes
                .get(site.node)
                .is_some_and(|node| node.span == span)
        })
    }
}

fn indentless_mapping_continuation(
    owned: &YamlOwnership,
    index: usize,
    node: &helm_schema_syntax::YamlNode,
    site: Span,
    selections: &[SelectedSpan],
) -> Option<Predicate> {
    if node.kind != YamlNodeKind::Item {
        return None;
    }
    let sequence = node.parent.and_then(|parent| owned.nodes.get(parent))?;
    if sequence.kind != YamlNodeKind::Sequence {
        return None;
    }
    let pair = sequence.parent.and_then(|parent| owned.nodes.get(parent))?;
    if pair.kind != YamlNodeKind::Pair {
        return None;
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
    if column(pair.span.start) != column(node.span.start) {
        return None;
    }
    let next = structural_peers(owned, index).find(|(other, _)| *other > index);
    Some(next.map_or(Predicate::False, |(_, dash)| {
        if has_placeholder_start(&owned.skeleton, Span::new(site.end, dash.start)) {
            return Predicate::False;
        }
        guard_beside(selections, site, dash)
    }))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ValuePresenceMode {
    /// Under-approximates presence (so `!present` over-approximates empty values).
    Must,
    /// Over-approximates presence (so `!present` under-approximates empty values).
    May,
}

/// The pairs before the splice at `index` that host it, each with its condition beside the
/// splice's own selection, and where no pair stands before it.
fn sequence_hosts(
    owned: &YamlOwnership,
    slots: &[SerializationSite],
    (index, slot): (usize, Span),
    terms: &[NodeRef],
    selections: &[SelectedSpan],
    siblings: &PredicateMemo,
) -> (Vec<(NodeIx, Bounds)>, Bounds) {
    let nowhere = (Vec::new(), Bounds::decided(false));
    let Some((node, preceding)) = owned.nodes.get(index).zip(owned.nodes.get(..index)) else {
        return nowhere;
    };
    if node.kind != YamlNodeKind::Pair {
        return nowhere;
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
        return nowhere;
    };
    let site = site_span(slot, node.span);
    let guard_at = |start| guard_beside(selections, site, Span::new(start, start + 1));
    let present = |index| Bounds {
        must: value_presence(owned, index, terms, &guard_at, ValuePresenceMode::Must),
        may: value_presence(owned, index, terms, &guard_at, ValuePresenceMode::May),
    };
    let mut skipped = Bounds::decided(true);
    let mut hosts = Vec::new();
    for (previous, pair) in
        preceding.iter().enumerate().rev().filter(|(_, sibling)| {
            sibling.parent == node.parent && sibling.kind == YamlNodeKind::Pair
        })
    {
        let active = Bounds::exact(guard_at(pair.span.start));
        let value = owned.pair_value(previous);
        // The splice continues a sequence value at its own column wherever that sequence renders,
        // and becomes the value of a key at its column wherever the key's value renders empty.
        let value_node = value.and_then(|value| Some((value, owned.nodes.get(value)?)));
        let mut host = Vec::new();
        if let Some((value_index, value)) = value_node
            && value.kind == YamlNodeKind::Sequence
            && column(value.span.start) == Some(splice_column)
        {
            host.push(present(value_index));
        }
        if column(pair.span.start) == Some(splice_column) {
            host.push(value_node.map_or(Bounds::decided(true), |(value, _)| !present(value)));
        }
        let host = normalized(Bounds::any(host), Predicate::normalize_boolean);
        if host.may != Predicate::False {
            hosts.push((
                NodeIx(previous),
                Bounds::all(vec![skipped.clone(), active.clone(), host]),
            ));
        }
        // An omitted sibling exposes the pair before it, and so does a list that goes on there.
        let list = slots
            .binary_search_by_key(&previous, |slot| slot.node)
            .ok()
            .and_then(|slot| slots.get(slot))
            .map_or(Bounds::decided(false), |slot| slot.list.clone());
        let exposed = exposed_before(active, list, siblings);
        if exposed.may == Predicate::False {
            return (hosts, exposed);
        }
        skipped = Bounds::all(vec![skipped, exposed]);
    }
    (hosts, skipped)
}

fn exposed_before(active: Bounds, list: Bounds, siblings: &PredicateMemo) -> Bounds {
    normalized(Bounds::any(vec![!active, list]), |p| siblings.normalize(p))
}

fn normalized(Bounds { must, may }: Bounds, normalize: impl Fn(Predicate) -> Predicate) -> Bounds {
    Bounds {
        must: normalize(must),
        may: normalize(may),
    }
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
        YamlNodeKind::Comment => return Predicate::False,
        YamlNodeKind::Document
        | YamlNodeKind::DocumentEnd
        | YamlNodeKind::Pair
        | YamlNodeKind::Item
        | YamlNodeKind::FlowMapping
        | YamlNodeKind::FlowPair
        | YamlNodeKind::FlowSequence
        | YamlNodeKind::Scalar(_)
        | YamlNodeKind::BlockScalar { indent: _ } => {
            return match mode {
                ValuePresenceMode::May => Predicate::True,
                ValuePresenceMode::Must => span_non_whitespace(owned, value.span, terms, guard_at),
            };
        }
    };
    let mut present = Vec::new();
    for child in owned
        .nodes
        .iter()
        .skip(index + 1)
        .filter(|child| child.parent == Some(index) && child.kind == entry)
    {
        let guard = match mode {
            ValuePresenceMode::May => guard_at(child.span.start),
            ValuePresenceMode::Must => span_non_whitespace(owned, child.span, terms, guard_at),
        };
        if guard == Predicate::True {
            return Predicate::True;
        }
        present.push(guard);
    }
    Predicate::Or(present).normalize_boolean()
}

fn has_non_whitespace_after_marker(text: &str) -> bool {
    strip_marker_text(text)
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
    // Literal bytes cost one scan and often always render, so they are asked before any hole.
    let mut guards = Vec::new();
    for segment in segments.iter().filter(|segment| !segment.placeholder) {
        let start = segment.range.start.max(span.start);
        let end = segment.range.end.min(span.end);
        let Some(text) = owned.skeleton.text.get(start..end) else {
            continue;
        };
        let renders = if multi_segment {
            has_unstrippable_non_whitespace(text)
        } else {
            has_non_whitespace_after_marker(text)
        };
        if renders {
            let guard = guard_at(start);
            if guard == Predicate::True {
                return Predicate::True;
            }
            guards.push(guard);
        }
    }
    for segment in segments.iter().filter(|segment| segment.placeholder) {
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

fn drop_one_round_predicate(predicate: Predicate) -> Predicate {
    if super::validity::predicate_about_one_round(&predicate) {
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
        drop_one_round_predicate(super::validity::under_approximate(&decision.when_true));
    let when_false =
        drop_one_round_predicate(super::validity::under_approximate(&decision.when_false));
    // Removing single-round conditions can leave gaps even for an exact decision.
    super::merged::select_proof(
        Coverage::CertifiedPartial,
        Some([&when_true, &when_false]),
        yes,
        no,
        std::convert::identity,
    )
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
    // Literal bytes always render, so they are asked before any value or choice.
    let (literals, values): (Vec<_>, Vec<_>) = graph
        .parts
        .iter()
        .partition(|node| matches!(node.content(), TextPart::Bytes(_)));
    let mut guards = Vec::new();
    for node in literals.into_iter().chain(values) {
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
                | ScalarType::Float64,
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
    drop_one_round_predicate(Predicate::Or(present))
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
        return drop_one_round_predicate(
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
    site: Span,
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
                            && !selection.covers(site)
                    })
                    .map(|selection| selection.condition.clone())
                    .collect(),
            ));
        }
    }
    None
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
            |(start, required)| {
                (
                    UntemplatedSite {
                        flow_node,
                        start,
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
            |(start, required, site_column, has_parent_entry)| {
                let extra_guard = if has_parent_entry {
                    sequence_continuation.negated()
                } else {
                    Predicate::all(vec![site.peers.clone(), sequence_continuation.negated()])
                };
                (
                    UntemplatedSite {
                        flow_node: false,
                        start,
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

/// A scalar or a collection written on one line needs no continuation column. A
/// sequence marker may precede another marker on that same line.
fn one_line(arm: &super::use_policy::RelationshipUse<'_>) -> Predicate {
    use helm_schema_core::ValuePattern;
    let singleton = |item| ValuePattern::Array {
        prefix: vec![item],
        items: None,
    };
    let scalar = ValuePattern::AnyOf(vec![
        ValuePattern::Scalar,
        ValuePattern::String {
            pattern: String::new(),
        },
    ]);
    let list = ValuePattern::AnyOf(vec![
        ValuePattern::Array {
            prefix: Vec::new(),
            items: None,
        },
        singleton(ValuePattern::AnyOf(vec![scalar.clone(), singleton(scalar)])),
    ]);
    Predicate::all(vec![
        arm.flow_condition(),
        Predicate::Or(vec![
            arm.scalar_condition(),
            Bounds::all(vec![arm.string_map(), !arm.min_members(2)]).must,
            Predicate::from(Guard::MatchesValue {
                path: arm.source.as_ref().clone(),
                pattern: list.into(),
            }),
        ]),
    ])
}

#[tracing::instrument(skip_all)]
fn serialization_transfer(
    owned: &YamlOwnership,
    site: &mut SerializationSite,
    part: &NodeRef,
    first: Bounds,
    memo: &PredicateMemo,
    is_manifest: bool,
    lexical: &mut LexicalTransfers,
) -> Option<SerializationTransfer> {
    let node = owned.nodes.get(site.node)?;
    let span = Span::new(node.span.start, site.range.end);
    let aligned = site.aligned == Predicate::True;
    let term = PlacedTerm {
        range: site.range,
        placeholder: true,
        node: part,
    };
    let alternatives = term.frozen_alternatives()?;
    let spelling = part.serializer.as_ref()?;
    let flow_node = spelling.flow_node;
    let untemplated = untemplated_site_for_transfer(
        owned,
        site,
        node,
        term.node.indentation,
        flow_node,
        is_manifest,
        &site.continued_list().may,
    );
    let mut query =
        super::relationship::RelationshipQuery::new(lexical.input_objects, memo, lexical.remaining);
    // Constant arms resolve under their own bound, so their work never widens other facts.
    let mut arms = super::work::WorkBudget::new(CONSTANT_ARM_WORK);
    let mut judged = Judged::default();
    for (guard, value) in alternatives {
        let exact = if aligned {
            judge_constant_arms(site, (value, &guard), flow_node, &mut arms, &mut judged)
        } else {
            Predicate::False
        };
        let relationships = query.value(value, &[]);
        crate::losses::record_parts(&relationships.lost, || value.inputs());
        for arm in relationships.known {
            if arm.capture.is_some() || !arm.output_path.is_empty() {
                continue;
            }
            if let super::relationship::Source::Sequence(list) = arm.source {
                if aligned && !flow_node && arm.omitted_members.is_empty() {
                    let coverage = memo.normalize(Predicate::all(vec![
                        guard.clone(),
                        arm.condition,
                        exact.negated(),
                    ]));
                    if coverage != Predicate::False {
                        site.judge_list(list, coverage, &mut query, lexical, memo, &mut judged);
                    }
                }
                continue;
            }
            let Ok(payload) = arm.destination() else {
                continue;
            };
            let mut coverage = Predicate::all(vec![guard.clone(), payload.condition.clone()]);
            if site.member_splice
                && aligned
                && site.block_node
                && !flow_node
                && payload.prints_text()
                && payload.split_segment.is_none()
                && payload
                    .text_preimage
                    .as_ref()
                    .is_none_or(|relation| *relation == helm_schema_core::TextPreimage::default())
            {
                let peers = if site.position.sequence {
                    &site.scalar_conflicts
                } else {
                    &site.peers
                };
                judged.lines.push((
                    Predicate::all(vec![coverage, peers.clone()]),
                    payload.source.as_ref().clone(),
                ));
                continue;
            }
            if payload.kind != crate::ValueKind::YamlSerialized || payload.capture.is_some() {
                continue;
            }
            if !aligned {
                if payload.merged.is_some() || !payload.omitted_members.is_empty() {
                    continue;
                }
                coverage = Predicate::all(vec![coverage, one_line(&payload)]);
                site.aligned =
                    memo.normalize(Predicate::Or(vec![site.aligned.clone(), coverage.clone()]));
            }
            site.judge_arm(&payload, coverage, &mut judged);
        }
        if !aligned {
            continue;
        }
        if let Some(untemplated) = &untemplated {
            judge_untemplated_alternative(value, &guard, untemplated, lexical, memo, &mut judged);
        }
    }
    lexical.remaining = lexical.remaining.saturating_sub(query.work());
    finish_serialization_transfer(site, span, first, aligned, judged, memo)
}

fn judge_untemplated_alternative(
    value: &FrozenValue,
    guard: &Predicate,
    (untemplated_site, extra_guard): &(UntemplatedSite, Predicate),
    lexical: &mut LexicalTransfers,
    memo: &PredicateMemo,
    judged: &mut Judged,
) {
    if *extra_guard == Predicate::False {
        return;
    }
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

fn finish_serialization_transfer(
    site: &mut SerializationSite,
    span: Span,
    first: Bounds,
    aligned: bool,
    judged: Judged,
    memo: &PredicateMemo,
) -> Option<SerializationTransfer> {
    let Judged {
        lines,
        preserved,
        invalid,
        lists,
        other,
        not_mapping,
        merged: _,
    } = judged;
    if site.position.sequence {
        let alone = super::validity::under_approximate(&site.peers.negated());
        site.whole_value = memo.normalize(if site.following_dash.is_some() {
            Predicate::all(vec![alone, Predicate::Or(not_mapping)])
        } else {
            alone
        });
    }
    site.list = normalized(
        Bounds::all(vec![
            Bounds::any(vec![first, site.continued_list()]),
            Bounds {
                must: memo.normalize(Predicate::Or(lists)),
                may: memo.normalize(Predicate::Or(other).negated()),
            },
        ]),
        Predicate::normalize_boolean,
    );
    if aligned && preserved.is_empty() && lines.is_empty() {
        return None;
    }
    Some(SerializationTransfer {
        lines,
        span,
        preserved: memo.normalize(Predicate::Or(preserved)),
        invalid: memo.normalize(Predicate::Or(invalid)),
    })
}

fn judge_constant_arms(
    site: &SerializationSite,
    (value, guard): (&FrozenValue, &Predicate),
    flow_node: bool,
    arms: &mut super::work::WorkBudget,
    judged: &mut Judged,
) -> Predicate {
    let mut resolved = Vec::new();
    for (arm, text) in super::text::exact_arms(value, arms) {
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
        resolved.push(arm.clone());
        let coverage = Predicate::all(vec![guard.clone(), arm]);
        site.judge(&ConstantArm { value, flow_node }, coverage, true, judged);
    }
    Predicate::Or(resolved)
}

/// Literal text as the YAML reader takes it, at an outer indentation. The decoder reads `\r\n` as
/// one line break (`read_line` in go-yaml's `scannerc.go`), so a Windows line ending is a `\n`.
fn indented_spelling(bytes: &str, indentation: usize) -> Cow<'_, str> {
    let bytes = if bytes.contains("\r\n") {
        Cow::Owned(bytes.replace("\r\n", "\n"))
    } else {
        Cow::Borrowed(bytes)
    };
    if indentation == 0 {
        bytes
    } else {
        Cow::Owned(bytes.replace('\n', &format!("\n{}", " ".repeat(indentation))))
    }
}

/// A constant arm proves an abort only when it completes the entire output stream.
/// A selection within the substituted text contributes its reach to the proof.
/// Selections outside that text can change chunk boundaries or replace fields.
fn constant_arm_failure(
    skeleton: &Skeleton,
    terms: &[NodeRef],
    selections: &[SelectedSpan],
) -> Predicate {
    let mut holes = skeleton
        .segments
        .iter()
        .filter(|segment| segment.placeholder);
    let Some(segment) = holes.next() else {
        return Predicate::False;
    };
    if holes.next().is_some()
        || selections.iter().any(|selection| {
            selection.local
                && (selection.repeat
                    || selection.decoded
                    || selection.range.start < segment.range.start
                    || segment.range.end < selection.range.end)
        })
    {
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
    let mut budget = super::work::WorkBudget::new(CONSTANT_ARM_WORK);
    let mut failures = Vec::new();
    let active = selection_guard(selections, segment.range);
    for (guard, value) in alternatives {
        for (arm, text) in super::text::exact_arms(value, &mut budget) {
            let mut completed = prefix.to_owned();
            completed.push_str(&indented_spelling(&text, node.indentation));
            completed.push_str(suffix);
            let rendered = strip_marker_text(&completed);
            if helm_schema_syntax::split_manifest_ranges(&rendered)
                .into_iter()
                .filter_map(|scope| rendered.get(scope.start..scope.end))
                .map(|chunk| chunk.trim_start_matches(char::is_whitespace))
                .any(|chunk| {
                    !chunk.is_empty()
                        && helm_schema_syntax::manifest_chunk_rejection(chunk) == Some(true)
                })
            {
                failures.push(Predicate::all(vec![active.clone(), guard.clone(), arm]));
            }
        }
    }
    Predicate::Or(failures)
}

/// Where a site's payload arms keep the lexical state, and where they break the document.
#[derive(Default)]
struct Judged {
    lines: Vec<(Predicate, ValuesPath)>,
    preserved: Vec<Predicate>,
    invalid: Vec<Predicate>,
    lists: Vec<Predicate>,
    other: Vec<Predicate>,
    not_mapping: Vec<Predicate>,
    /// The merged maps already judged, with their coverage.
    merged: Vec<(*const super::merged::MergedMember, Predicate)>,
}

impl SerializationSite {
    /// Where a list before the value ends at its column, so that the items of the value go on there.
    fn continued_list(&self) -> Bounds {
        Bounds::any(
            self.hosts
                .iter()
                .map(|(_, hosted)| hosted.clone())
                .collect(),
        )
    }

    fn judge_list(
        &mut self,
        value: &FrozenValue,
        coverage: Predicate,
        query: &mut super::relationship::RelationshipQuery<'_, '_>,
        lexical: &mut LexicalTransfers,
        memo: &PredicateMemo,
        judged: &mut Judged,
    ) {
        let mut sources = Vec::new();
        let Some(nonempty) = query.sequence_checks(value, |path, slice, guard| {
            sources.push((path.clone(), slice, guard));
        }) else {
            return;
        };
        let list = BuiltList {
            filled: nonempty,
            contained: super::text_actions::serialized_contained(
                value,
                lexical.input_objects,
                memo,
                &mut lexical.remaining,
            ),
        };
        let printed = self.judge(&list, coverage, false, judged);
        for (mut path, slice, guard) in sources {
            if let Some(unchanged) = query.original_unchanged_guard(&path, &value.heap) {
                let mut conditions = vec![printed.clone(), unchanged, guard];
                if slice {
                    conditions.push(Predicate::from(Guard::TypeIs {
                        path: path.clone(),
                        schema_type: "array".to_owned(),
                    }));
                    path.push_each_member();
                }
                self.entries.push(PrintedEntry {
                    path,
                    condition: Predicate::all(conditions),
                });
            }
        }
    }

    /// Judges one relationship arm. Every layer arm of one merge answers for the same merged map,
    /// which is judged once as a whole.
    fn judge_arm(
        &mut self,
        payload: &super::use_policy::RelationshipUse<'_>,
        coverage: Predicate,
        judged: &mut Judged,
    ) {
        let Some(merged) = &payload.merged else {
            let printed = self.judge(
                payload,
                coverage,
                !payload.omitted_members.is_empty(),
                judged,
            );
            if (self.position.sequence || !self.hosts.is_empty())
                && printed != Predicate::False
                && payload.omitted_members.is_empty()
            {
                let mut path = payload.source.as_ref().clone();
                path.push_each_member();
                let condition = if self.position.sequence {
                    Predicate::all(vec![printed, super::over_approximate(&self.peers)])
                } else {
                    printed
                };
                self.entries.push(PrintedEntry { path, condition });
            }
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
        judged: &mut Judged,
    ) -> Predicate {
        let unchanged = payload.unchanged();
        let sequence = Bounds::all(vec![
            Bounds::decided(!payload.flow_node()),
            payload.type_is("array"),
            payload.truthy(),
        ]);
        let mapping = Bounds::all(vec![payload.type_is("object"), payload.min_members(1)]);
        let hosted = Bounds::all(vec![self.continued_list(), sequence.clone()]);
        let structural = if self.position.sequence {
            sequence.clone()
        } else {
            Bounds::any(vec![mapping.clone(), hosted.clone()])
        };
        let printed = Bounds::all(vec![Bounds::exact(coverage.clone()), unchanged.clone()]);
        let list = Bounds::all(vec![printed.clone(), sequence.clone()]).must;
        judged.lists.push(list.clone());
        if self.following_dash.is_some() {
            judged
                .not_mapping
                .push(Bounds::all(vec![printed.clone(), !mapping.clone()]).must);
        }
        judged
            .other
            .push(Bounds::all(vec![printed, !sequence]).must);
        let boundary = self.preservation(payload, structural.clone());
        judged
            .preserved
            .push(Predicate::all(vec![coverage.clone(), boundary.must]));
        if omitted_members {
            return list;
        }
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
                    Bounds::exact(self.scalar_conflicts.clone()),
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
                        let closes = self.following_dash.as_ref().map_or_else(
                            || Bounds::decided(false),
                            |dash| {
                                Bounds::all(vec![
                                    mapping,
                                    Bounds {
                                        must: dash.negated(),
                                        may: Predicate::Or(vec![
                                            dash.negated(),
                                            payload.may_end_in_list(),
                                        ]),
                                    },
                                ])
                            },
                        );
                        !Bounds::any(vec![structural, closes])
                    },
                ])
                .must,
            ]));
        }
        list
    }

    fn preservation(&self, payload: &impl PayloadFacts, structural: Bounds) -> Bounds {
        let unchanged = payload.unchanged();
        if payload.flow_node() || self.block_node && !self.position.inline {
            // Later siblings stay where the skeleton has them only where the payload's text
            // stays inside its block.
            if !self.member_splice {
                return unchanged;
            }
            // Entries hold their place with or without peers, so this does not ask which peers
            // are printed: that may be unknown.
            return Bounds::all(vec![
                unchanged,
                Bounds::any(vec![Bounds::exact(self.peers.negated()), structural]),
            ]);
        }
        let alone = Bounds::all(vec![payload.scalar(), payload.flow_stable()]);
        if !self.member_splice {
            return alone;
        }
        Bounds::any(vec![
            Bounds::all(vec![Bounds::exact(self.peers.negated()), alone]),
            Bounds::all(vec![
                Bounds::exact(self.peers.clone()),
                structural,
                unchanged,
            ]),
        ])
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
            let HelmYamlMappingKey::Key { name, kind: _ } = helm_yaml_mapping_key(text) else {
                return None;
            };
            path.push(name);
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
        layout_work: usize,
    ) -> Option<OutputPlacement> {
        let exit = self.exits.first()?;
        Some(OutputPlacement::bounded(
            PlacementSource {
                graph,
                condition,
                decision_scope: exit.state.heap.arena.decision_scope.get(),
                chain: Some(&*exit.state.heap.arena),
            },
            &exit.state.heap.arena.predicate_memo,
            FileOutput::YamlDocument,
            &mut SyntaxContexts::default(),
            &exit.state.heap.arena.input_paths.borrow(),
            &exit.state.heap.arena.input_objects.borrow(),
            layout_work,
        ))
    }
}

pub(super) struct DecodeLayout<'a> {
    pub(super) condition: &'a Predicate,
    pub(super) invalid: Predicate,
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
        !self.document.selections.is_empty() || !self.document.slots.is_empty()
    }
}

impl OutputPlacement {
    pub(super) fn for_decode(
        graph: &Rc<TextBuffer>,
        condition: &Predicate,
        state: &super::State,
        layout_work: usize,
    ) -> Self {
        Self::bounded(
            PlacementSource {
                graph,
                condition,
                decision_scope: state.heap.arena.decision_scope.get(),
                chain: None,
            },
            &state.heap.arena.predicate_memo,
            FileOutput::YamlDocument,
            &mut SyntaxContexts::default(),
            &state.heap.arena.input_paths.borrow(),
            &state.heap.arena.input_objects.borrow(),
            layout_work,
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum PayloadStart {
    Inline,
    Line,
    Trimmed,
}

impl PayloadStart {
    fn after(prefix: &str) -> Self {
        if prefix.is_empty() || prefix.ends_with('\n') {
            Self::Line
        } else {
            Self::Inline
        }
    }

    /// Where a site behind `prefix` starts. An indent that encloses the site has written its blanks
    /// before the first line and writes them before each later one, so these all begin alike.
    fn at(prefix: &str, indentation: usize) -> Self {
        let line = prefix.rsplit('\n').next().unwrap_or(prefix);
        if line.len() == indentation && line.bytes().all(|byte| byte == b' ') {
            Self::Line
        } else {
            Self::after(prefix)
        }
    }
}

/// Where an untemplated serializer site sits: in a flow node, at a line start, how deep a
/// block payload must stay to remain the site's value, and (for a manifest mapping member splice)
/// the exact column its entries must start at.
#[derive(Clone, Copy)]
struct UntemplatedSite {
    flow_node: bool,
    start: PayloadStart,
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

impl UntemplatedQuery<'_> {
    fn contained(&mut self, value: &FrozenValue) -> Predicate {
        super::text_actions::serialized_contained(value, self.inputs, self.memo, self.remaining)
    }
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
        } if let Some(text) = super::text::shared_projection(&value.value) => {
            untemplated_serializer_term_preservation(text.term, site, query, depth + 1)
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
        ValueNode::Leaf(_) if let Some(source) = value.value.trim_source() => {
            // Alignment already checked the first line at the call site.
            // Indents inside trim still supply the continuation column.
            untemplated_serializer_preservation(
                source,
                UntemplatedSite {
                    start: PayloadStart::Trimmed,
                    ..site
                },
                query,
                depth + 1,
            )
        }
        ValueNode::Leaf(_) => {
            let Some(helm_schema_core::GuardValue::String(text)) = value
                .value
                .constant()
                .filter(|_| site.start != PayloadStart::Trimmed)
            else {
                return Predicate::False;
            };
            let UntemplatedSite {
                flow_node,
                start,
                required,
                exact_column,
                indentation,
            } = site;
            let starts_line = start == PayloadStart::Line;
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
                decided(!text.contains('\n'))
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
) -> Option<(PayloadStart, usize)> {
    let start = PayloadStart::at(owned.skeleton.text.get(..site_start)?, indentation);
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
    Some((start, required))
}

fn untemplated_mapping_splice_bounds(
    owned: &YamlOwnership,
    site_start: usize,
    node: &helm_schema_syntax::YamlNode,
    indentation: usize,
) -> Option<(PayloadStart, usize, usize, bool)> {
    let start = PayloadStart::at(owned.skeleton.text.get(..site_start)?, indentation);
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
    Some((start, required, site_column, parent_entry.is_some()))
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
    let start = site.start;
    match term {
        // `toYaml` keeps a block payload inside its block only where the value is contained.
        TextTerm::Yaml {
            value,
            pretty: false,
        } if site.flow_node
            || (start != PayloadStart::Inline
                && site.required == 0
                && site
                    .exact_column
                    .is_none_or(|column| site.indentation == column)) =>
        {
            let contained = query.contained(value);
            if start == PayloadStart::Trimmed {
                let edges = super::text_actions::trimmed_placement(
                    value,
                    query.inputs,
                    query.memo,
                    query.remaining,
                );
                Predicate::all(vec![contained, edges])
            } else {
                contained
            }
        }
        TextTerm::Json {
            value,
            pretty: false,
            escape_html,
            literal: _,
        } if site.flow_node || (site.required == 0 && site.exact_column.is_none()) => {
            // Escaped JSON encloses even a NEL inside a quoted string and escapes the
            // marker Helm removes. A NEL may fold, so only the boundary follows from this.
            if site.flow_node && *escape_html {
                return Predicate::True;
            }
            query.contained(value)
        }
        TextTerm::Resolved { term, literal: _ } => {
            untemplated_serializer_term_preservation(term, site, query, depth + 1)
        }
        TextTerm::Indent {
            value,
            width,
            newline,
        } if !site.flow_node || (!*newline && *width == 0) => untemplated_serializer_preservation(
            value,
            UntemplatedSite {
                start: if *newline && start == PayloadStart::Inline {
                    PayloadStart::Line
                } else {
                    start
                },
                required: site.required.saturating_sub(*width),
                indentation: site.indentation.saturating_add(*width),
                ..site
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
    let mut start = site.start;
    let mut has_tab = false;
    let mut single: Option<&TextPart> = None;
    for part in &graph.parts {
        match part.content() {
            TextPart::Bytes(bytes)
                if bytes
                    .bytes()
                    .all(|byte| matches!(byte, b' ' | b'\t' | b'\n' | b'\r')) =>
            {
                has_tab |= bytes.as_bytes().contains(&b'\t');
                if single.is_none() && !bytes.is_empty() && start != PayloadStart::Trimmed {
                    start = PayloadStart::after(bytes);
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
    let empty =
        !site.flow_node && (site.exact_column.is_none() || site.start != PayloadStart::Inline);
    let site = UntemplatedSite { start, ..site };
    match single {
        None => decided(empty),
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
