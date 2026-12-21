//! Tree-level neutrality certificate for optional and repeated YAML regions.
//!
//! Given a parsed [`YamlOwnership`] tree (or a list of Helm `SplitManifests` chunks),
//! [`neutral`] and [`neutral_manifest`] decide whether removing a region (0 copies) — and when
//! `repeatable` is true, also duplicating it (2 copies) — leaves every YAML node outside the
//! region (and both copies when repeatable) on the exact same structural path.
//!
//! Every rule is a conservative certificate read strictly from go-yaml's parsed ownership tree
//! and verified against the pinned Go reader in `tests/law_r.rs` (Law R).

use crate::{Chomping, Span, YamlNode, YamlNodeKind, YamlOwnership};

/// One parsed chunk produced by Helm's `SplitManifests` over a manifest skeleton.
#[derive(Clone, Copy, Debug)]
pub struct ManifestChunk<'a> {
    /// Byte range in the full manifest text between document separators.
    pub scope: Span,
    /// Byte offset of the first non-whitespace byte in this chunk (`scope.start <= offset <= scope.end`).
    pub offset: usize,
    /// Parsed YAML ownership of the chunk's first document (`text[offset..scope.end]`).
    pub ownership: &'a YamlOwnership,
}

/// Whether removing `span` (0 copies) — and when `repeatable` is true, also copying `span`
/// twice (2 copies) — preserves the YAML parse structure and node paths of every node outside
/// `span` (and of both copies when `repeatable` is true).
#[must_use]
pub fn neutral(owned: &YamlOwnership, span: Span, repeatable: bool) -> bool {
    let text = &owned.skeleton.text;
    let Span { start: a, end: b } = span;
    if a > b || b > text.len() {
        return false;
    }
    if a == b {
        return true;
    }
    if !text_is_safe_for_neutral(text) {
        return false;
    }
    if owned
        .nodes
        .iter()
        .any(|node| node.kind == YamlNodeKind::DocumentEnd)
    {
        return false;
    }
    // Reject chunks where go-yaml closed the first document before EOF (for example a root
    // collection at column > 0 followed by a line at a smaller column), because unparsed trailing
    // content can interact with removal or duplication (caught by Law R fuzzing).
    if let Some(doc) = owned.nodes.first()
        && let Some(trailing) = text.get(doc.span.end..)
        && trailing.lines().any(|line| {
            let trimmed = line.trim();
            !trimmed.is_empty() && !trimmed.starts_with('#')
        })
    {
        return false;
    }
    if !has_whole_line_bounds(text, span, repeatable) {
        return false;
    }
    let Some(slice) = text.get(a..b) else {
        return false;
    };
    if slice
        .lines()
        .any(|line| line.starts_with("---") || line.starts_with("..."))
    {
        return false;
    }
    if block_scalar_boundary_hazard(owned, span, repeatable) {
        return false;
    }
    let bytes = text.as_bytes();
    let at_lf_both = bytes.get(a) == Some(&b'\n') && bytes.get(b) == Some(&b'\n');
    let effective_b = if at_lf_both { b + 1 } else { b };
    let no_non_comment_after_b = !owned
        .nodes
        .iter()
        .any(|node| node.span.start >= effective_b && node.kind != YamlNodeKind::Comment);
    let ends_in_span = |node: &YamlNode| {
        node.span.end <= effective_b || (node.span.end == text.len() && no_non_comment_after_b)
    };
    for node in &owned.nodes {
        if node.span.start < a {
            if node.span.end <= a {
                continue;
            }
            match node.kind {
                YamlNodeKind::Document
                | YamlNodeKind::Mapping
                | YamlNodeKind::Sequence
                | YamlNodeKind::Pair
                | YamlNodeKind::Item => {}
                YamlNodeKind::DocumentEnd
                | YamlNodeKind::FlowMapping
                | YamlNodeKind::FlowPair
                | YamlNodeKind::FlowSequence
                | YamlNodeKind::Scalar(_)
                | YamlNodeKind::BlockScalar
                | YamlNodeKind::Comment => return false,
            }
        } else if node.span.start < b {
            match node.kind {
                // `Document` and implicit block collections created by the first entry inside
                // `[a, b)` may legitimately extend past `b` to cover later siblings.
                YamlNodeKind::Document | YamlNodeKind::Mapping | YamlNodeKind::Sequence => {}
                YamlNodeKind::DocumentEnd
                | YamlNodeKind::Pair
                | YamlNodeKind::Item
                | YamlNodeKind::FlowMapping
                | YamlNodeKind::FlowPair
                | YamlNodeKind::FlowSequence
                | YamlNodeKind::Scalar(_)
                | YamlNodeKind::BlockScalar
                | YamlNodeKind::Comment => {
                    if !ends_in_span(node) {
                        return false;
                    }
                }
            }
        }
    }
    check_top_level_uniformity(owned, span, repeatable)
}

/// Returns the shared parent collection node index (`Mapping` or `Sequence`) of all top-level
/// non-comment entries inside `span`, or `None` when `span` has no non-comment entries or does
/// not consist of uniform entries under one block collection.
///
/// Multi-body `Repeat` regions require every non-empty body span to agree on this parent so
/// arbitrary interleavings (`B2 + B1`) cannot reparent one body under another.
#[must_use]
pub fn neutral_group_parent(owned: &YamlOwnership, span: Span) -> Option<usize> {
    let entries = top_level_entries(owned, span);
    let first = entries.first().copied()?;
    let first_node = owned.nodes.get(first)?;
    if !matches!(first_node.kind, YamlNodeKind::Pair | YamlNodeKind::Item) {
        return None;
    }
    let parent = first_node.parent?;
    let parent_node = owned.nodes.get(parent)?;
    if !matches!(
        parent_node.kind,
        YamlNodeKind::Mapping | YamlNodeKind::Sequence
    ) {
        return None;
    }
    let expected_kind = first_node.kind;
    entries
        .iter()
        .all(|&idx| {
            owned
                .nodes
                .get(idx)
                .is_some_and(|node| node.parent == Some(parent) && node.kind == expected_kind)
        })
        .then_some(parent)
}

/// Whether `span` in a multi-document Helm manifest (`SplitManifests` chunks) is neutral across
/// 0, 1, and (when `repeatable` is true) 2 copies.
#[must_use]
pub fn neutral_manifest(
    text: &str,
    chunks: &[ManifestChunk<'_>],
    span: Span,
    repeatable: bool,
) -> bool {
    let Span { start: a, end: b } = span;
    if a > b || b > text.len() {
        return false;
    }
    if a == b {
        return true;
    }
    if !text_is_safe_for_neutral(text) || !has_whole_line_bounds(text, span, repeatable) {
        return false;
    }
    let Some(slice) = text.get(a..b) else {
        return false;
    };
    let has_sep_in_span = slice.lines().any(|line| line.starts_with("---"));
    if !has_sep_in_span {
        return neutral_single_chunk_manifest(text, chunks, span, repeatable);
    }
    neutral_multi_chunk_manifest(text, chunks, span, slice, repeatable)
}

fn neutral_single_chunk_manifest(
    text: &str,
    chunks: &[ManifestChunk<'_>],
    span: Span,
    repeatable: bool,
) -> bool {
    let Span { start: a, end: b } = span;
    let overlapping: Vec<&ManifestChunk<'_>> = chunks
        .iter()
        .filter(|chunk| chunk.scope.start < b && a < chunk.scope.end)
        .collect();
    let Some(&chunk) = overlapping.first() else {
        // Outside every parsed chunk: neutral only if purely ASCII YAML whitespace.
        return text
            .get(a..b)
            .is_some_and(|slice| slice.bytes().all(is_ascii_yaml_space));
    };
    if overlapping.len() > 1 || a < chunk.scope.start || b > chunk.scope.end {
        return false;
    }
    if b <= chunk.offset {
        // Whitespace strictly before the chunk's first non-whitespace byte: neutral only if
        // `chunk.offset` is at column 0 (otherwise repeating can shift copy 2) or `!repeatable`.
        return text
            .get(a..b)
            .is_some_and(|slice| slice.bytes().all(is_ascii_yaml_space))
            && (!repeatable || byte_column(text, chunk.offset) == 0);
    }
    if a <= chunk.offset {
        // Removing `[a, b)` deletes the beginning of this chunk. If any non-whitespace remains
        // in this chunk after `b`, `SplitManifests` will trim leading horizontal spaces before
        // it, shifting its column if `col > 0`.
        if let Some(next_rel) = text
            .get(b..chunk.scope.end)
            .and_then(|rest| rest.find(|ch: char| !ch.is_whitespace()))
            && byte_column(text, b + next_rel) > 0
        {
            return false;
        }
        // If this chunk started at `col > 0` and is repeatable, copy 2's leading spaces would
        // not be trimmed while copy 1's were.
        if repeatable && byte_column(text, chunk.offset) > 0 {
            return false;
        }
    }
    let local_a = a.saturating_sub(chunk.offset);
    let local_b = b.saturating_sub(chunk.offset);
    neutral(chunk.ownership, Span::new(local_a, local_b), repeatable)
}

fn neutral_multi_chunk_manifest(
    text: &str,
    chunks: &[ManifestChunk<'_>],
    span: Span,
    slice: &str,
    repeatable: bool,
) -> bool {
    let Span { start: a, end: b } = span;
    // Reject non-clean `---foo` lines inside the span or `...` markers.
    for line in slice.lines() {
        if let Some(rest) = line.strip_prefix("---") {
            if !rest.bytes().all(|byte| matches!(byte, b' ' | b'\t' | 0x0c)) {
                return false;
            }
        } else if line.starts_with("...") {
            return false;
        }
    }
    // Every chunk must lie strictly outside `[a, b)` or completely inside `[a, b)` (by content).
    for chunk in chunks {
        let content_end = trimmed_end(text, chunk.offset, chunk.scope.end);
        let starts_before = chunk.offset < a;
        let ends_after = content_end > b;
        let overlaps = chunk.offset < b && content_end > a;
        if overlaps && (starts_before || ends_after) {
            return false;
        }
        if overlaps
            && chunk
                .ownership
                .nodes
                .iter()
                .any(|node| node.kind == YamlNodeKind::DocumentEnd)
        {
            return false;
        }
    }
    // Check 0-copy merge hazard: if non-whitespace content exists both before `a` and after `b`,
    // there must be an outside separator between them so removing `[a, b)` does not merge chunks.
    let before_has_content = text
        .get(..a)
        .is_some_and(|prefix| prefix.lines().any(is_non_separator_content_line));
    let after_has_content = text
        .get(b..)
        .is_some_and(|suffix| suffix.lines().any(is_non_separator_content_line));
    if before_has_content && after_has_content {
        let sep_after_last_before = text
            .get(..a)
            .and_then(|prefix| prefix.lines().rev().find(|line| !line.trim().is_empty()))
            .is_some_and(|line| line.starts_with("---"));
        let sep_before_first_after = text
            .get(b..)
            .and_then(|suffix| suffix.lines().find(|line| !line.trim().is_empty()))
            .is_some_and(|line| line.starts_with("---"));
        if !sep_after_last_before && !sep_before_first_after {
            return false;
        }
    }
    // Check 2-copy merge hazard when repeatable: `span + span` must separate copy 1 and copy 2.
    if repeatable {
        let starts_with_sep = slice
            .lines()
            .find(|line| !line.trim().is_empty())
            .is_some_and(|line| line.starts_with("---"));
        let ends_with_sep = slice
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .is_some_and(|line| line.starts_with("---"));
        if !starts_with_sep && !ends_with_sep {
            return false;
        }
    }
    true
}

fn text_is_safe_for_neutral(text: &str) -> bool {
    for ch in text.chars() {
        let code = u32::from(ch);
        if matches!(ch, '\r' | '\u{85}' | '\u{2028}' | '\u{2029}')
            || (code < 0x20 && !matches!(ch, '\t' | '\n'))
            || code == 0x7f
        {
            return false;
        }
    }
    !text.lines().any(|line| line.starts_with('%'))
}

fn has_whole_line_bounds(text: &str, span: Span, repeatable: bool) -> bool {
    let bytes = text.as_bytes();
    let after_lf = (span.start == 0 || bytes.get(span.start - 1) == Some(&b'\n'))
        && (bytes.get(span.end.saturating_sub(1)) == Some(&b'\n')
            || (!repeatable && span.end == text.len()));
    let at_lf = bytes.get(span.start) == Some(&b'\n')
        && (span.end == text.len() || bytes.get(span.end) == Some(&b'\n'));
    after_lf || at_lf
}

fn block_scalar_boundary_hazard(owned: &YamlOwnership, span: Span, repeatable: bool) -> bool {
    if owned.blocks.is_empty() {
        return false;
    }
    let text = &owned.skeleton.text;
    let Span { start: a, end: b } = span;
    let slice = text.get(a..b).unwrap_or_default();
    let content_slice = slice.strip_prefix('\n').unwrap_or(slice);
    let span_starts_with_blank = content_slice
        .lines()
        .next()
        .is_some_and(|line| line.trim().is_empty());
    let span_has_non_comment = owned.nodes.iter().any(|node| {
        a <= node.span.start && node.span.start < b && node.kind != YamlNodeKind::Comment
    });

    // Check if the immediately preceding non-comment node before `a` is a `BlockScalar`.
    let prev_non_comment = owned
        .nodes
        .iter()
        .enumerate()
        .rev()
        .find(|(_, node)| node.span.start < a && node.kind != YamlNodeKind::Comment);
    if let Some((prev_idx, prev_node)) = prev_non_comment
        && prev_node.kind == YamlNodeKind::BlockScalar
        && let Ok(pos) = owned.blocks.binary_search_by_key(&prev_idx, |blk| blk.node)
        && let Some(block) = owned.blocks.get(pos)
    {
        // Any blank/comment-only span or leading blank line after a block scalar can alter
        // trailing newlines (especially `Chomping::Keep`) or fall into block content.
        if !span_has_non_comment
            || (block.header.chomping == Chomping::Keep && span_starts_with_blank)
            || content_slice.lines().any(|line| {
                !line.is_empty() && line.bytes().all(|byte| matches!(byte, b' ' | b'\t'))
            })
        {
            return true;
        }
    }

    // For repeatable spans, if the last non-comment node inside `[a, b)` is a `Chomping::Keep`
    // block scalar and copy 2 begins with a blank line (or copy 1 ends with `\n` while copy 2
    // starts with `\n`), duplication appends a newline to copy 1's block scalar.
    let repeat_boundary_blank =
        span_starts_with_blank || (slice.starts_with('\n') && slice.ends_with('\n'));
    if repeatable && repeat_boundary_blank {
        let last_in_span = owned.nodes.iter().enumerate().rev().find(|(_, node)| {
            a <= node.span.start && node.span.start < b && node.kind != YamlNodeKind::Comment
        });
        if let Some((last_idx, last_node)) = last_in_span
            && last_node.kind == YamlNodeKind::BlockScalar
            && let Ok(pos) = owned.blocks.binary_search_by_key(&last_idx, |blk| blk.node)
            && owned
                .blocks
                .get(pos)
                .is_some_and(|block| block.header.chomping == Chomping::Keep)
        {
            return true;
        }
    }
    false
}

fn top_level_entries(owned: &YamlOwnership, span: Span) -> Vec<usize> {
    let Span { start: a, end: b } = span;
    let mut entries = Vec::new();
    for (idx, node) in owned.nodes.iter().enumerate() {
        if node.span.start < a
            || node.span.start >= b
            || matches!(node.kind, YamlNodeKind::Document | YamlNodeKind::Comment)
        {
            continue;
        }
        let parent_outside = node.parent.is_none_or(|parent_idx| {
            owned.nodes.get(parent_idx).is_some_and(|parent| {
                parent.span.start < a || parent.kind == YamlNodeKind::Document
            })
        });
        if !parent_outside {
            continue;
        }
        if matches!(node.kind, YamlNodeKind::Mapping | YamlNodeKind::Sequence) {
            // Unwrap an implicit block collection whose first entry starts inside `[a, b)` to
            // its direct non-comment entries inside `[a, b)`.
            for (child_idx, child) in owned.nodes.iter().enumerate().skip(idx + 1) {
                if child.span.start >= b {
                    break;
                }
                if child.parent == Some(idx) && child.kind != YamlNodeKind::Comment {
                    entries.push(child_idx);
                }
            }
        } else {
            entries.push(idx);
        }
    }
    entries
}

fn check_top_level_uniformity(owned: &YamlOwnership, span: Span, repeatable: bool) -> bool {
    let entries = top_level_entries(owned, span);
    if entries.is_empty() {
        return true;
    }
    if neutral_group_parent(owned, span).is_some() {
        return true;
    }
    // A single standalone value under an already-open `Pair`, `Item`, or `Document` (e.g.
    // `port:\n[  80\n]` or `[  {a: 1}\n]`) is safe for 0/1 copies, never for 2 copies.
    if !repeatable && entries.len() == 1 {
        let Some(&only_idx) = entries.first() else {
            return false;
        };
        let Some(only) = owned.nodes.get(only_idx) else {
            return false;
        };
        if !only.key
            && only
                .parent
                .and_then(|p| owned.nodes.get(p))
                .is_some_and(|parent| {
                    matches!(
                        parent.kind,
                        YamlNodeKind::Pair | YamlNodeKind::Item | YamlNodeKind::Document
                    )
                })
        {
            return true;
        }
    }
    false
}

fn is_ascii_yaml_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0c)
}

fn is_non_separator_content_line(line: &str) -> bool {
    !line.trim().is_empty() && !line.starts_with("---")
}

fn byte_column(text: &str, offset: usize) -> usize {
    text.get(..offset)
        .and_then(|prefix| prefix.rsplit('\n').next())
        .map_or(0, str::len)
}

fn trimmed_end(text: &str, start: usize, end: usize) -> usize {
    let slice = text.get(start..end).unwrap_or_default();
    start + slice.trim_end().len()
}
