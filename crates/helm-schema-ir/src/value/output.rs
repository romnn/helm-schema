use super::scalar_value::ScalarContent;
use super::text_dag::TextParts;
use super::{Consumption, Datum, Exit, Flow, FrozenValue, Leaf, ObjectData, Value, ValueNode};
use super::{
    DocumentExecution, ExecutedSite, ExecutedText, ObservationId, OutputNode, TextBuffer, TextPart,
};
use crate::losses::lost;
use ahash::{AHashMap, AHashSet};
use helm_schema_core::{Guard, GuardValue, Predicate, PredicateMemo, Validity};
use std::collections::{BTreeMap, BTreeSet};

/// Maximum exact text events retained per output buffer before widening.
pub const OUTPUT_EVENT_LIMIT: usize = 4096;

#[derive(Clone, Debug, Default)]
pub(super) struct TextCounter {
    counts: BranchCounts,
    arena: Option<std::rc::Rc<super::Arena>>,
    /// Deferred ambient path for lazy domain restriction when the buffer is still well below
    /// `OUTPUT_EVENT_LIMIT`. Materialized into `counts.domain` only if the buffer nears overflow
    /// or joins with a branch that already has a restricted domain.
    ambient: Option<super::path::Path>,
}

impl TextCounter {
    fn materialized_counts(&self, arena: &super::Arena) -> BranchCounts {
        if self.counts.domain == super::guard::RuntimeGuard::True
            && let Some(ambient) = &self.ambient
        {
            let runtime = arena.path_guard(ambient);
            return self.counts.restrict(&runtime, arena);
        }
        self.counts.clone()
    }
}

impl Default for TextBuffer {
    fn default() -> Self {
        Self {
            parts: TextParts::default(),
            counter: Some(TextCounter::default()),
        }
    }
}

impl TextBuffer {
    /// Frozen text retains rendered parts without owning mutable budget accounting.
    pub(super) fn immutable_text(parts: impl Into<TextParts>) -> Self {
        Self {
            parts: parts.into(),
            counter: None,
        }
    }

    #[tracing::instrument(
        skip_all,
        level = "debug",
        target = "helm_schema_ir::value::output_work"
    )]
    fn push(&mut self, part: OutputNode) {
        self.parts.push(part);
        let Some(TextCounter {
            counts,
            arena,
            ambient,
        }) = &mut self.counter
        else {
            return;
        };
        counts.increment();
        if counts.is_empty() || counts.definitely_below(OUTPUT_EVENT_LIMIT + 1) {
            return;
        }
        if let (Some(arena), Some(ambient_path)) = (arena.as_ref(), ambient.take()) {
            let runtime = arena.path_guard(&ambient_path);
            counts.restrict_in_place(&runtime, arena);
            if counts.is_empty() {
                return;
            }
        }
        let overflow = if counts.definitely_at_least(OUTPUT_EVENT_LIMIT + 1) {
            Ok(counts.domain.clone())
        } else if let Some(arena) = arena {
            counts.overflow(arena)
        } else {
            Err(super::BoundReason::BudgetNodes)
        };
        let reason = match &overflow {
            Ok(guard) if guard.is_impossible() => return,
            Ok(_) => super::BoundReason::OutputTerms,
            Err(reason) => *reason,
        };
        tracing::debug_span!(target: "helm_schema_ir::counters", "output_bound", ?reason)
            .in_scope(|| {});

        // Keep the linear prefix of an exact overflow without extending the lives of
        // heap snapshots. The tail includes any previous widening.
        let mut parts = self.parts.iter().cloned().peekable();
        let mut prefix = TextParts::default();
        if overflow.is_ok() {
            for _ in 0..OUTPUT_EVENT_LIMIT.min(self.parts.len() - 1) {
                let Some(part) = parts.next_if(|part| match part.content() {
                    TextPart::Bytes(_) => true,
                    TextPart::Frozen(FrozenValue { heap: _, value }) => matches!(
                        value.node.as_ref(),
                        ValueNode::Leaf(Leaf {
                            datum: Datum::Scalar {
                                go_type: _,
                                content: _
                            },
                            origin: _,
                        })
                    ),
                    TextPart::Unknown(_) | TextPart::Select { .. } | TextPart::Repeat(_) => false,
                }) else {
                    break;
                };
                prefix.push(part);
            }
        }
        let tail = Self::immutable_text(parts.collect::<Vec<_>>());
        let inputs = tail.inputs();
        crate::losses::record(
            if overflow.is_ok() {
                lost!(OutputBound, OutputTerms)
            } else {
                lost!(OutputBound, BudgetNodes)
            },
            &inputs,
        );
        let unknown: OutputNode = TextPart::Unknown(inputs).into();
        if let (Some(arena), Ok(overflow)) = (arena, overflow)
            && overflow != counts.domain
        {
            let allowed = arena.complement_runtime_guard(&overflow);
            let decision = arena.budget_test(overflow.clone());
            let exact = {
                let _span = tracing::debug_span!(
                    target: "helm_schema_ir::value::output_work",
                    "retain_output"
                )
                .entered();
                TextRetention::default().retain(&std::rc::Rc::new(tail), &allowed)
            };
            prefix.push(
                TextPart::Select {
                    decision,
                    yes: std::rc::Rc::new(Self::immutable_text(vec![unknown])),
                    no: exact,
                }
                .into(),
            );
            self.parts = prefix;
            counts.reset_overflow(overflow);
            return;
        }
        prefix.push(unknown);
        self.parts = prefix;
        *counts = BranchCounts::constant_on(1, counts.domain.clone());
    }

    pub(super) fn clear(&mut self) {
        self.parts = TextParts::default();
        if let Some(counter) = &mut self.counter {
            *counter = TextCounter::default();
        }
    }

    #[cfg(test)]
    pub(super) fn restrict_budget(
        &mut self,
        active: &super::guard::RuntimeGuard,
        arena: &std::rc::Rc<super::Arena>,
    ) {
        if let Some(TextCounter {
            counts,
            arena: attached,
            ambient,
        }) = &mut self.counter
        {
            counts.restrict_in_place(active, arena);
            *attached = Some(std::rc::Rc::clone(arena));
            *ambient = None;
        }
    }

    pub(super) fn set_ambient(
        &mut self,
        active: &super::path::Path,
        arena: &std::rc::Rc<super::Arena>,
    ) {
        if let Some(TextCounter {
            counts,
            arena: attached,
            ambient,
        }) = &mut self.counter
        {
            if counts.domain == super::guard::RuntimeGuard::True
                && counts.definitely_below(OUTPUT_EVENT_LIMIT)
            {
                *ambient = Some(active.clone());
                *attached = Some(std::rc::Rc::clone(arena));
            } else {
                let runtime = arena.path_guard(active);
                counts.restrict_in_place(&runtime, arena);
                *ambient = None;
                *attached = Some(std::rc::Rc::clone(arena));
            }
        }
    }

    pub(super) fn inputs(&self) -> BTreeSet<helm_schema_core::ValuesPath> {
        Self::part_inputs(&self.parts)
    }

    #[tracing::instrument(
        skip_all,
        name = "inputs",
        level = "debug",
        target = "helm_schema_ir::value::output_work"
    )]
    fn part_inputs(parts: &TextParts) -> BTreeSet<helm_schema_core::ValuesPath> {
        let mut inputs = BTreeSet::new();
        let mut pending = vec![parts];
        let mut seen = BTreeSet::new();
        while let Some(parts) = pending.pop() {
            if !seen.insert(std::ptr::from_ref(parts)) {
                continue;
            }
            for part in parts {
                match part.content() {
                    TextPart::Bytes(_) => {}
                    TextPart::Frozen(value) => inputs.extend(value.inputs()),
                    TextPart::Unknown(paths) => inputs.extend(paths.iter().cloned()),
                    TextPart::Repeat(repeat) => inputs.extend(repeat.inputs.iter().cloned()),
                    TextPart::Select {
                        decision: _,
                        yes,
                        no,
                    } => pending.extend([&yes.parts, &no.parts]),
                }
            }
        }
        inputs
    }

    #[tracing::instrument(
        skip_all,
        level = "debug",
        target = "helm_schema_ir::value::output_work"
    )]
    pub(super) fn is_widened_under(
        &self,
        active: &super::guard::RuntimeGuard,
        arena: &super::Arena,
    ) -> bool {
        TextQuery::default().is_widened_under(self, active, arena)
    }

    /// Whether any reachable output branch holds a widened `TextPart::Unknown` node (ignoring
    /// exact/partial `Select` decisions whose branches themselves have no `Unknown` part).
    pub(super) fn has_unknown_part(&self) -> bool {
        TextQuery::default().has_unknown_part(self)
    }

    pub(super) fn join(
        decision: std::rc::Rc<super::FrozenTest>,
        yes: &Self,
        no: &Self,
        arena: &std::rc::Rc<super::Arena>,
    ) -> Self {
        let prefix = yes
            .parts
            .iter()
            .zip(&no.parts)
            .take_while(|(yes, no)| yes.same_part(no))
            .count();
        // Both arms descend from the same execution buffer.
        debug_assert!(matches!(
            (&yes.counter, &no.counter),
            (Some(_), Some(_)) | (None, None)
        ));
        let counter = yes
            .counter
            .as_ref()
            .zip(no.counter.as_ref())
            .map(|(yes, no)| {
                let counts = if yes.counts.domain == super::guard::RuntimeGuard::True
                    && no.counts.domain == super::guard::RuntimeGuard::True
                {
                    BranchCounts::selected(&decision, &yes.counts, &no.counts, arena)
                } else {
                    let yes_counts = yes.materialized_counts(arena);
                    let no_counts = no.materialized_counts(arena);
                    BranchCounts::selected(&decision, &yes_counts, &no_counts, arena)
                };
                TextCounter {
                    counts,
                    arena: Some(std::rc::Rc::clone(arena)),
                    ambient: None,
                }
            });
        let mut output = Self {
            parts: yes.parts.iter().take(prefix).cloned().collect(),
            counter,
        };
        let yes = Self::immutable_text(yes.parts.iter().skip(prefix).cloned().collect::<Vec<_>>());
        let no = Self::immutable_text(no.parts.iter().skip(prefix).cloned().collect::<Vec<_>>());
        if !yes.parts.is_empty() || !no.parts.is_empty() {
            // The selector stores alternatives; each execution pays only for its selected source terms.
            output.parts.push(
                TextPart::Select {
                    decision,
                    yes: std::rc::Rc::new(yes),
                    no: std::rc::Rc::new(no),
                }
                .into(),
            );
        }
        output
    }

    pub(super) fn bytes(&mut self, bytes: &str) {
        if !bytes.is_empty() {
            self.push(TextPart::Bytes(bytes.to_owned()).into());
        }
    }

    pub(super) fn emit(&mut self, value: FrozenValue) {
        self.push(TextPart::Frozen(value).into());
    }

    pub(super) fn select(&mut self, decision: std::rc::Rc<super::FrozenTest>, yes: Self, no: Self) {
        self.push(
            TextPart::Select {
                decision,
                yes: std::rc::Rc::new(yes),
                no: std::rc::Rc::new(no),
            }
            .into(),
        );
    }

    pub(super) fn suffix_after(&self, entry: &Self) -> Option<Self> {
        let mut parts = self.parts.iter();
        for old in &entry.parts {
            if !parts.next().is_some_and(|new| old.same_part(new)) {
                return None;
            }
        }
        Some(Self::immutable_text(parts.cloned().collect::<Vec<_>>()))
    }

    pub(super) fn repeat(&mut self, output: std::rc::Rc<super::RepeatedOutput>) {
        self.push(TextPart::Repeat(output).into());
    }

    pub(crate) fn exact_text(&self) -> Option<String> {
        TextQuery::default().exact_text(self)
    }

    pub(super) fn stripped_value(&self) -> Value {
        super::text::capture(self, true)
    }

    /// Literal anchors bound the trim even when later substitutions change length.
    pub(super) fn trimmed(&self, remaining: &mut usize) -> Option<std::rc::Rc<Self>> {
        *remaining = remaining.checked_sub(self.parts.len())?;
        let mut nodes = self.parts.iter();
        let first = nodes.next()?;
        let last = nodes.next_back()?;
        let (TextPart::Bytes(start), TextPart::Bytes(end)) = (first.content(), last.content())
        else {
            return None;
        };
        let start = start.trim_start();
        let end = end.trim_end();
        if start.is_empty() || end.is_empty() || start.starts_with('<') || end.ends_with('>') {
            return None;
        }
        let edge = |node: &OutputNode, text: &str| OutputNode {
            part: TextPart::Bytes(text.to_owned()),
            occurrences: node.occurrences.clone(),
        };
        let parts = std::iter::once(edge(first, start))
            .chain(nodes.cloned())
            .chain(std::iter::once(edge(last, end)))
            .collect::<TextParts>();
        Some(std::rc::Rc::new(Self::immutable_text(parts)))
    }

    /// Rewrites observation program identifiers according to `programs` so repeated replays inside
    /// one file keep distinct site identities.
    pub(super) fn remap_programs(&self, programs: &AHashMap<u64, u64>) -> Self {
        if programs.is_empty() {
            return self.clone();
        }
        let parts = self
            .parts
            .iter()
            .map(|node| {
                let occurrences = node
                    .occurrences
                    .iter()
                    .map(|id| ObservationId {
                        program: programs.get(&id.program).copied().unwrap_or(id.program),
                        ordinal: id.ordinal,
                        span: id.span,
                    })
                    .collect();
                let part = match &node.part {
                    TextPart::Bytes(bytes) => TextPart::Bytes(bytes.clone()),
                    TextPart::Frozen(value) => TextPart::Frozen(value.clone()),
                    TextPart::Unknown(inputs) => TextPart::Unknown(inputs.clone()),
                    TextPart::Repeat(repeated) => {
                        TextPart::Repeat(std::rc::Rc::new(super::RepeatedOutput {
                            bodies: repeated
                                .bodies
                                .iter()
                                .map(|body| body.remap_programs(programs))
                                .collect(),
                            breaks: repeated
                                .breaks
                                .iter()
                                .map(|body| body.remap_programs(programs))
                                .collect(),
                            inputs: repeated.inputs.clone(),
                        }))
                    }
                    TextPart::Select { decision, yes, no } => TextPart::Select {
                        decision: std::rc::Rc::clone(decision),
                        yes: std::rc::Rc::new(yes.remap_programs(programs)),
                        no: std::rc::Rc::new(no.remap_programs(programs)),
                    },
                };
                OutputNode { occurrences, part }
            })
            .collect::<Vec<_>>();
        Self::immutable_text(parts)
    }
}

// Overflow makes the complementary output unreachable; release its snapshots before storing it.
#[derive(Default)]
struct TextRetention {
    buffers: AHashMap<(*const TextBuffer, u64), std::rc::Rc<TextBuffer>>,
}

impl TextRetention {
    fn retain(
        &mut self,
        buffer: &std::rc::Rc<TextBuffer>,
        allowed: &super::guard::RuntimeGuard,
    ) -> std::rc::Rc<TextBuffer> {
        let key = (std::rc::Rc::as_ptr(buffer), allowed.id());
        if let Some(retained) = self.buffers.get(&key) {
            return std::rc::Rc::clone(retained);
        }
        let mut parts = Vec::new();
        let mut changed = allowed.is_impossible() && !buffer.parts.is_empty();
        if !allowed.is_impossible() {
            for part in &buffer.parts {
                match part.content() {
                    TextPart::Bytes(_)
                    | TextPart::Frozen(_)
                    | TextPart::Unknown(_)
                    | TextPart::Repeat(_) => {
                        parts.push(part.clone());
                    }
                    TextPart::Select { decision, yes, no } => {
                        if let Some(taken) = allowed.implies_test(decision) {
                            changed = true;
                            let selected = self.retain(if taken { yes } else { no }, allowed);
                            parts.extend(selected.parts.iter().cloned());
                        } else {
                            // Keep one admissibility mask across shared children.
                            // Only globally forced arms are pruned.
                            let retained_yes = self.retain(yes, allowed);
                            let retained_no = self.retain(no, allowed);
                            changed |= !std::rc::Rc::ptr_eq(yes, &retained_yes)
                                || !std::rc::Rc::ptr_eq(no, &retained_no);
                            parts.push(
                                TextPart::Select {
                                    decision: std::rc::Rc::clone(decision),
                                    yes: retained_yes,
                                    no: retained_no,
                                }
                                .into(),
                            );
                        }
                    }
                }
            }
        }
        let retained = if changed {
            std::rc::Rc::new(TextBuffer::immutable_text(parts))
        } else {
            std::rc::Rc::clone(buffer)
        };
        self.buffers.insert(key, std::rc::Rc::clone(&retained));
        retained
    }
}

// Each query visits the shared output graph, rather than re-expanding its execution paths.
#[derive(Default)]
pub(super) struct TextQuery {
    uncertainty: AHashMap<*const TextBuffer, bool>,
    widening_domains: AHashMap<*const TextBuffer, Option<super::guard::RuntimeGuard>>,
    widened: AHashMap<(*const TextBuffer, u64), bool>,
    text: AHashMap<*const TextBuffer, Option<String>>,
}

impl TextQuery {
    fn widening_domain(
        &mut self,
        buffer: &TextBuffer,
        arena: &super::Arena,
    ) -> Option<super::guard::RuntimeGuard> {
        let key = std::ptr::from_ref(buffer);
        if let Some(domain) = self.widening_domains.get(&key) {
            return domain.clone();
        }
        let mut domain = Some(super::guard::RuntimeGuard::False);
        for part in &buffer.parts {
            let widened = match part.content() {
                TextPart::Bytes(_) | TextPart::Frozen(_) | TextPart::Repeat(_) => {
                    Some(super::guard::RuntimeGuard::False)
                }
                TextPart::Unknown(_) => Some(super::guard::RuntimeGuard::True),
                TextPart::Select { decision, yes, no } => {
                    if decision.coverage != super::Coverage::Exact
                        && decision
                            .runtime
                            .as_ref()
                            .is_none_or(|runtime| !runtime.is_input_exact())
                    {
                        None
                    } else {
                        self.widening_domain(yes, arena)
                            .zip(self.widening_domain(no, arena))
                            .map(|(yes, no)| {
                                let selected = arena.runtime_path(&[super::DecisionEdge {
                                    test: std::rc::Rc::clone(decision),
                                    taken: true,
                                }]);
                                arena.select_runtime_guard(&selected, &yes, &no)
                            })
                    }
                }
            };
            domain = domain
                .zip(widened)
                .map(|(domain, widened)| arena.union_runtime_guards(&domain, &widened));
            if domain.is_none() || domain == Some(super::guard::RuntimeGuard::True) {
                break;
            }
        }
        self.widening_domains.insert(key, domain.clone());
        domain
    }

    fn has_unknown_part(&mut self, buffer: &TextBuffer) -> bool {
        let key = std::ptr::from_ref(buffer);
        if let Some(result) = self.uncertainty.get(&key) {
            return *result;
        }
        let result = buffer.parts.iter().any(|part| match part.content() {
            TextPart::Bytes(_) | TextPart::Frozen(_) => false,
            TextPart::Unknown(_) => true,
            TextPart::Repeat(repeat) => repeat
                .bodies
                .iter()
                .chain(&repeat.breaks)
                .any(|body| self.has_unknown_part(body)),
            TextPart::Select {
                decision: _,
                yes,
                no,
            } => self.has_unknown_part(yes) || self.has_unknown_part(no),
        });
        self.uncertainty.insert(key, result);
        result
    }

    fn can_be_widened(&mut self, buffer: &TextBuffer) -> bool {
        let key = std::ptr::from_ref(buffer);
        if let Some(result) = self.uncertainty.get(&key) {
            return *result;
        }
        let result = buffer.parts.iter().any(|part| match part.content() {
            TextPart::Bytes(_) | TextPart::Frozen(_) | TextPart::Repeat(_) => false,
            TextPart::Unknown(_) => true,
            TextPart::Select { decision, yes, no } => {
                decision.coverage != super::Coverage::Exact
                    || self.can_be_widened(yes)
                    || self.can_be_widened(no)
            }
        });
        self.uncertainty.insert(key, result);
        result
    }

    fn is_widened_under(
        &mut self,
        buffer: &TextBuffer,
        active: &super::guard::RuntimeGuard,
        arena: &super::Arena,
    ) -> bool {
        if active.is_impossible() || !self.can_be_widened(buffer) {
            return false;
        }
        // Derive an exact domain once per shared buffer before restricting it to this execution.
        // Carrying each path into the graph would enumerate independent output choices.
        if let Some(domain) = self.widening_domain(buffer, arena) {
            return active.overlaps(&domain);
        }
        let key = (std::ptr::from_ref(buffer), active.id());
        if let Some(result) = self.widened.get(&key) {
            return *result;
        }
        let result = buffer.parts.iter().any(|part| match part.content() {
            TextPart::Bytes(_) | TextPart::Frozen(_) | TextPart::Repeat(_) => false,
            TextPart::Unknown(_) => true,
            TextPart::Select { decision, yes, no } => {
                if let Some(taken) = active.implies_test(decision) {
                    self.is_widened_under(if taken { yes } else { no }, active, arena)
                } else {
                    decision.coverage != super::Coverage::Exact
                        || [(yes, true), (no, false)]
                            .into_iter()
                            .any(|(branch, taken)| {
                                let selected = arena.runtime_path(&[super::DecisionEdge {
                                    test: std::rc::Rc::clone(decision),
                                    taken,
                                }]);
                                self.is_widened_under(
                                    branch,
                                    &arena.intersect_runtime_guards(active, &selected),
                                    arena,
                                )
                            })
                }
            }
        });
        self.widened.insert(key, result);
        result
    }

    fn exact_text(&mut self, buffer: &TextBuffer) -> Option<String> {
        let key = std::ptr::from_ref(buffer);
        if let Some(result) = self.text.get(&key) {
            return result.clone();
        }
        let mut output = String::new();
        let mut exact = true;
        for part in &buffer.parts {
            let text = match part.content() {
                TextPart::Bytes(bytes) => Some(bytes.clone()),
                TextPart::Frozen(value) => value.exact_text(),
                TextPart::Unknown(_) | TextPart::Repeat(_) => None,
                TextPart::Select {
                    decision: _,
                    yes,
                    no,
                } => self
                    .exact_text(yes)
                    .zip(self.exact_text(no))
                    .and_then(|(yes, no)| (yes == no).then_some(yes)),
            };
            if let Some(text) = text {
                output.push_str(&text);
            } else {
                exact = false;
                break;
            }
        }
        let result = exact.then_some(output);
        self.text.insert(key, result.clone());
        result
    }
}

impl OutputNode {
    pub(super) fn inputs(&self) -> BTreeSet<helm_schema_core::ValuesPath> {
        match self.content() {
            TextPart::Bytes(_) => BTreeSet::new(),
            TextPart::Frozen(value) => value.inputs(),
            TextPart::Unknown(inputs) => inputs.clone(),
            TextPart::Repeat(repeat) => repeat.inputs.clone(),
            TextPart::Select {
                decision: _,
                yes,
                no,
            } => yes.inputs().into_iter().chain(no.inputs()).collect(),
        }
    }

    fn same_part(&self, other: &Self) -> bool {
        let Self { occurrences, part } = self;
        let Self {
            occurrences: other_occurrences,
            part: other_part,
        } = other;
        occurrences == other_occurrences && part.same_part(other_part)
    }
}

impl TextPart {
    fn same_part(&self, other: &Self) -> bool {
        match self {
            Self::Bytes(bytes) => matches!(other, Self::Bytes(other) if bytes == other),
            Self::Frozen(value) => {
                matches!(other, Self::Frozen(other) if same_frozen_value(value, other))
            }
            Self::Unknown(inputs) => matches!(other, Self::Unknown(other) if inputs == other),
            Self::Repeat(output) => {
                matches!(other, Self::Repeat(other) if std::rc::Rc::ptr_eq(output, other))
            }
            Self::Select { decision, yes, no } => matches!(
                other,
                Self::Select { decision: other, yes: other_yes, no: other_no }
                    if decision.id == other.id && std::rc::Rc::ptr_eq(yes, other_yes) && std::rc::Rc::ptr_eq(no, other_no)
            ),
        }
    }
}

fn same_frozen_value(left: &FrozenValue, right: &FrozenValue) -> bool {
    let FrozenValue {
        heap: left_heap,
        value: left_value,
    } = left;
    let FrozenValue {
        heap: right_heap,
        value: right_value,
    } = right;
    std::rc::Rc::ptr_eq(left_heap, right_heap) && left_value == right_value
}

impl ExecutedSite {
    #[cfg(test)]
    pub(crate) fn plain_scalar_placement(&self) -> helm_schema_core::PlainScalarPlacement {
        self.plain_scalar_placement
    }

    fn same_site(&self, other: &Self) -> bool {
        let Self {
            program,
            coverage_exact: _,
            rendered_unchanged,
            ordinal,
            span,
            source_path,
            helper,
            condition,
            value,
            consumption_binder,
            plain_scalar_placement,
            rendered,
        } = self;
        let Self {
            program: other_program,
            coverage_exact: _,
            rendered_unchanged: other_unchanged,
            ordinal: other_ordinal,
            span: other_span,
            source_path: other_source,
            helper: other_helper,
            condition: other_condition,
            value: other_value,
            consumption_binder: other_binder,
            plain_scalar_placement: other_plain_scalar_placement,
            rendered: other_rendered,
        } = other;
        program == other_program
            && rendered_unchanged == other_unchanged
            && ordinal == other_ordinal
            && span == other_span
            && source_path == other_source
            && helper == other_helper
            && plain_scalar_placement == other_plain_scalar_placement
            && same_frozen_value(value, other_value)
            && rendered == other_rendered
            && consumption_binder == other_binder
            && condition == other_condition
            && self.coverage_exact() == other.coverage_exact()
    }

    fn history_fingerprint(&self) -> u64 {
        // Runtime condition equality can compare projections of distinct runtime guards.
        let Self {
            program,
            coverage_exact: _,
            rendered_unchanged,
            ordinal,
            span,
            source_path,
            helper,
            condition: _,
            value: FrozenValue { heap, value: _ },
            consumption_binder,
            plain_scalar_placement,
            rendered,
        } = self;
        super::history::fingerprint(&(
            program,
            ordinal,
            span,
            source_path.as_deref(),
            helper,
            std::rc::Rc::as_ptr(heap),
            consumption_binder,
            plain_scalar_placement,
            rendered_unchanged,
            rendered,
        ))
    }

    pub(crate) fn coverage_exact(&self) -> bool {
        self.coverage_exact && self.condition.exact()
    }

    pub(crate) fn span(&self) -> helm_schema_syntax::Span {
        self.span
    }
    pub(crate) fn source_path(&self) -> Option<&str> {
        self.source_path.as_deref()
    }
    pub(crate) fn condition(&self) -> Predicate {
        self.condition.predicate()
    }
    pub(crate) fn validity(&self) -> Option<&helm_schema_core::Validity> {
        self.condition.validity.as_ref()
    }
    pub(crate) fn rendered(&self) -> bool {
        self.rendered
    }
    pub(crate) fn value(&self) -> &FrozenValue {
        &self.value
    }
    pub(crate) fn projected_scalar(&self) -> Option<super::ScalarValueDispatch> {
        if !self.coverage_exact() {
            return None;
        }
        let mut arms = Vec::new();
        let mut remaining = super::MAX_SCALAR_DISPATCH_STATES;
        collect_scalar_projection(
            &self.value.value,
            Predicate::True,
            &mut arms,
            &mut remaining,
            &self.condition.arena.predicate_memo,
        );
        (!arms.is_empty()).then(|| super::ScalarValueDispatch::bind_content(arms))
    }

    pub(crate) fn rendered_scalar(&self) -> Option<super::ScalarValueDispatch> {
        if !self.rendered {
            return None;
        }
        let projected = self.projected_scalar()?;
        if self.rendered_unchanged {
            return Some(projected);
        }
        let mut arms = Vec::new();
        for (condition, content) in projected.content()?.arms() {
            if let ScalarContent::Identity(path) = content {
                arms.push((
                    self.condition
                        .arena
                        .predicate_memo
                        .normalize(Predicate::all(vec![
                            condition.clone(),
                            marker_preserving_scalar(path, &self.condition.arena.predicate_memo),
                        ])),
                    content.clone(),
                ));
            }
        }
        (!arms.is_empty()).then(|| super::ScalarValueDispatch::bind_content(arms))
    }

    /// Original values the site prints unchanged, each under its own selection guard.
    pub(crate) fn formatted_inputs(&self) -> Vec<super::RawFormatInput> {
        if !self.rendered || !self.coverage_exact() {
            return Vec::new();
        }
        let inputs = self.condition.arena.input_objects.borrow();
        super::relationship::RelationshipQuery::new(
            &inputs,
            &self.condition.arena.predicate_memo,
            1024,
        )
        .raw_format_inputs(&self.value)
    }
}

fn marker_preserving_scalar(
    path: &helm_schema_core::ValuesPath,
    memo: &PredicateMemo,
) -> Predicate {
    use helm_schema_core::Guard;
    let type_is = |schema_type: &str| {
        Predicate::from(Guard::TypeIs {
            path: path.clone(),
            schema_type: schema_type.to_owned(),
        })
    };
    memo.normalize(Predicate::Or(vec![
        type_is("boolean"),
        type_is("number"),
        Predicate::all(vec![
            type_is("string"),
            Predicate::from(Guard::NotMatchesPattern {
                path: path.clone(),
                pattern: marker_overlap_pattern().to_owned(),
            }),
        ]),
    ]))
}

fn marker_overlap_pattern() -> &'static str {
    static PATTERN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    PATTERN.get_or_init(|| {
        const MARKER: &str = "<no value>";
        let mut overlaps = BTreeSet::from(["^$".to_owned(), MARKER.to_owned()]);
        for boundary in 1..MARKER.len() {
            if let Some(suffix) = MARKER.get(boundary..) {
                overlaps.insert(format!("^{suffix}"));
            }
            if let Some(prefix) = MARKER.get(..boundary) {
                overlaps.insert(format!("{prefix}$"));
            }
        }
        // An emission can also lie entirely inside a marker spanning both neighbors.
        for start in 0..MARKER.len() {
            for end in start + 1..=MARKER.len() {
                if let Some(middle) = MARKER.get(start..end) {
                    overlaps.insert(format!("^{middle}$"));
                }
            }
        }
        overlaps.into_iter().collect::<Vec<_>>().join("|")
    })
}

fn collect_scalar_projection(
    value: &Value,
    condition: Predicate,
    arms: &mut Vec<(Predicate, ScalarContent)>,
    remaining: &mut usize,
    memo: &PredicateMemo,
) {
    if condition == Predicate::False || *remaining == 0 {
        return;
    }
    match value.node.as_ref() {
        ValueNode::Select { decision, yes, no } => {
            let Some([when_true, when_false]) = decision.certified_guards() else {
                return;
            };
            collect_scalar_projection(
                yes,
                memo.normalize(Predicate::all(vec![condition.clone(), when_true.clone()])),
                arms,
                remaining,
                memo,
            );
            collect_scalar_projection(
                no,
                memo.normalize(Predicate::all(vec![condition, when_false.clone()])),
                arms,
                remaining,
                memo,
            );
        }
        ValueNode::Leaf(Leaf { datum, origin }) => {
            *remaining -= 1;
            let content = match datum {
                Datum::Text(_) => value.constant().cloned().map(ScalarContent::Literal),
                Datum::Scalar {
                    go_type: _,
                    content: Some(content),
                } => Some(content.clone()),
                Datum::Scalar {
                    go_type: _,
                    content: None,
                }
                | Datum::Map { view: _, target: _ }
                | Datum::Sequence(_)
                | Datum::Strings(_)
                | Datum::Slot {
                    backing: _,
                    index: _,
                }
                | Datum::Unknown(_) => origin.identity.clone().map(ScalarContent::Identity),
            };
            if let Some(content) = content {
                arms.push((condition, content));
            }
        }
    }
}

#[derive(Debug)]
struct CountThresholdResult {
    threshold: usize,
    guard: super::guard::CachedGuard,
}

// Immutable graph certificates replay work charges without retaining guard nodes.
#[derive(Clone, Copy, Debug)]
struct RetainedWork {
    count_nodes: usize,
    guard_nodes: usize,
    exact: bool,
}

#[derive(Debug)]
struct CountExpression {
    // Derived answers must not keep obsolete decision graphs alive through count history.
    threshold: std::cell::RefCell<Option<CountThresholdResult>>,
    retained_work: std::cell::Cell<Option<RetainedWork>>,
    minimum: usize,
    maximum: usize,
    kind: CountExpressionKind,
}

#[derive(Clone, Debug)]
enum CountExpressionKind {
    Constant(usize),
    Increment {
        source: std::rc::Rc<CountExpression>,
        delta: usize,
    },
    Select {
        condition: super::guard::RuntimeGuard,
        yes: std::rc::Rc<CountExpression>,
        no: std::rc::Rc<CountExpression>,
    },
}

impl CountExpression {
    fn constant(count: usize) -> std::rc::Rc<Self> {
        let count = count.min(OUTPUT_EVENT_LIMIT + 1);
        std::rc::Rc::new(Self {
            minimum: count,
            maximum: count,
            kind: CountExpressionKind::Constant(count),
            threshold: std::cell::RefCell::default(),
            retained_work: std::cell::Cell::default(),
        })
    }

    fn add(source: &std::rc::Rc<Self>, delta: usize) -> std::rc::Rc<Self> {
        if delta == 0 {
            return std::rc::Rc::clone(source);
        }
        let minimum = source
            .minimum
            .saturating_add(delta)
            .min(OUTPUT_EVENT_LIMIT + 1);
        let maximum = source
            .maximum
            .saturating_add(delta)
            .min(OUTPUT_EVENT_LIMIT + 1);
        if minimum == maximum {
            return Self::constant(minimum);
        }
        if let CountExpressionKind::Increment {
            source: base,
            delta: prior,
        } = &source.kind
        {
            return std::rc::Rc::new(Self {
                minimum,
                maximum,
                kind: CountExpressionKind::Increment {
                    source: std::rc::Rc::clone(base),
                    delta: prior.saturating_add(delta),
                },
                threshold: std::cell::RefCell::default(),
                retained_work: std::cell::Cell::new(source.retained_work.get()),
            });
        }
        std::rc::Rc::new(Self {
            minimum,
            maximum,
            kind: CountExpressionKind::Increment {
                source: std::rc::Rc::clone(source),
                delta,
            },
            threshold: std::cell::RefCell::default(),
            retained_work: std::cell::Cell::new(source.retained_work.get().map(|work| {
                RetainedWork {
                    count_nodes: work.count_nodes.saturating_add(1),
                    guard_nodes: work.guard_nodes,
                    exact: work.exact,
                }
            })),
        })
    }

    fn increment(source: &std::rc::Rc<Self>) -> std::rc::Rc<Self> {
        Self::add(source, 1)
    }

    fn selected(
        condition: super::guard::RuntimeGuard,
        yes: &std::rc::Rc<Self>,
        no: &std::rc::Rc<Self>,
    ) -> std::rc::Rc<Self> {
        if condition.is_impossible() {
            return std::rc::Rc::clone(no);
        }
        if condition == super::guard::RuntimeGuard::True || std::rc::Rc::ptr_eq(yes, no) {
            return std::rc::Rc::clone(yes);
        }
        if yes.minimum == yes.maximum && no.minimum == no.maximum && yes.minimum == no.minimum {
            return Self::constant(yes.minimum);
        }
        std::rc::Rc::new(Self {
            minimum: yes.minimum.min(no.minimum),
            maximum: yes.maximum.max(no.maximum),
            threshold: std::cell::RefCell::default(),
            retained_work: std::cell::Cell::default(),
            kind: CountExpressionKind::Select {
                condition,
                yes: std::rc::Rc::clone(yes),
                no: std::rc::Rc::clone(no),
            },
        })
    }
}

struct CountThreshold {
    results: AHashMap<(*const CountExpression, usize), super::guard::RuntimeGuard>,
    remaining: usize,
    guards: super::guard::GuardWorkBudget,
}

impl Default for CountThreshold {
    fn default() -> Self {
        Self::new(4096, 32768)
    }
}

impl CountThreshold {
    fn new(nodes: usize, guards: usize) -> Self {
        Self {
            results: AHashMap::new(),
            remaining: nodes,
            guards: super::guard::GuardWorkBudget::new(guards),
        }
    }

    fn finish(&mut self, state: CountState, domain: super::guard::RuntimeGuard) -> BranchCounts {
        if domain.is_impossible() && !matches!(state, CountState::Exhausted) {
            return BranchCounts {
                state: std::cell::RefCell::new(CountState::Empty),
                domain,
            };
        }
        let retained = match &state {
            CountState::Empty => Ok(()),
            CountState::Exact(expression) => self.retain(expression),
            CountState::Exhausted => Err(super::BoundReason::BudgetNodes),
        };
        if retained.is_ok() {
            if self.guards.include([&domain]).is_ok() {
                return BranchCounts {
                    state: std::cell::RefCell::new(state),
                    domain,
                };
            }
            if let CountState::Exact(expression) = &state
                && expression
                    .retained_work
                    .get()
                    .is_some_and(|work| !work.exact)
            {
                let mut exact_query = Self::default();
                if exact_query.retain_exact(expression).is_ok()
                    && exact_query.guards.include([&domain]).is_ok()
                {
                    return BranchCounts {
                        state: std::cell::RefCell::new(state),
                        domain,
                    };
                }
            }
            // The count graph fits in budget; only the ambient domain exceeded guard nodes.
            // Keep the exact count over the sound superset domain `True`.
            return BranchCounts {
                state: std::cell::RefCell::new(state),
                domain: super::guard::RuntimeGuard::True,
            };
        }
        if !matches!(state, CountState::Exhausted) {
            tracing::debug!(reason = ?super::BoundReason::BudgetNodes, "widen stored count graph");
        }
        BranchCounts {
            state: std::cell::RefCell::new(CountState::Exhausted),
            domain: super::guard::RuntimeGuard::True,
        }
    }

    fn child_work(expression: &CountExpression) -> Option<(usize, usize, bool)> {
        if matches!(&expression.kind, CountExpressionKind::Constant(_)) {
            Some((1, 0, true))
        } else {
            expression
                .retained_work
                .get()
                .map(|work| (work.count_nodes, work.guard_nodes, work.exact))
        }
    }

    fn retain(&mut self, expression: &CountExpression) -> Result<(), super::BoundReason> {
        if matches!(&expression.kind, CountExpressionKind::Constant(_)) {
            return Ok(());
        }
        if let Some(work) = expression.retained_work.get() {
            if work.count_nodes <= self.remaining && work.guard_nodes <= self.guards.remaining() {
                self.remaining -= work.count_nodes;
                return self.guards.consume(work.guard_nodes);
            }
            if work.exact {
                let Some(remaining) = self.remaining.checked_sub(work.count_nodes) else {
                    self.remaining = 0;
                    return Err(super::BoundReason::BudgetNodes);
                };
                self.remaining = remaining;
                return self.guards.consume(work.guard_nodes);
            }
        } else {
            match &expression.kind {
                CountExpressionKind::Constant(_) => return Ok(()),
                CountExpressionKind::Increment { source, delta: _ } => {
                    if let Some((source_nodes, source_guards, source_exact)) =
                        Self::child_work(source)
                    {
                        let count_nodes = source_nodes.saturating_add(1);
                        if count_nodes <= self.remaining && source_guards <= self.guards.remaining()
                        {
                            self.remaining -= count_nodes;
                            let _ = self.guards.consume(source_guards);
                            expression.retained_work.set(Some(RetainedWork {
                                count_nodes,
                                guard_nodes: source_guards,
                                exact: source_exact,
                            }));
                            return Ok(());
                        }
                    }
                }
                CountExpressionKind::Select { condition, yes, no } => {
                    let upper = match (&yes.kind, &no.kind) {
                        (
                            CountExpressionKind::Increment {
                                source: yes_base,
                                delta: _,
                            },
                            _,
                        ) if std::rc::Rc::ptr_eq(yes_base, no) => Self::child_work(no)
                            .map(|(nodes, guards, _)| (nodes.saturating_add(2), guards)),
                        (
                            _,
                            CountExpressionKind::Increment {
                                source: no_base,
                                delta: _,
                            },
                        ) if std::rc::Rc::ptr_eq(no_base, yes) => Self::child_work(yes)
                            .map(|(nodes, guards, _)| (nodes.saturating_add(2), guards)),
                        (
                            CountExpressionKind::Increment {
                                source: yes_base,
                                delta: _,
                            },
                            CountExpressionKind::Increment {
                                source: no_base,
                                delta: _,
                            },
                        ) if std::rc::Rc::ptr_eq(yes_base, no_base) => Self::child_work(yes_base)
                            .map(|(nodes, guards, _)| (nodes.saturating_add(3), guards)),
                        _ => Self::child_work(yes).zip(Self::child_work(no)).map(
                            |((yes_nodes, yes_guards, _), (no_nodes, no_guards, _))| {
                                (
                                    1usize.saturating_add(yes_nodes).saturating_add(no_nodes),
                                    yes_guards.saturating_add(no_guards),
                                )
                            },
                        ),
                    };
                    if let Some((upper_nodes, child_guards)) = upper
                        && upper_nodes <= self.remaining
                        && child_guards <= self.guards.remaining()
                        && let Ok(cond_guards) = self.guards.guard_nodes(condition)
                    {
                        let upper_guards = cond_guards.saturating_add(child_guards);
                        if upper_guards <= self.guards.remaining() {
                            self.remaining -= upper_nodes;
                            let _ = self.guards.consume(upper_guards);
                            expression.retained_work.set(Some(RetainedWork {
                                count_nodes: upper_nodes,
                                guard_nodes: upper_guards,
                                exact: false,
                            }));
                            return Ok(());
                        }
                    }
                }
            }
        }
        self.retain_exact(expression)
    }

    fn retain_exact(&mut self, expression: &CountExpression) -> Result<(), super::BoundReason> {
        let mut pending = vec![expression];
        let mut visited = AHashSet::new();
        let mut guards = Vec::new();
        while let Some(expression) = pending.pop() {
            if !visited.insert(std::ptr::from_ref(expression)) {
                continue;
            }
            self.remaining = self
                .remaining
                .checked_sub(1)
                .ok_or(super::BoundReason::BudgetNodes)?;
            match &expression.kind {
                CountExpressionKind::Constant(_) => {}
                CountExpressionKind::Increment { source, delta: _ } => pending.push(source),
                CountExpressionKind::Select { condition, yes, no } => {
                    guards.push(condition);
                    pending.extend([yes.as_ref(), no.as_ref()]);
                }
            }
        }
        let guard_nodes = self.guards.include(guards)?;
        expression.retained_work.set(Some(RetainedWork {
            count_nodes: visited.len(),
            guard_nodes,
            exact: true,
        }));
        Ok(())
    }

    fn select(
        &mut self,
        condition: &super::guard::RuntimeGuard,
        yes: &super::guard::RuntimeGuard,
        no: &super::guard::RuntimeGuard,
        arena: &super::Arena,
    ) -> Result<super::guard::RuntimeGuard, super::BoundReason> {
        arena.select_runtime_guard_bounded(condition, yes, no, &mut self.guards)
    }

    fn below(
        &mut self,
        mut expression: &std::rc::Rc<CountExpression>,
        mut threshold: usize,
        arena: &super::Arena,
    ) -> Result<super::guard::RuntimeGuard, super::BoundReason> {
        // Walk unshared `Increment` chains iteratively without hashing unreachable links.
        while let CountExpressionKind::Increment { source, delta } = &expression.kind
            && std::rc::Rc::strong_count(expression) == 1
        {
            if expression.minimum >= threshold {
                return Ok(super::guard::RuntimeGuard::False);
            }
            if expression.maximum < threshold {
                return Ok(super::guard::RuntimeGuard::True);
            }
            self.remaining = self
                .remaining
                .checked_sub(1)
                .ok_or(super::BoundReason::BudgetNodes)?;
            expression = source;
            threshold = threshold.saturating_sub(*delta);
        }
        if expression.minimum >= threshold {
            return Ok(super::guard::RuntimeGuard::False);
        }
        if expression.maximum < threshold {
            return Ok(super::guard::RuntimeGuard::True);
        }
        let key = (std::rc::Rc::as_ptr(expression), threshold);
        if let Some(result) = self.results.get(&key) {
            return Ok(result.clone());
        }
        self.remaining = self
            .remaining
            .checked_sub(1)
            .ok_or(super::BoundReason::BudgetNodes)?;
        let cached = expression
            .threshold
            .borrow()
            .as_ref()
            .filter(|result| result.threshold == threshold)
            .and_then(|result| result.guard.upgrade());
        if let Some(result) = cached {
            self.guards.include([&result])?;
            self.results.insert(key, result.clone());
            return Ok(result);
        }
        let result = match &expression.kind {
            CountExpressionKind::Constant(count) => {
                if *count < threshold {
                    super::guard::RuntimeGuard::True
                } else {
                    super::guard::RuntimeGuard::False
                }
            }
            CountExpressionKind::Increment { source, delta } => {
                self.below(source, threshold.saturating_sub(*delta), arena)?
            }
            CountExpressionKind::Select { condition, yes, no } => {
                self.guards.include([condition])?;
                let yes = self.below(yes, threshold, arena)?;
                let no = self.below(no, threshold, arena)?;
                self.select(condition, &yes, &no, arena)?
            }
        };
        if matches!(
            &expression.kind,
            CountExpressionKind::Select {
                condition: _,
                yes: _,
                no: _
            }
        ) {
            *expression.threshold.borrow_mut() = Some(CountThresholdResult {
                threshold,
                guard: super::guard::CachedGuard::new(&result),
            });
        }
        self.results.insert(key, result.clone());
        Ok(result)
    }
}

#[derive(Clone, Debug)]
enum CountState {
    Empty,
    Exact(std::rc::Rc<CountExpression>),
    Exhausted,
}

// Only mutable execution roots own counts. Bounds are conservative on their live domain.
#[derive(Clone, Debug)]
pub(super) struct BranchCounts {
    state: std::cell::RefCell<CountState>,
    domain: super::guard::RuntimeGuard,
}

impl Default for BranchCounts {
    fn default() -> Self {
        Self::constant_on(0, super::guard::RuntimeGuard::True)
    }
}

fn same_count_state(left: &CountState, right: &CountState) -> bool {
    match (left, right) {
        (CountState::Empty, CountState::Empty) | (CountState::Exhausted, CountState::Exhausted) => {
            true
        }
        (CountState::Exact(left), CountState::Exact(right)) => {
            std::rc::Rc::ptr_eq(left, right)
                || (left.minimum == left.maximum
                    && right.minimum == right.maximum
                    && left.minimum == right.minimum)
        }
        (CountState::Empty, CountState::Exact(_) | CountState::Exhausted)
        | (CountState::Exact(_), CountState::Empty | CountState::Exhausted)
        | (CountState::Exhausted, CountState::Empty | CountState::Exact(_)) => false,
    }
}

impl BranchCounts {
    fn empty() -> Self {
        Self::with_state(CountState::Empty, super::guard::RuntimeGuard::False)
    }
    fn with_state(state: CountState, domain: super::guard::RuntimeGuard) -> Self {
        CountThreshold::default().finish(state, domain)
    }
    fn constant_on(count: usize, domain: super::guard::RuntimeGuard) -> Self {
        if domain.is_impossible() {
            return Self::empty();
        }
        Self::with_state(CountState::Exact(CountExpression::constant(count)), domain)
    }
    fn exhaust(&self) {
        if !self.is_exhausted() {
            tracing::debug!(reason = ?super::BoundReason::BudgetNodes, "exhaust budget computation");
        }
        *self.state.borrow_mut() = CountState::Exhausted;
    }
    fn is_empty(&self) -> bool {
        !self.is_exhausted()
            && (self.domain.is_impossible() || matches!(*self.state.borrow(), CountState::Empty))
    }
    fn is_exhausted(&self) -> bool {
        matches!(*self.state.borrow(), CountState::Exhausted)
    }
    fn definitely_below(&self, threshold: usize) -> bool {
        match &*self.state.borrow() {
            CountState::Empty => true,
            CountState::Exact(value) => value.maximum < threshold,
            CountState::Exhausted => false,
        }
    }
    fn definitely_at_least(&self, threshold: usize) -> bool {
        match &*self.state.borrow() {
            CountState::Exact(value) => value.minimum >= threshold,
            CountState::Empty | CountState::Exhausted => false,
        }
    }

    fn selected(
        decision: &std::rc::Rc<super::FrozenTest>,
        yes: &Self,
        no: &Self,
        arena: &super::Arena,
    ) -> Self {
        if yes.domain == no.domain && same_count_state(&yes.state.borrow(), &no.state.borrow()) {
            return yes.clone();
        }
        let condition = arena.runtime_path(&[super::DecisionEdge {
            test: std::rc::Rc::clone(decision),
            taken: true,
        }]);
        if condition.is_impossible() {
            return no.clone();
        }
        if condition == super::guard::RuntimeGuard::True {
            return yes.clone();
        }
        let state = match (&*yes.state.borrow(), &*no.state.borrow()) {
            (
                CountState::Exhausted,
                CountState::Empty | CountState::Exact(_) | CountState::Exhausted,
            )
            | (CountState::Empty | CountState::Exact(_), CountState::Exhausted) => {
                CountState::Exhausted
            }
            (CountState::Exact(yes), CountState::Exact(no)) => {
                CountState::Exact(CountExpression::selected(condition.clone(), yes, no))
            }
            (CountState::Exact(value), CountState::Empty)
            | (CountState::Empty, CountState::Exact(value)) => {
                CountState::Exact(std::rc::Rc::clone(value))
            }
            (CountState::Empty, CountState::Empty) => CountState::Empty,
        };
        if matches!(state, CountState::Exhausted) {
            return BranchCounts {
                state: std::cell::RefCell::new(CountState::Exhausted),
                domain: super::guard::RuntimeGuard::True,
            };
        }
        let domain = if yes.domain == no.domain {
            yes.domain.clone()
        } else {
            CountThreshold::default()
                .select(&condition, &yes.domain, &no.domain, arena)
                .unwrap_or(super::guard::RuntimeGuard::True)
        };
        CountThreshold::default().finish(state, domain)
    }

    fn increment(&mut self) {
        let CountState::Exact(source) = self.state.get_mut() else {
            return;
        };
        let next = CountExpression::increment(source);
        if CountThreshold::default().retain(&next).is_ok() {
            *self.state.get_mut() = CountState::Exact(next);
        } else {
            self.exhaust();
        }
    }

    #[tracing::instrument(
        skip_all,
        level = "debug",
        target = "helm_schema_ir::value::budget_work"
    )]
    fn overflow(
        &self,
        arena: &super::Arena,
    ) -> Result<super::guard::RuntimeGuard, super::BoundReason> {
        if self.is_exhausted() {
            return Err(super::BoundReason::BudgetNodes);
        }
        if self.is_empty() || self.definitely_below(OUTPUT_EVENT_LIMIT + 1) {
            return Ok(super::guard::RuntimeGuard::False);
        }
        if self.definitely_at_least(OUTPUT_EVENT_LIMIT + 1) {
            return Ok(self.domain.clone());
        }
        let mut query = CountThreshold::default();
        // D ∧ ¬(D ∧ L) = D ∧ ¬L: mask the raw threshold once, after complementing it.
        let result = match &*self.state.borrow() {
            CountState::Exact(expression) => query
                .below(expression, OUTPUT_EVENT_LIMIT + 1, arena)
                .and_then(|below| {
                    query.select(
                        &below,
                        &super::guard::RuntimeGuard::False,
                        &self.domain,
                        arena,
                    )
                }),
            CountState::Empty => Ok(super::guard::RuntimeGuard::False),
            CountState::Exhausted => Err(super::BoundReason::BudgetNodes),
        };
        if result.is_err() {
            self.exhaust();
        }
        result
    }

    fn reset_overflow(&mut self, overflow: super::guard::RuntimeGuard) {
        let CountState::Exact(source) = self.state.get_mut() else {
            return;
        };
        if overflow.is_impossible() {
            return;
        }
        if overflow == self.domain {
            *source = CountExpression::constant(1);
            return;
        }
        // On this live domain only count `OUTPUT_EVENT_LIMIT + 1` overflowed;
        // the complementary arm is at most `OUTPUT_EVENT_LIMIT`.
        let next = std::rc::Rc::new(CountExpression {
            minimum: source.minimum.min(1),
            maximum: OUTPUT_EVENT_LIMIT,
            threshold: std::cell::RefCell::default(),
            retained_work: std::cell::Cell::default(),
            kind: CountExpressionKind::Select {
                condition: overflow,
                yes: CountExpression::constant(1),
                no: std::rc::Rc::clone(source),
            },
        });
        *self = CountThreshold::default().finish(CountState::Exact(next), self.domain.clone());
    }

    pub(super) fn overflow_under(
        &self,
        active: &super::guard::RuntimeGuard,
        arena: &super::Arena,
    ) -> bool {
        if active.is_impossible() {
            return false;
        }
        let result = self.overflow(arena).and_then(|overflow| {
            if overflow.is_impossible() {
                return Ok(super::guard::RuntimeGuard::False);
            }
            CountThreshold::default().select(
                active,
                &overflow,
                &super::guard::RuntimeGuard::False,
                arena,
            )
        });
        if let Ok(overflow) = result {
            !overflow.is_impossible()
        } else {
            self.exhaust();
            true
        }
    }

    fn restrict(&self, active: &super::guard::RuntimeGuard, arena: &super::Arena) -> Self {
        if self.is_exhausted() || matches!(*self.state.borrow(), CountState::Empty) {
            return self.clone();
        }
        if active.is_impossible() || self.domain.is_impossible() {
            return Self::empty();
        }
        if self.domain == *active || *active == super::guard::RuntimeGuard::True {
            return self.clone();
        }
        let mut query = CountThreshold::default();
        let domain = query.select(
            active,
            &self.domain,
            &super::guard::RuntimeGuard::False,
            arena,
        );
        match domain {
            Ok(domain) if domain == self.domain => {
                if self.domain.is_impossible() {
                    Self::empty()
                } else {
                    self.clone()
                }
            }
            Ok(domain) if domain.is_impossible() => Self::empty(),
            Ok(domain) => {
                let restricted = query.finish(self.state.borrow().clone(), domain);
                if restricted.is_exhausted() {
                    // Tightening a live count's domain must not widen the file when an inherited
                    // ambient guard exceeds the budget-node limit; keep the sound superset domain.
                    self.clone()
                } else {
                    restricted
                }
            }
            Err(_) => self.clone(),
        }
    }

    fn restrict_in_place(&mut self, active: &super::guard::RuntimeGuard, arena: &super::Arena) {
        if self.is_exhausted()
            || self.domain == *active
            || *active == super::guard::RuntimeGuard::True
        {
            return;
        }
        *self = self.restrict(active, arena);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Admission {
    All,
    Restricted(super::guard::RuntimeGuard),
}

#[derive(Clone, Debug)]
pub(super) struct RuntimeCondition {
    arena: std::rc::Rc<super::Arena>,
    // Retain the admitted joint so its existing projection entries remain reachable.
    admitted: super::guard::RuntimeGuard,
    ambient: super::path::Path,
    /// The analysis validity of the facts recorded under the condition (ADR 0072 §2).
    validity: Option<helm_schema_core::Validity>,
    admission: Admission,
}

impl PartialEq for RuntimeCondition {
    fn eq(&self, other: &Self) -> bool {
        let Self {
            arena,
            admitted,
            ambient,
            validity,
            admission,
        } = self;
        let Self {
            arena: other_arena,
            admitted: other_admitted,
            ambient: other_ambient,
            validity: other_validity,
            admission: other_admission,
        } = other;
        validity == other_validity
            && ((std::rc::Rc::ptr_eq(arena, other_arena)
                && admitted == other_admitted
                && ambient == other_ambient
                && admission == other_admission)
                || self.predicate() == other.predicate())
    }
}
impl Eq for RuntimeCondition {}

impl RuntimeCondition {
    pub(super) fn at_requirement(state: &super::State) -> Self {
        let validity = if state.validity.has_instance_scopes() {
            state.validity_reading(&state.path_predicate(), BTreeSet::new)
        } else {
            state.fact_validity()
        };
        Self {
            arena: std::rc::Rc::clone(&state.heap.arena),
            admitted: super::guard::RuntimeGuard::True,
            ambient: state.active.clone(),
            validity,
            admission: Admission::All,
        }
    }

    pub(super) fn selected_requirement_guard(
        &self,
        selected: &[super::DecisionEdge],
        live: &Predicate,
    ) -> Option<super::guard::RuntimeGuard> {
        if live.contains_approximation() {
            return None;
        }
        let mut active = self.ambient.clone();
        for edge in selected {
            active.push(edge.clone(), super::path::LinkKind::Branch);
        }
        if live != &Predicate::True {
            active.push(
                super::DecisionEdge {
                    test: self.arena.decision(
                        live.clone(),
                        live.clone().negated(),
                        super::Coverage::Exact,
                    ),
                    taken: true,
                },
                super::path::LinkKind::Branch,
            );
        }
        let guard = self.arena.exported_path_guard(&active);
        Some(self.arena.intersect_runtime_guards(&guard, &self.admitted))
    }

    pub(super) fn requirement_identity(&self) -> super::consumption::RequirementScope {
        self.arena.requirement_identity.borrow().clone()
    }

    pub(super) fn requirement_scope(&self) -> String {
        self.arena.requirement_scope.borrow().clone()
    }

    pub(super) fn shares_ambient(&self, active: &super::path::Path) -> bool {
        self.ambient.ptr_eq(active)
    }

    /// Re-guards a summary condition recorded from an empty root path under a caller's path and
    /// analysis validity.
    pub(super) fn reguard(
        &self,
        caller_active: &super::path::Path,
        caller_validity: Option<helm_schema_core::Validity>,
        caller_reach: &Predicate,
        caller_exact: bool,
    ) -> Self {
        let mut ambient = caller_active.clone();
        for link in self.ambient.links() {
            ambient.push(link.edge().clone(), link.kind());
        }
        let summary_validity = self.validity.as_ref().and_then(|validity| {
            self.arena
                .reguard_validity(validity, caller_reach, caller_exact)
        });
        let validity = self
            .arena
            .conjoined_validity([caller_validity, summary_validity]);
        Self {
            arena: std::rc::Rc::clone(&self.arena),
            admitted: self.admitted.clone(),
            ambient,
            validity,
            admission: self.admission.clone(),
        }
    }

    fn restricted_test(&self) -> Option<std::rc::Rc<super::FrozenTest>> {
        match &self.admission {
            Admission::All => None,
            Admission::Restricted(_) => Some(self.arena.budget_test(self.admitted.clone())),
        }
    }

    fn exact(&self) -> bool {
        self.restricted_test()
            .is_none_or(|test| test.coverage == super::Coverage::Exact)
    }

    #[tracing::instrument(skip_all, level = "debug", target = "helm_schema_ir::value::proof_materialization", fields(admitted = self.admitted.id(), restricted = matches!(self.admission, Admission::Restricted(_))))]
    fn predicate(&self) -> Predicate {
        if self.admitted.is_impossible() {
            return Predicate::False;
        }
        // Preserve each frozen test's partial-coverage envelope at the observation boundary.
        let domain = self.ambient.exported_predicate();
        match self.restricted_test() {
            None => domain,
            Some(admitted) => self.arena.predicate_memo.normalize(Predicate::all(vec![
                domain,
                admitted.possible_predicate(true),
            ])),
        }
    }
}

pub(super) struct BudgetSlot {
    pub(super) condition: RuntimeCondition,
    pub(super) ordinal: usize,
}

impl super::State {
    #[cfg(test)]
    #[tracing::instrument(
        skip_all,
        level = "debug",
        target = "helm_schema_ir::value::output_work"
    )]
    fn reserve_count(
        &self,
        count: &BranchCounts,
        ordinal: usize,
    ) -> Result<(Vec<BudgetSlot>, bool), super::BoundReason> {
        self.reserve_count_under(count, &super::guard::RuntimeGuard::True, ordinal)
    }

    fn reserve_count_under(
        &self,
        count: &BranchCounts,
        active: &super::guard::RuntimeGuard,
        ordinal: usize,
    ) -> Result<(Vec<BudgetSlot>, bool), super::BoundReason> {
        if count.is_empty() || active.is_impossible() || count.domain.is_impossible() {
            return Ok((Vec::new(), false));
        }
        let ambient_slot = || {
            vec![BudgetSlot {
                condition: RuntimeCondition {
                    arena: std::rc::Rc::clone(&self.heap.arena),
                    // Unrestricted records need the frozen ambient path, not a counter snapshot.
                    admitted: super::guard::RuntimeGuard::True,
                    ambient: self.active.clone(),
                    validity: self.instance_validity(),
                    admission: Admission::All,
                },
                ordinal,
            }]
        };
        // Storage ordinals preserve event order; only admission consumes the branch-local budget.
        if count.definitely_below(OUTPUT_EVENT_LIMIT) {
            return Ok((ambient_slot(), false));
        }
        let effective_domain = if count.domain == super::guard::RuntimeGuard::True {
            active.clone()
        } else if *active == super::guard::RuntimeGuard::True || count.domain == *active {
            count.domain.clone()
        } else {
            let domain = CountThreshold::default()
                .select(
                    active,
                    &count.domain,
                    &super::guard::RuntimeGuard::False,
                    &self.heap.arena,
                )
                .unwrap_or_else(|_| count.domain.clone());
            if domain.is_impossible() {
                return Ok((Vec::new(), false));
            }
            domain
        };
        let mut query = CountThreshold::default();
        let expression = match &*count.state.borrow() {
            CountState::Exact(expression) => std::rc::Rc::clone(expression),
            CountState::Empty => return Ok((Vec::new(), false)),
            CountState::Exhausted => return Err(super::BoundReason::BudgetNodes),
        };
        let admission = query
            .below(&expression, OUTPUT_EVENT_LIMIT, &self.heap.arena)
            .inspect_err(|_| count.exhaust())?;
        if admission == super::guard::RuntimeGuard::True {
            return Ok((ambient_slot(), false));
        }
        if admission.is_impossible() {
            return Ok((Vec::new(), true));
        }
        let (admitted, rejected) = match query.select(
            &admission,
            &effective_domain,
            &super::guard::RuntimeGuard::False,
            &self.heap.arena,
        ) {
            Ok(admitted) => {
                let rejected = admitted != effective_domain;
                (admitted, rejected)
            }
            Err(_) if effective_domain != count.domain => {
                // Tightening against a huge ambient guard must not exhaust a live count; fall back
                // to the count's sound superset domain just as `restrict_in_place` did.
                let mut fallback = CountThreshold::default();
                let admitted = fallback
                    .select(
                        &admission,
                        &count.domain,
                        &super::guard::RuntimeGuard::False,
                        &self.heap.arena,
                    )
                    .inspect_err(|_| count.exhaust())?;
                let rejected = admitted != count.domain;
                (admitted, rejected)
            }
            Err(reason) => {
                count.exhaust();
                return Err(reason);
            }
        };
        if admitted.is_impossible() {
            return Ok((Vec::new(), rejected));
        }
        // The active domain already carries this guard when every live branch has room.
        if !rejected {
            return Ok((ambient_slot(), false));
        }
        Ok((
            vec![BudgetSlot {
                condition: RuntimeCondition {
                    arena: std::rc::Rc::clone(&self.heap.arena),
                    admitted,
                    ambient: self.active.clone(),
                    validity: self.instance_validity(),
                    admission: Admission::Restricted(admission),
                },
                ordinal,
            }],
            rejected,
        ))
    }
    fn reserve_observation(&mut self) -> Vec<BudgetSlot> {
        if self.observation_count.is_exhausted() {
            self.output_widened = true;
            return Vec::new();
        }
        let active = self.heap.arena.path_guard(&self.active);
        if active.is_impossible() || self.observation_count.is_empty() {
            return Vec::new();
        }
        if self.observation_count.definitely_below(OUTPUT_EVENT_LIMIT) {
            let slot = BudgetSlot {
                condition: RuntimeCondition {
                    arena: std::rc::Rc::clone(&self.heap.arena),
                    admitted: super::guard::RuntimeGuard::True,
                    ambient: self.active.clone(),
                    validity: self.instance_validity(),
                    admission: Admission::All,
                },
                ordinal: self.sites.len() + self.text_sites.len(),
            };
            self.observation_count.increment();
            return vec![slot];
        }
        if self.observation_count.domain == super::guard::RuntimeGuard::True
            && self
                .observation_count
                .definitely_at_least(OUTPUT_EVENT_LIMIT + 1)
        {
            self.output_widened = true;
            return Vec::new();
        }
        let Ok((slots, rejected)) = self.reserve_count_under(
            &self.observation_count,
            &active,
            self.sites.len() + self.text_sites.len(),
        ) else {
            self.observation_count.exhaust();
            self.output_widened = true;
            return Vec::new();
        };
        self.output_widened |= rejected;
        self.observation_count.increment();
        slots
    }
    pub(super) fn invocations_complete(&self) -> bool {
        self.invocation_records_complete
            && !self.invocation_count.is_exhausted()
            && !self
                .invocation_count
                .overflow_under(&self.heap.arena.path_guard(&self.active), &self.heap.arena)
    }

    pub(super) fn reserve_invocation(&mut self) -> Vec<BudgetSlot> {
        if self.invocation_count.is_exhausted() {
            self.invocation_records_complete = false;
            return Vec::new();
        }
        let active = self.heap.arena.path_guard(&self.active);
        if active.is_impossible() || self.invocation_count.is_empty() {
            return Vec::new();
        }
        if self.invocation_count.definitely_below(OUTPUT_EVENT_LIMIT) {
            let slot = BudgetSlot {
                condition: RuntimeCondition {
                    arena: std::rc::Rc::clone(&self.heap.arena),
                    admitted: super::guard::RuntimeGuard::True,
                    ambient: self.active.clone(),
                    validity: self.instance_validity(),
                    admission: Admission::All,
                },
                ordinal: self.invocations.len(),
            };
            self.invocation_count.increment();
            return vec![slot];
        }
        if self.invocation_count.domain == super::guard::RuntimeGuard::True
            && self
                .invocation_count
                .definitely_at_least(OUTPUT_EVENT_LIMIT + 1)
        {
            return Vec::new();
        }
        let Ok((slots, _)) =
            self.reserve_count_under(&self.invocation_count, &active, self.invocations.len())
        else {
            self.invocation_count.exhaust();
            self.invocation_records_complete = false;
            return Vec::new();
        };
        self.invocation_count.increment();
        slots
    }
    /// Records the transformed uses in a completed first pass, including its terminal exits.
    /// These frozen uses can inform authoring policy before the file has a placement.
    pub(super) fn retain_rendered_uses_since(&mut self, entry: &Self) {
        for site in self
            .sites
            .since(&entry.sites)
            .filter(|site| site.rendered && site.value.value.identity().is_none())
        {
            let condition = site.condition();
            for path in site.value.inputs() {
                if path.segments().next().is_some() {
                    self.reads.insert(super::RuntimeRead {
                        coverage: super::ReadCoverage::SerializedInfluence,
                        path,
                        condition: condition.clone(),
                        validity: site.validity().cloned(),
                    });
                }
            }
        }
    }

    /// Retains each pass's frozen observations under its original reach and validity.
    /// Destination placement remains provisional until the complete file is certified.
    pub(super) fn retain_loop_facts(&mut self, pass: &Self) {
        self.sites = self.sites.union_by_hashed(
            &pass.sites,
            ExecutedSite::same_site,
            ExecutedSite::history_fingerprint,
        );
        self.text_sites = self.text_sites.union_by_hashed(
            &pass.text_sites,
            PartialEq::eq,
            ExecutedText::history_fingerprint,
        );
        self.consumptions = self.consumptions.union_by_hashed(
            &pass.consumptions,
            PartialEq::eq,
            Consumption::history_fingerprint,
        );
        self.reads = self.reads.union(&pass.reads);
    }

    pub(super) fn merge_observations(
        &mut self,
        decision: &std::rc::Rc<super::FrozenTest>,
        yes: &Self,
        no: &Self,
    ) {
        self.output = TextBuffer::join(
            std::rc::Rc::clone(decision),
            &yes.output,
            &no.output,
            &self.heap.arena,
        );
        self.output.set_ambient(&self.active, &self.heap.arena);
        self.output_widened = yes.output_widened || no.output_widened;
        self.observation_count = BranchCounts::selected(
            decision,
            &yes.observation_count,
            &no.observation_count,
            &self.heap.arena,
        );
        self.invocation_count = BranchCounts::selected(
            decision,
            &yes.invocation_count,
            &no.invocation_count,
            &self.heap.arena,
        );
        self.sites = yes.sites.union_by_hashed(
            &no.sites,
            ExecutedSite::same_site,
            ExecutedSite::history_fingerprint,
        );
        self.text_sites = yes.text_sites.union_by_hashed(
            &no.text_sites,
            PartialEq::eq,
            ExecutedText::history_fingerprint,
        );
        self.invocations = yes.invocations.union_by_hashed(
            &no.invocations,
            PartialEq::eq,
            super::ExecutedInvocationRecord::history_fingerprint,
        );
        self.invocation_records_complete =
            yes.invocation_records_complete && no.invocation_records_complete;
    }

    #[tracing::instrument(
        skip_all,
        level = "debug",
        target = "helm_schema_ir::value::output_work"
    )]
    pub(super) fn emit_bytes(
        &mut self,
        span: helm_schema_syntax::Span,
        source_path: Option<&str>,
        bytes: &str,
    ) {
        if bytes.is_empty() {
            return;
        }
        let mut slots = self.reserve_observation();
        if self.validity.has_instance_scopes() {
            let validity = if self.active.is_empty() {
                self.instance_validity()
            } else {
                self.validity_reading(&self.path_predicate(), BTreeSet::new)
            };
            for slot in &mut slots {
                slot.condition.validity.clone_from(&validity);
            }
        }
        self.output.push(OutputNode {
            occurrences: slots
                .iter()
                .map(|slot| ObservationId {
                    program: self.program,
                    ordinal: slot.ordinal,
                    span,
                })
                .collect(),
            part: TextPart::Bytes(bytes.to_owned()),
        });
        if !self.output_widened
            && self
                .output
                .is_widened_under(&self.heap.arena.path_guard(&self.active), &self.heap.arena)
        {
            self.output_widened = true;
        }
        for slot in slots {
            self.text_sites.push(ExecutedText {
                program: self.program,
                rendered_unchanged: true,
                coverage_exact: self.active.exported_coverage_exact(),
                ordinal: slot.ordinal,
                bytes: bytes.to_owned(),
                span,
                source_path: source_path.map(str::to_owned),
                helper: self.calls.last().and_then(|call| call.provenance.clone()),
                condition: slot.condition,
            });
        }
    }
    #[tracing::instrument(
        skip_all,
        level = "debug",
        target = "helm_schema_ir::value::output_work"
    )]
    pub(super) fn observe(
        &mut self,
        span: helm_schema_syntax::Span,
        source_path: Option<&str>,
        value: &Value,
        rendered: bool,
    ) {
        if rendered {
            self.record_container_read(value);
        }
        let value = self.heap.freeze(&self.consumed_contents(value));
        let mut slots = self.reserve_observation();
        if self.validity.has_instance_scopes() {
            // Only effects in the instances the site reads can change what it renders.
            let validity = self.validity_reading_frozen(&self.path_predicate(), &value);
            for slot in &mut slots {
                slot.condition.validity.clone_from(&validity);
            }
        }
        if rendered {
            self.output.push(OutputNode {
                occurrences: slots
                    .iter()
                    .map(|slot| ObservationId {
                        program: self.program,
                        ordinal: slot.ordinal,
                        span,
                    })
                    .collect(),
                part: TextPart::Frozen(value.clone()),
            });
        }
        if !self.output_widened
            && self
                .output
                .is_widened_under(&self.heap.arena.path_guard(&self.active), &self.heap.arena)
        {
            self.output_widened = true;
        }
        for slot in slots {
            self.sites.push(ExecutedSite {
                program: self.program,
                rendered_unchanged: true,
                coverage_exact: self.active.exported_coverage_exact(),
                ordinal: slot.ordinal,
                span,
                source_path: source_path.map(str::to_owned),
                helper: self.calls.last().and_then(|call| call.provenance.clone()),
                condition: slot.condition,
                value: value.clone(),
                consumption_binder: self.body_loops(),
                plain_scalar_placement: helm_schema_core::PlainScalarPlacement::Unknown,
                rendered,
            });
        }
    }
}
#[tracing::instrument(
    skip_all,
    level = "debug",
    target = "helm_schema_ir::value::document_sealing"
)]
fn capture_map_argument(
    read: &super::RuntimeRead,
    allows_nil: bool,
    facts: &mut crate::observed_facts::ObservedFacts,
    failures: &mut Vec<FailureProof>,
) -> bool {
    failures.push(FailureProof {
        condition: map_argument_failure(&read.path, allows_nil, read.condition.clone()),
        validity: read.validity.clone(),
    });
    let condition = super::validity::conjoin(read.condition.clone(), read.validity.as_ref());
    let mut ranged = crate::range_modes::RangeModes::default();
    if read
        .path
        .segments()
        .any(helm_schema_core::Segment::is_each_member)
    {
        if allows_nil || read.path.item_parent().is_some() {
            return false;
        }
        let collection = helm_schema_core::ValuesPath::from_segments(
            read.path
                .segments()
                .take_while(|segment| !segment.is_each_member())
                .cloned(),
        );
        ranged.mark_member_identity(&collection);
        let mut parent = read.path.parent();
        for _ in 0..super::MAX_SCALAR_DISPATCH_STATES {
            let Some(path) = parent.filter(|path| {
                path.segments()
                    .any(helm_schema_core::Segment::is_each_member)
            }) else {
                break;
            };
            facts.captures.insert(crate::observed_facts::FailCapture {
                conjunction: helm_schema_core::Conjunction::new([condition.clone()]),
                ranged: ranged.clone(),
                kind: crate::observed_facts::CaptureKind::ValueType {
                    path: path.clone(),
                    schema_type: "object".to_owned(),
                    null_aborts: true,
                },
            });
            facts.captures.insert(crate::observed_facts::FailCapture {
                conjunction: helm_schema_core::Conjunction::new([condition.clone()]),
                ranged: ranged.clone(),
                kind: crate::observed_facts::CaptureKind::AbsenceAborts { path: path.clone() },
            });
            parent = path.parent();
        }
    }
    let type_condition = super::query::without_ancestor_nil(&condition, &read.path)
        .unwrap_or_else(|| condition.clone());
    facts.captures.insert(crate::observed_facts::FailCapture {
        conjunction: helm_schema_core::Conjunction::new([type_condition]),
        ranged: ranged.clone(),
        kind: crate::observed_facts::CaptureKind::ValueType {
            path: read.path.clone(),
            schema_type: "object".to_owned(),
            null_aborts: !allows_nil,
        },
    });
    if !allows_nil {
        facts.captures.insert(crate::observed_facts::FailCapture {
            conjunction: helm_schema_core::Conjunction::new([condition]),
            ranged,
            kind: crate::observed_facts::CaptureKind::AbsenceAborts {
                path: read.path.clone(),
            },
        });
    }
    true
}

fn map_argument_failure(
    path: &helm_schema_core::ValuesPath,
    allows_nil: bool,
    condition: Predicate,
) -> Predicate {
    let invalid = Predicate::from(helm_schema_core::Guard::TypeIs {
        path: path.clone(),
        schema_type: "object".to_owned(),
    })
    .negated();
    Predicate::all(vec![
        condition,
        invalid,
        if allows_nil {
            super::kinds::input_nil_predicate(path).negated()
        } else {
            Predicate::True
        },
    ])
}

#[derive(Debug)]
pub(super) struct FailureProof {
    pub(super) condition: Predicate,
    pub(super) validity: Option<Validity>,
}

/// The consumptions the exits recorded, each once.
fn distinct_consumptions(exits: &[Exit]) -> Vec<&Consumption> {
    Consumption::distinct(super::history::History::shared_items(
        exits.iter().map(|exit| &exit.state.consumptions),
    ))
}

/// A raw host demand can already own the failure even when its individual occurrences reach
/// through opaque choices. Join those occurrences before projecting their input condition.
fn covered_opaque_host_failures(arena: &super::Arena, exits: &[Exit]) -> Vec<FailureProof> {
    use super::guard::RuntimeGuard;

    let mut grouped = BTreeMap::new();
    for (path, allows_nil, guard, validity) in distinct_consumptions(exits)
        .into_iter()
        .filter_map(Consumption::opaque_document_member_host)
    {
        let joined = grouped
            .entry((path, allows_nil, validity))
            .or_insert(RuntimeGuard::False);
        *joined = arena.union_runtime_guards(joined, guard);
    }
    grouped
        .into_iter()
        .filter(|(_, guard)| guard.is_input_exact() && !guard.is_impossible())
        .filter_map(|((path, allows_nil, validity), guard)| {
            let test = arena.budget_test(guard);
            if test.coverage != super::Coverage::Exact || test.when_true.contains_approximation() {
                return None;
            }
            Some(FailureProof {
                condition: map_argument_failure(path, allows_nil, test.when_true.clone()),
                validity: validity.cloned(),
            })
        })
        .collect()
}

#[tracing::instrument(
    skip_all,
    level = "debug",
    target = "helm_schema_ir::value::document_sealing"
)]
fn capture_member_host(
    read: &super::RuntimeRead,
    allows_nil: bool,
    facts: &mut crate::observed_facts::ObservedFacts,
) {
    let mut ranged = crate::range_modes::RangeModes::default();
    if let Some(parent) = read.path.item_parent() {
        ranged.mark_member_identity(&parent);
    }
    let invalid_host = Predicate::from(helm_schema_core::Guard::TypeIs {
        path: read.path.clone(),
        schema_type: "object".to_owned(),
    })
    .negated();
    facts.captures.insert(crate::observed_facts::FailCapture {
        conjunction: helm_schema_core::Conjunction::new([
            super::validity::conjoin(read.condition.clone(), read.validity.as_ref()),
            invalid_host,
        ]),
        ranged,
        kind: crate::observed_facts::CaptureKind::MemberAccess {
            path: read.path.clone(),
            handled_kinds: if allows_nil {
                BTreeSet::from(["null".to_owned()])
            } else {
                BTreeSet::new()
            },
        },
    });
}

#[tracing::instrument(
    skip_all,
    level = "debug",
    target = "helm_schema_ir::value::document_sealing"
)]
/// The conditions under which `exit` installed each root merge fallback.
fn installed_root_fallbacks(
    exit: &Exit,
) -> BTreeMap<&helm_schema_core::ValuesPath, Vec<Predicate>> {
    let mut conditions = BTreeMap::<_, Vec<_>>::new();
    for read in exit
        .state
        .reads
        .recorded(super::ReadCoverage::RootMergeFallback)
    {
        conditions
            .entry(&read.path)
            .or_default()
            .push(super::validity::conjoin(
                read.condition.clone(),
                read.validity.as_ref(),
            ));
    }
    conditions
}

fn always_installed_root_fallbacks(exits: &[Exit]) -> BTreeSet<helm_schema_core::ValuesPath> {
    let sources = exits
        .iter()
        .flat_map(|exit| installed_root_fallbacks(exit).into_keys().cloned())
        .collect::<BTreeSet<_>>();
    if sources.is_empty() {
        return BTreeSet::new();
    }
    let normal = exits
        .iter()
        .filter(|exit| matches!(exit.flow, Flow::Normal(_)))
        .map(|exit| (exit, installed_root_fallbacks(exit)))
        .collect::<Vec<_>>();
    if normal.is_empty() {
        return BTreeSet::new();
    }
    sources
        .into_iter()
        .filter(|path| {
            normal.iter().all(|(exit, installed)| {
                let reached = exit.state.fact_predicate_for(path);
                let installed = Predicate::Or(installed.get(path).cloned().unwrap_or_default());
                exit.state
                    .heap
                    .arena
                    .predicate_memo
                    .exactly_implies(&reached, &installed)
            })
        })
        .collect()
}

impl DocumentExecution {
    #[tracing::instrument(
        skip_all,
        level = "debug",
        target = "helm_schema_ir::value::document_sealing"
    )]
    pub(super) fn new(mut exits: Vec<Exit>, output: super::FileOutput) -> Self {
        let placement = super::yaml::FilePlacement::seal(&exits, output);
        placement.certify_sites(&mut exits);
        let site_index = super::site_index::SiteIndex::new(&exits);
        let exits = super::session::finish_file(exits);
        let root_programs = exits.iter().map(|exit| exit.state.program).collect();
        let mut execution = Self {
            exits,
            root_programs,
            site_index,
            observed_facts: crate::observed_facts::ObservedFacts::default(),
            placement,
        };
        execution.observed_facts.consumptions = Consumption::freeze_histories(
            execution.exits.iter().map(|exit| &exit.state.consumptions),
        );
        let mut observed_type_failures = execution.capture_read_facts();
        if !execution.placement.failures.is_empty()
            && let Some(exit) = execution.exits.first()
        {
            let arena = &exit.state.heap.arena;
            observed_type_failures.extend(covered_opaque_host_failures(arena, &execution.exits));
            for FailureProof {
                condition,
                validity,
            } in &execution.placement.failures
            {
                let covered = observed_type_failures
                    .iter()
                    .filter(|failure| {
                        arena.validity_implies(validity.as_ref(), failure.validity.as_ref())
                    })
                    .map(|failure| failure.condition.clone())
                    .collect();
                let residual = arena.predicate_memo.normalize(Predicate::all(vec![
                    condition.clone(),
                    Predicate::Or(covered).negated(),
                ]));
                if residual == Predicate::False {
                    continue;
                }
                let validity = validity
                    .iter()
                    .cloned()
                    .map(|head| Predicate::from(Guard::Validity(head)));
                execution
                    .observed_facts
                    .captures
                    .insert(crate::observed_facts::FailCapture {
                        conjunction: helm_schema_core::Conjunction::new(
                            std::iter::once(residual).chain(validity),
                        ),
                        ranged: crate::range_modes::RangeModes::default(),
                        kind: crate::observed_facts::CaptureKind::Fail,
                    });
            }
        }
        execution
    }
    #[tracing::instrument(
        skip_all,
        level = "debug",
        target = "helm_schema_ir::value::document_sealing"
    )]
    fn capture_read_facts(&mut self) -> Vec<FailureProof> {
        let mut observed_type_failures = Vec::new();
        let mut map_arguments: BTreeMap<_, Vec<_>> = BTreeMap::new();
        let mut captured_member_hosts = AHashSet::new();
        let always_installed_sources = always_installed_root_fallbacks(&self.exits);
        let captures = [
            super::ReadCoverage::RootMergeFallback,
            super::ReadCoverage::OpaqueValuesRoot,
            super::ReadCoverage::MemberHost { allows_nil: false },
            super::ReadCoverage::MemberHost { allows_nil: true },
            super::ReadCoverage::MapArgument { allows_nil: false },
            super::ReadCoverage::MapArgument { allows_nil: true },
        ];
        let reads = super::read_set::ReadSet::collect_recorded_coverages(
            self.exits.iter().map(|exit| &exit.state.reads),
            &captures,
        );
        for read in reads.iter().map(std::rc::Rc::as_ref) {
            if read.coverage == super::ReadCoverage::OpaqueValuesRoot {
                self.observed_facts
                    .opaque_values_root_paths
                    .insert(read.path.clone());
                continue;
            }
            if read.coverage == super::ReadCoverage::RootMergeFallback {
                let source = crate::ValuesDefaultSource {
                    target_path: helm_schema_core::ValuesPath::default(),
                    source_path: read.path.clone(),
                };
                if always_installed_sources.contains(&read.path)
                    || (read.condition == Predicate::True && read.validity.is_none())
                {
                    self.observed_facts.values_default_sources.insert(source);
                } else if !read.condition.contains_approximation() {
                    let condition =
                        helm_schema_core::GuardDnf::from_conjunction([read.condition.clone()]);
                    for guards in condition.guard_conjunctions() {
                        self.observed_facts.activated_values_default_sources.insert(
                            crate::observed_facts::ActivatedValuesDefaultSource {
                                guards,
                                validity: read.validity.clone(),
                                source: source.clone(),
                            },
                        );
                    }
                }
                continue;
            }
            let allows_nil = match read.coverage {
                super::ReadCoverage::MemberHost { allows_nil } => allows_nil,
                super::ReadCoverage::MapArgument { allows_nil } => {
                    map_arguments
                        .entry((read.path.clone(), allows_nil, read.validity.clone()))
                        .or_default()
                        .push(read.condition.clone());
                    continue;
                }
                super::ReadCoverage::ExactPath
                | super::ReadCoverage::UnknownRegion
                | super::ReadCoverage::DefaultFallback
                | super::ReadCoverage::RootMergeFallback
                | super::ReadCoverage::OpaqueValuesRoot
                | super::ReadCoverage::SerializedInfluence => continue,
            };
            // Repeated immutable reads insert the same capture; keep its first representative.
            if captured_member_hosts.insert(std::ptr::from_ref(read)) {
                capture_member_host(read, allows_nil, &mut self.observed_facts);
            }
        }
        let memo = self
            .exits
            .first()
            .map(|exit| &exit.state.heap.arena.predicate_memo);
        for ((path, allows_nil, validity), conditions) in map_arguments {
            let condition = match memo {
                Some(memo) => memo.normalize(Predicate::Or(conditions)),
                None => Predicate::Or(conditions).normalize_boolean(),
            };
            let read = super::RuntimeRead {
                path,
                condition,
                validity,
                coverage: super::ReadCoverage::MapArgument { allows_nil },
            };
            if !capture_map_argument(
                &read,
                allows_nil,
                &mut self.observed_facts,
                &mut observed_type_failures,
            ) {
                capture_member_host(&read, allows_nil, &mut self.observed_facts);
            }
        }
        observed_type_failures
    }

    #[cfg(test)]
    pub(crate) fn unknown_read_regions(
        &self,
    ) -> impl Iterator<Item = &helm_schema_core::ValuesPath> {
        self.exits
            .iter()
            .flat_map(|exit| &exit.state.reads)
            .filter(|read| read.coverage == super::ReadCoverage::UnknownRegion)
            .map(|read| &read.path)
    }
    #[cfg(test)]
    pub(crate) fn reads(&self) -> Vec<crate::fragment_eval::ValueRead> {
        Self::lower_reads(self.exits.iter().flat_map(|exit| exit.state.reads.iter())).collect()
    }

    fn lower_reads<'a>(
        reads: impl Iterator<Item = &'a super::RuntimeRead>,
    ) -> impl Iterator<Item = crate::fragment_eval::ValueRead> {
        // Persistent sets keep each immutable read and its predicate DAG alive for this call.
        // Identity preserves the sharing that participates in bounded normalization.
        let mut seen = AHashSet::new();
        let mut conditions = AHashMap::new();
        reads.filter_map(move |read| {
            let kind = match read.coverage {
                super::ReadCoverage::ExactPath => crate::ValueKind::WidenedDependency,
                super::ReadCoverage::UnknownRegion => crate::ValueKind::WidenedRegion,
                super::ReadCoverage::DefaultFallback => crate::ValueKind::Scalar,
                super::ReadCoverage::SerializedInfluence => crate::ValueKind::Serialized,
                super::ReadCoverage::MemberHost { .. }
                | super::ReadCoverage::MapArgument { .. }
                | super::ReadCoverage::RootMergeFallback
                | super::ReadCoverage::OpaqueValuesRoot => {
                    return None;
                }
            };
            let condition = if read.coverage == super::ReadCoverage::DefaultFallback {
                // Each fallback conversion retains its freshly allocated Default atom.
                helm_schema_core::GuardDnf::from_conjunction([
                    read.condition.clone(),
                    Predicate::from(helm_schema_core::Guard::Default {
                        path: read.path.clone(),
                    }),
                ])
            } else {
                if !seen.insert(std::ptr::from_ref(read)) {
                    return None;
                }
                conditions
                    .entry(read.condition.node_id())
                    .or_insert_with(|| {
                        helm_schema_core::GuardDnf::from_conjunction([read.condition.clone()])
                    })
                    .clone()
            };
            Some(crate::fragment_eval::ValueRead {
                values_path: read.path.clone(),
                kind,
                condition,
                validity: read.validity.clone(),
                resource: None,
                provenance: Vec::new(),
                dependency: true,
            })
        })
    }

    fn projected_dependencies(&self) -> BTreeSet<crate::fragment_eval::ValueRead> {
        use super::{ReadCoverage, read_set::ReadSet};

        let sets = || self.exits.iter().map(|exit| &exit.state.reads);
        let mut regions = ReadSet::regions(sets(), |_| true);
        let mut distinct = std::mem::take(&mut regions.distinct_guard_nodes);
        let mut guard_nodes = AHashMap::new();
        // Equal predicates can carry different DAGs and charge different proof work.
        // Keep the per-exit representative wherever their sharing differs.
        for guard in regions.conditions() {
            if *guard_nodes.entry(guard).or_insert_with(|| guard.node_id()) != guard.node_id() {
                distinct.insert(guard);
            }
        }
        let unknown_regions =
            ReadSet::collect_recorded_coverages(sets(), &[ReadCoverage::UnknownRegion]);
        for read in unknown_regions.iter().map(std::rc::Rc::as_ref) {
            if read.validity.is_none()
                && guard_nodes
                    .get(&read.condition)
                    .is_some_and(|node| *node != read.condition.node_id())
            {
                distinct.insert(&read.condition);
            }
        }
        let mut reads = BTreeSet::new();
        if distinct.is_empty() {
            let recorded = ReadSet::collect_recorded_all(sets());
            reads.extend(Self::lower_reads(recorded.iter().map(std::rc::Rc::as_ref)));
        } else {
            let witnesses = ReadSet::collect_projection_witnesses(sets(), |condition| {
                distinct.contains(condition)
            });
            reads.extend(Self::lower_reads(witnesses.iter().map(std::rc::Rc::as_ref)));
        }
        regions.retain(|condition| !distinct.contains(condition));
        let mut conditions = AHashMap::new();
        regions.visit(|guard, paths| {
            let condition = conditions
                .entry(guard.node_id())
                .or_insert_with(|| helm_schema_core::GuardDnf::from_conjunction([guard.clone()]));
            reads.extend(paths.iter().cloned().map(|values_path| {
                crate::fragment_eval::ValueRead {
                    values_path,
                    kind: crate::ValueKind::WidenedRegion,
                    condition: condition.clone(),
                    validity: None,
                    resource: None,
                    provenance: Vec::new(),
                    dependency: true,
                }
            }));
        });
        reads
    }

    #[tracing::instrument(
        skip_all,
        level = "debug",
        target = "helm_schema_ir::value::projection_reads"
    )]
    pub(crate) fn projection_reads(&self) -> Vec<crate::fragment_eval::ValueRead> {
        let mut reads = self.projected_dependencies();
        let mut seen = AHashSet::new();
        for site in self
            .sites()
            .filter(|site| site.rendered && seen.insert(std::ptr::from_ref(*site)))
        {
            let condition = std::cell::LazyCell::new(|| {
                helm_schema_core::GuardDnf::from_conjunction([site.condition()])
            });
            for values_path in site.value.inputs() {
                if values_path.segments().next().is_none() {
                    continue;
                }
                reads.insert(crate::fragment_eval::ValueRead {
                    values_path,
                    kind: crate::ValueKind::Serialized,
                    condition: (*condition).clone(),
                    validity: site.validity().cloned(),
                    resource: None,
                    provenance: Vec::new(),
                    dependency: true,
                });
            }
        }
        reads.into_iter().collect()
    }
    pub(crate) fn observed_facts(&self) -> &crate::observed_facts::ObservedFacts {
        &self.observed_facts
    }
    pub(crate) fn observations(
        &self,
        id: super::ObservationId,
    ) -> impl Iterator<Item = super::site_index::Observation<'_>> {
        self.site_index.observations(&self.exits, id)
    }

    pub(crate) fn is_root_observation(&self, id: super::ObservationId) -> bool {
        self.root_programs.contains(&id.program)
    }

    pub(crate) fn placed_documents(&self) -> impl Iterator<Item = super::yaml::PlacedDocument<'_>> {
        self.placement.documents(&self.root_programs)
    }

    pub(crate) fn literal_conditions(&self) -> impl Iterator<Item = Predicate> {
        self.exits
            .iter()
            .filter(|exit| matches!(exit.flow, Flow::Normal(_)))
            .flat_map(|exit| exit.state.text_sites.iter())
            .filter(|site| self.root_programs.contains(&site.program))
            .map(super::ExecutedText::condition)
    }

    pub(crate) fn sites(&self) -> impl Iterator<Item = &ExecutedSite> {
        self.exits
            .iter()
            .filter(|exit| matches!(exit.flow, Flow::Normal(_)))
            .flat_map(|exit| exit.state.sites.iter())
            .filter(|site| self.root_programs.contains(&site.program))
    }
    #[cfg(test)]
    pub(crate) fn abort_predicate(&self) -> Predicate {
        self.placement.abort_predicate()
    }
}
/// Whether an exit's exported branch guard fails to prove that every matching document aborts.
///
/// Survival links only record earlier checks whose failing arm already aborted, so partial
/// coverage on a survival link does not let a matching document continue past an abort.
pub(super) fn flow_may_continue(flow: &Flow, active: &super::path::Path) -> bool {
    !matches!(flow, Flow::Abort(_)) || !active.exported_coverage_exact()
}

impl FrozenValue {
    pub(crate) fn range_key(&self) -> Option<(Predicate, &helm_schema_core::ValuesPath)> {
        fn key(value: &Value) -> Option<&helm_schema_core::ValuesPath> {
            if let ValueNode::Leaf(Leaf {
                datum:
                    Datum::Scalar {
                        go_type: _,
                        content: Some(ScalarContent::RangeKey(path)),
                    },
                origin: _,
            }) = value.node.as_ref()
            {
                Some(path)
            } else {
                None
            }
        }
        if let ValueNode::Select {
            decision,
            yes: _,
            no,
        } = self.value.node.as_ref()
        {
            let [_, map] = decision.certified_guards()?;
            Some((map.clone(), key(no)?))
        } else {
            Some((Predicate::True, key(&self.value)?))
        }
    }

    pub(crate) fn exact_text(&self) -> Option<String> {
        match self.value.node.as_ref() {
            ValueNode::Leaf(Leaf {
                datum: Datum::Text(text),
                origin: _,
            }) => return text.exact_text(),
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
            }) => {}
            ValueNode::Select {
                decision: _,
                yes,
                no,
            } => {
                let text = printed_literal(yes.constant()?)?;
                return (text == printed_literal(no.constant()?)?).then_some(text);
            }
        }
        printed_literal(self.literal()?)
    }
    pub(super) fn json_with(&self, query: &mut JsonQuery<'_>) -> Option<serde_json::Value> {
        json(&self.value, &self.heap, &mut BTreeSet::new(), 0, query)
    }
}
type JsonLeaf<'a> = dyn Fn(
        &Value,
        &super::HeapVersion,
        &mut usize,
    ) -> Result<serde_json::Value, super::text::Unresolved>
    + 'a;

pub(super) struct JsonQuery<'a> {
    pub(super) preserve_nil_collections: bool,
    pub(super) remaining: Option<&'a mut usize>,
    pub(super) outcome: &'a dyn Fn(&super::FrozenTest) -> Option<bool>,
    pub(super) choice: Option<std::rc::Rc<super::FrozenTest>>,
    pub(super) leaf: Option<&'a JsonLeaf<'a>>,
}

fn printed_literal(value: &GuardValue) -> Option<String> {
    match value {
        GuardValue::String(text) => Some(text.clone()),
        GuardValue::Float(text) => {
            let integer = text.parse::<i64>().ok()?;
            super::text::decimal_spelling_is_invariant(integer).then(|| integer.to_string())
        }
        GuardValue::Null => Some("<no value>".to_owned()),
        GuardValue::Int(_) | GuardValue::Bool(_) => Some(value.to_string()),
    }
}

impl JsonQuery<'_> {
    fn taken(&mut self, decision: &std::rc::Rc<super::FrozenTest>) -> Option<bool> {
        let taken = decision
            .constant_outcome()
            .or_else(|| (self.outcome)(decision));
        if taken.is_none() {
            self.choice = Some(std::rc::Rc::clone(decision));
        }
        taken
    }

    fn unchanged_copy<'a>(
        &mut self,
        value: &Value,
        heap: &'a super::HeapVersion,
    ) -> Option<&'a FrozenValue> {
        self.leaf?;
        let remaining = self.remaining.as_mut()?;
        let ValueNode::Leaf(Leaf {
            datum:
                Datum::Map {
                    target: Some(id),
                    view: _,
                },
            origin: _,
        }) = value.node.as_ref()
        else {
            return None;
        };
        heap.unchanged_deep_copy_source(id, || {
            let Some(next) = remaining.checked_sub(1) else {
                return false;
            };
            **remaining = next;
            true
        })
    }
}

fn json_string_slice(
    slice: &super::StringSlice,
    heap: &super::HeapVersion,
    seen: &BTreeSet<super::ObjectId>,
    depth: usize,
    query: &mut JsonQuery<'_>,
) -> Option<serde_json::Value> {
    let storage = heap.object(&slice.backing)?;
    let super::ObjectVersion {
        data: ObjectData::Strings(slots),
        revision: _,
        multiplicity: _,
        strings: _,
    } = storage.as_ref()
    else {
        return None;
    };
    let slots = slots.get(slice.start..slice.start.checked_add(slice.length)?)?;
    Some(serde_json::Value::Array(
        slots
            .iter()
            .map(|value| json(value, heap, &mut seen.clone(), depth + 1, query))
            .collect::<Option<Vec<_>>>()?,
    ))
}

fn json_map(
    id: &super::ObjectId,
    heap: &super::HeapVersion,
    seen: &BTreeSet<super::ObjectId>,
    depth: usize,
    query: &mut JsonQuery<'_>,
) -> Option<serde_json::Value> {
    let storage = heap.object(id)?;
    let super::ObjectVersion {
        data:
            ObjectData::Map {
                fields,
                remainder: super::Remainder::Closed,
            },
        revision: _,
        multiplicity: _,
        strings: _,
    } = storage.as_ref()
    else {
        return None;
    };
    let mut result = serde_json::Map::new();
    for (key, field) in fields.iter() {
        if let Some(remaining) = query.remaining.as_mut()
            && key.len() > 64 * 1024
        {
            **remaining = 0;
            return None;
        }
        let mut field = field;
        let mut field_depth = depth;
        while let super::Field::Select { decision, yes, no } = field {
            field_depth += 1;
            if field_depth > 32 {
                return None;
            }
            if let Some(remaining) = &mut query.remaining {
                **remaining = remaining.checked_sub(1)?;
            }
            field = if query.taken(decision)? { yes } else { no };
        }
        match field {
            super::Field::Present(value) => {
                result.insert(
                    key.clone(),
                    json(value, heap, &mut seen.clone(), depth + 1, query)?,
                );
            }
            super::Field::Absent => {}
            super::Field::Unknown
            | super::Field::Select {
                decision: _,
                yes: _,
                no: _,
            } => return None,
        }
    }
    Some(serde_json::Value::Object(result))
}

fn json_sequence(
    sequence: &super::InterfaceSequence,
    heap: &super::HeapVersion,
    seen: &BTreeSet<super::ObjectId>,
    depth: usize,
    query: &mut JsonQuery<'_>,
) -> Option<serde_json::Value> {
    if sequence
        .storage
        .as_ref()
        .is_none_or(|storage| storage.is_nil())
    {
        return Some(if query.preserve_nil_collections {
            serde_json::Value::Array(Vec::new())
        } else {
            serde_json::Value::Null
        });
    }
    if sequence
        .storage
        .as_ref()
        .is_some_and(|storage| storage.is_bytes())
        && !query.preserve_nil_collections
    {
        use base64::Engine as _;
        let bytes = super::hosts::sequence_bytes(sequence)?;
        if let Some(remaining) = query.remaining.as_mut() {
            **remaining = remaining.checked_sub(bytes.len())?;
        }
        return Some(serde_json::Value::String(
            base64::engine::general_purpose::STANDARD.encode(bytes),
        ));
    }
    Some(serde_json::Value::Array(
        sequence
            .items()?
            .iter()
            .map(|value| json(value, heap, &mut seen.clone(), depth + 1, query))
            .collect::<Option<Vec<_>>>()?,
    ))
}

pub(super) fn json(
    value: &Value,
    heap: &super::HeapVersion,
    seen: &mut BTreeSet<super::ObjectId>,
    depth: usize,
    query: &mut JsonQuery<'_>,
) -> Option<serde_json::Value> {
    let mut value = value;
    loop {
        if let Some(remaining) = &mut query.remaining {
            **remaining = remaining.checked_sub(1)?;
        }
        if depth > 32 {
            return None;
        }
        let ValueNode::Select { decision, yes, no } = value.node.as_ref() else {
            break;
        };
        // Selecting a member does not add a JSON container level.
        value = if query.taken(decision)? { yes } else { no };
    }
    if let Some(literal) = value.constant() {
        if let (Some(remaining), GuardValue::String(text)) = (query.remaining.as_mut(), literal)
            && text.len() > 64 * 1024
        {
            **remaining = 0;
            return None;
        }
        if matches!(literal, GuardValue::Float(_)) {
            return None;
        }
        return serde_json::to_value(literal).ok();
    }
    if let Some(source) = query.unchanged_copy(value, heap) {
        return json(&source.value, &source.heap, seen, depth + 1, query);
    }
    if let Some(leaf) = query.leaf
        && let Some(remaining) = query.remaining.as_mut()
    {
        match leaf(value, heap, remaining) {
            Ok(json) => return Some(json),
            Err(super::text::Unresolved::Choice(decision)) => {
                query.choice = Some(decision);
                return None;
            }
            Err(super::text::Unresolved::Exhausted) => return None,
            Err(super::text::Unresolved::Unknown) => {}
        }
    }
    match value.node.as_ref() {
        ValueNode::Leaf(Leaf {
            datum: Datum::Strings(slice),
            origin: _,
        }) => json_string_slice(slice, heap, seen, depth, query),
        ValueNode::Leaf(Leaf {
            datum:
                Datum::Map {
                    target: Some(id),
                    view: _,
                },
            origin: _,
        }) if seen.insert(id.clone()) => json_map(id, heap, seen, depth, query),
        ValueNode::Leaf(Leaf {
            datum: Datum::Sequence(sequence),
            origin: _,
        }) => json_sequence(sequence, heap, seen, depth, query),
        ValueNode::Leaf(Leaf {
            datum: Datum::Map {
                target: None,
                view: _,
            },
            origin: _,
        }) => Some(if query.preserve_nil_collections {
            serde_json::Value::Object(serde_json::Map::new())
        } else {
            serde_json::Value::Null
        }),
        ValueNode::Leaf(Leaf {
            datum:
                Datum::Text(_)
                | Datum::Scalar {
                    go_type: _,
                    content: _,
                }
                | Datum::Map {
                    target: Some(_),
                    view: _,
                }
                | Datum::Slot {
                    backing: _,
                    index: _,
                }
                | Datum::Unknown(_),
            origin: _,
        })
        | ValueNode::Select {
            decision: _,
            yes: _,
            no: _,
        } => None,
    }
}

impl PartialEq for ExecutedText {
    fn eq(&self, other: &Self) -> bool {
        let Self {
            program,
            coverage_exact: _,
            rendered_unchanged,
            ordinal,
            bytes,
            span,
            source_path,
            helper,
            condition,
        } = self;
        let Self {
            program: other_program,
            coverage_exact: _,
            rendered_unchanged: other_unchanged,
            ordinal: other_ordinal,
            bytes: other_bytes,
            span: other_span,
            source_path: other_source,
            helper: other_helper,
            condition: other_condition,
        } = other;
        program == other_program
            && rendered_unchanged == other_unchanged
            && ordinal == other_ordinal
            && bytes == other_bytes
            && span == other_span
            && source_path == other_source
            && helper == other_helper
            && condition == other_condition
            && self.coverage_exact() == other.coverage_exact()
    }
}

impl super::ExecutedText {
    fn history_fingerprint(&self) -> u64 {
        let Self {
            program,
            coverage_exact: _,
            rendered_unchanged,
            ordinal,
            bytes,
            span,
            source_path,
            helper,
            condition: _,
        } = self;
        super::history::fingerprint(&(
            program,
            ordinal,
            span,
            source_path.as_deref(),
            helper,
            bytes.len(),
            rendered_unchanged,
        ))
    }

    pub(crate) fn coverage_exact(&self) -> bool {
        self.coverage_exact && self.condition.exact()
    }

    pub(crate) fn span(&self) -> helm_schema_syntax::Span {
        self.span
    }
    pub(crate) fn source_path(&self) -> Option<&str> {
        self.source_path.as_deref()
    }
    pub(crate) fn condition(&self) -> Predicate {
        self.condition.predicate()
    }
    #[cfg(test)]
    pub(crate) fn bytes(&self) -> &str {
        &self.bytes
    }
}

impl super::ExecutedInvocationRecord {
    fn history_fingerprint(&self) -> u64 {
        let Self {
            ordinal,
            invocation,
            program,
            site,
            function: _,
            values_fallback: _,
            condition: _,
        } = self;
        super::history::fingerprint(&(invocation, program, site, ordinal))
    }
}

#[cfg(test)]
#[path = "../tests/runtime_output_work.rs"]
mod output_work_tests;

#[cfg(test)]
#[path = "../tests/runtime_scalar_projection.rs"]
mod scalar_projection_tests;

#[cfg(test)]
#[path = "../tests/runtime_raw_format_inputs.rs"]
mod raw_format_input_tests;

#[cfg(test)]
#[path = "../tests/runtime_count_expression.rs"]
mod count_expression_tests;

#[cfg(test)]
#[path = "../tests/runtime_conditions.rs"]
mod condition_tests;
