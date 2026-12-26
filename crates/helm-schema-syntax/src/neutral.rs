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
    (span.start == span.end || text_is_safe_for_neutral(&owned.skeleton.text))
        && neutral_in_safe_text(owned, span, repeatable)
}

/// [`neutral`] for a tree over text that [`text_is_safe_for_neutral`] accepted, so that the
/// regions of one text share one scan. The tree may cover only a part of that text.
#[must_use]
pub fn neutral_in_safe_text(owned: &YamlOwnership, span: Span, repeatable: bool) -> bool {
    let text = &owned.skeleton.text;
    let span = normalize_shifted_span(text, span, repeatable);
    let Span { start: a, end: b } = span;
    if a > b || b > text.len() {
        return false;
    }
    if a == b {
        return true;
    }
    // A part may begin inside a line of the checked text, where `%` would not start a directive.
    if text.starts_with('%')
        || owned
            .nodes
            .iter()
            .any(|node| node.kind == YamlNodeKind::DocumentEnd)
        || has_trailing_unparsed_content(owned)
        || !has_whole_line_bounds(text, span, repeatable)
    {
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
                // `Pair` and `Item` spans can be extended by `close_slot` over proved-irrelevant
                // trailing trivia (blank/comment lines at EOF, or blank lines trailing an
                // interior block scalar when `!repeatable`).
                YamlNodeKind::Pair | YamlNodeKind::Item => {
                    let contained = node.span.end <= effective_b
                        || ends_with_pair_or_item_eof_trivia(owned, effective_b, node)
                        || (!repeatable
                            && ends_with_block_trailing_blanks(owned, a, effective_b, node));
                    if !contained {
                        return false;
                    }
                }
                // Scalars, block scalars, flow collections, comments, and document-end tokens
                // must end strictly inside `[a, effective_b]`: any bytes after `effective_b`
                // belong to the node's own syntax (for example an unclosed quote, flow bracket,
                // multiline plain scalar continuation, or block scalar body).
                YamlNodeKind::DocumentEnd
                | YamlNodeKind::FlowMapping
                | YamlNodeKind::FlowPair
                | YamlNodeKind::FlowSequence
                | YamlNodeKind::Scalar(_)
                | YamlNodeKind::BlockScalar
                | YamlNodeKind::Comment => {
                    if node.span.end > effective_b {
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
    let span = normalize_shifted_span(&owned.skeleton.text, span, true);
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
    (span.start == span.end || text_is_safe_for_neutral(text))
        && neutral_manifest_in_safe_text(text, chunks, span, repeatable)
}

/// [`neutral_manifest`] for text that [`text_is_safe_for_neutral`] accepted.
#[must_use]
pub fn neutral_manifest_in_safe_text(
    text: &str,
    chunks: &[ManifestChunk<'_>],
    span: Span,
    repeatable: bool,
) -> bool {
    let span = past_trailing_spaces(text, span, repeatable);
    let span = normalize_shifted_span(text, span, repeatable);
    let Span { start: a, end: b } = span;
    if a > b || b > text.len() {
        return false;
    }
    if a == b {
        return true;
    }
    if !has_whole_line_bounds(text, span, repeatable) {
        return false;
    }
    let Some(slice) = text.get(a..b) else {
        return false;
    };
    let has_sep_in_span = slice.lines().any(|line| line.starts_with("---"));
    if !has_sep_in_span {
        return neutral_single_chunk_manifest(text, chunks, span, repeatable);
    }
    // Two such regions side by side each leave the other's separator, and both together none.
    !separated_at_both_ends(slice)
        && neutral_multi_chunk_manifest(text, chunks, span, slice, repeatable)
}

/// Whether separators are the first and the last thing in `region`. They can be the same one.
fn separated_at_both_ends(region: &str) -> bool {
    let blank = |text: &str| text.chars().all(helm_schema_goyaml::stages::is_space);
    region
        .trim_start_matches(helm_schema_goyaml::stages::is_space)
        .starts_with("---")
        && split_manifest_ranges(region)
            .last()
            .and_then(|last| region.get(last.start..last.end))
            .is_some_and(blank)
}

/// Splits `text` using Helm 4.3.3's exact `SplitManifests` separator grammar:
/// `(?m)^---[ \t]*` over `text.trim_start_matches(is_space)`.
#[must_use]
pub fn split_manifest_ranges(text: &str) -> Vec<Span> {
    helm_schema_goyaml::stages::split_manifest_ranges(text)
        .into_iter()
        .map(|range| Span::new(range.start, range.end))
        .collect()
}

#[derive(Clone, Copy)]
enum ChunkTrailingMode {
    /// No block scalars in chunk: trailing ASCII space/newline differences do not affect YAML.
    NoBlocks,
    /// Only `Chomping::Strip` block scalars: trailing newline count does not affect YAML.
    StripBlocks,
    /// `Chomping::Keep`/`Chomping::Clip` block scalar or unparsed chunk: require exact equality.
    Exact,
}

fn non_empty_chunk_slices(text: &str) -> Vec<(Span, usize, &str)> {
    split_manifest_ranges(text)
        .into_iter()
        .filter_map(|scope| {
            let trimmed = text
                .get(scope.start..scope.end)?
                .trim_start_matches(helm_schema_goyaml::stages::is_space);
            (!trimmed.is_empty()).then_some((scope, scope.end - trimmed.len(), trimmed))
        })
        .collect()
}

fn chunk_trailing_mode(chunks: &[ManifestChunk<'_>], offset: usize) -> ChunkTrailingMode {
    let Some(chunk) = chunks.iter().find(|chunk| chunk.offset == offset) else {
        return ChunkTrailingMode::Exact;
    };
    if chunk.ownership.blocks.is_empty() {
        ChunkTrailingMode::NoBlocks
    } else if chunk
        .ownership
        .blocks
        .iter()
        .any(|block| block.header.chomping != Chomping::Strip)
    {
        ChunkTrailingMode::Exact
    } else {
        ChunkTrailingMode::StripBlocks
    }
}

fn chunk_slice_matches(expected: &str, actual: &str, mode: ChunkTrailingMode) -> bool {
    if expected == actual {
        return true;
    }
    match mode {
        ChunkTrailingMode::Exact => false,
        ChunkTrailingMode::StripBlocks => {
            expected.trim_end_matches('\n') == actual.trim_end_matches('\n')
        }
        ChunkTrailingMode::NoBlocks => {
            expected.trim_end_matches([' ', '\n']) == actual.trim_end_matches([' ', '\n'])
        }
    }
}

fn manifest_chunks_match(expected: &[(&str, ChunkTrailingMode)], actual: &[&str]) -> bool {
    expected.len() == actual.len()
        && expected
            .iter()
            .zip(actual)
            .all(|(&(exp, mode), &act)| chunk_slice_matches(exp, act, mode))
}

fn render_manifest_without(text: &str, a: usize, b: usize) -> Option<String> {
    let prefix = text.get(..a)?;
    let suffix = text.get(b..)?;
    let mut out = String::with_capacity(prefix.len() + suffix.len());
    out.push_str(prefix);
    out.push_str(suffix);
    Some(out)
}

fn render_manifest_doubled(text: &str, a: usize, b: usize) -> Option<String> {
    let prefix = text.get(..a)?;
    let mid = text.get(a..b)?;
    let suffix = text.get(b..)?;
    let mut out = String::with_capacity(prefix.len() + mid.len() * 2 + suffix.len());
    out.push_str(prefix);
    out.push_str(mid);
    out.push_str(mid);
    out.push_str(suffix);
    Some(out)
}

fn verify_unchanged_manifest_split(
    text: &str,
    chunks: &[ManifestChunk<'_>],
    span: Span,
    repeatable: bool,
) -> bool {
    let base_slices = non_empty_chunk_slices(text);
    let expected: Vec<(&str, ChunkTrailingMode)> = base_slices
        .iter()
        .map(|&(_, offset, slice)| (slice, chunk_trailing_mode(chunks, offset)))
        .collect();
    let Some(text_0) = render_manifest_without(text, span.start, span.end) else {
        return false;
    };
    let actual_0: Vec<&str> = non_empty_chunk_slices(&text_0)
        .into_iter()
        .map(|(_, _, slice)| slice)
        .collect();
    if !manifest_chunks_match(&expected, &actual_0) {
        return false;
    }
    if repeatable {
        let Some(text_2) = render_manifest_doubled(text, span.start, span.end) else {
            return false;
        };
        let actual_2: Vec<&str> = non_empty_chunk_slices(&text_2)
            .into_iter()
            .map(|(_, _, slice)| slice)
            .collect();
        if !manifest_chunks_match(&expected, &actual_2) {
            return false;
        }
    }
    true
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
        // Outside every parsed chunk: neutral only if purely ASCII YAML whitespace and
        // `SplitManifests` yields identical chunks across 0 (and 2) copies.
        return text
            .get(a..b)
            .is_some_and(|slice| slice.bytes().all(is_ascii_yaml_space))
            && verify_unchanged_manifest_split(text, chunks, span, repeatable);
    };
    if overlapping.len() > 1 || a < chunk.scope.start || b > chunk.scope.end {
        return false;
    }
    if b <= chunk.offset {
        // Whitespace strictly before the chunk's first non-whitespace byte: neutral only if
        // `SplitManifests` yields identical chunks across 0 (and 2) copies.
        return text
            .get(a..b)
            .is_some_and(|slice| slice.bytes().all(is_ascii_yaml_space))
            && (!repeatable || byte_column(text, chunk.offset) == 0)
            && verify_unchanged_manifest_split(text, chunks, span, repeatable);
    }
    let content_end = trimmed_end(text, chunk.offset, chunk.scope.end);
    let local_a = a.saturating_sub(chunk.offset);
    let mut local_b = b.saturating_sub(chunk.offset);
    if a < chunk.offset
        && b >= chunk.offset
        && text.as_bytes().get(a) == Some(&b'\n')
        && text.as_bytes().get(b) == Some(&b'\n')
        && (!repeatable || text.get(a..chunk.offset) == Some("\n"))
    {
        local_b = (local_b + 1).min(chunk.ownership.skeleton.text.len());
    }
    // Whenever `span` touches the chunk's leading or trailing content boundary, verify against
    // Helm's actual `SplitManifests` splitter that 0-copy (and 2-copy) produce the exact same
    // neighboring chunks and the exact reduced local edit on this chunk.
    if (a <= chunk.offset || b >= content_end)
        && !verify_single_chunk_manifest_split(
            text,
            chunks,
            chunk,
            span,
            Span::new(local_a, local_b),
            content_end,
            repeatable,
        )
    {
        return false;
    }
    neutral_in_safe_text(chunk.ownership, Span::new(local_a, local_b), repeatable)
}

fn verify_single_chunk_manifest_split(
    text: &str,
    chunks: &[ManifestChunk<'_>],
    chunk: &ManifestChunk<'_>,
    span: Span,
    local: Span,
    content_end: usize,
    repeatable: bool,
) -> bool {
    let base_slices = non_empty_chunk_slices(text);
    let Some(target_idx) = base_slices
        .iter()
        .position(|&(_, offset, _)| offset == chunk.offset)
    else {
        return false;
    };
    let chunk_text = &chunk.ownership.skeleton.text;
    let target_mode = chunk_trailing_mode(chunks, chunk.offset);
    let whole_deleted = span.start <= chunk.offset && span.end >= content_end;
    let chunk_0 = (!whole_deleted)
        .then(|| render_manifest_without(chunk_text, local.start, local.end))
        .flatten();
    if !whole_deleted && chunk_0.is_none() {
        return false;
    }
    let mut expected_0: Vec<(&str, ChunkTrailingMode)> = Vec::with_capacity(base_slices.len());
    for (idx, &(_, offset, slice)) in base_slices.iter().enumerate() {
        if idx == target_idx {
            if let Some(ref edited) = chunk_0 {
                expected_0.push((edited.as_str(), target_mode));
            }
        } else {
            expected_0.push((slice, chunk_trailing_mode(chunks, offset)));
        }
    }
    let Some(text_0) = render_manifest_without(text, span.start, span.end) else {
        return false;
    };
    let actual_0: Vec<&str> = non_empty_chunk_slices(&text_0)
        .into_iter()
        .map(|(_, _, slice)| slice)
        .collect();
    if !manifest_chunks_match(&expected_0, &actual_0) {
        return false;
    }
    if repeatable {
        let Some(chunk_2) = render_manifest_doubled(chunk_text, local.start, local.end) else {
            return false;
        };
        let mut expected_2: Vec<(&str, ChunkTrailingMode)> = Vec::with_capacity(base_slices.len());
        for (idx, &(_, offset, slice)) in base_slices.iter().enumerate() {
            if idx == target_idx {
                expected_2.push((chunk_2.as_str(), target_mode));
            } else {
                expected_2.push((slice, chunk_trailing_mode(chunks, offset)));
            }
        }
        let Some(text_2) = render_manifest_doubled(text, span.start, span.end) else {
            return false;
        };
        let actual_2: Vec<&str> = non_empty_chunk_slices(&text_2)
            .into_iter()
            .map(|(_, _, slice)| slice)
            .collect();
        if !manifest_chunks_match(&expected_2, &actual_2) {
            return false;
        }
    }
    true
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
            if !rest.bytes().all(|byte| matches!(byte, b' ' | b'\t')) {
                return false;
            }
        } else if line.starts_with("...") {
            return false;
        }
    }
    // Every parsed chunk must lie strictly outside `[a, b)` or completely inside `[a, b)` and
    // any chunk inside `[a, b)` must not contain a `...` document-end marker.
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
    // Partition ALL non-empty `SplitManifests` slices (including comment-only chunks) into
    // strictly before, strictly inside, and strictly after `[a, b)`.
    let base_slices = non_empty_chunk_slices(text);
    let mut before: Vec<(&str, ChunkTrailingMode)> = Vec::new();
    let mut inside: Vec<(&str, ChunkTrailingMode)> = Vec::new();
    let mut after: Vec<(&str, ChunkTrailingMode)> = Vec::new();
    for (scope, offset, chunk_slice) in base_slices {
        let content_end = trimmed_end(text, offset, scope.end);
        let mode = chunk_trailing_mode(chunks, offset);
        if content_end <= a {
            before.push((chunk_slice, mode));
        } else if a <= offset && content_end <= b {
            inside.push((chunk_slice, mode));
        } else if offset >= b {
            after.push((chunk_slice, mode));
        } else {
            return false;
        }
    }
    // Verify 0-copy chunking against Helm's actual `SplitManifests` splitter.
    let Some(text_0) = render_manifest_without(text, a, b) else {
        return false;
    };
    let mut expected_0 = Vec::with_capacity(before.len() + after.len());
    expected_0.extend_from_slice(&before);
    expected_0.extend_from_slice(&after);
    let actual_0: Vec<&str> = non_empty_chunk_slices(&text_0)
        .into_iter()
        .map(|(_, _, s)| s)
        .collect();
    if !manifest_chunks_match(&expected_0, &actual_0) {
        return false;
    }
    // Verify 2-copy chunking when repeatable.
    if repeatable {
        let Some(text_2) = render_manifest_doubled(text, a, b) else {
            return false;
        };
        let mut expected_2 = Vec::with_capacity(before.len() + inside.len() * 2 + after.len());
        expected_2.extend_from_slice(&before);
        expected_2.extend_from_slice(&inside);
        expected_2.extend_from_slice(&inside);
        expected_2.extend_from_slice(&after);
        let actual_2: Vec<&str> = non_empty_chunk_slices(&text_2)
            .into_iter()
            .map(|(_, _, s)| s)
            .collect();
        if !manifest_chunks_match(&expected_2, &actual_2) {
            return false;
        }
    }
    true
}

/// A span that a rendered text holds once, not at all, or, when `repeatable`, any number of times.
#[derive(Clone, Copy, Debug)]
pub struct OptionalSpan {
    /// The bytes in the text that holds every span once.
    pub span: Span,
    /// Whether copies of the span can follow each other.
    pub repeatable: bool,
}

/// Which of `optional` are pieces of the text of a block scalar whose absence, together with that
/// of any others, moves no node of the document: the reader finds the block scalar in the same
/// place, or refuses the text.
///
/// `optional` holds every optional span of the text; two of them are disjoint or one encloses the
/// other. A line is content of the block scalar as long as its indentation is printed. So a piece
/// can be missing if it is made of whole lines, or if it begins behind the indentation of its
/// line and ends inside a line, and whatever prints that indentation, when it is optional too,
/// begins behind one itself.
#[must_use]
pub fn neutral_block_text(owned: &YamlOwnership, optional: &[OptionalSpan]) -> Vec<bool> {
    let text = &owned.skeleton.text;
    let mut accepted = vec![false; optional.len()];
    if !text_is_safe_for_neutral(text) {
        return accepted;
    }
    for block in &owned.blocks {
        let Some(node) = owned.nodes.get(block.node).filter(|node| !node.key) else {
            continue;
        };
        let Some(content) = BlockContent::of(text, node.span) else {
            continue;
        };
        let mut inside: Vec<usize> = (0..optional.len())
            .filter(|&index| {
                optional
                    .get(index)
                    .is_some_and(|piece| content.holds(text, piece.span))
            })
            .collect();
        inside.sort_by_key(|&index| optional.get(index).map(|piece| piece.span.start));
        let mut anchored = vec![false; optional.len()];
        for &index in &inside {
            let Some(&OptionalSpan { span, repeatable }) = optional.get(index) else {
                continue;
            };
            let behind_indentation =
                content
                    .indentation_before(text, span.start)
                    .is_some_and(|indentation| {
                        optional.iter().zip(&anchored).all(|(other, &anchored)| {
                            let encloses =
                                other.span.start <= span.start && span.end <= other.span.end;
                            let apart = other.span.end <= indentation.start
                                || indentation.end <= other.span.start;
                            encloses || apart || anchored
                        })
                    })
                    && (!repeatable || content.indented_after(text, span));
            if let Some(slot) = anchored.get_mut(index) {
                *slot = behind_indentation;
            }
            if let Some(slot) = accepted.get_mut(index) {
                *slot = has_whole_line_bounds(text, span, repeatable)
                    || behind_indentation && text.as_bytes().get(span.end - 1) != Some(&b'\n');
            }
        }
    }
    accepted
}

/// The lines of a block scalar behind its header.
struct BlockContent {
    /// From the line break that ends the header line to the end of the last line.
    span: Span,
    /// The indentation the reader detects on the first line that is not blank.
    indentation: usize,
}

impl BlockContent {
    fn of(text: &str, block: Span) -> Option<Self> {
        let blank = |line: &&str| line.trim_end_matches('\n').bytes().all(|byte| byte == b' ');
        let header = text.get(block.start..block.end)?.find('\n')?;
        let start = block.start + header;
        let indentation = text
            .get(start + 1..block.end)?
            .lines()
            .find(|line| !blank(line))
            .map(|line| line.len() - line.trim_start_matches(' ').len())?;
        (indentation > 0).then_some(Self {
            span: Span::new(start, block.end),
            indentation,
        })
    }

    fn holds(&self, text: &str, piece: Span) -> bool {
        let last_break = text.as_bytes().get(self.span.end) == Some(&b'\n');
        piece.start < piece.end
            && self.span.start <= piece.start
            && piece.end <= self.span.end + usize::from(last_break)
    }

    /// The line break and the spaces that make the line of `at` content, if `at` stands behind them.
    fn indentation_before(&self, text: &str, at: usize) -> Option<Span> {
        let line_break = text.get(..at)?.rfind('\n')?;
        let end = line_break + 1 + self.indentation;
        (self.span.start <= line_break
            && end <= at
            && text
                .get(line_break + 1..end)?
                .bytes()
                .all(|byte| byte == b' '))
        .then_some(Span::new(line_break, end))
    }

    /// Whether a copy of `piece` behind another one begins behind an indentation again.
    fn indented_after(&self, text: &str, piece: Span) -> bool {
        text.get(piece.start..piece.end).is_some_and(|copy| {
            copy.rsplit_once('\n').is_none_or(|(_, tail)| {
                tail.len() >= self.indentation
                    && tail.bytes().take(self.indentation).all(|byte| byte == b' ')
            })
        })
    }
}

/// Rejects chunks where go-yaml closed the first document before EOF (for example a root
/// collection at column > 0 followed by a line at a smaller column), because unparsed trailing
/// content can interact with removal or duplication (caught by Law R fuzzing).
fn has_trailing_unparsed_content(owned: &YamlOwnership) -> bool {
    owned
        .nodes
        .first()
        .and_then(|doc| owned.skeleton.text.get(doc.span.end..))
        .is_some_and(|trailing| {
            trailing.lines().any(|line| {
                let trimmed = line.trim();
                !trimmed.is_empty() && !trimmed.starts_with('#')
            })
        })
}

/// Whether `text` holds only characters and lines the certificate can reason about.
#[must_use]
pub fn text_is_safe_for_neutral(text: &str) -> bool {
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

/// Moves the bounds of a span over the spaces that end their lines (`{{ end }} ` or
/// `{{ if }} {{/* */}}`). Behind other text of the line such spaces are part of no path, so the
/// text has the same nodes without either span. They can end the last line of a block scalar
/// that stands before them; that changes its value only. A span that ends on a line without text
/// took the break of the line it begins in along: the one behind the spaces may be missing too.
fn past_trailing_spaces(text: &str, span: Span, repeatable: bool) -> Span {
    if span.start >= span.end || has_whole_line_bounds(text, span, repeatable) {
        return span;
    }
    let line_end = |at: usize| {
        let rest = text.get(at..)?;
        let spaces = rest.len() - rest.trim_start_matches(' ').len();
        matches!(rest.as_bytes().get(spaces), None | Some(&b'\n')).then_some(at + spaces)
    };
    let behind_text = |at: usize| {
        text.get(..at)
            .and_then(|before| before.trim_end_matches(' ').bytes().next_back())
            .is_some_and(|byte| !is_ascii_yaml_space(byte))
    };
    match (line_end(span.start), line_end(span.end)) {
        (Some(start), Some(end)) if behind_text(span.start) && behind_text(span.end) => {
            Span::new(start, end)
        }
        _ => span,
    }
}

/// Shifts a span whose start and end both sit after the same `k > 0` leading spaces on a line
/// back by `k` bytes (`P (X P)^n == (P X)^n P` for every copy count `n >= 0`).
fn normalize_shifted_span(text: &str, span: Span, repeatable: bool) -> Span {
    let Span { start: a, end: b } = span;
    if a >= b || b > text.len() || has_whole_line_bounds(text, span, repeatable) {
        return span;
    }
    let bytes = text.as_bytes();
    if a == 0 || bytes.get(a - 1) != Some(&b' ') {
        return span;
    }
    let line_start = text
        .get(..a)
        .and_then(|prefix| prefix.rfind('\n').map(|idx| idx + 1))
        .unwrap_or(0);
    let shift = a - line_start;
    if shift == 0 || b < a + shift + 1 || bytes.get(b - shift - 1) != Some(&b'\n') {
        return span;
    }
    let Some(lead) = bytes.get(line_start..a) else {
        return span;
    };
    let Some(trail) = bytes.get(b - shift..b) else {
        return span;
    };
    if lead.iter().all(|&byte| byte == b' ') && trail == lead {
        Span::new(line_start, b - shift)
    } else {
        span
    }
}

/// Returns whether a `Pair` or `Item` starting in `[a, effective_b)` extends to EOF solely
/// because go-yaml's `close_slot` absorbed trailing blank and `#`-comment lines at stream end.
fn ends_with_pair_or_item_eof_trivia(
    owned: &YamlOwnership,
    effective_b: usize,
    node: &YamlNode,
) -> bool {
    let text = &owned.skeleton.text;
    if !matches!(node.kind, YamlNodeKind::Pair | YamlNodeKind::Item)
        || node.span.end != text.len()
        || effective_b == 0
        || node.span.end <= effective_b
        || text.as_bytes().get(effective_b - 1) != Some(&b'\n')
    {
        return false;
    }
    let no_non_comment_after = !owned
        .nodes
        .iter()
        .any(|other| other.span.start >= effective_b && other.kind != YamlNodeKind::Comment);
    no_non_comment_after
        && text.get(effective_b..).is_some_and(|tail| {
            tail.lines().all(|line| {
                let trimmed = line.trim_start_matches([' ', '\t']);
                trimmed.is_empty() || trimmed.starts_with('#')
            })
        })
}

/// Returns whether a `Pair` or `Item` starting in `[a, effective_b)` extends past `effective_b`
/// solely due to trailing blank lines owned by a block scalar inside the span (go-yaml includes
/// following blank lines when closing the enclosing slot).
fn ends_with_block_trailing_blanks(
    owned: &YamlOwnership,
    a: usize,
    effective_b: usize,
    node: &YamlNode,
) -> bool {
    if !matches!(node.kind, YamlNodeKind::Pair | YamlNodeKind::Item)
        || effective_b == 0
        || node.span.end <= effective_b
    {
        return false;
    }
    let text = &owned.skeleton.text;
    if text.as_bytes().get(effective_b - 1) != Some(&b'\n') {
        return false;
    }
    let Some(tail) = text.get(effective_b..node.span.end) else {
        return false;
    };
    if tail.is_empty()
        || !tail
            .bytes()
            .all(|byte| matches!(byte, b' ' | b'\t' | b'\n'))
    {
        return false;
    }
    let no_nodes_in_tail = !owned.nodes.iter().any(|other| {
        effective_b <= other.span.start
            && other.span.start < node.span.end
            && other.kind != YamlNodeKind::Comment
    });
    no_nodes_in_tail
        && owned.blocks.iter().any(|blk| {
            owned.nodes.get(blk.node).is_some_and(|blk_node| {
                a <= blk_node.span.start
                    && blk_node.span.end <= effective_b
                    && text
                        .get(blk_node.span.end..node.span.end)
                        .is_some_and(|gap| {
                            gap.bytes().all(|byte| matches!(byte, b' ' | b'\t' | b'\n'))
                        })
            })
        })
}

/// Whether `span` is made of whole lines, with the line break behind each or the one before each.
///
/// A span that ends behind a line break has to begin a line. Otherwise it takes the break of the
/// line it begins in along, and the line behind it continues that one as soon as the next line
/// break is missing with another span.
fn has_whole_line_bounds(text: &str, span: Span, repeatable: bool) -> bool {
    let bytes = text.as_bytes();
    let begins_line = span.start == 0 || bytes.get(span.start - 1) == Some(&b'\n');
    let ends_line = bytes.get(span.end.saturating_sub(1)) == Some(&b'\n');
    let ends_text = span.end == text.len();
    let between_breaks = bytes.get(span.start) == Some(&b'\n')
        && !ends_line
        && (ends_text || bytes.get(span.end) == Some(&b'\n'));
    begins_line && (ends_line || ends_text && !repeatable) || between_breaks
}

fn block_scalar_boundary_hazard(owned: &YamlOwnership, span: Span, repeatable: bool) -> bool {
    if owned.blocks.is_empty() {
        return false;
    }
    let text = &owned.skeleton.text;
    let Span { start: a, end: b } = span;
    let slice = text.get(a..b).unwrap_or_default();
    let content_slice = slice.strip_prefix('\n').unwrap_or(slice);
    let first_line_trimmed = content_slice
        .lines()
        .next()
        .map(|line| line.trim_start_matches([' ', '\t']));
    let span_starts_with_blank = first_line_trimmed.is_some_and(str::is_empty);
    let span_starts_with_comment = first_line_trimmed.is_some_and(|line| line.starts_with('#'));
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
        // Likewise, if removing `[a, b)` exposes a blank line or `#` comment right after
        // `prev_node`, keep conservative so `prev_node` cannot absorb it as block content.
        let bytes = text.as_bytes();
        let after_b = if bytes.get(a) == Some(&b'\n') && bytes.get(b) == Some(&b'\n') {
            b + 1
        } else {
            b
        };
        let after_starts_with_blank_or_comment = text
            .get(after_b..)
            .and_then(|rest| rest.lines().next())
            .is_some_and(|line| {
                let trimmed = line.trim_start_matches([' ', '\t']);
                trimmed.is_empty() || trimmed.starts_with('#')
            });
        if !span_has_non_comment
            || (block.header.chomping == Chomping::Keep && span_starts_with_blank)
            || after_starts_with_blank_or_comment
            || content_slice.lines().any(|line| {
                !line.is_empty() && line.bytes().all(|byte| matches!(byte, b' ' | b'\t'))
            })
        {
            return true;
        }
    }

    // For repeatable spans, if the last non-comment node inside `[a, b)` is a `BlockScalar`:
    // - an indented `#` comment at the start of copy 2 can be absorbed as block content;
    // - for `Chomping::Keep`, a blank line at copy 2's start (or `\n`..`\n` join) appends a
    //   trailing newline to copy 1's decoded scalar. A body of whole lines can begin with an
    //   empty line, which `content_slice` no longer shows.
    let repeat_boundary_blank =
        span_starts_with_blank || (slice.starts_with('\n') && slice.ends_with('\n'));
    if repeatable && (repeat_boundary_blank || span_starts_with_comment) {
        let last_in_span = owned.nodes.iter().enumerate().rev().find(|(_, node)| {
            a <= node.span.start && node.span.start < b && node.kind != YamlNodeKind::Comment
        });
        if let Some((last_idx, last_node)) = last_in_span
            && last_node.kind == YamlNodeKind::BlockScalar
            && let Ok(pos) = owned.blocks.binary_search_by_key(&last_idx, |blk| blk.node)
            && let Some(block) = owned.blocks.get(pos)
            && (span_starts_with_comment || block.header.chomping == Chomping::Keep)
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

fn byte_column(text: &str, offset: usize) -> usize {
    text.get(..offset)
        .and_then(|prefix| prefix.rsplit('\n').next())
        .map_or(0, str::len)
}

fn trimmed_end(text: &str, start: usize, end: usize) -> usize {
    let slice = text.get(start..end).unwrap_or_default();
    start + slice.trim_end().len()
}
