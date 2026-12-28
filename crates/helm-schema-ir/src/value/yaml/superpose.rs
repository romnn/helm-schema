//! Superposed layout builder, tree-derived payload slots, and 32-pin structural loop.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::rc::Rc;

use ahash::{AHashMap, AHashSet};
use helm_schema_core::Predicate;
use helm_schema_syntax::{
    ManifestChunk, OptionalSpan, ScalarStyle, Skeleton, SkeletonSegment, Span, YamlNode,
    YamlNodeKind, YamlOwnership, neutral_block_text, neutral_group_parent, neutral_in_safe_text,
    neutral_manifest_in_safe_text, split_manifest_ranges, text_is_safe_for_neutral,
};

use super::super::quoted::LexicalState;
use super::super::relationship::ValueOperation;
use super::super::text::TextTerm;
use super::super::{
    Coverage, Datum, FileOutput, FrozenTest, FrozenValue, Leaf, ObservationId, OutputNode,
    ScalarType, TextBuffer, TextPart, Value, ValueNode,
};
use super::blame::{LaidArm, RefusedChunk};
use super::spelling::{
    DetectedSerializer, PayloadShape, buffer_is_empty, detect_partial_select_serializer,
};
use super::{
    ChunkParseError, DocumentLayout, LayoutBuilder, LayoutContext, ManifestChunks, NodeRef,
    ParsedDocuments, REMOVED_MARKER, SelectedSpan, SerializerSpelling, SyntaxContexts,
    flow_ancestor, indented_spelling, marker_ranges, possible_layout_guard, segments_in,
    selection_guard, token, token_query,
};
use crate::losses::lost;

pub(super) const MAX_SKELETON_BYTES: usize = 256 * 1024;
const MAX_PINNED_LAYOUTS: usize = 32;
const MAX_PIN_STEPS: usize = 128;
const PER_WALK_NODE_BUDGET: usize = 8192;

#[derive(Clone)]
struct PinState {
    pinned: Vec<(Rc<FrozenTest>, bool)>,
    /// The arms laid out empty. Where one is reached, its document is unknown; elsewhere none of
    /// its bytes are printed and the remaining text is the rendered one.
    emptied: Vec<(Rc<FrozenTest>, bool)>,
    ambient: Predicate,
}

impl PinState {
    fn with_empty_arm(mut self, decision: Rc<FrozenTest>, taken: bool) -> Self {
        self.emptied.push((decision, taken));
        self
    }

    fn is_emptied(&self, decision: &Rc<FrozenTest>, taken: bool) -> bool {
        self.emptied
            .iter()
            .any(|(emptied, outcome)| Rc::ptr_eq(emptied, decision) && *outcome == taken)
    }

    fn pinned_outcome(&self, decision: &Rc<FrozenTest>) -> Option<bool> {
        self.pinned
            .iter()
            .find(|(p, _)| Rc::ptr_eq(p, decision))
            .map(|(_, taken)| *taken)
    }
}

struct Frame<'a> {
    indentation: usize,
    context: &'a Rc<Vec<ObservationId>>,
    ambient: &'a Predicate,
    /// Extra `<no value>` strip passes from unwrapped `tpl` captures before manifest stripping.
    strip_marker_passes: usize,
}

struct PayloadSlot {
    piece: usize,
    seg_idx: usize,
    detected: DetectedSerializer,
    ambient: Predicate,
    shape: Option<PayloadShape>,
    in_block_scalar: bool,
    dropped_arm: bool,
    select_guard: Option<(Rc<FrozenTest>, bool)>,
    applied: bool,
}

impl PayloadSlot {
    /// What stands for the value inside a line.
    fn inline_shape(&self) -> PayloadShape {
        if self.detected.flow_node {
            PayloadShape::Mapping
        } else {
            PayloadShape::Scalar
        }
    }
}

struct InlineSelect {
    decision: Rc<FrozenTest>,
    piece: usize,
    seg_idx: usize,
    range: Span,
    yes: Rc<TextBuffer>,
    no: Rc<TextBuffer>,
}

impl InlineSelect {
    /// The outcome whose text stands for the choice: the true one unless it prints nothing.
    fn printed_arm(&self) -> bool {
        !buffer_is_empty(&self.yes, &mut 32)
    }
}

/// A place in the skeleton whose rendered text is unknown where `reach` holds.
struct UnknownPlace {
    /// The segments printed at the place where it is not reached.
    seg_range: (usize, usize),
    reach: Predicate,
}

/// The conditions that make rendered text unknown.
#[derive(Default)]
struct UnknownReach {
    /// Each one loses the whole file.
    whole: Vec<Predicate>,
    /// The other documents that lose their claims, with the condition that keeps them.
    documents: Vec<(Span, Predicate)>,
    /// Every condition of both kinds.
    anywhere: Vec<Predicate>,
}

enum LocalRegionKind {
    Arm(Rc<FrozenTest>, bool),
    Repeat(usize),
    Break,
}

struct LocalRegion {
    selection_idx: usize,
    seg_range: (usize, usize),
    kind: LocalRegionKind,
    /// When set, this arm was line-anchored to a preceding `\n<spaces>` prefix (`lead_back` bytes
    /// before `seg_range.0`) and its enclosing `Select` ends at segment index `select_end_seg`.
    line_anchor: Option<(usize, usize)>,
}

struct Superposed {
    context: LayoutContext,
    payload_slots: Vec<PayloadSlot>,
    inline_selects: Vec<InlineSelect>,
    local_regions: Vec<LocalRegion>,
    unknown_places: Vec<UnknownPlace>,
    next_repeat_group: usize,
    hit_limit: bool,
}

struct CaptureUnwrap {
    graph: Rc<TextBuffer>,
    prefix: String,
    indentation: usize,
    strip_marker_passes: usize,
}

struct ExpandedSelect {
    decision: Rc<FrozenTest>,
    yes: Rc<TextBuffer>,
    no: Rc<TextBuffer>,
    prefix: String,
    extra_indent: usize,
}

struct CertifiedLayout {
    context: LayoutContext,
    documents: ManifestChunks,
    partial_unknown: Predicate,
    all_unknown: Predicate,
    /// The documents known only under a condition of their own.
    known: Vec<(Span, Predicate)>,
    suffix_guards: Vec<(Span, Predicate, bool)>,
}

enum StructuralOutcome {
    Certified(Box<CertifiedLayout>),
    /// Both outcomes of `fork` need a layout of their own. Without room for two, the arm `empty`
    /// is laid out empty.
    Pin {
        fork: Rc<FrozenTest>,
        empty: (Rc<FrozenTest>, bool),
    },
    /// No layout holds the arm.
    Empty(Rc<FrozenTest>, bool),
    Widen(&'static crate::losses::Lost),
}

impl StructuralOutcome {
    fn pin(decision: &Rc<FrozenTest>, taken: bool) -> Self {
        Self::Pin {
            fork: Rc::clone(decision),
            empty: (Rc::clone(decision), taken),
        }
    }
}

struct SuperposeWalker<'a, 'b> {
    builder: &'a mut LayoutBuilder<'b>,
    pin_state: &'a PinState,
    state: Superposed,
    walk_remaining: usize,
}

impl LayoutBuilder<'_> {
    pub(super) fn build_superposed(&mut self, graph: &Rc<TextBuffer>, root_condition: &Predicate) {
        if !self.feasible(root_condition, &Predicate::True) {
            return;
        }
        let root = PinState {
            pinned: Vec::new(),
            emptied: Vec::new(),
            ambient: root_condition.clone(),
        };
        if matches!(self.output, FileOutput::Text) {
            let mut sup = self.superpose(graph, &root);
            if sup.hit_limit {
                self.lose(lost!(LayoutBudget, LayoutWork));
                self.unknown.push(root_condition.clone());
                return;
            }
            sup.context.condition = root_condition.clone();
            self.seal_layout(sup.context, ManifestChunks::default());
            return;
        }
        let mut pending = VecDeque::from([root]);
        let mut completed = 0_usize;
        let mut steps = 0_usize;
        while let Some(pin_state) = pending.pop_front() {
            if self.remaining == 0 || steps >= MAX_PIN_STEPS {
                self.lose(lost!(LayoutBudget, LayoutWork));
                self.unknown.push(pin_state.ambient);
                self.unknown.extend(pending.into_iter().map(|s| s.ambient));
                break;
            }
            steps += 1;
            self.remaining = self.remaining.saturating_sub(1);
            let sup = self.superpose(graph, &pin_state);
            match self.certify_superposed(sup, &pin_state) {
                StructuralOutcome::Certified(certified) => {
                    if self.seal_certified_layout(*certified, pin_state.ambient) {
                        completed += 1;
                    }
                }
                StructuralOutcome::Empty(decision, taken) => {
                    self.lose(lost!(LayoutUnreadable));
                    pending.push_front(pin_state.with_empty_arm(decision, taken));
                }
                StructuralOutcome::Pin {
                    fork,
                    empty: (emptied, taken),
                } => {
                    let (children, uncovered) = self.split_pin_state(&pin_state, &fork);
                    let fits = completed + pending.len() + children.len() <= MAX_PINNED_LAYOUTS;
                    tracing::debug!(
                        target: "helm_schema_ir::value::yaml::superpose",
                        decision_id = fork.id,
                        cause = emptied.id,
                        when_true = ?fork.when_true,
                        when_false = ?fork.when_false,
                        coverage = ?fork.coverage,
                        pinned_len = pin_state.pinned.len(),
                        completed,
                        pending = pending.len(),
                        fits,
                        "pinning structural decision"
                    );
                    if fits {
                        if uncovered != Predicate::False {
                            self.unknown.push(uncovered);
                        }
                        // The combinations that depart least from the chart's own values come
                        // first: most installations use them, whatever room the others leave.
                        let (shipped, others): (Vec<_>, Vec<_>) = children
                            .into_iter()
                            .partition(|child| !self.departs_from_defaults(child));
                        for child in shipped.into_iter().rev() {
                            pending.push_front(child);
                        }
                        pending.extend(others);
                    } else {
                        self.lose(lost!(LayoutOverflow, LayoutContexts));
                        pending.push_front(pin_state.with_empty_arm(emptied, taken));
                    }
                }
                StructuralOutcome::Widen(loss) => {
                    tracing::debug!(
                        target: "helm_schema_ir::value::yaml::superpose",
                        ?loss,
                        pinned_len = pin_state.pinned.len(),
                        "widening superposed layout"
                    );
                    self.lose(loss);
                    self.unknown.push(pin_state.ambient);
                }
            }
        }
        tracing::debug!(
            target: "helm_schema_ir::value::yaml::superpose",
            completed,
            steps,
            "file laid out"
        );
    }

    /// Whether the chart's own values exclude the side that `state` pinned last. The condition of
    /// the whole file does not count: a file that is off by default is mostly used with the
    /// defaults of everything else.
    fn departs_from_defaults(&self, state: &PinState) -> bool {
        let Some(defaults) = self.chain.and_then(|arena| arena.chart_defaults.get()) else {
            return false;
        };
        state.pinned.last().is_some_and(|(decision, taken)| {
            let guard = possible_layout_guard(decision, *taken);
            super::super::validity::condition_holds_on_defaults(&guard, defaults) == Some(false)
        })
    }

    fn seal_certified_layout(&mut self, certified: CertifiedLayout, ambient: Predicate) -> bool {
        let CertifiedLayout {
            mut context,
            documents,
            partial_unknown,
            all_unknown,
            known,
            suffix_guards,
        } = certified;
        for (range, condition) in known {
            context.selections.push(SelectedSpan {
                range,
                condition: self
                    .memo
                    .normalize(Predicate::all(vec![ambient.clone(), condition])),
                capability: None,
                local: false,
                repeat: false,
                survival_suffix: false,
            });
        }
        if all_unknown != Predicate::False {
            let unknown_slice = self
                .memo
                .normalize(Predicate::all(vec![ambient.clone(), all_unknown]));
            if unknown_slice != Predicate::False {
                self.unknown.push(unknown_slice);
            }
        }
        if partial_unknown == Predicate::False {
            context.condition = ambient;
        } else {
            let covered = partial_unknown.negated();
            context.selections.push(SelectedSpan {
                range: Span::new(0, context.skeleton.text.len()),
                condition: covered.clone(),
                capability: None,
                local: false,
                repeat: false,
                survival_suffix: false,
            });
            context.condition = self.memo.normalize(Predicate::all(vec![ambient, covered]));
        }
        for (range, condition, survival_suffix) in suffix_guards {
            context.selections.push(SelectedSpan {
                range,
                condition,
                capability: None,
                local: true,
                repeat: false,
                survival_suffix,
            });
        }
        if context.condition == Predicate::False {
            false
        } else {
            self.seal_layout(context, documents);
            true
        }
    }

    fn split_pin_state(
        &self,
        parent: &PinState,
        decision: &Rc<FrozenTest>,
    ) -> (Vec<PinState>, Predicate) {
        let guards = [
            possible_layout_guard(decision, true),
            possible_layout_guard(decision, false),
        ];
        let covered = self.memo.normalize(Predicate::Or(guards.to_vec()));
        let uncovered = if covered == Predicate::True {
            Predicate::False
        } else {
            self.memo.normalize(Predicate::all(vec![
                parent.ambient.clone(),
                covered.negated(),
            ]))
        };
        let children = [true, false]
            .into_iter()
            .zip(guards)
            .filter_map(|(taken, guard)| {
                let ambient = self
                    .memo
                    .normalize(Predicate::all(vec![parent.ambient.clone(), guard]));
                self.feasible(&ambient, &Predicate::True).then(|| {
                    let mut pinned = parent.pinned.clone();
                    pinned.push((Rc::clone(decision), taken));
                    PinState {
                        pinned,
                        emptied: parent.emptied.clone(),
                        ambient,
                    }
                })
            })
            .collect();
        (children, uncovered)
    }

    fn decision_arm_selection(
        &self,
        decision: &FrozenTest,
        taken: bool,
        range: Span,
        local: bool,
    ) -> SelectedSpan {
        let FrozenTest {
            id,
            when_true,
            when_false,
            coverage,
            capability: _,
            runtime: _,
            string_check: _,
        } = decision;
        let exact = *coverage == Coverage::Exact && decision.certified_guards().is_some();
        let guard = if taken { when_true } else { when_false };
        let capability = (!local)
            .then(|| decision.placement_capability(taken))
            .flatten();
        let condition = if exact {
            guard.clone()
        } else if capability.is_none()
            && *when_true == Predicate::False
            && *when_false == Predicate::False
        {
            let choice = Predicate::Approximate(
                format!("executed output choice {:016x}:{id}", self.decision_scope),
                BTreeSet::new(),
                helm_schema_core::ApproximationRole::OutputBranch,
                None,
            );
            if taken { choice } else { choice.negated() }
        } else {
            let approx = Predicate::approximate_with_sound_predicate(
                format!("executed output {:016x}:{id} {taken}", self.decision_scope),
                BTreeSet::new(),
                guard.clone(),
            );
            let possible = possible_layout_guard(decision, taken);
            if possible == Predicate::True {
                approx
            } else {
                self.memo.normalize(Predicate::all(vec![possible, approx]))
            }
        };
        SelectedSpan {
            range,
            condition,
            capability,
            local,
            repeat: false,
            survival_suffix: false,
        }
    }

    fn superpose(&mut self, graph: &Rc<TextBuffer>, pin_state: &PinState) -> Superposed {
        let state = Superposed {
            context: LayoutContext::empty(),
            payload_slots: Vec::new(),
            inline_selects: Vec::new(),
            local_regions: Vec::new(),
            unknown_places: Vec::new(),
            next_repeat_group: 0,
            hit_limit: false,
        };
        let empty_ctx = Rc::new(Vec::new());
        let mut walker = SuperposeWalker {
            builder: self,
            pin_state,
            state,
            walk_remaining: PER_WALK_NODE_BUDGET,
        };
        walker.walk_buffer(
            graph,
            &Frame {
                indentation: 0,
                context: &empty_ctx,
                ambient: &pin_state.ambient,
                strip_marker_passes: 0,
            },
        );
        let mut state = walker.state;
        let full = Span::new(0, state.context.skeleton.text.len());
        for (decision, taken) in &pin_state.pinned {
            state
                .context
                .selections
                .push(self.decision_arm_selection(decision, *taken, full, false));
        }
        state
    }

    fn certify_superposed(
        &mut self,
        mut sup: Superposed,
        pin_state: &PinState,
    ) -> StructuralOutcome {
        if sup.hit_limit {
            return StructuralOutcome::Widen(lost!(LayoutBudget, LayoutWork));
        }
        if let Some(outcome) = self.marker_outcome(&sup) {
            return outcome;
        }
        let mut parsed = match self.parse_pass1(&mut sup) {
            Ok(parsed) => parsed,
            Err(outcome) => return outcome,
        };
        if sup.payload_slots.iter().any(|slot| slot.shape.is_none()) {
            classify_all_payload_slots(&mut sup, &parsed.chunks.owned);
            if !apply_payload_slots(&mut sup) {
                return StructuralOutcome::Widen(lost!(LayoutUnreadable));
            }
            let Some(next) = self.remaining.checked_sub(1) else {
                return StructuralOutcome::Widen(lost!(LayoutBudget, LayoutWork));
            };
            self.remaining = next;
            let Some(pass2) = self.syntax.documents(&sup.context.skeleton, self.output) else {
                return StructuralOutcome::Widen(lost!(LayoutUnreadable));
            };
            parsed = pass2;
        }
        if let Some(outcome) = self.refused_arm(&sup, &parsed) {
            return outcome;
        }
        if let Some(outcome) =
            unowned_serializer_outcome(&sup, &parsed, self.output, pin_state.pinned.len())
        {
            return outcome;
        }
        if let Some(inline) = self.first_structural_inline(&sup, &parsed) {
            tracing::debug!(
                target: "helm_schema_ir::value::yaml::superpose",
                decision_id = inline.decision.id,
                "structural inline select"
            );
            return StructuralOutcome::pin(&inline.decision, inline.printed_arm());
        }
        if let Some(outcome) = self.first_structural_region(&sup, &parsed) {
            return outcome;
        }
        let ordinary_keys = self.ordinary_keys(&sup, &parsed.chunks.owned);
        let UnknownReach {
            whole,
            documents: known,
            anywhere,
        } = self.unknown_reach(&sup, ordinary_keys);
        let (partial_unknown, all_unknown, mut suffix_guards) =
            self.collect_partial_slot_guards(&sup, &parsed.chunks.owned, whole, anywhere);
        for slot in &sup.payload_slots {
            if let Some((decision, taken)) = &slot.select_guard
                && let Some(seg) = sup.context.skeleton.segments.get(slot.seg_idx)
                && seg.range.start < seg.range.end
            {
                let sel = self.decision_arm_selection(decision, *taken, seg.range, true);
                suffix_guards.push((seg.range, sel.condition, false));
            }
        }
        StructuralOutcome::Certified(Box::new(CertifiedLayout {
            context: sup.context,
            documents: parsed.chunks,
            partial_unknown,
            all_unknown,
            known,
            suffix_guards,
        }))
    }

    /// What becomes of a file whose text still holds `<no value>` after every piece lost its own.
    /// Either the marker is spread over several pieces and Helm deletes it, or deleting others
    /// brought it together and Helm keeps it: nobody knows which.
    fn marker_outcome(&self, sup: &Superposed) -> Option<StructuralOutcome> {
        if !matches!(self.output, FileOutput::Manifest) {
            return None;
        }
        let marker = *marker_ranges(&sup.context.skeleton.text).first()?;
        Some(
            superposed_arms(sup)
                .filter(|arm| arm.span.start < marker.end && marker.start < arm.span.end)
                .max_by_key(|arm| arm.span.end - arm.span.start)
                .map_or(StructuralOutcome::Widen(lost!(LayoutUnresolved)), |arm| {
                    StructuralOutcome::pin(&arm.decision, arm.taken)
                }),
        )
    }

    /// The outcome that gets a refused chunk read, or `None` when no arm is to blame.
    fn refused_arm(&self, sup: &Superposed, parsed: &ParsedDocuments) -> Option<StructuralOutcome> {
        for err in &parsed.errors {
            let arms: Vec<LaidArm> = superposed_arms(sup)
                .filter_map(|arm| {
                    let start = arm.span.start.max(err.offset);
                    let end = arm.span.end.min(err.scope.end);
                    (start < end).then(|| LaidArm {
                        span: Span::new(start - err.offset, end - err.offset),
                        ..arm
                    })
                })
                .collect();
            let text = sup
                .context
                .skeleton
                .text
                .get(err.offset..err.scope.end)
                .unwrap_or_default();
            let refused = RefusedChunk::new(text, err.problem.saturating_sub(err.offset), arms);
            if let Some(blame) = refused.blame() {
                // A layout of its own proves that the file is refused where the arm is printed.
                return Some(if blame.fork || err.exact_rejection {
                    StructuralOutcome::pin(&blame.decision, blame.taken)
                } else {
                    StructuralOutcome::Empty(blame.decision, blame.taken)
                });
            }
            self.lose(lost!(LayoutUnreadable));
        }
        None
    }

    /// What the places of unknown text and the computed keys leave unknown.
    fn unknown_reach(
        &self,
        sup: &Superposed,
        ordinary_keys: Vec<(Span, Predicate)>,
    ) -> UnknownReach {
        let segments = &sup.context.skeleton.segments;
        let end_of = |count: usize| {
            count
                .checked_sub(1)
                .and_then(|index| segments.get(index))
                .map_or(0, |segment| segment.range.end)
        };
        let several = split_manifest_ranges(&sup.context.skeleton.text).len() > 1;
        let mut known = UnknownReach::default();
        let places = sup
            .unknown_places
            .iter()
            .map(|UnknownPlace { seg_range, reach }| {
                let (first, last) = *seg_range;
                // A condition over loop members has no form for the whole document: it may hold
                // for some member.
                let safe = super::super::validity::under_approximate_unbound_wildcards(
                    &self.memo.normalize(reach.negated()),
                    &BTreeSet::new(),
                );
                (Span::new(end_of(first), end_of(last)), safe)
            })
            .chain(ordinary_keys);
        for (printed, safe) in places {
            known.anywhere.push(safe.negated());
            match self.output {
                FileOutput::Manifest if several => known.documents.extend(
                    documents_changed_from(sup, printed)
                        .into_iter()
                        .map(|document| (document, safe.clone())),
                ),
                FileOutput::Manifest | FileOutput::YamlDocument | FileOutput::Text => {
                    known.whole.push(safe.negated());
                }
            }
        }
        known
    }

    /// The computed keys over a collection, each with the condition under which it is not the
    /// merge key `<<`. The merge can replace entries written before the key.
    fn ordinary_keys(
        &mut self,
        sup: &Superposed,
        owned_docs: &[DocumentLayout],
    ) -> Vec<(Span, Predicate)> {
        let mut ordinary_keys = Vec::new();
        for doc in owned_docs {
            let owned = &doc.ownership;
            for key in owned
                .computed_keys
                .iter()
                .filter_map(|&index| owned.nodes.get(index))
            {
                // Texts of this state hold no `<`. A tagged key can still spell `<<` with escapes; it
                // is no plain token, so what follows it is unknown.
                let terms = &sup.context.terms;
                let ordinary =
                    token_query(&mut self.lexical, owned, terms, key.span.start, |lexical| {
                        lexical.range(
                            owned,
                            key.span,
                            terms,
                            BTreeMap::from([(LexicalState::SingleSafe, Predicate::True)]),
                            self.memo,
                        )
                    })
                    .remove(&LexicalState::SingleSafe)
                    .unwrap_or(Predicate::False);
                let printed = Span::new(doc.offset + key.span.start, doc.offset + key.span.end);
                let active = selection_guard(&sup.context.selections, printed);
                let safe = super::super::validity::under_approximate_unbound_wildcards(
                    &self
                        .memo
                        .normalize(Predicate::Or(vec![active.negated(), ordinary])),
                    &BTreeSet::new(),
                );
                if safe != Predicate::True {
                    self.lose(lost!(LayoutUnresolved));
                    ordinary_keys.push((printed, safe));
                }
            }
        }
        ordinary_keys
    }

    fn collect_partial_slot_guards(
        &self,
        sup: &Superposed,
        owned_docs: &[DocumentLayout],
        mut whole_unknown_parts: Vec<Predicate>,
        mut all_unknown_parts: Vec<Predicate>,
    ) -> (Predicate, Predicate, Vec<(Span, Predicate, bool)>) {
        let mut suffix_guards = Vec::new();
        let total_len = sup.context.skeleton.text.len();
        for slot in &sup.payload_slots {
            if (slot.in_block_scalar && !slot.dropped_arm)
                || slot.detected.unknown_guard == Predicate::False
            {
                continue;
            }
            let slot_unknown = self.memo.normalize(Predicate::all(vec![
                slot.ambient.clone(),
                slot.detected.unknown_guard.clone(),
            ]));
            if slot_unknown == Predicate::False {
                continue;
            }
            all_unknown_parts.push(slot_unknown.clone());
            if let Some(slot_range) = slot_nested_in_literal_pair(sup, owned_docs, slot) {
                // When the slot sits strictly indented under a literal block-mapping key (e.g.
                // `labels: {{- include "tplvalues.render" ... | nindent 4 }}`), an action-free
                // string with no unindented YAML line break cannot escape its pair to alter
                // earlier sibling fields; keep `!unknown_guard` on the slot itself and
                // `!slot_unknown` on the trailing suffix `[slot_range.end..total_len)`.
                whole_unknown_parts.push(Predicate::all(vec![
                    slot_unknown.clone(),
                    slot.detected.prefix_safe_guard.negated(),
                ]));
                suffix_guards.push((slot_range, slot.detected.unknown_guard.negated(), false));
                if slot_range.end < total_len {
                    suffix_guards.push((
                        Span::new(slot_range.end, total_len),
                        slot_unknown.negated(),
                        true,
                    ));
                }
            } else {
                whole_unknown_parts.push(slot_unknown);
            }
        }
        (
            self.memo.normalize(Predicate::Or(whole_unknown_parts)),
            self.memo.normalize(Predicate::Or(all_unknown_parts)),
            suffix_guards,
        )
    }

    fn parse_pass1(&mut self, sup: &mut Superposed) -> Result<ParsedDocuments, StructuralOutcome> {
        let mut retries = sup.payload_slots.len().min(8);
        loop {
            let Some(next) = self.remaining.checked_sub(1) else {
                return Err(StructuralOutcome::Widen(lost!(LayoutBudget, LayoutWork)));
            };
            self.remaining = next;
            let Some(parsed) = self.syntax.documents(&sup.context.skeleton, self.output) else {
                return Err(StructuralOutcome::Widen(lost!(LayoutUnreadable)));
            };
            if parsed.errors.is_empty() || sup.payload_slots.is_empty() {
                return Ok(parsed);
            }
            if retries > 0 && fill_inline_slot_at_error(sup, &parsed.errors) {
                retries -= 1;
                continue;
            }
            if let Some(outcome) = self.refused_arm(sup, &parsed) {
                return Err(outcome);
            }
            return Ok(parsed);
        }
    }

    fn first_structural_inline<'s>(
        &self,
        sup: &'s Superposed,
        parsed: &ParsedDocuments,
    ) -> Option<&'s InlineSelect> {
        let is_yaml_doc = matches!(self.output, FileOutput::YamlDocument);
        for inline in &sup.inline_selects {
            if parsed.refused(inline.range) {
                continue;
            }
            if is_yaml_doc
                && inline.decision.coverage == Coverage::Exact
                && (buffer_is_empty(&inline.yes, &mut 32)
                    || buffer_is_empty(&inline.no, &mut 32)
                    || inline.yes.parts.len() > 1
                    || inline.no.parts.len() > 1)
            {
                return Some(inline);
            }
            let Some(doc) = parsed
                .chunks
                .owned
                .iter()
                .find(|d| d.offset <= inline.range.start && inline.range.end <= d.scope.end)
            else {
                return Some(inline);
            };
            let local = Span::new(
                inline.range.start - doc.offset,
                inline.range.end - doc.offset,
            );
            if !inline_select_certified(&doc.ownership, local, inline) {
                return Some(inline);
            }
        }
        None
    }

    fn first_structural_region(
        &self,
        sup: &Superposed,
        parsed: &ParsedDocuments,
    ) -> Option<StructuralOutcome> {
        let owned_docs = &parsed.chunks.owned;
        let text = &sup.context.skeleton.text;
        let is_manifest = matches!(self.output, FileOutput::Manifest);
        let chunks: Vec<ManifestChunk<'_>> = owned_docs
            .iter()
            .map(|doc| ManifestChunk {
                scope: doc.scope,
                offset: doc.offset,
                ownership: &doc.ownership,
            })
            .collect();
        let text_is_safe = text_is_safe_for_neutral(text);
        let block_text = if is_manifest {
            regions_of_block_text(sup, owned_docs)
        } else {
            vec![false; sup.local_regions.len()]
        };
        let mut repeat_parents = AHashMap::new();
        let mut first_widen: Option<StructuralOutcome> = None;
        for (region, in_block, selection) in outermost_first(sup, block_text) {
            let span = selection.range;
            // Nothing in a refused document is placed. Its last line break still decides whether
            // the separator behind it begins a line.
            let refused = parsed.refused(span);
            let ends_document =
                span.end < text.len() && parsed.errors.iter().any(|err| err.scope.end == span.end);
            if span.start >= span.end || refused && !ends_document {
                continue;
            }
            let repeatable = matches!(region.kind, LocalRegionKind::Repeat(_));
            let line_anchor_ok = region.line_anchor.is_none_or(|(_, select_end_seg)| {
                line_anchor_satisfied(&sup.context.skeleton, &chunks, span, select_end_seg)
            });
            let is_neutral = !refused
                && (in_block
                    || line_anchor_ok
                        && text_is_safe
                        && region_is_neutral(
                            text,
                            owned_docs,
                            &chunks,
                            is_manifest,
                            span,
                            repeatable,
                        ));
            let group_ok = match region.kind {
                LocalRegionKind::Repeat(group) if in_block => {
                    repeat_parents.entry(group).or_insert(None).is_none()
                }
                LocalRegionKind::Repeat(group) if is_neutral => {
                    check_repeat_group_parent(&chunks, span, group, &mut repeat_parents)
                }
                _ => true,
            };
            let has_capability = match &region.kind {
                LocalRegionKind::Arm(decision, _) => {
                    decision.placement_capability(true).is_some()
                        || decision.placement_capability(false).is_some()
                }
                _ => false,
            };
            let header_conflict = is_neutral
                && !in_block
                && matches!(region.kind, LocalRegionKind::Arm(..))
                && (!selection.is_proved() || has_capability)
                && span_overlaps_root_header(&chunks, span);
            if is_neutral && group_ok && !header_conflict {
                continue;
            }
            tracing::debug!(
                target: "helm_schema_ir::value::yaml::superpose",
                is_manifest,
                repeatable,
                is_neutral,
                in_block,
                group_ok,
                header_conflict,
                span = ?span,
                token = ?owned_docs
                    .iter()
                    .find(|doc| doc.scope.start <= span.start && span.end <= doc.scope.end)
                    .and_then(|doc| {
                        let local = Span::new(
                            span.start.checked_sub(doc.offset)?,
                            span.end.checked_sub(doc.offset)?,
                        );
                        enclosing_token(&doc.ownership, local).map(|node| (node.kind, node.key))
                    }),
                snippet = ?text.get(span.start..span.end.min(span.start + 160)),
                "non-neutral local region"
            );
            let outcome = pin_for_non_neutral_region(sup, &region.kind, span, header_conflict);
            if matches!(outcome, StructuralOutcome::Pin { .. }) {
                return Some(outcome);
            }
            first_widen.get_or_insert(outcome);
        }
        first_widen
    }
}

/// The optional regions, each with whether it is block text. The outermost comes first: where its
/// text is not printed, the choices inside it need no layout at all. Asked last, it would double
/// every layout they made.
fn outermost_first(
    sup: &Superposed,
    block_text: Vec<bool>,
) -> Vec<(&LocalRegion, bool, &SelectedSpan)> {
    let mut regions = sup
        .local_regions
        .iter()
        .zip(block_text)
        .filter_map(|(region, in_block)| {
            let selection = sup.context.selections.get(region.selection_idx)?;
            Some((region, in_block, selection))
        })
        .collect::<Vec<_>>();
    regions.sort_by_key(|(_, _, selection)| {
        std::cmp::Reverse(selection.range.end.saturating_sub(selection.range.start))
    });
    regions
}

fn unowned_serializer_outcome(
    sup: &Superposed,
    parsed: &ParsedDocuments,
    output: FileOutput,
    pinned_len: usize,
) -> Option<StructuralOutcome> {
    let owned = &parsed.chunks.owned;
    let trailing_limit = matches!(output, FileOutput::YamlDocument)
        .then(|| owned.first().map(|doc| doc.scope.end))
        .flatten();
    let has_unowned = sup.context.skeleton.segments.iter().any(|seg| {
        seg.placeholder
            && trailing_limit.is_none_or(|end| seg.range.start < end)
            && sup
                .context
                .terms
                .get(seg.piece)
                .is_some_and(|t| t.serializer.is_some())
            && trimmed_non_ws_span(&sup.context.skeleton.text, seg.range).is_some_and(|core| {
                !parsed.refused(core)
                    && !owned
                        .iter()
                        .any(|doc| doc.scope.start <= core.start && core.end <= doc.scope.end)
            })
    });
    if !has_unowned {
        return None;
    }
    tracing::debug!(
        target: "helm_schema_ir::value::yaml::superpose",
        pinned_len,
        "unowned serializer in superposed layout"
    );
    Some(
        superposed_arms(sup)
            .next()
            .map_or(StructuralOutcome::Widen(lost!(LayoutUnresolved)), |arm| {
                StructuralOutcome::pin(&arm.decision, arm.taken)
            }),
    )
}

fn line_anchor_satisfied(
    skeleton: &Skeleton,
    chunks: &[ManifestChunk<'_>],
    span: Span,
    select_end_seg: usize,
) -> bool {
    let end_at_eol = select_end_seg
        .checked_sub(1)
        .and_then(|i| skeleton.segments.get(i))
        .map(|s| s.range.end)
        .and_then(|end| skeleton.text.get(end..))
        .is_some_and(|rest| {
            matches!(
                rest.trim_start_matches(' ').as_bytes().first(),
                None | Some(&b'\n')
            )
        });
    let not_in_scalar = chunks
        .iter()
        .find(|c| c.offset <= span.start && span.start <= c.scope.end)
        .is_none_or(|c| {
            let local = span.start - c.offset;
            !c.ownership.nodes.iter().any(|n| {
                matches!(
                    n.kind,
                    YamlNodeKind::Scalar(_) | YamlNodeKind::BlockScalar { indent: _ }
                ) && n.span.start <= local
                    && local < n.span.end
            })
        });
    end_at_eol && not_in_scalar
}

/// Whether `span` is neutral in `text`, which [`text_is_safe_for_neutral`] accepted.
fn region_is_neutral(
    text: &str,
    owned_docs: &[DocumentLayout],
    chunks: &[ManifestChunk<'_>],
    is_manifest: bool,
    span: Span,
    repeatable: bool,
) -> bool {
    if is_manifest {
        return neutral_manifest_in_safe_text(text, chunks, span, repeatable);
    }
    owned_docs.first().is_some_and(|doc| {
        !doc.trailing_content
            && doc.scope.end == text.len()
            && neutral_in_safe_text(&doc.ownership, span, repeatable)
            && !doc.ownership.nodes.iter().any(|n| {
                span.start <= n.span.start
                    && n.span.start < span.end
                    && match n.kind {
                        YamlNodeKind::Sequence => repeatable || n.span.end > span.end,
                        YamlNodeKind::Item => {
                            repeatable
                                || !n
                                    .parent
                                    .and_then(|p| doc.ownership.nodes.get(p))
                                    .is_some_and(|seq| {
                                        seq.kind == YamlNodeKind::Sequence
                                            && span.start <= seq.span.start
                                            && seq.span.end <= span.end
                                    })
                        }
                        _ => false,
                    }
            })
    })
}

fn pin_for_non_neutral_region(
    sup: &Superposed,
    kind: &LocalRegionKind,
    span: Span,
    header_conflict: bool,
) -> StructuralOutcome {
    let enclosing: Vec<_> = superposed_arms(sup)
        .filter(|arm| arm.span.start <= span.start && span.end <= arm.span.end)
        .collect();
    let outside_of = |inner: &Rc<FrozenTest>, exact: bool| {
        enclosing
            .iter()
            .filter(|arm| !Rc::ptr_eq(&arm.decision, inner))
            .filter(|arm| !exact || is_exact_choice(&arm.decision))
            .max_by_key(|arm| arm.span.end - arm.span.start)
            .map(|arm| &arm.decision)
    };
    match kind {
        LocalRegionKind::Arm(decision, taken) => {
            let outer = if header_conflict {
                outside_of(decision, false)
            } else if is_exact_choice(decision) {
                None
            } else {
                outside_of(decision, true)
            };
            StructuralOutcome::Pin {
                fork: Rc::clone(outer.unwrap_or(decision)),
                empty: (Rc::clone(decision), *taken),
            }
        }
        LocalRegionKind::Repeat(_) | LocalRegionKind::Break => {
            let Some(inner) = enclosing
                .iter()
                .min_by_key(|arm| arm.span.end - arm.span.start)
            else {
                return StructuralOutcome::Widen(lost!(LayoutUnreadable));
            };
            let fork = outside_of(&inner.decision, true).unwrap_or(&inner.decision);
            StructuralOutcome::Pin {
                fork: Rc::clone(fork),
                empty: (Rc::clone(&inner.decision), inner.taken),
            }
        }
    }
}

fn is_exact_choice(decision: &FrozenTest) -> bool {
    decision.coverage == Coverage::Exact && decision.certified_guards().is_some()
}

#[derive(Clone, Copy)]
struct WalkCheckpoint {
    text: usize,
    segments: usize,
    terms: usize,
    selections: usize,
    local_regions: usize,
    payload_slots: usize,
    inline_selects: usize,
    without_marker: usize,
}

impl SuperposeWalker<'_, '_> {
    fn walk_buffer(&mut self, graph: &Rc<TextBuffer>, frame: &Frame<'_>) {
        for (index, output) in graph.parts.iter().enumerate() {
            if self.state.hit_limit {
                return;
            }
            if !matches!(output.content(), TextPart::Bytes(_)) {
                let Some(next) = self.walk_remaining.checked_sub(1) else {
                    self.state.hit_limit = true;
                    return;
                };
                self.walk_remaining = next;
            }
            let node = NodeRef {
                buffer: Rc::clone(graph),
                index,
                start: 0,
                indentation: frame.indentation,
                context: Rc::clone(frame.context),
                serializer: None,
            };
            match output.content() {
                TextPart::Bytes(bytes) => {
                    self.append_literal(bytes, node, frame.strip_marker_passes);
                }
                TextPart::Frozen(value) => self.walk_frozen(value, node, frame),
                TextPart::Select { decision, yes, no } => {
                    self.walk_select(decision, [yes, no], &node, frame);
                }
                TextPart::Repeat(repeat) => self.walk_repeat(repeat, &node, frame),
                TextPart::Unknown(_) => {
                    self.state.hit_limit |= !self.state.context.append("00000000", true, node);
                }
            }
        }
    }

    fn walk_frozen(&mut self, value: &FrozenValue, node: NodeRef, frame: &Frame<'_>) {
        let spelling = self.builder.syntax.frozen_spelling(value);
        if let Some(text) = &spelling.text
            && spelling.independent
        {
            self.append_literal(text, node, frame.strip_marker_passes);
            return;
        }
        let is_text = matches!(self.builder.output, FileOutput::Text);
        if !is_text
            && let Some(detected) = spelling.serializer(value).cloned()
            && self.payload_slot_feasible(frame.ambient, &detected.unknown_guard)
        {
            self.push_payload_slot(node, detected, frame.ambient, false, None);
            return;
        }
        let allow_strip_marker = matches!(self.builder.output, FileOutput::Manifest);
        if let Some(CaptureUnwrap {
            graph,
            prefix,
            indentation: extra_indent,
            strip_marker_passes,
        }) = unwrap_capture(value, allow_strip_marker, &mut 64)
        {
            if !prefix.is_empty() && !self.state.context.append(&prefix, false, node.clone()) {
                self.state.hit_limit = true;
                return;
            }
            let occs = node.node().into_iter().flat_map(|o| &o.occurrences);
            let child_ctx = Rc::new(node.context.iter().chain(occs).copied().collect());
            self.walk_buffer(
                &graph,
                &Frame {
                    indentation: node.indentation.saturating_add(extra_indent),
                    context: &child_ctx,
                    ambient: frame.ambient,
                    strip_marker_passes: frame
                        .strip_marker_passes
                        .saturating_add(strip_marker_passes),
                },
            );
            return;
        }
        let at_block_start = self.at_line_start_or_indent();
        if !is_text
            && let Some(ExpandedSelect {
                decision,
                yes,
                no,
                prefix,
                extra_indent,
            }) = expand_structural_value_select(
                self.builder.syntax,
                value,
                node.node(),
                at_block_start,
            )
        {
            if !prefix.is_empty() && !self.state.context.append(&prefix, false, node.clone()) {
                self.state.hit_limit = true;
                return;
            }
            self.walk_select(
                &decision,
                [&yes, &no],
                &node,
                &Frame {
                    indentation: node.indentation.saturating_add(extra_indent),
                    context: frame.context,
                    ambient: frame.ambient,
                    strip_marker_passes: frame.strip_marker_passes,
                },
            );
            return;
        }
        let text = spelling.text.as_deref();
        if text.is_none()
            && !is_text
            && let Some(prefix) = opaque_indent_prefix(value, 32)
            && !self.state.context.append(&prefix, false, node.clone())
        {
            self.state.hit_limit = true;
            return;
        }
        if let Some(text) = text {
            self.append_literal(text, node, frame.strip_marker_passes);
        } else {
            self.state.hit_limit |= !self.state.context.append("00000000", true, node);
        }
    }

    /// Appends text as Helm writes it: a missing value prints `<no value>`, which Helm deletes
    /// from every rendered file (and once per enclosing `tpl` return before manifest output).
    fn append_literal(&mut self, text: &str, node: NodeRef, strip_marker_passes: usize) {
        if !matches!(self.builder.output, FileOutput::Manifest) || !text.contains(REMOVED_MARKER) {
            self.state.hit_limit |= !self.state.context.append(text, false, node);
            return;
        }
        let mut written = text.replace(REMOVED_MARKER, "");
        for _ in 0..strip_marker_passes {
            if !written.contains(REMOVED_MARKER) {
                break;
            }
            written = written.replace(REMOVED_MARKER, "");
        }
        if !written.is_empty() {
            let occurrences = node
                .node()
                .map(|node| node.occurrences.clone())
                .unwrap_or_default();
            let without_marker = NodeRef {
                buffer: Rc::new(TextBuffer::immutable_text(vec![OutputNode {
                    part: TextPart::Bytes(written.clone()),
                    occurrences,
                }])),
                index: 0,
                ..node.clone()
            };
            self.state.hit_limit |= !self.state.context.append(&written, false, without_marker);
        }
        self.state.context.without_marker.push(node);
    }

    fn walk_select(
        &mut self,
        decision: &Rc<FrozenTest>,
        branches: [&Rc<TextBuffer>; 2],
        node: &NodeRef,
        frame: &Frame<'_>,
    ) {
        let [yes, no] = branches;
        if let Some(taken) = self.pin_state.pinned_outcome(decision) {
            self.walk_buffer(if taken { yes } else { no }, frame);
            return;
        }
        if self.pin_state.is_emptied(decision, true) || self.pin_state.is_emptied(decision, false) {
            self.walk_beside_empty_arm(decision, branches, frame);
            return;
        }
        if Rc::ptr_eq(yes, no) {
            self.walk_buffer(yes, frame);
            return;
        }
        if buffer_is_empty(yes, &mut 64) && buffer_is_empty(no, &mut 64) {
            return;
        }
        let yes_ok = self
            .builder
            .feasible(frame.ambient, &possible_layout_guard(decision, true));
        let no_ok = self
            .builder
            .feasible(frame.ambient, &possible_layout_guard(decision, false));
        match (yes_ok, no_ok) {
            (false, false) => return,
            (true, false) => {
                self.walk_buffer(yes, frame);
                return;
            }
            (false, true) => {
                self.walk_buffer(no, frame);
                return;
            }
            (true, true) => {}
        }
        let is_text = matches!(self.builder.output, FileOutput::Text);
        let has_capability = decision.placement_capability(true).is_some()
            || decision.placement_capability(false).is_some();
        if !is_text
            && !has_capability
            && let Some((detected, ser_is_yes)) =
                detect_partial_select_serializer(decision, yes, no)
            && self.payload_slot_feasible(frame.ambient, &detected.unknown_guard)
            && let Some((frozen_index, target, mut frozen_det)) = single_serializer_target(
                self.builder.syntax,
                if ser_is_yes { yes } else { no },
                node,
            )
        {
            let arm = if ser_is_yes { yes } else { no };
            frozen_det.unknown_guard = detected.unknown_guard;
            frozen_det.prefix_safe_guard = detected.prefix_safe_guard;
            frozen_det.non_serializer_indent = detected.non_serializer_indent;
            frozen_det.non_serializer_starts_newline = detected.non_serializer_starts_newline;
            self.emit_arm_whitespace(arm, 0..frozen_index, &target.context, frame.indentation);
            self.push_payload_slot(
                target.clone(),
                frozen_det,
                frame.ambient,
                true,
                Some((Rc::clone(decision), ser_is_yes)),
            );
            self.emit_arm_whitespace(
                arm,
                frozen_index + 1..arm.parts.len(),
                &target.context,
                frame.indentation,
            );
            return;
        }
        let at_start = self.at_line_start_or_indent();
        let mut inline = InlineCheck::new(self.builder.syntax);
        if !is_text
            && !has_capability
            && is_inline_scalar_buffer(yes, &mut inline)
            && is_inline_scalar_buffer(no, &mut inline)
            && (!at_start
                || ({
                    let mut rem = 128;
                    buffer_is_dynamic_only(yes, &mut rem) && buffer_is_dynamic_only(no, &mut rem)
                }))
        {
            push_inline_select(decision, [yes, no], node, &mut self.state);
            return;
        }
        self.walk_select_arms(decision, [yes, no], frame, is_text);
    }

    /// Lays out the arms of a decision that has an empty one. Where the empty arm is not reached,
    /// the other one is printed whenever the place is, so it needs no region of its own.
    fn walk_beside_empty_arm(
        &mut self,
        decision: &Rc<FrozenTest>,
        [yes, no]: [&Rc<TextBuffer>; 2],
        frame: &Frame<'_>,
    ) {
        let (_, seg_start) = self.mark();
        let mut reaches = Vec::new();
        for (taken, arm) in [(true, yes), (false, no)] {
            let ambient = self.builder.memo.normalize(Predicate::all(vec![
                frame.ambient.clone(),
                possible_layout_guard(decision, taken),
            ]));
            if !self.builder.feasible(&ambient, &Predicate::True) {
                continue;
            }
            if self.pin_state.is_emptied(decision, taken) {
                reaches.push(ambient);
            } else {
                self.walk_buffer(
                    arm,
                    &Frame {
                        ambient: &ambient,
                        ..*frame
                    },
                );
            }
        }
        let (_, seg_end) = self.mark();
        self.state
            .unknown_places
            .extend(reaches.into_iter().map(|reach| UnknownPlace {
                seg_range: (seg_start, seg_end),
                reach,
            }));
    }

    fn walk_checkpoint(&self) -> WalkCheckpoint {
        WalkCheckpoint {
            text: self.state.context.skeleton.text.len(),
            segments: self.state.context.skeleton.segments.len(),
            terms: self.state.context.terms.len(),
            selections: self.state.context.selections.len(),
            local_regions: self.state.local_regions.len(),
            payload_slots: self.state.payload_slots.len(),
            inline_selects: self.state.inline_selects.len(),
            without_marker: self.state.context.without_marker.len(),
        }
    }

    fn append_literal_pad(&mut self, pad: &str, context: &Rc<Vec<ObservationId>>) -> bool {
        let pad_node = NodeRef {
            buffer: Rc::new(TextBuffer::immutable_text(vec![OutputNode::from(
                TextPart::Bytes(pad.to_owned()),
            )])),
            index: 0,
            start: 0,
            indentation: 0,
            context: Rc::clone(context),
            serializer: None,
        };
        if !self.state.context.append(pad, false, pad_node) {
            self.state.hit_limit = true;
            return false;
        }
        true
    }

    fn rollback_empty_pad(&mut self, cp: WalkCheckpoint, after_pad: usize, end: usize) -> bool {
        if end == after_pad
            && self.state.context.selections.len() == cp.selections
            && self.state.local_regions.len() == cp.local_regions
            && self.state.payload_slots.len() == cp.payload_slots
            && self.state.inline_selects.len() == cp.inline_selects
            && self.state.context.without_marker.len() == cp.without_marker
        {
            self.state.context.skeleton.text.truncate(cp.text);
            self.state.context.skeleton.segments.truncate(cp.segments);
            self.state.context.terms.truncate(cp.terms);
            return true;
        }
        false
    }

    fn arm_line_anchor_span(
        &self,
        need_pad: bool,
        line_prefix_lf: Option<usize>,
        first_emitted_inline: &mut bool,
        start: usize,
        emitted_span: Span,
        prev_regions_len: usize,
    ) -> (usize, usize, bool) {
        let emitted = emitted_span.end > emitted_span.start;
        let starts_nl = emitted
            && self
                .state
                .context
                .skeleton
                .text
                .as_bytes()
                .get(emitted_span.start)
                == Some(&b'\n');
        let ends_nl_or_indent = emitted
            && self
                .state
                .context
                .skeleton
                .text
                .get(emitted_span.start..emitted_span.end)
                .is_some_and(|slice| {
                    let trimmed = slice.trim_end_matches(' ');
                    trimmed.is_empty() || trimmed.ends_with('\n')
                });
        if need_pad && emitted {
            (start, 0, true)
        } else if !need_pad
            && emitted
            && !starts_nl
            && !ends_nl_or_indent
            && let Some(last_lf) = line_prefix_lf
            && !*first_emitted_inline
            && self.can_extend_to_line_anchor(last_lf, start, prev_regions_len)
        {
            *first_emitted_inline = true;
            (last_lf, start - last_lf, true)
        } else {
            (start, 0, false)
        }
    }

    fn walk_select_arms(
        &mut self,
        decision: &Rc<FrozenTest>,
        branches: [&Rc<TextBuffer>; 2],
        frame: &Frame<'_>,
        is_text: bool,
    ) {
        let [yes, no] = branches;
        let line_prefix = (!is_text).then(|| self.line_indent_prefix()).flatten();
        let mut anchored_regions: Vec<usize> = Vec::new();
        let mut first_emitted_inline = false;
        for (arm_idx, (taken, arm)) in [(true, yes), (false, no)].into_iter().enumerate() {
            if self.state.hit_limit {
                return;
            }
            let arm_ambient = self.builder.memo.normalize(Predicate::all(vec![
                frame.ambient.clone(),
                possible_layout_guard(decision, taken),
            ]));
            let need_pad = arm_idx == 1
                && first_emitted_inline
                && line_prefix.is_some()
                && !buffer_starts_with_newline(arm, &mut 32);
            let checkpoint = need_pad.then_some(self.walk_checkpoint());
            let (start, seg_start) = self.mark();
            let prev_regions_len = self.state.local_regions.len();
            if need_pad
                && let Some((_, ref pad)) = line_prefix
                && !self.append_literal_pad(pad, frame.context)
            {
                return;
            }
            let after_pad = self.state.context.skeleton.text.len();
            self.walk_buffer(
                arm,
                &Frame {
                    indentation: frame.indentation,
                    context: frame.context,
                    ambient: &arm_ambient,
                    strip_marker_passes: frame.strip_marker_passes,
                },
            );
            let end = self.state.context.skeleton.text.len();
            if let Some(cp) = checkpoint
                && self.rollback_empty_pad(cp, after_pad, end)
            {
                continue;
            }
            let (arm_start, lead_back, is_anchored) = self.arm_line_anchor_span(
                need_pad,
                line_prefix.as_ref().map(|&(last_lf, _)| last_lf),
                &mut first_emitted_inline,
                start,
                Span::new(after_pad, end),
                prev_regions_len,
            );
            let sel = self.builder.decision_arm_selection(
                decision,
                taken,
                Span::new(arm_start, end),
                true,
            );
            let reg_idx = self.state.local_regions.len();
            self.record_local_region(
                seg_start,
                sel,
                LocalRegionKind::Arm(Rc::clone(decision), taken),
                is_anchored.then_some((lead_back, 0)),
            );
            if is_anchored && self.state.local_regions.len() > reg_idx {
                anchored_regions.push(reg_idx);
            }
        }
        let end_seg = self.state.context.skeleton.segments.len();
        for reg_idx in anchored_regions {
            if let Some(region) = self.state.local_regions.get_mut(reg_idx)
                && let Some((_, ref mut select_end_seg)) = region.line_anchor
            {
                *select_end_seg = end_seg;
            }
        }
    }

    fn walk_repeat(
        &mut self,
        repeat: &super::super::RepeatedOutput,
        node: &NodeRef,
        frame: &Frame<'_>,
    ) {
        let non_empty: Vec<(&TextBuffer, bool)> = repeat
            .bodies
            .iter()
            .map(|b| (b, true))
            .chain(repeat.breaks.iter().map(|b| (b, false)))
            .filter(|(b, _)| !buffer_is_empty(b, &mut 64))
            .collect();
        if non_empty.is_empty() {
            return;
        }
        let at_line_start = self.state.context.skeleton.text.is_empty()
            || self.state.context.skeleton.text.ends_with('\n');
        let mut inline = InlineCheck::new(self.builder.syntax);
        if !at_line_start
            && non_empty
                .iter()
                .all(|(b, _)| is_inline_scalar_buffer(b, &mut inline))
        {
            self.state.hit_limit |= !self.state.context.append("00000000", true, node.clone());
            return;
        }
        let group = self.state.next_repeat_group;
        self.state.next_repeat_group += 1;
        let inputs: BTreeSet<String> = repeat
            .inputs
            .iter()
            .map(helm_schema_core::ValuesPath::encode)
            .collect();
        for (idx, (body, repeatable)) in non_empty.into_iter().enumerate() {
            let (start, seg_start) = self.mark();
            self.walk_buffer(&Rc::new(body.clone()), frame);
            let tag = if repeatable {
                "executed repeat"
            } else {
                "executed repeat break"
            };
            let approx = Predicate::approximate_output_selection(
                format!("{tag} {:016x}:{group}:{idx}", self.builder.decision_scope),
                inputs.clone(),
                Predicate::False,
            );
            let condition = self
                .builder
                .memo
                .normalize(Predicate::all(vec![frame.ambient.clone(), approx]));
            let sel = SelectedSpan {
                range: Span::new(start, self.state.context.skeleton.text.len()),
                condition,
                capability: None,
                local: true,
                repeat: true,
                survival_suffix: false,
            };
            let kind = if repeatable {
                LocalRegionKind::Repeat(group)
            } else {
                LocalRegionKind::Break
            };
            self.record_local_region(seg_start, sel, kind, None);
        }
    }

    fn payload_slot_feasible(&self, ambient: &Predicate, unknown_guard: &Predicate) -> bool {
        if *unknown_guard == Predicate::False {
            return true;
        }
        if super::super::validity::predicate_about_one_round(ambient)
            || super::super::validity::predicate_about_one_round(unknown_guard)
        {
            return false;
        }
        self.builder.feasible(ambient, &unknown_guard.negated())
            || self.builder.feasible(
                &self.pin_state.ambient,
                &super::super::validity::under_approximate(&ambient.negated()),
            )
    }

    fn emit_arm_whitespace(
        &mut self,
        arm: &Rc<TextBuffer>,
        indices: std::ops::Range<usize>,
        context: &Rc<Vec<ObservationId>>,
        indentation: usize,
    ) {
        for index in indices {
            if self.state.hit_limit {
                return;
            }
            if let Some(part) = arm.parts.get(index)
                && let TextPart::Bytes(bytes) = part.content()
            {
                let indented = indented_spelling(bytes, indentation);
                let node = NodeRef {
                    buffer: Rc::clone(arm),
                    index,
                    start: 0,
                    indentation,
                    context: Rc::clone(context),
                    serializer: None,
                };
                self.state.hit_limit |= !self.state.context.append(&indented, false, node);
            }
        }
    }

    fn push_payload_slot(
        &mut self,
        mut node: NodeRef,
        detected: DetectedSerializer,
        ambient: &Predicate,
        dropped_arm: bool,
        select_guard: Option<(Rc<FrozenTest>, bool)>,
    ) {
        let (piece, seg_idx) = (
            self.state.context.terms.len(),
            self.state.context.skeleton.segments.len(),
        );
        node.serializer = Some(SerializerSpelling::new(PayloadShape::Mapping, &detected));
        if self.state.context.append("", true, node) {
            self.state.payload_slots.push(PayloadSlot {
                piece,
                seg_idx,
                detected,
                ambient: ambient.clone(),
                shape: None,
                in_block_scalar: false,
                dropped_arm,
                select_guard,
                applied: false,
            });
        } else {
            self.state.hit_limit = true;
        }
    }

    fn at_line_start_or_indent(&self) -> bool {
        let text = &self.state.context.skeleton.text;
        let line_start = text.rfind('\n').map_or(0, |i| i + 1);
        text.get(line_start..)
            .is_some_and(|rest| rest.bytes().all(|b| b == b' '))
    }

    fn line_indent_prefix(&self) -> Option<(usize, String)> {
        let text = &self.state.context.skeleton.text;
        let last_lf = text.rfind('\n')?;
        let rest = text.get(last_lf + 1..)?;
        rest.bytes()
            .all(|b| b == b' ')
            .then(|| (last_lf, text.get(last_lf..).unwrap_or_default().to_owned()))
    }

    fn can_extend_to_line_anchor(
        &self,
        last_lf: usize,
        start: usize,
        prev_regions_len: usize,
    ) -> bool {
        if last_lf >= start {
            return false;
        }
        let no_placeholder = self
            .state
            .context
            .skeleton
            .segments
            .iter()
            .rev()
            .take_while(|seg| seg.range.end > last_lf)
            .all(|seg| !seg.placeholder || seg.range.start >= start);
        let no_earlier_region = self
            .state
            .local_regions
            .get(..prev_regions_len)
            .unwrap_or_default()
            .iter()
            .filter_map(|r| self.state.context.selections.get(r.selection_idx))
            .all(|sel| sel.range.end <= last_lf || sel.range.start >= start);
        no_placeholder && no_earlier_region
    }

    fn mark(&self) -> (usize, usize) {
        (
            self.state.context.skeleton.text.len(),
            self.state.context.skeleton.segments.len(),
        )
    }

    fn record_local_region(
        &mut self,
        seg_start: usize,
        selection: SelectedSpan,
        kind: LocalRegionKind,
        line_anchor: Option<(usize, usize)>,
    ) {
        let seg_end = self.state.context.skeleton.segments.len();
        if seg_end > seg_start {
            let selection_idx = self.state.context.selections.len();
            self.state.context.selections.push(selection);
            self.state.local_regions.push(LocalRegion {
                selection_idx,
                seg_range: (seg_start, seg_end),
                kind,
                line_anchor,
            });
        }
    }
}

/// The arms in the skeleton with the outcome that prints each. An inline choice counts as one arm.
fn superposed_arms(sup: &Superposed) -> impl Iterator<Item = LaidArm> {
    let arms = sup.local_regions.iter().filter_map(|region| {
        let LocalRegionKind::Arm(decision, taken) = &region.kind else {
            return None;
        };
        Some(LaidArm {
            span: sup.context.selections.get(region.selection_idx)?.range,
            decision: Rc::clone(decision),
            taken: *taken,
            stand_in: false,
        })
    });
    let inlines = sup.inline_selects.iter().map(|inline| LaidArm {
        span: inline.range,
        decision: Rc::clone(&inline.decision),
        taken: inline.printed_arm(),
        stand_in: true,
    });
    arms.chain(inlines)
}

/// The text that `region` prints. An anchored arm also claims the start of its line, which is
/// printed without it.
fn text_of_region(sup: &Superposed, region: &LocalRegion) -> Option<Span> {
    let lead_back = region.line_anchor.map_or(0, |(lead_back, _)| lead_back);
    let claimed = sup.context.selections.get(region.selection_idx)?.range;
    Some(Span::new(claimed.start + lead_back, claimed.end))
}

/// The documents that text at `printed` can change. Helm splits a file at its separator lines
/// before it reads any YAML, so a document is safe behind a separator that is printed whenever
/// the document or that text is.
fn documents_changed_from(sup: &Superposed, printed: Span) -> Vec<Span> {
    let text = &sup.context.skeleton.text;
    let mut documents = split_manifest_ranges(text);
    let separators: Vec<Span> = documents
        .iter()
        .zip(documents.iter().skip(1))
        .map(|(left, right)| {
            let end = left.end
                + text
                    .get(left.end..right.start)
                    .map_or(0, |separator| separator.trim_end().len());
            // It separates only at the start of a line, so the break before it belongs to it.
            Span::new(end.saturating_sub("\n---".len()), end)
        })
        // Text in front of the one that begins the file would stand in its line.
        .filter(|separator| text.get(separator.start..separator.end) == Some("\n---"))
        .collect();
    let regions: Vec<Span> = sup
        .local_regions
        .iter()
        .filter_map(|region| text_of_region(sup, region))
        .collect();
    let holds = |region: &Span, span: Span| region.start <= span.start && span.end <= region.end;
    // Text laid out empty touches its neighbours, but only what reaches beyond it on both sides
    // holds it.
    let holds_printed = |region: &Span| {
        if printed.start < printed.end {
            holds(region, printed)
        } else {
            region.start < printed.start && printed.end < region.end
        }
    };
    let without_blanks = |document: Span| {
        let blanks = text
            .get(document.start..document.end)
            .map_or(0, |text| text.len() - text.trim_start().len());
        Span::new(document.start + blanks, document.end)
    };
    let kept = |separator: &Span, document: Span| {
        regions
            .iter()
            .filter(|region| region.start < separator.end && separator.start < region.end)
            .all(|region| holds_printed(region) || holds(region, without_blanks(document)))
    };
    // The last document runs to the end of the file, blank lines included.
    if let Some(last) = documents.last_mut() {
        last.end = last.end.min(last.start.max(text.trim_end().len()));
    }
    documents
        .into_iter()
        .filter(|document| {
            document.start < document.end
                && !separators.iter().any(|separator| {
                    let between = (printed.end <= separator.start
                        && separator.end <= document.start)
                        || (document.end <= separator.end && separator.end <= printed.start);
                    between && kept(separator, *document)
                })
        })
        .collect()
}

/// Which regions are pieces of the text of a block scalar that can be missing.
fn regions_of_block_text(sup: &Superposed, documents: &[DocumentLayout]) -> Vec<bool> {
    let ranges: Vec<Span> = sup
        .local_regions
        .iter()
        .map(|region| text_of_region(sup, region).unwrap_or(Span::new(0, 0)))
        .collect();
    let mut inside = vec![false; ranges.len()];
    for document in documents {
        if document.ownership.blocks.is_empty() {
            continue;
        }
        let local = |at: usize| {
            at.saturating_sub(document.offset)
                .min(document.ownership.skeleton.text.len())
        };
        let pieces: Vec<OptionalSpan> = sup
            .local_regions
            .iter()
            .zip(&ranges)
            .map(|(region, range)| OptionalSpan {
                span: Span::new(local(range.start), local(range.end)),
                repeatable: matches!(region.kind, LocalRegionKind::Repeat(_)),
            })
            .collect();
        let accepted = neutral_block_text(&document.ownership, &pieces);
        for ((inside, range), accepted) in inside.iter_mut().zip(&ranges).zip(accepted) {
            *inside |=
                accepted && document.offset <= range.start && range.end <= document.scope.end;
        }
    }
    inside
}

fn block_scalar_first_line(text: &str, span: Span) -> Option<usize> {
    let mut lines = text
        .get(span.start..span.end)?
        .split_inclusive(helm_schema_syntax::is_yaml_line_break);
    let mut end = span.start + lines.next()?.len();
    for line in lines {
        end += line.len();
        if line
            .chars()
            .any(|c| c != ' ' && !helm_schema_syntax::is_yaml_line_break(c))
        {
            return Some(end);
        }
    }
    None
}

/// Whether every body of a loop prints entries of the same collection. The text of a block scalar
/// has no parent (`None`): a line of it behind an entry would continue that entry's value.
fn check_repeat_group_parent(
    chunks: &[ManifestChunk<'_>],
    span: Span,
    group: usize,
    parents: &mut AHashMap<usize, Option<(usize, usize)>>,
) -> bool {
    let Some((chunk_idx, chunk)) = chunks
        .iter()
        .enumerate()
        .find(|(_, c)| c.scope.start <= span.start && span.end <= c.scope.end)
    else {
        return true;
    };
    let local = Span::new(
        span.start.saturating_sub(chunk.offset),
        span.end.saturating_sub(chunk.offset),
    );
    let Some(parent_node) = neutral_group_parent(chunk.ownership, local) else {
        return true;
    };
    let parent = Some((chunk_idx, parent_node));
    *parents.entry(group).or_insert(parent) == parent
}

fn span_overlaps_root_header(chunks: &[ManifestChunk<'_>], span: Span) -> bool {
    chunks.iter().any(|chunk| {
        let local_start = span.start.saturating_sub(chunk.offset);
        let local_end = span.end.min(chunk.scope.end).saturating_sub(chunk.offset);
        local_start < local_end
            && chunk.ownership.nodes.iter().any(|node| {
                node.key
                    && node.span.start < local_end
                    && local_start < node.span.end
                    && chunk
                        .ownership
                        .nodes
                        .get(node.parent.unwrap_or(usize::MAX))
                        .and_then(|pair| chunk.ownership.nodes.get(pair.parent?))
                        .and_then(|map| chunk.ownership.nodes.get(map.parent?))
                        .is_some_and(|doc| doc.kind == YamlNodeKind::Document)
                    && chunk
                        .ownership
                        .skeleton
                        .text
                        .get(node.span.start..node.span.end)
                        .is_some_and(|k| matches!(k.trim(), "apiVersion" | "kind"))
            })
    })
}

fn slot_nested_in_literal_pair(
    sup: &Superposed,
    owned_docs: &[DocumentLayout],
    slot: &PayloadSlot,
) -> Option<Span> {
    if slot.dropped_arm
        || slot.detected.prefix_safe_guard == Predicate::False
        || !slot.detected.lead_prefix.contains('\n')
        || !slot.detected.non_serializer_starts_newline
    {
        return None;
    }
    let seg = sup.context.skeleton.segments.get(slot.seg_idx)?;
    let doc = owned_docs
        .iter()
        .find(|doc| doc.offset <= seg.range.start && seg.range.end <= doc.scope.end)?;
    let owned = &doc.ownership;
    let local_seg = Span::new(seg.range.start - doc.offset, seg.range.end - doc.offset);
    let outer_indent = sup
        .context
        .terms
        .get(slot.piece)
        .map_or(0, |term| term.indentation);
    let effective_indent = slot
        .detected
        .non_serializer_indent
        .saturating_add(outer_indent);
    for (pair_idx, pair) in owned.nodes.iter().enumerate() {
        if pair.kind != YamlNodeKind::Pair {
            continue;
        }
        let Some(val_idx) = owned.pair_value(pair_idx) else {
            continue;
        };
        let Some(val) = owned.nodes.get(val_idx) else {
            continue;
        };
        // go-yaml includes trailing newlines in block mapping/sequence spans; trim YAML
        // whitespace before checking that the pair value lives entirely inside `local_seg`.
        let val_end = owned
            .skeleton
            .text
            .get(val.span.start..val.span.end)
            .map_or(val.span.end, |slice| {
                val.span.start + slice.trim_end_matches([' ', '\n', '\r']).len()
            });
        if val.span.start < local_seg.start || val_end > local_seg.end {
            continue;
        }
        let Some(key) = owned
            .nodes
            .iter()
            .skip(pair_idx + 1)
            .take_while(|child| child.span.start <= pair.span.end)
            .find(|child| child.parent == Some(pair_idx) && child.key)
        else {
            continue;
        };
        if segments_in(&owned.skeleton, key.span).any(|segment| segment.placeholder) {
            return None;
        }
        if owned
            .skeleton
            .text
            .get(key.span.start..key.span.end)
            .is_some_and(|text| text.trim() == "<<")
        {
            return None;
        }
        let mut ancestor = pair.parent;
        while let Some(idx) = ancestor {
            let Some(node) = owned.nodes.get(idx) else {
                break;
            };
            if matches!(
                node.kind,
                YamlNodeKind::FlowMapping
                    | YamlNodeKind::FlowSequence
                    | YamlNodeKind::BlockScalar { indent: _ }
            ) {
                return None;
            }
            ancestor = node.parent;
        }
        let pair_col = byte_column(&owned.skeleton.text, pair.span.start);
        if effective_indent > pair_col {
            return Some(seg.range);
        }
    }
    None
}

fn classify_all_payload_slots(sup: &mut Superposed, owned_docs: &[DocumentLayout]) {
    let text = &sup.context.skeleton.text;
    for slot in &mut sup.payload_slots {
        if slot.shape.is_some() {
            continue;
        }
        let pos = sup
            .context
            .skeleton
            .segments
            .get(slot.seg_idx)
            .map_or(0, |seg| seg.range.start);
        let doc_and_local = owned_docs
            .iter()
            .find(|doc| doc.offset <= pos && pos <= doc.scope.end)
            .map(|doc| (doc, pos - doc.offset));
        if let Some((doc, local_pos)) = doc_and_local {
            let outer_indent = sup
                .context
                .terms
                .get(slot.piece)
                .map_or(0, |t| t.indentation);
            let full_prefix = indented_spelling(&slot.detected.lead_prefix, outer_indent);
            let line_start = text
                .get(..pos)
                .and_then(|p| p.rfind('\n').map(|i| i + 1))
                .unwrap_or(0);
            let blank_before_pos = text
                .get(line_start..pos)
                .is_some_and(|s| s.bytes().all(|b| b == b' '));
            let starts_new_line = full_prefix.contains('\n') || blank_before_pos;
            let column = if full_prefix.contains('\n') {
                full_prefix.rsplit('\n').next().map_or(0, str::len)
            } else {
                byte_column(text, pos).saturating_add(full_prefix.len())
            };
            if let Some(block_node) = doc.ownership.nodes.iter().find(|n| {
                matches!(n.kind, YamlNodeKind::BlockScalar { indent }
                    if n.span.start < local_pos
                        && (local_pos < n.span.end
                            || (local_pos == n.span.end && (!starts_new_line || column >= indent))))
            }) {
                // Only exempt `unknown_guard` when the block scalar's indentation is already
                // fixed by non-whitespace content before `local_pos` (and `!slot.dropped_arm`
                // ensures `block_scalar_boundary` still inspects every reachable arm).
                let block_text = &doc.ownership.skeleton.text;
                let has_content_before_slot = block_text
                    .get(block_node.span.start..block_node.span.end)
                    .and_then(|s| s.find('\n'))
                    .and_then(|rel_nl| {
                        let body_start = block_node.span.start + rel_nl + 1;
                        block_text.get(body_start..local_pos.min(block_node.span.end))
                    })
                    .is_some_and(|prefix| prefix.bytes().any(|b| !b.is_ascii_whitespace()));
                slot.in_block_scalar = has_content_before_slot;
                slot.shape = Some(PayloadShape::Scalar);
                continue;
            }
            if slot.detected.flow_node {
                slot.shape = Some(PayloadShape::Mapping);
                continue;
            }
            slot.shape = Some(classify_slot_in_tree(
                &doc.ownership,
                local_pos,
                starts_new_line,
                column,
            ));
        } else {
            slot.shape = Some(PayloadShape::Mapping);
        }
    }
}

fn classify_slot_in_tree(
    owned: &YamlOwnership,
    local_pos: usize,
    starts_new_line: bool,
    column: usize,
) -> PayloadShape {
    let text = &owned.skeleton.text;
    if owned.nodes.iter().any(|n| {
        matches!(
            n.kind,
            YamlNodeKind::FlowMapping | YamlNodeKind::FlowSequence
        ) && n.span.start < local_pos
            && local_pos < n.span.end
    }) {
        return PayloadShape::Scalar;
    }
    let line_start = text
        .get(..local_pos)
        .and_then(|p| p.rfind('\n').map(|i| i + 1))
        .unwrap_or(0);
    if !starts_new_line
        && let Some((prev_idx, prev)) = owned.nodes.iter().enumerate().rev().find(|(_, n)| {
            n.kind != YamlNodeKind::Comment
                && line_start <= n.span.start
                && n.span.start < local_pos
        })
    {
        if prev.kind == YamlNodeKind::Item {
            let has_seq = owned.nodes.iter().any(|c| {
                c.parent == Some(prev_idx)
                    && c.kind == YamlNodeKind::Sequence
                    && byte_column(text, c.span.start) == column
            });
            return if has_seq {
                PayloadShape::Sequence
            } else {
                PayloadShape::Mapping
            };
        }
        return PayloadShape::Scalar;
    }
    let has_between = |from: usize, to: usize| {
        owned
            .nodes
            .iter()
            .any(|n| n.kind != YamlNodeKind::Comment && from <= n.span.start && n.span.start < to)
    };
    let is_indentless_pair_seq = |seq: &YamlNode| {
        seq.parent
            .and_then(|p| owned.nodes.get(p))
            .is_some_and(|pair| {
                pair.kind == YamlNodeKind::Pair
                    && byte_column(text, pair.span.start) == column
                    && pair
                        .parent
                        .and_then(|gp| owned.nodes.get(gp))
                        .is_some_and(|map| map.kind == YamlNodeKind::Mapping)
            })
    };
    // An indentless sequence (same column as its enclosing mapping pair) with no later sequence
    // items can end and expose a sibling mapping key; its `Mapping` spelling already models both
    // the indentless sequence and the enclosing mapping splice via `sequence_hosts`. Check `Item`
    // as well as `Sequence` because a sequence with items both before and after `local_pos`
    // starts before `local_pos`.
    let has_later_seq_at_col = owned.nodes.iter().any(|n| {
        matches!(n.kind, YamlNodeKind::Sequence | YamlNodeKind::Item)
            && byte_column(text, n.span.start) == column
            && local_pos <= n.span.start
            && !has_between(local_pos, n.span.start)
    });
    let has_indented_prev_seq_at_col = owned.nodes.iter().any(|n| {
        n.kind == YamlNodeKind::Sequence
            && byte_column(text, n.span.start) == column
            && n.span.start <= local_pos
            && !has_between(n.span.end, local_pos)
            && !is_indentless_pair_seq(n)
    });
    if has_later_seq_at_col || has_indented_prev_seq_at_col {
        PayloadShape::Sequence
    } else {
        PayloadShape::Mapping
    }
}

/// Prints a serialized value inside a line where the reader stops for want of it
/// (`[{{ toYaml .x }}, a]`).
fn fill_inline_slot_at_error(sup: &mut Superposed, errors: &[ChunkParseError]) -> bool {
    let missing: Vec<usize> = errors
        .iter()
        .filter_map(|err| slot_missing_at(sup, err))
        .collect();
    for index in &missing {
        if let Some(slot) = sup.payload_slots.get_mut(*index) {
            slot.shape = Some(slot.inline_shape());
        }
    }
    !missing.is_empty() && apply_payload_slots(sup)
}

/// The slot on the refused line or the one before it that gets the reader past the problem once
/// it is printed. A slot that does not is not what the reader misses.
fn slot_missing_at(sup: &Superposed, err: &ChunkParseError) -> Option<usize> {
    let text = &sup.context.skeleton.text;
    let err_span = error_line_span(text, err);
    let prev_start = text
        .get(..err_span.start.saturating_sub(1))
        .and_then(|p| p.rfind('\n').map(|i| i + 1))
        .unwrap_or(err.offset)
        .max(err.offset);
    let mut near: Vec<(usize, Span, String)> = sup
        .payload_slots
        .iter()
        .enumerate()
        .filter(|(_, slot)| slot.shape.is_none() && !slot.detected.lead_prefix.contains('\n'))
        .filter_map(|(index, slot)| {
            let place = sup.context.skeleton.segments.get(slot.seg_idx)?.range;
            let indentation = sup.context.terms.get(slot.piece)?.indentation;
            (prev_start <= place.start && place.start <= err_span.end).then(|| {
                let printed = slot.detected.render(slot.inline_shape());
                let printed = indented_spelling(&printed, indentation).into_owned();
                (index, place, printed)
            })
        })
        .collect();
    near.sort_by_key(|(_, place, _)| place.start.abs_diff(err.problem));
    near.into_iter()
        .find(|(_, place, printed)| {
            let mut filled = text
                .get(err.offset..place.start)
                .unwrap_or_default()
                .to_owned();
            filled.push_str(printed);
            filled.push_str(text.get(place.end..err.scope.end).unwrap_or_default());
            let shift = if place.start <= err.problem {
                printed.len()
            } else {
                0
            };
            helm_schema_syntax::first_document_ownership_with_error_line(Skeleton {
                text: filled,
                segments: Vec::new(),
            })
            .map_or_else(
                |refusal| {
                    refusal
                        .offset
                        .is_some_and(|offset| err.problem + shift < err.offset + offset)
                },
                |_| true,
            )
        })
        .map(|(index, _, _)| index)
}

fn apply_payload_slots(sup: &mut Superposed) -> bool {
    let mut replacements: AHashMap<usize, (String, SerializerSpelling)> = AHashMap::new();
    for slot in &mut sup.payload_slots {
        if slot.applied {
            continue;
        }
        let (Some(shape), Some(term)) = (slot.shape, sup.context.terms.get(slot.piece)) else {
            continue;
        };
        let indented =
            indented_spelling(&slot.detected.render(shape), term.indentation).into_owned();
        let spelling = SerializerSpelling::new(shape, &slot.detected);
        replacements.insert(slot.seg_idx, (indented, spelling));
        slot.applied = true;
    }
    if replacements.is_empty() {
        return true;
    }
    let old_text = &sup.context.skeleton.text;
    let mut new_text = String::with_capacity(old_text.len() + replacements.len() * 24);
    let mut new_segments = Vec::with_capacity(sup.context.skeleton.segments.len());
    for (seg_idx, segment) in sup.context.skeleton.segments.iter().enumerate() {
        let SkeletonSegment {
            range,
            piece,
            placeholder,
        } = *segment;
        let new_start = new_text.len();
        if let Some((replacement, spelling)) = replacements.get(&seg_idx) {
            new_text.push_str(replacement);
            if let Some(term) = sup.context.terms.get_mut(piece) {
                term.serializer = Some(*spelling);
            }
        } else if let Some(slice) = old_text.get(range.start..range.end) {
            new_text.push_str(slice);
        }
        let new_end = new_text.len();
        if new_end > MAX_SKELETON_BYTES {
            return false;
        }
        if let Some(term) = sup.context.terms.get_mut(piece) {
            term.start = new_start;
        }
        new_segments.push(SkeletonSegment {
            range: Span::new(new_start, new_end),
            piece,
            placeholder,
        });
    }
    for sel in &mut sup.context.selections {
        if !sel.local {
            sel.range = Span::new(0, new_text.len());
        }
    }
    for region in &sup.local_regions {
        let (s, e) = region.seg_range;
        if let (Some(first), Some(last), Some(sel)) = (
            new_segments.get(s),
            e.checked_sub(1).and_then(|i| new_segments.get(i)),
            sup.context.selections.get_mut(region.selection_idx),
        ) {
            let lead_back = region.line_anchor.map_or(0, |(lb, _)| lb);
            sel.range = Span::new(first.range.start.saturating_sub(lead_back), last.range.end);
        }
    }
    for inline in &mut sup.inline_selects {
        if let Some(seg) = new_segments.get(inline.seg_idx) {
            inline.range = seg.range;
        }
    }
    sup.context.skeleton.text = new_text;
    sup.context.skeleton.segments = new_segments;
    true
}

/// The innermost node whose bytes hold `local`.
fn enclosing_token(owned: &YamlOwnership, local: Span) -> Option<&YamlNode> {
    owned.nodes.iter().rev().find(|node| {
        node.kind != YamlNodeKind::Comment
            && node.span.start <= local.start
            && local.end <= node.span.end
    })
}

fn inline_select_certified(owned: &YamlOwnership, local: Span, inline: &InlineSelect) -> bool {
    let Some(node) = enclosing_token(owned, local) else {
        return false;
    };
    if node.key {
        let mut remaining = 128;
        if !buffer_is_dynamic_only(&inline.yes, &mut remaining)
            || !buffer_is_dynamic_only(&inline.no, &mut remaining)
        {
            return false;
        }
    }
    match node.kind {
        YamlNodeKind::BlockScalar { indent: _ } => {
            block_scalar_first_line(&owned.skeleton.text, node.span)
                .is_some_and(|after_first| local.start >= after_first)
        }
        YamlNodeKind::Scalar(style) => {
            let choice = token::Choice {
                piece: inline.piece,
                arms: [&inline.yes, &inline.no],
            };
            token::ends(owned, node, style, &choice).is_some_and(|ends| {
                ends.iter().all(|end| match style {
                    ScalarStyle::DoubleQuoted => *end == LexicalState::Closed,
                    ScalarStyle::SingleQuoted => *end == LexicalState::SingleEnd,
                    ScalarStyle::Plain => match end {
                        LexicalState::Plain | LexicalState::FlowPlain | LexicalState::Closed => {
                            true
                        }
                        LexicalState::PlainStart | LexicalState::FlowPlainStart => {
                            !node.key && !plain_scalar_empty_could_adopt_child(owned, node)
                        }
                        LexicalState::PlainColon | LexicalState::FlowPlainColon => !node.key,
                        _ => false,
                    },
                })
            })
        }
        _ => false,
    }
}

fn buffer_is_dynamic_only(buffer: &TextBuffer, remaining: &mut usize) -> bool {
    let Some(next) = remaining.checked_sub(1) else {
        return false;
    };
    *remaining = next;
    buffer.parts.iter().any(|part| match part.content() {
        TextPart::Frozen(v) => {
            v.exact_text().is_none() && value_is_dynamic_only(&v.value, remaining)
        }
        TextPart::Select {
            decision: _,
            yes,
            no,
        } => buffer_is_dynamic_only(yes, remaining) && buffer_is_dynamic_only(no, remaining),
        TextPart::Bytes(_) | TextPart::Repeat(_) | TextPart::Unknown(_) => false,
    })
}

fn value_is_dynamic_only(value: &Value, remaining: &mut usize) -> bool {
    let Some(next) = remaining.checked_sub(1) else {
        return false;
    };
    *remaining = next;
    if value.constant().is_some() {
        return false;
    }
    match value.node.as_ref() {
        ValueNode::Select {
            decision: _,
            yes,
            no,
        } => value_is_dynamic_only(yes, remaining) && value_is_dynamic_only(no, remaining),
        ValueNode::Leaf(Leaf {
            datum: Datum::Text(text),
            origin: _,
        }) => term_is_dynamic_only(text.term(), remaining),
        ValueNode::Leaf(_) => true,
    }
}

fn term_is_dynamic_only(term: &TextTerm, remaining: &mut usize) -> bool {
    let Some(next) = remaining.checked_sub(1) else {
        return false;
    };
    *remaining = next;
    match term {
        TextTerm::Resolved { term, literal: _ } => term_is_dynamic_only(term, remaining),
        TextTerm::Capture {
            graph,
            strip_marker: _,
        } => buffer_is_dynamic_only(graph, remaining),
        TextTerm::Tpl { source: _, result } => value_is_dynamic_only(&result.value, remaining),
        TextTerm::Quote { value } | TextTerm::Encoded { value, alphabet: _ } => {
            value.exact_text().is_none() && value_is_dynamic_only(&value.value, remaining)
        }
        TextTerm::Yaml { .. } | TextTerm::Json { .. } | TextTerm::Indent { .. } => false,
    }
}

fn error_line_span(text: &str, err: &ChunkParseError) -> Span {
    if let Some(line) = err.line
        && let Some(chunk) = text.get(err.offset..err.scope.end)
        && let Some((start, end)) = chunk
            .split_inclusive('\n')
            .scan(err.offset, |pos, slice| {
                let start = *pos;
                *pos += slice.len();
                Some((start, *pos))
            })
            .nth(line.saturating_sub(1))
    {
        return Span::new(start, end);
    }
    Span::new(err.offset, err.scope.end)
}

fn push_inline_select(
    decision: &Rc<FrozenTest>,
    branches: [&Rc<TextBuffer>; 2],
    node: &NodeRef,
    state: &mut Superposed,
) {
    let [yes, no] = branches;
    let mut occs = BTreeSet::new();
    if let Some(o) = node.node() {
        occs.extend(o.occurrences.iter().copied());
    }
    collect_buffer_occurrences(yes, &mut occs, &mut 128);
    collect_buffer_occurrences(no, &mut occs, &mut 128);
    let selected = OutputNode {
        occurrences: occs.into_iter().collect(),
        part: TextPart::Select {
            decision: Rc::clone(decision),
            yes: Rc::clone(yes),
            no: Rc::clone(no),
        },
    };
    let collapsed = NodeRef {
        buffer: Rc::new(TextBuffer::immutable_text(vec![selected])),
        index: 0,
        start: 0,
        indentation: node.indentation,
        context: Rc::clone(&node.context),
        serializer: None,
    };
    let (piece, seg_idx) = (
        state.context.terms.len(),
        state.context.skeleton.segments.len(),
    );
    let start = state.context.skeleton.text.len();
    if !state.context.append("00000000", true, collapsed) {
        state.hit_limit = true;
        return;
    }
    state.inline_selects.push(InlineSelect {
        decision: Rc::clone(decision),
        piece,
        seg_idx,
        range: Span::new(start, state.context.skeleton.text.len()),
        yes: Rc::clone(yes),
        no: Rc::clone(no),
    });
}

fn unwrap_capture(
    value: &FrozenValue,
    allow_strip_marker: bool,
    remaining: &mut usize,
) -> Option<CaptureUnwrap> {
    *remaining = remaining.checked_sub(1)?;
    match value.value.node.as_ref() {
        ValueNode::Leaf(Leaf {
            datum: Datum::Text(text),
            origin: _,
        }) => unwrap_capture_term(text.term(), allow_strip_marker, remaining),
        ValueNode::Leaf(Leaf { datum: _, origin }) => {
            let derivation = origin.derivation.as_ref()?;
            if derivation.operation != ValueOperation::Trim {
                return None;
            }
            let inner = unwrap_capture(&derivation.source, allow_strip_marker, remaining)?;
            trim_capture_unwrap(inner)
        }
        ValueNode::Select {
            decision: _,
            yes: _,
            no: _,
        } => None,
    }
}

fn unwrap_capture_term(
    term: &TextTerm,
    allow_strip_marker: bool,
    remaining: &mut usize,
) -> Option<CaptureUnwrap> {
    *remaining = remaining.checked_sub(1)?;
    match term {
        TextTerm::Resolved { term, literal: _ } => {
            unwrap_capture_term(term, allow_strip_marker, remaining)
        }
        TextTerm::Capture {
            graph,
            strip_marker,
        } => (!*strip_marker || allow_strip_marker).then(|| CaptureUnwrap {
            graph: Rc::clone(graph),
            prefix: String::new(),
            indentation: 0,
            strip_marker_passes: usize::from(*strip_marker),
        }),
        TextTerm::Tpl { source: _, result } => {
            unwrap_capture(result, allow_strip_marker, remaining)
        }
        TextTerm::Indent {
            value,
            width,
            newline,
        } => {
            let mut inner = unwrap_capture(value, allow_strip_marker, remaining)?;
            inner.prefix = super::super::text::indent(&inner.prefix, *width, *newline);
            inner.indentation = inner.indentation.checked_add(*width)?;
            (inner.prefix.len() <= 64 * 1024 && inner.indentation <= 64 * 1024).then_some(inner)
        }
        TextTerm::Encoded {
            value: _,
            alphabet: _,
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
        } => None,
    }
}

const fn is_go_ascii_space(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\n' | '\r' | '\x0B' | '\x0C')
}

fn trim_go_space_start(text: &str) -> Option<&str> {
    let rest = text.trim_start_matches(is_go_ascii_space);
    (!rest.chars().next().is_some_and(char::is_whitespace)).then_some(rest)
}

fn trim_go_space_end(text: &str) -> Option<&str> {
    let rest = text.trim_end_matches(is_go_ascii_space);
    (!rest.chars().next_back().is_some_and(char::is_whitespace)).then_some(rest)
}

/// Applies `trim` to an unwrapped capture when both outer edges are anchored by literal bytes.
///
/// The leading non-whitespace byte must not start with `<` and the trailing byte must not end
/// with `>`, so `<no value>` removal can never erase an anchor and expose further whitespace.
fn trim_capture_unwrap(mut unwrap: CaptureUnwrap) -> Option<CaptureUnwrap> {
    if !trim_go_space_start(&unwrap.prefix)?.is_empty() {
        return None;
    }
    unwrap.prefix.clear();
    let mut parts: Vec<OutputNode> = unwrap.graph.parts.iter().cloned().collect();

    // Trim leading whitespace up to the first fixed non-whitespace literal anchor
    let mut start = 0;
    let mut lead_occurrences = Vec::new();
    while let Some(node) = parts.get(start) {
        let TextPart::Bytes(bytes) = node.content() else {
            return None;
        };
        if bytes.contains(REMOVED_MARKER) {
            return None;
        }
        let rest = trim_go_space_start(bytes)?;
        if rest.is_empty() {
            lead_occurrences.extend(node.occurrences.iter().copied());
            start += 1;
            continue;
        }
        if rest.starts_with('<') {
            return None;
        }
        if rest.len() != bytes.len() || !lead_occurrences.is_empty() {
            let trimmed = rest.to_owned();
            let mut occurrences = std::mem::take(&mut lead_occurrences);
            occurrences.extend(node.occurrences.iter().copied());
            if let Some(slot) = parts.get_mut(start) {
                *slot = OutputNode {
                    part: TextPart::Bytes(trimmed),
                    occurrences,
                };
            }
        }
        break;
    }
    if start >= parts.len() {
        return None;
    }

    // Trim trailing whitespace back to the last fixed non-whitespace literal anchor
    let mut end = parts.len();
    let mut trail_occurrences = Vec::new();
    while end > start {
        let node = parts.get(end - 1)?;
        let TextPart::Bytes(bytes) = node.content() else {
            return None;
        };
        if bytes.contains(REMOVED_MARKER) {
            return None;
        }
        let rest = trim_go_space_end(bytes)?;
        if rest.is_empty() {
            trail_occurrences.extend(node.occurrences.iter().copied());
            end -= 1;
            continue;
        }
        if rest.ends_with('>') {
            return None;
        }
        if rest.len() != bytes.len() || !trail_occurrences.is_empty() {
            let trimmed = rest.to_owned();
            let mut occurrences = node.occurrences.clone();
            occurrences.extend(std::mem::take(&mut trail_occurrences));
            if let Some(slot) = parts.get_mut(end - 1) {
                *slot = OutputNode {
                    part: TextPart::Bytes(trimmed),
                    occurrences,
                };
            }
        }
        break;
    }
    if end <= start {
        return None;
    }

    parts.drain(end..);
    parts.drain(..start);
    unwrap.graph = Rc::new(TextBuffer::immutable_text(parts));
    Some(unwrap)
}

fn opaque_indent_prefix(value: &FrozenValue, depth: usize) -> Option<String> {
    let next = depth.checked_sub(1)?;
    let ValueNode::Leaf(Leaf {
        datum: Datum::Text(text),
        origin: _,
    }) = value.value.node.as_ref()
    else {
        return None;
    };
    opaque_indent_prefix_term(text.term(), next)
}

fn opaque_indent_prefix_term(term: &TextTerm, depth: usize) -> Option<String> {
    let next = depth.checked_sub(1)?;
    match term {
        TextTerm::Resolved { term, literal: _ } => opaque_indent_prefix_term(term, next),
        TextTerm::Indent {
            value,
            width,
            newline,
        } if *width <= 1024 => {
            let inner = opaque_indent_prefix(value, next).unwrap_or_default();
            let prefix = super::super::text::indent(&inner, *width, *newline);
            (!prefix.is_empty() && prefix.len() <= 64 * 1024).then_some(prefix)
        }
        _ => None,
    }
}

fn unwrap_indent_select(term: &TextTerm) -> Option<(&FrozenValue, usize, bool)> {
    match term {
        TextTerm::Resolved { term, literal: _ } => unwrap_indent_select(term),
        TextTerm::Indent {
            value,
            width,
            newline,
        } if *width <= 1024 => Some((value, *width, *newline)),
        _ => None,
    }
}

fn first_nonl_indent_width(value: &Value, remaining: &mut usize) -> Option<usize> {
    *remaining = remaining.checked_sub(1)?;
    match value.node.as_ref() {
        ValueNode::Select {
            decision: _,
            yes,
            no,
        } => first_nonl_indent_width(yes, remaining)
            .or_else(|| first_nonl_indent_width(no, remaining)),
        ValueNode::Leaf(Leaf {
            datum: Datum::Text(text),
            origin: _,
        }) => {
            let (_, width, newline) = unwrap_indent_select(text.term())?;
            (!newline && width > 0).then_some(width)
        }
        ValueNode::Leaf(_) => None,
    }
}

fn unindent_nonl(text: &str, width: usize) -> Option<String> {
    let mut out = String::with_capacity(text.len());
    for (idx, part) in text.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let trimmed = part.as_bytes().get(..width)?;
        if !trimmed.iter().all(|&b| b == b' ') {
            return None;
        }
        out.push_str(part.get(width..)?);
    }
    Some(out)
}

fn strip_shared_nonl_indent(
    fv: &FrozenValue,
    width: usize,
    occs: &[ObservationId],
    remaining: &mut usize,
) -> Option<Rc<TextBuffer>> {
    *remaining = remaining.checked_sub(1)?;
    match fv.value.node.as_ref() {
        ValueNode::Select { decision, yes, no } => {
            let yes_fv = FrozenValue::at(Rc::clone(&fv.heap), yes.clone());
            let no_fv = FrozenValue::at(Rc::clone(&fv.heap), no.clone());
            let yes_buf = strip_shared_nonl_indent(&yes_fv, width, occs, remaining)?;
            let no_buf = strip_shared_nonl_indent(&no_fv, width, occs, remaining)?;
            Some(Rc::new(TextBuffer::immutable_text(vec![OutputNode {
                part: TextPart::Select {
                    decision: Rc::clone(decision),
                    yes: yes_buf,
                    no: no_buf,
                },
                occurrences: occs.to_vec(),
            }])))
        }
        ValueNode::Leaf(leaf) => {
            if let Datum::Text(text) = &leaf.datum
                && let Some((inner, w, newline)) = unwrap_indent_select(text.term())
                && w == width
                && !newline
            {
                return Some(Rc::new(TextBuffer::immutable_text(vec![OutputNode {
                    part: TextPart::Frozen(inner.clone()),
                    occurrences: occs.to_vec(),
                }])));
            }
            let exact = fv.exact_text()?;
            let stripped = unindent_nonl(&exact, width)?;
            Some(Rc::new(TextBuffer::immutable_text(vec![OutputNode {
                part: TextPart::Bytes(stripped),
                occurrences: occs.to_vec(),
            }])))
        }
    }
}

struct SelectIndent {
    width: usize,
    newline: bool,
}

struct TrimmedIndent<'a> {
    heap: &'a Rc<super::super::HeapVersion>,
    width: usize,
    newline: bool,
}

struct SelectWrapper<'a> {
    outer_trim_source: Option<&'a FrozenValue>,
    outer_indent: Option<SelectIndent>,
    trim_inner_indent: Option<TrimmedIndent<'a>>,
    inner_heap: &'a Rc<super::super::HeapVersion>,
    decision: &'a Rc<FrozenTest>,
    yes: &'a Value,
    no: &'a Value,
}

fn unwrap_select_wrapper(value: &FrozenValue) -> Option<SelectWrapper<'_>> {
    match value.value.node.as_ref() {
        ValueNode::Select { decision, yes, no } => Some(SelectWrapper {
            outer_trim_source: None,
            outer_indent: None,
            trim_inner_indent: None,
            inner_heap: &value.heap,
            decision,
            yes,
            no,
        }),
        ValueNode::Leaf(Leaf {
            datum: Datum::Text(text),
            origin: _,
        }) => {
            let (inner, width, newline) = unwrap_indent_select(text.term())?;
            let outer_indent = Some(SelectIndent { width, newline });
            match inner.value.node.as_ref() {
                ValueNode::Select { decision, yes, no } => Some(SelectWrapper {
                    outer_trim_source: None,
                    outer_indent,
                    trim_inner_indent: None,
                    inner_heap: &inner.heap,
                    decision,
                    yes,
                    no,
                }),
                ValueNode::Leaf(Leaf { datum: _, origin }) => {
                    let derivation = origin.derivation.as_ref()?;
                    if derivation.operation != ValueOperation::Trim {
                        return None;
                    }
                    let ValueNode::Select { decision, yes, no } =
                        derivation.source.value.node.as_ref()
                    else {
                        return None;
                    };
                    Some(SelectWrapper {
                        outer_trim_source: Some(inner),
                        outer_indent,
                        trim_inner_indent: None,
                        inner_heap: &derivation.source.heap,
                        decision,
                        yes,
                        no,
                    })
                }
            }
        }
        ValueNode::Leaf(Leaf { datum: _, origin }) => {
            let derivation = origin.derivation.as_ref()?;
            if derivation.operation != ValueOperation::Trim {
                return None;
            }
            match derivation.source.value.node.as_ref() {
                ValueNode::Select { decision, yes, no } => Some(SelectWrapper {
                    outer_trim_source: Some(value),
                    outer_indent: None,
                    trim_inner_indent: None,
                    inner_heap: &derivation.source.heap,
                    decision,
                    yes,
                    no,
                }),
                ValueNode::Leaf(Leaf {
                    datum: Datum::Text(text),
                    origin: _,
                }) => {
                    let (inner, width, newline) = unwrap_indent_select(text.term())?;
                    let ValueNode::Select { decision, yes, no } = inner.value.node.as_ref() else {
                        return None;
                    };
                    Some(SelectWrapper {
                        outer_trim_source: Some(value),
                        outer_indent: None,
                        trim_inner_indent: Some(TrimmedIndent {
                            heap: &derivation.source.heap,
                            width,
                            newline,
                        }),
                        inner_heap: &inner.heap,
                        decision,
                        yes,
                        no,
                    })
                }
                ValueNode::Leaf(_) => None,
            }
        }
    }
}

fn expand_structural_value_select(
    syntax: &SyntaxContexts,
    value: &FrozenValue,
    output: Option<&OutputNode>,
    at_block_start: bool,
) -> Option<ExpandedSelect> {
    let occs = output.map(|n| n.occurrences.clone()).unwrap_or_default();
    let wrap_buf = |fv: FrozenValue| {
        Rc::new(TextBuffer::immutable_text(vec![OutputNode {
            part: TextPart::Frozen(fv),
            occurrences: occs.clone(),
        }]))
    };
    if let ValueNode::Select { decision, yes, no } = value.value.node.as_ref()
        && let Some(width) = first_nonl_indent_width(&value.value, &mut 64)
    {
        let yes_fv = FrozenValue::at(Rc::clone(&value.heap), yes.clone());
        let no_fv = FrozenValue::at(Rc::clone(&value.heap), no.clone());
        let mut remaining = 256;
        if let (Some(yes_buf), Some(no_buf)) = (
            strip_shared_nonl_indent(&yes_fv, width, &occs, &mut remaining),
            strip_shared_nonl_indent(&no_fv, width, &occs, &mut remaining),
        ) {
            return Some(ExpandedSelect {
                decision: Rc::clone(decision),
                yes: yes_buf,
                no: no_buf,
                prefix: super::super::text::indent("", width, false),
                extra_indent: width,
            });
        }
    }
    let SelectWrapper {
        outer_trim_source,
        outer_indent,
        trim_inner_indent,
        inner_heap,
        decision,
        yes,
        no,
    } = unwrap_select_wrapper(value)?;
    // A single line can be a whole YAML field.
    // Let the reader see both alternatives there, as it does for a choice in the output buffer.
    let newline_indent = outer_indent.as_ref().is_some_and(|indent| indent.newline)
        || trim_inner_indent
            .as_ref()
            .is_some_and(|indent| indent.newline);
    if !at_block_start && !newline_indent {
        let mut inline = InlineCheck::new(syntax);
        if is_inline_scalar_value(yes, &mut inline) && is_inline_scalar_value(no, &mut inline) {
            return None;
        }
    }
    let (prefix, extra_indent) = match outer_indent {
        Some(SelectIndent { width, newline }) => {
            (super::super::text::indent("", width, newline), width)
        }
        None => (String::new(), 0),
    };
    let build = |arm: &Value| {
        let mut frozen = FrozenValue::at(Rc::clone(inner_heap), arm.clone());
        if let Some(TrimmedIndent {
            heap,
            width,
            newline,
        }) = &trim_inner_indent
        {
            let indented = Value::frozen_text(
                TextTerm::Indent {
                    value: frozen,
                    width: *width,
                    newline: *newline,
                },
                arm.inputs(),
            );
            frozen = FrozenValue::at(Rc::clone(heap), indented);
        }
        if let Some(trimmed_outer) = outer_trim_source {
            let trimmed = Value::scalar(ScalarType::String, None)
                .with_influences(arm.inputs(), lost!(flat TextEdit))
                .derived(frozen, ValueOperation::Trim);
            frozen = FrozenValue::at(Rc::clone(&trimmed_outer.heap), trimmed);
        }
        wrap_buf(frozen)
    };
    Some(ExpandedSelect {
        decision: Rc::clone(decision),
        yes: build(yes),
        no: build(no),
        prefix,
        extra_indent,
    })
}

struct InlineCheck<'a> {
    syntax: &'a SyntaxContexts,
    remaining: usize,
    values: AHashSet<*const ValueNode>,
    buffers: AHashSet<*const TextBuffer>,
}

impl<'a> InlineCheck<'a> {
    /// Every node is visited once, so the limit bounds the size of one choice, not its nesting.
    fn new(syntax: &'a SyntaxContexts) -> Self {
        Self {
            syntax,
            remaining: 8192,
            values: AHashSet::new(),
            buffers: AHashSet::new(),
        }
    }
}

fn is_inline_scalar_value(value: &Value, check: &mut InlineCheck<'_>) -> bool {
    if !check.values.insert(Rc::as_ptr(&value.node)) {
        return true;
    }
    let Some(next) = check.remaining.checked_sub(1) else {
        return false;
    };
    check.remaining = next;
    if let Some(helm_schema_core::GuardValue::String(text)) = value.constant() {
        return !text.chars().any(helm_schema_syntax::is_yaml_line_break);
    }
    match value.node.as_ref() {
        ValueNode::Select {
            decision: _,
            yes,
            no,
        } => is_inline_scalar_value(yes, check) && is_inline_scalar_value(no, check),
        ValueNode::Leaf(Leaf {
            datum: Datum::Text(text),
            origin: _,
        }) => is_inline_scalar_term(text.term(), check),
        ValueNode::Leaf(Leaf { datum: _, origin }) => {
            !origin.derivation.as_ref().is_some_and(|d| {
                d.operation == super::super::relationship::ValueOperation::Trim
                    && !is_inline_scalar_value(&d.source.value, check)
            })
        }
    }
}

fn is_inline_scalar_term(term: &TextTerm, check: &mut InlineCheck<'_>) -> bool {
    let Some(next) = check.remaining.checked_sub(1) else {
        return false;
    };
    check.remaining = next;
    match term {
        TextTerm::Resolved { term, literal: _ } => is_inline_scalar_term(term, check),
        TextTerm::Capture {
            graph,
            strip_marker: _,
        } => is_inline_scalar_buffer(graph, check),
        TextTerm::Encoded {
            value: _,
            alphabet: _,
        }
        | TextTerm::Quote { value: _ } => true,
        TextTerm::Tpl { source: _, result } => is_inline_scalar_value(&result.value, check),
        TextTerm::Yaml { .. } | TextTerm::Json { .. } | TextTerm::Indent { .. } => false,
    }
}

fn plain_scalar_empty_could_adopt_child(owned: &YamlOwnership, node: &YamlNode) -> bool {
    if flow_ancestor(owned, node).is_some() {
        return false;
    }
    let text = &owned.skeleton.text;
    if text
        .get(node.span.start..node.span.end)
        .is_none_or(|slice| slice.contains('\n'))
    {
        return true;
    }
    let parent = node.parent.and_then(|idx| owned.nodes.get(idx));
    let owner_col = parent.map_or(0, |p| byte_column(text, p.span.start));
    let is_pair = parent.is_some_and(|p| p.kind == YamlNodeKind::Pair);
    let Some(after_line) = text
        .get(node.span.end..)
        .and_then(|rest| rest.find('\n').map(|nl| node.span.end + nl + 1))
    else {
        return false;
    };
    owned
        .nodes
        .iter()
        .find(|n| {
            !matches!(
                n.kind,
                YamlNodeKind::Document | YamlNodeKind::Comment | YamlNodeKind::DocumentEnd
            ) && n.span.start >= after_line
        })
        .is_some_and(|next| {
            let col = byte_column(text, next.span.start);
            col > owner_col
                || (is_pair
                    && col == owner_col
                    && matches!(next.kind, YamlNodeKind::Sequence | YamlNodeKind::Item))
        })
}

fn is_inline_scalar_buffer(buffer: &TextBuffer, check: &mut InlineCheck<'_>) -> bool {
    if !check.buffers.insert(std::ptr::from_ref(buffer)) {
        return true;
    }
    let Some(next) = check.remaining.checked_sub(1) else {
        return false;
    };
    check.remaining = next;
    buffer.parts.iter().all(|part| match part.content() {
        TextPart::Bytes(bytes) => !bytes.chars().any(helm_schema_syntax::is_yaml_line_break),
        TextPart::Frozen(value) => {
            is_inline_scalar_value(&value.value, check)
                && check
                    .syntax
                    .frozen_spelling(value)
                    .serializer(value)
                    .is_none()
        }
        TextPart::Select { decision, yes, no } => {
            decision.placement_capability(true).is_none()
                && decision.placement_capability(false).is_none()
                && is_inline_scalar_buffer(yes, check)
                && is_inline_scalar_buffer(no, check)
        }
        TextPart::Repeat(repeat) => repeat
            .bodies
            .iter()
            .chain(&repeat.breaks)
            .all(|body| is_inline_scalar_buffer(body, check)),
        TextPart::Unknown(_) => false,
    })
}

fn buffer_starts_with_newline(buffer: &TextBuffer, remaining: &mut usize) -> bool {
    let Some(next) = remaining.checked_sub(1) else {
        return false;
    };
    *remaining = next;
    for part in &buffer.parts {
        match part.content() {
            TextPart::Bytes(bytes) if bytes.is_empty() => {}
            TextPart::Bytes(bytes) => return indented_spelling(bytes, 0).starts_with('\n'),
            TextPart::Frozen(v) => {
                if let Some(exact) = v.exact_text() {
                    if exact.is_empty() {
                        continue;
                    }
                    return exact.starts_with('\n');
                }
                if let ValueNode::Leaf(Leaf {
                    datum: Datum::Text(text),
                    origin: _,
                }) = v.value.node.as_ref()
                {
                    if let Some((_, _, newline)) = unwrap_indent_select(text.term()) {
                        return newline;
                    }
                    if let TextTerm::Capture {
                        graph,
                        strip_marker: false,
                    } = text.term()
                    {
                        return buffer_starts_with_newline(graph, remaining);
                    }
                }
                return false;
            }
            TextPart::Select {
                decision: _,
                yes,
                no,
            } => {
                return buffer_starts_with_newline(yes, remaining)
                    || buffer_starts_with_newline(no, remaining);
            }
            TextPart::Repeat(_) | TextPart::Unknown(_) => return false,
        }
    }
    false
}

fn collect_buffer_occurrences(
    buffer: &TextBuffer,
    out: &mut BTreeSet<ObservationId>,
    remaining: &mut usize,
) {
    for part in &buffer.parts {
        let Some(next) = remaining.checked_sub(1) else {
            return;
        };
        *remaining = next;
        out.extend(part.occurrences.iter().copied());
        match part.content() {
            TextPart::Select {
                decision: _,
                yes,
                no,
            } => {
                collect_buffer_occurrences(yes, out, remaining);
                collect_buffer_occurrences(no, out, remaining);
            }
            TextPart::Repeat(repeat) => {
                for body in repeat.bodies.iter().chain(&repeat.breaks) {
                    collect_buffer_occurrences(body, out, remaining);
                }
            }
            TextPart::Bytes(_) | TextPart::Frozen(_) | TextPart::Unknown(_) => {}
        }
    }
}

fn single_serializer_target(
    syntax: &SyntaxContexts,
    arm: &Rc<TextBuffer>,
    outer: &NodeRef,
) -> Option<(usize, NodeRef, DetectedSerializer)> {
    let mut found = None;
    for (index, part) in arm.parts.iter().enumerate() {
        match part.content() {
            TextPart::Bytes(bytes) if super::spelling::is_yaml_whitespace(bytes) => {}
            TextPart::Frozen(value) if found.is_none() => {
                let detected = syntax.frozen_spelling(value).serializer(value)?.clone();
                found = Some((index, detected));
            }
            _ => return None,
        }
    }
    let (index, detected) = found?;
    let occs = outer.node().into_iter().flat_map(|o| &o.occurrences);
    let context = Rc::new(outer.context.iter().chain(occs).copied().collect());
    Some((
        index,
        NodeRef {
            buffer: Rc::clone(arm),
            index,
            start: 0,
            indentation: outer.indentation,
            context,
            serializer: None,
        },
        detected,
    ))
}

fn trimmed_non_ws_span(text: &str, range: Span) -> Option<Span> {
    let slice = text.get(range.start..range.end)?;
    let lead = slice.bytes().take_while(u8::is_ascii_whitespace).count();
    let tail = slice
        .get(lead..)?
        .bytes()
        .rev()
        .take_while(u8::is_ascii_whitespace)
        .count();
    let start = range.start + lead;
    let end = range.end - tail;
    (start < end).then_some(Span::new(start, end))
}

fn byte_column(text: &str, offset: usize) -> usize {
    text.get(..offset)
        .and_then(|p| p.rsplit('\n').next())
        .map_or(0, str::len)
}
