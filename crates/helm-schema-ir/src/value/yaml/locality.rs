//! Scoped local layout degradation and reader-backed containment checks.

use std::collections::{BTreeMap, BTreeSet};

use helm_schema_core::{Predicate, PredicateMemo, ValuesPath};
use helm_schema_syntax::{Skeleton, YamlNodeKind, YamlOwnership};

use super::spelling::Spellings;
use super::{Continuation, PlacedDocument, REMOVED_MARKER, indented_spelling};
use crate::losses::lost;
use crate::value::{Datum, FrozenValue, Leaf, OutputNode, TextBuffer, TextPart, ValueNode};

/// One span whose internal YAML layout was dropped without widening the whole file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LocalUnknownSpan {
    /// Byte offset in the layout/document skeleton where the omitted span occurred.
    pub(super) at: usize,
    /// Minimum column (>= 1) of any non-empty line the omitted span can emit.
    pub(super) min_column: usize,
    /// Guard under which this span was omitted.
    pub(super) condition: Predicate,
}

pub(super) fn skipped_inputs<'a>(
    parts: impl Iterator<Item = &'a OutputNode>,
) -> BTreeSet<ValuesPath> {
    let mut inputs = BTreeSet::new();
    for part in parts {
        inputs.extend(part.inputs());
        if let TextPart::Select {
            decision,
            yes: _,
            no: _,
        } = part.content()
        {
            inputs.extend(decision.when_true.value_paths());
            inputs.extend(decision.when_false.value_paths());
        }
    }
    inputs
}

/// Returns the uniform leading column of non-flow YAML spellings (`toYaml | nindent/indent N`).
pub(super) fn payload_leading_column(
    payload: &Spellings,
    indentation: usize,
    prefixes_end_with_newline: bool,
) -> Option<usize> {
    if payload.known.is_empty() {
        return None;
    }
    let mut column = None;
    for arm in &payload.known {
        if arm.bytes.trim().is_empty() {
            continue;
        }
        if arm.flow_node {
            return None;
        }
        let line = if let Some(rest) = arm.bytes.strip_prefix('\n') {
            rest.trim_start_matches('\n')
        } else if prefixes_end_with_newline {
            arm.bytes.as_str()
        } else {
            return None;
        };
        if line.starts_with('\t') {
            return None;
        }
        let spaces = line.bytes().take_while(|byte| *byte == b' ').count();
        let effective = spaces.checked_add(indentation)?;
        if let Some(previous) = column {
            if previous != effective {
                return None;
            }
        } else {
            column = Some(effective);
        }
    }
    column
}

/// Checks whether `part` is self-contained above `target_column` and returns its minimum
/// non-empty line column (`usize::MAX` if every arm is whitespace-only).
///
/// Every admitted arm must start at a line boundary (or be empty), contain no document
/// separator or non-LF line break, leave no unclosed quote/flow/block-scalar/open-slot that
/// can capture a sibling at `target_column`, and contain only balanced dynamic holes.
pub(super) fn part_contained_min_column(
    part: &OutputNode,
    indentation: usize,
    target: Continuation,
    budget: &mut usize,
) -> Option<usize> {
    let (target_column, follow_kind) = match target {
        Continuation::End => (1, None),
        Continuation::Block {
            indentation,
            kind: Some(kind),
        } => (indentation, Some(kind)),
        Continuation::Block {
            indentation: _,
            kind: None,
        }
        | Continuation::LineBreak
        | Continuation::DocumentBoundary
        | Continuation::Opaque => return None,
    };
    let mut arms = Vec::new();
    let mut min_column = usize::MAX;
    collect_part_probes(
        part,
        indentation,
        target_column,
        budget,
        &mut arms,
        &mut min_column,
    )?;
    let required = target_column.max(1);
    if min_column < required {
        return None;
    }
    for (probe, arm_min) in &arms {
        if probe.trim().is_empty() {
            continue;
        }
        if !probe_preserves_continuation(probe, target_column, follow_kind, *arm_min) {
            return None;
        }
    }
    Some(min_column)
}

fn collect_part_probes(
    part: &OutputNode,
    indentation: usize,
    target_column: usize,
    budget: &mut usize,
    arms: &mut Vec<(String, usize)>,
    min_column: &mut usize,
) -> Option<()> {
    *budget = budget.checked_sub(1)?;
    match part.content() {
        TextPart::Select {
            decision: _,
            yes,
            no,
        } => {
            collect_buffer_probes(yes, indentation, target_column, budget, arms, min_column)?;
            collect_buffer_probes(no, indentation, target_column, budget, arms, min_column)?;
            Some(())
        }
        TextPart::Bytes(_) | TextPart::Frozen(_) => {
            let mut probe = String::new();
            let mut arm_min = usize::MAX;
            append_leaf_probe(
                part,
                indentation,
                target_column,
                true,
                budget,
                &mut probe,
                &mut arm_min,
            )?;
            *min_column = (*min_column).min(arm_min);
            if !probe.is_empty() {
                arms.push((probe, arm_min));
            }
            Some(())
        }
        TextPart::Unknown(_) | TextPart::Repeat(_) => None,
    }
}

fn collect_buffer_probes(
    buffer: &TextBuffer,
    indentation: usize,
    target_column: usize,
    budget: &mut usize,
    arms: &mut Vec<(String, usize)>,
    min_column: &mut usize,
) -> Option<()> {
    *budget = budget.checked_sub(1)?;
    let mut linear = String::new();
    let mut arm_min = usize::MAX;
    let mut at_line_start = true;
    for part in &buffer.parts {
        match part.content() {
            TextPart::Select {
                decision: _,
                yes,
                no,
            } => {
                if !linear.is_empty() {
                    if !linear.trim().is_empty() && !linear.starts_with('\n') {
                        return None;
                    }
                    arms.push((std::mem::take(&mut linear), arm_min));
                    arm_min = usize::MAX;
                }
                collect_buffer_probes(yes, indentation, target_column, budget, arms, min_column)?;
                collect_buffer_probes(no, indentation, target_column, budget, arms, min_column)?;
                at_line_start = true;
            }
            TextPart::Bytes(_) | TextPart::Frozen(_) => {
                append_leaf_probe(
                    part,
                    indentation,
                    target_column,
                    at_line_start,
                    budget,
                    &mut linear,
                    &mut arm_min,
                )?;
                *min_column = (*min_column).min(arm_min);
                at_line_start = linear.is_empty() || linear.ends_with('\n');
            }
            TextPart::Unknown(_) | TextPart::Repeat(_) => return None,
        }
    }
    if !linear.is_empty() {
        arms.push((linear, arm_min));
    }
    Some(())
}

fn append_leaf_probe(
    part: &OutputNode,
    indentation: usize,
    target_column: usize,
    at_line_start: bool,
    budget: &mut usize,
    probe: &mut String,
    min_column: &mut usize,
) -> Option<()> {
    *budget = budget.checked_sub(1)?;
    match part.content() {
        TextPart::Bytes(bytes) => {
            append_literal_bytes(bytes, indentation, at_line_start, probe, min_column)
        }
        TextPart::Frozen(value) => append_frozen_probe(
            value,
            indentation,
            target_column,
            at_line_start,
            budget,
            probe,
            min_column,
        ),
        TextPart::Select { .. } | TextPart::Unknown(_) | TextPart::Repeat(_) => None,
    }
}

fn append_literal_bytes(
    bytes: &str,
    indentation: usize,
    at_line_start: bool,
    probe: &mut String,
    min_column: &mut usize,
) -> Option<()> {
    if bytes.is_empty() {
        return Some(());
    }
    if bytes.contains(REMOVED_MARKER)
        || bytes
            .chars()
            .any(|ch| matches!(ch, '\r' | '\u{85}' | '\u{2028}' | '\u{2029}'))
    {
        return None;
    }
    let text = indented_spelling(bytes, indentation);
    if probe.len().saturating_add(text.len()) > 64 * 1024 {
        return None;
    }
    if at_line_start && !text.trim().is_empty() && !text.starts_with('\n') {
        // Require a leading line break (or pure spaces already at line start) so parts cannot
        // concatenate onto the tail of an earlier scalar line.
        if !text.starts_with(' ') {
            return None;
        }
    }
    let mut line_start = at_line_start;
    for segment in text.split_inclusive('\n') {
        if line_start {
            let trimmed_end = segment.trim_end_matches('\n');
            if !trimmed_end.trim().is_empty() {
                if trimmed_end.starts_with('\t') {
                    return None;
                }
                let spaces = trimmed_end.bytes().take_while(|byte| *byte == b' ').count();
                let body = &trimmed_end[spaces..];
                if !body.starts_with('#') {
                    if body
                        .strip_prefix("---")
                        .is_some_and(|tail| tail.is_empty() || tail.starts_with([' ', '\t']))
                        || body
                            .strip_prefix("...")
                            .is_some_and(|tail| tail.is_empty() || tail.starts_with([' ', '\t']))
                    {
                        return None;
                    }
                    *min_column = (*min_column).min(spaces);
                }
            }
        }
        line_start = segment.ends_with('\n');
    }
    probe.push_str(&text);
    Some(())
}

fn append_frozen_probe(
    value: &FrozenValue,
    indentation: usize,
    target_column: usize,
    at_line_start: bool,
    budget: &mut usize,
    probe: &mut String,
    min_column: &mut usize,
) -> Option<()> {
    *budget = budget.checked_sub(1)?;
    if let Some(exact) = value.exact_text() {
        return append_literal_bytes(&exact, indentation, at_line_start, probe, min_column);
    }
    let text = match value.value.node.as_ref() {
        ValueNode::Leaf(Leaf {
            datum: Datum::Text(text),
            origin: _,
        }) => text,
        ValueNode::Select {
            decision: _,
            yes: _,
            no: _,
        } => crate::value::text::shared_capture_serialization(&value.value)?,
        ValueNode::Leaf(Leaf {
            datum: _,
            origin: _,
        }) => return None,
    };
    append_text_term_probe(
        &text.0,
        indentation,
        target_column,
        at_line_start,
        budget,
        probe,
        min_column,
    )
}

fn append_text_term_probe(
    term: &crate::value::text::TextTerm,
    indentation: usize,
    target_column: usize,
    at_line_start: bool,
    budget: &mut usize,
    probe: &mut String,
    min_column: &mut usize,
) -> Option<()> {
    use crate::value::text::TextTerm;
    *budget = budget.checked_sub(1)?;
    match term {
        TextTerm::Resolved { term, literal: _ } => append_text_term_probe(
            term,
            indentation,
            target_column,
            at_line_start,
            budget,
            probe,
            min_column,
        ),
        TextTerm::Indent {
            value,
            width,
            newline,
        } => {
            let effective = indentation.checked_add(*width)?;
            if effective > 1024 || (!*newline && !at_line_start) {
                return None;
            }
            if is_balanced_serializer(value, budget) {
                let col = effective;
                if col < target_column.max(1) {
                    return None;
                }
                *min_column = (*min_column).min(col);
                if *newline {
                    probe.push('\n');
                }
                probe.extend(std::iter::repeat_n(' ', col));
                probe.push_str("a: 0");
                Some(())
            } else {
                if *newline {
                    probe.push('\n');
                }
                append_frozen_probe(
                    value,
                    effective,
                    target_column,
                    true,
                    budget,
                    probe,
                    min_column,
                )
            }
        }
        TextTerm::Quote { value: _ }
        | TextTerm::Json {
            value: _,
            pretty: false,
            escape_html: _,
            literal: _,
        } => {
            // Single-line balanced token admitted only inside an already-indented line.
            if at_line_start {
                return None;
            }
            probe.push_str("\"x\"");
            Some(())
        }
        TextTerm::Capture {
            graph,
            strip_marker: false,
        } => append_capture_probe(graph, indentation, target_column, budget, probe, min_column),
        TextTerm::Yaml {
            value: _,
            pretty: _,
        }
        | TextTerm::Json {
            value: _,
            pretty: true,
            escape_html: _,
            literal: _,
        }
        | TextTerm::Capture {
            graph: _,
            strip_marker: true,
        }
        | TextTerm::Tpl {
            source: _,
            result: _,
        }
        | TextTerm::Encoded {
            value: _,
            alphabet: _,
        } => None,
    }
}

fn append_capture_probe(
    graph: &TextBuffer,
    indentation: usize,
    target_column: usize,
    budget: &mut usize,
    probe: &mut String,
    min_column: &mut usize,
) -> Option<()> {
    let mut arms = Vec::new();
    collect_buffer_probes(
        graph,
        indentation,
        target_column,
        budget,
        &mut arms,
        min_column,
    )?;
    match arms.as_slice() {
        [] => Some(()),
        [(arm, _)] => {
            probe.push_str(arm);
            Some(())
        }
        _ => None,
    }
}

fn is_balanced_serializer(value: &FrozenValue, budget: &mut usize) -> bool {
    let Some(next) = budget.checked_sub(1) else {
        return false;
    };
    *budget = next;
    if let ValueNode::Select {
        decision: _,
        yes: _,
        no: _,
    } = value.value.node.as_ref()
        && let Some(text) = crate::value::text::shared_capture_serialization(&value.value)
    {
        return is_balanced_serializer_term(text.term(), budget);
    }
    match value.value.node.as_ref() {
        ValueNode::Leaf(Leaf {
            datum: Datum::Text(text),
            origin: _,
        }) => is_balanced_serializer_term(text.term(), budget),
        ValueNode::Leaf(_) | ValueNode::Select { .. } => false,
    }
}

fn is_balanced_serializer_term(term: &crate::value::text::TextTerm, budget: &mut usize) -> bool {
    use crate::value::text::TextTerm;
    match term {
        TextTerm::Resolved { term, literal: _ } => {
            matches!(term.as_ref(), TextTerm::Yaml { .. } | TextTerm::Json { .. })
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
        } => true,
        TextTerm::Indent {
            value,
            width: _,
            newline: _,
        } => is_balanced_serializer(value, budget),
        TextTerm::Capture { .. }
        | TextTerm::Quote { .. }
        | TextTerm::Tpl { .. }
        | TextTerm::Encoded { .. } => false,
    }
}

/// Verifies with Helm's pinned go-yaml v2 reader that `probe` leaves a sibling at
/// `target_column` in the exact same root container as the preceding host.
fn probe_preserves_continuation(
    probe: &str,
    target_column: usize,
    follow_kind: Option<YamlNodeKind>,
    min_column: usize,
) -> bool {
    let body = if probe.starts_with('\n') {
        probe
    } else {
        return false;
    };
    let indent = " ".repeat(target_column);
    let (wrapped, expected_root, sentinel_key) = match follow_kind {
        Some(YamlNodeKind::Sequence) if min_column == target_column => (
            format!("{indent}- __host__{body}\n{indent}- __sentinel__\n"),
            YamlNodeKind::Sequence,
            false,
        ),
        Some(YamlNodeKind::Mapping) if min_column == target_column => (
            format!("{indent}__host__: 0{body}\n{indent}__sentinel__: 0\n"),
            YamlNodeKind::Mapping,
            true,
        ),
        // Strictly deeper than `target_column`, or end-of-document: nest under `__host__:`.
        _ => {
            let host_col = if follow_kind.is_none() {
                0
            } else {
                target_column
            };
            let host_indent = " ".repeat(host_col);
            (
                format!("{host_indent}__host__:{body}\n{host_indent}__sentinel__: 0\n"),
                YamlNodeKind::Mapping,
                true,
            )
        }
    };
    let Ok(owned) = helm_schema_syntax::first_document_ownership(Skeleton {
        text: wrapped,
        segments: Vec::new(),
    }) else {
        return false;
    };
    let Some((root_index, root)) = owned
        .nodes
        .iter()
        .enumerate()
        .find(|(_, node)| node.kind == expected_root)
    else {
        return false;
    };
    if root.parent.is_none_or(|parent| {
        owned
            .nodes
            .get(parent)
            .is_none_or(|doc| doc.kind != YamlNodeKind::Document)
    }) {
        return false;
    }
    let direct_children = owned
        .nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| node.parent == Some(root_index))
        .collect::<Vec<_>>();
    if direct_children.len() < 2 {
        return false;
    }
    let Some((last_index, last)) = direct_children.last().copied() else {
        return false;
    };
    if sentinel_key {
        last.kind == YamlNodeKind::Pair
            && owned.nodes.iter().any(|child| {
                child.parent == Some(last_index)
                    && child.key
                    && owned.skeleton.text.get(child.span.start..child.span.end)
                        == Some("__sentinel__")
            })
    } else {
        last.kind == YamlNodeKind::Item
            && owned
                .skeleton
                .text
                .get(last.span.start..last.span.end)
                .is_some_and(|text| text.contains("__sentinel__"))
    }
}

/// Restricts `survivors` for earlier pairs in a mapping when a `LocalUnknownSpan` falls inside
/// that mapping's scope at a column `<= mapping_column`.
pub(super) fn apply_local_unknown_overwrites(
    document: &PlacedDocument<'_>,
    pairs: &[super::NodeIx],
    survivors: &mut BTreeMap<super::NodeIx, Predicate>,
    memo: &PredicateMemo,
) {
    let local_unknowns = &document.document.local_unknowns;
    if local_unknowns.is_empty() {
        return;
    }
    let owned = document.ownership;
    let Some(first_pair) = pairs.first().and_then(|pair| owned.nodes.get(pair.0)) else {
        return;
    };
    let Some(mapping_index) = first_pair.parent else {
        return;
    };
    let Some(mapping_column) = owned
        .skeleton
        .text
        .get(..first_pair.span.start)
        .map(|text| text.rsplit('\n').next().unwrap_or_default().len())
    else {
        return;
    };
    let last_pair_index = pairs.last().map_or(0, |pair| pair.0);
    // Find the earliest node after the mapping's subtree that is not a descendant of `mapping`.
    let scope_end = owned
        .nodes
        .iter()
        .enumerate()
        .skip(last_pair_index + 1)
        .find(|(_, node)| !is_descendant_of(owned, node.parent, mapping_index))
        .map_or(owned.skeleton.text.len(), |(_, node)| node.span.start);
    for pair in pairs {
        let Some(node) = owned.nodes.get(pair.0) else {
            continue;
        };
        let mut blockers = Vec::new();
        for unknown in local_unknowns {
            if unknown.min_column <= mapping_column
                && node.span.end <= unknown.at
                && unknown.at <= scope_end
            {
                blockers.push(unknown.condition.negated());
            }
        }
        if !blockers.is_empty()
            && let Some(existing) = survivors.get_mut(pair)
        {
            blockers.push(existing.clone());
            let surviving = memo.normalize(Predicate::all(blockers));
            if crate::losses::enabled() && surviving != *existing {
                let inputs: BTreeSet<_> = document
                    .terms(node.span)
                    .flat_map(|term| term.inputs())
                    .collect();
                crate::losses::record(lost!(LayoutLocalOverwrite), &inputs);
            }
            *existing = surviving;
        }
    }
}

fn is_descendant_of(owned: &YamlOwnership, mut parent: Option<usize>, ancestor: usize) -> bool {
    while let Some(index) = parent {
        if index == ancestor {
            return true;
        }
        parent = owned.nodes.get(index).and_then(|node| node.parent);
    }
    false
}
