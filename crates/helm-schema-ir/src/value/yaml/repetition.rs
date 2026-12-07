//! YAML boundaries before an unbounded range continuation.

use std::collections::BTreeMap;

use helm_schema_core::Predicate;
use helm_schema_syntax::{ScalarStyle, SkeletonSegment, Span, YamlNodeKind, YamlOwnership};

use super::super::quoted::{self, LexicalState};
use super::{DocumentLayout, LayoutBuilder, LayoutContext, ManifestChunks};
use crate::value::{RepeatedOutput, TextBuffer, TextPart, text_dag::TextParts};

fn include_prefix(common: &mut Option<String>, literal: String) {
    let Some(previous) = common else {
        *common = Some(literal);
        return;
    };
    let mut shared = previous
        .bytes()
        .zip(literal.bytes())
        .take_while(|(left, right)| left == right)
        .count();
    while !previous.is_char_boundary(shared) {
        shared -= 1;
    }
    previous.truncate(shared);
}

enum RepeatPrefix {
    Empty,
    /// An empty string means an iteration can emit before producing known bytes.
    Literal(String),
}

fn repeat_prefix(repeat: &RepeatedOutput, budget: &mut usize) -> Option<RepeatPrefix> {
    let RepeatedOutput {
        bodies,
        breaks,
        inputs: _,
    } = repeat;
    let mut common = None;
    for body in bodies.iter().chain(breaks) {
        first_emission(
            vec![(&body.parts).into_iter()],
            String::new(),
            &mut common,
            budget,
        )?;
        if common.as_deref() == Some("") {
            break;
        }
    }
    Some(common.map_or(RepeatPrefix::Empty, RepeatPrefix::Literal))
}

fn first_emission(
    mut pending: Vec<<&TextParts as IntoIterator>::IntoIter>,
    mut literal: String,
    common: &mut Option<String>,
    budget: &mut usize,
) -> Option<()> {
    while let Some(parts) = pending.last_mut() {
        let Some(part) = parts.next() else {
            pending.pop();
            continue;
        };
        *budget = budget.checked_sub(1)?;
        match part.content() {
            TextPart::Bytes(text) => {
                if literal.len().saturating_add(text.len()) > 64 * 1024 {
                    return None;
                }
                literal.push_str(text);
            }
            TextPart::Select {
                decision: _,
                yes,
                no,
            } => {
                let mut alternative = pending.clone();
                alternative.push((&yes.parts).into_iter());
                first_emission(alternative, literal.clone(), common, budget)?;
                if common.as_deref() == Some("") {
                    return Some(());
                }
                pending.push((&no.parts).into_iter());
            }
            TextPart::Repeat(repeat)
                if matches!(repeat_prefix(repeat, budget)?, RepeatPrefix::Empty) => {}
            TextPart::Frozen(value) if value.exact_text().is_some_and(|text| text.is_empty()) => {}
            TextPart::Frozen(_) | TextPart::Unknown(_) | TextPart::Repeat(_) => {
                include_prefix(common, literal);
                return Some(());
            }
        }
    }
    if !literal.is_empty() {
        include_prefix(common, literal);
    }
    Some(())
}

struct ClosedRepetition {
    /// Leading literal bytes of the new sequence item's plain scalar (e.g. `""` for `"- "` or
    /// `"--flag="` for `"- --flag="`) when the post-range suffix begins at a line break or EOF.
    item_scalar_prefix: Option<String>,
}

impl LayoutBuilder<'_> {
    pub(super) fn place_repetitions(
        &mut self,
        context: &mut LayoutContext,
    ) -> ahash::AHashMap<usize, Predicate> {
        let mut guards = ahash::AHashMap::new();
        for piece in 0..context.terms.len() {
            let Some(reference) = context.terms.get(piece) else {
                continue;
            };
            let Some(TextPart::Repeat(repeat)) =
                reference.node().map(crate::value::OutputNode::content)
            else {
                continue;
            };
            let repeat = std::rc::Rc::clone(repeat);
            let Some(prefix) = repeat_prefix(&repeat, &mut self.remaining) else {
                continue;
            };
            let closed = match &prefix {
                RepeatPrefix::Empty => None,
                RepeatPrefix::Literal(prefix) => {
                    let Some(closed) = self.repetition_closes_scalar(context, piece, prefix) else {
                        continue;
                    };
                    Some(closed)
                }
            };
            let hole_guard = context
                .skeleton
                .segments
                .iter()
                .find(|segment| segment.piece == piece && segment.placeholder)
                .map_or(Predicate::True, |segment| {
                    super::selection_guard(&context.selections, segment.range)
                });
            let repeat_preserved = match (&prefix, &closed) {
                (
                    RepeatPrefix::Literal(literal),
                    Some(ClosedRepetition {
                        item_scalar_prefix: Some(item_prefix),
                    }),
                ) => self.repeat_scalar_preservation(&repeat, literal, item_prefix),
                _ => Predicate::False,
            };
            // Seal the zero-repetition layout with the real suffix. A nonempty
            // continuation stays at its zero-width position, preserved wherever the
            // enclosing local choice is inactive or every iteration stays lexically closed.
            if context.replace_spelling(piece, "", None) {
                if matches!(prefix, RepeatPrefix::Empty) {
                    context
                        .skeleton
                        .segments
                        .retain(|segment| segment.piece != piece);
                } else {
                    let preserved = if hole_guard.contains_approximation() {
                        repeat_preserved
                    } else {
                        self.memo
                            .normalize(Predicate::Or(vec![hole_guard.negated(), repeat_preserved]))
                    };
                    if preserved != Predicate::False
                        && !preserved.contains_approximation()
                        && self.memo.normalize(Predicate::all(vec![
                            context.condition.clone(),
                            preserved.clone(),
                        ])) != Predicate::False
                    {
                        guards.insert(piece, preserved);
                    }
                }
            }
        }
        guards
    }

    fn repeat_scalar_preservation(
        &mut self,
        repeat: &RepeatedOutput,
        prefix: &str,
        item_scalar_prefix: &str,
    ) -> Predicate {
        let RepeatedOutput {
            bodies,
            breaks,
            inputs: _,
        } = repeat;
        if bodies.is_empty() || !breaks.is_empty() {
            return Predicate::False;
        }
        let initial = quoted::literal(
            BTreeMap::from([(LexicalState::PlainStart, Predicate::True)]),
            item_scalar_prefix,
            self.memo,
        );
        if initial.is_empty() {
            return Predicate::False;
        }
        let mut guards = Vec::with_capacity(bodies.len());
        for body in bodies {
            let guard = self.body_scalar_preservation(body, prefix, initial.clone());
            if guard == Predicate::False || guard.contains_approximation() {
                return Predicate::False;
            }
            guards.push(guard);
        }
        self.memo.normalize(Predicate::all(guards))
    }

    fn body_scalar_preservation(
        &mut self,
        body: &TextBuffer,
        prefix: &str,
        mut states: BTreeMap<LexicalState, Predicate>,
    ) -> Predicate {
        let mut remaining_prefix = prefix;
        let mut tail_parts: Vec<(&TextPart, Option<&str>)> = Vec::new();
        for node in &body.parts {
            let content = node.content();
            if remaining_prefix.is_empty() {
                tail_parts.push((content, None));
                continue;
            }
            let TextPart::Bytes(bytes) = content else {
                return Predicate::False;
            };
            if let Some(rest) = remaining_prefix.strip_prefix(bytes.as_str()) {
                remaining_prefix = rest;
            } else if let Some(extra) = bytes.strip_prefix(remaining_prefix) {
                remaining_prefix = "";
                if !extra.is_empty() {
                    tail_parts.push((content, Some(extra)));
                }
            } else {
                return Predicate::False;
            }
        }
        if !remaining_prefix.is_empty() {
            return Predicate::False;
        }
        // Strip a single trailing line break (and blank-line spaces) emitted by `{{ end }}`.
        if let Some((last_part, slice)) = tail_parts.last_mut()
            && let TextPart::Bytes(bytes) = *last_part
        {
            let text = slice.unwrap_or(bytes.as_str());
            if let Some(before_nl) = text.strip_suffix('\n')
                && !before_nl.contains('\n')
            {
                *slice = Some(before_nl);
            } else if let Some((before_nl, after_nl)) = text.split_once('\n')
                && after_nl.bytes().all(|byte| byte == b' ')
            {
                *slice = Some(before_nl);
            }
        }
        for (part, slice) in tail_parts {
            if let Some(text) = slice {
                if !text.is_empty() {
                    states = quoted::literal(states, text, self.memo);
                }
            } else {
                states = quoted::compose(
                    states,
                    |start| self.lexical.part(part, start, &[], self.memo),
                    self.memo,
                );
            }
            if states.is_empty() {
                return Predicate::False;
            }
        }
        let mut preserved = Vec::new();
        for end in [
            LexicalState::Plain,
            LexicalState::PlainStart,
            LexicalState::Closed,
            LexicalState::SingleEnd,
        ] {
            if let Some(guard) = states.remove(&end)
                && guard != Predicate::False
            {
                preserved.push(guard);
            }
        }
        if preserved.is_empty() {
            Predicate::False
        } else {
            self.memo.normalize(Predicate::Or(preserved))
        }
    }

    fn repetition_closes_scalar(
        &mut self,
        context: &LayoutContext,
        piece: usize,
        prefix: &str,
    ) -> Option<ClosedRepetition> {
        let reference = context.terms.get(piece)?;
        let tail_index = context
            .skeleton
            .segments
            .iter()
            .position(|segment| segment.piece == piece && segment.placeholder)?;
        let tail = context.skeleton.segments.get(tail_index)?.range;
        let tail_len = tail.end.saturating_sub(tail.start);
        let previous = context.skeleton.segments.get(tail_index.checked_sub(1)?)?;
        if !previous.placeholder || previous.range.end != tail.start {
            return None;
        }
        let hole = previous.range;
        let prefix = super::indented_spelling(prefix, reference.indentation);
        if !prefix.contains('\n') || !super::marker_ranges(&context.skeleton.text).is_empty() {
            return None;
        }
        self.remaining = self.remaining.checked_sub(2)?;

        // The zero-repetition parse includes the actual post-range suffix.
        let zero = self
            .syntax
            .documents(&context.skeleton, &[tail], self.output)?;
        let (zero_doc, zero_item, _) = owning_item(&zero, hole)?;

        // Retain the guaranteed bytes before the opaque remainder. The YAML reader must see
        // another item in the same sequence within those bytes.
        let mut placed = context.clone();
        let spelling = prefix.clone() + context.skeleton.text.get(tail.start..tail.end)?;
        if !placed.replace_spelling(piece, &spelling, None) {
            return None;
        }
        let end = tail.start + prefix.len();
        placed.skeleton.segments.get_mut(tail_index)?.range.start = end;
        placed.terms.get_mut(piece)?.start = end;
        placed.skeleton.segments.insert(
            tail_index,
            SkeletonSegment {
                range: Span::new(tail.start, end),
                piece,
                placeholder: false,
            },
        );
        let nonempty = self.syntax.documents(&placed.skeleton, &[], self.output)?;
        let (doc, item, sequence) = owning_item(&nonempty, hole)?;
        let new_item_index = doc.ownership.nodes.iter().position(|node| {
            node.kind == YamlNodeKind::Item
                && node.parent == Some(sequence)
                && (tail.start..end).contains(&(doc.offset + node.span.start))
        })?;
        if doc.offset != zero_doc.offset || item.span.start != zero_item.span.start {
            return None;
        }
        let suffix_at_line_boundary = placed
            .skeleton
            .text
            .get(end + tail_len..)
            .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('\n'));
        let item_scalar_prefix = if suffix_at_line_boundary {
            let placeholder_start = end.checked_sub(doc.offset)?;
            let placeholder_end = (end + tail_len).checked_sub(doc.offset)?;
            doc.ownership
                .nodes
                .iter()
                .find(|node| {
                    node.kind == YamlNodeKind::Scalar(ScalarStyle::Plain)
                        && !node.key
                        && node.parent == Some(new_item_index)
                        && node.span.start <= placeholder_start
                        && node.span.end == placeholder_end
                })
                .and_then(|node| {
                    let prefix_text = placed
                        .skeleton
                        .text
                        .get((doc.offset + node.span.start)..end)?;
                    (!prefix_text.contains('\n')).then(|| prefix_text.to_owned())
                })
        } else {
            None
        };
        Some(ClosedRepetition { item_scalar_prefix })
    }
}

fn owning_item(
    chunks: &ManifestChunks,
    hole: Span,
) -> Option<(&DocumentLayout, &helm_schema_syntax::YamlNode, usize)> {
    let doc = chunks
        .owned
        .iter()
        .find(|doc| doc.offset <= hole.start && hole.end <= doc.scope.end)?;
    let owned: &YamlOwnership = &doc.ownership;
    let local = Span::new(hole.start - doc.offset, hole.end - doc.offset);
    let scalar = owned.nodes.iter().find(|node| {
        node.kind == YamlNodeKind::Scalar(ScalarStyle::Plain) && !node.key && node.span == local
    })?;
    if !matches!(
        super::block_parent(owned, scalar),
        Some(YamlNodeKind::Pair | YamlNodeKind::Item)
    ) {
        return None;
    }
    let item = std::iter::successors(Some(scalar), |node| {
        node.parent.and_then(|parent| owned.nodes.get(parent))
    })
    .find(|node| node.kind == YamlNodeKind::Item)?;
    let sequence = item.parent?;
    (owned.nodes.get(sequence)?.kind == YamlNodeKind::Sequence).then_some((doc, item, sequence))
}
