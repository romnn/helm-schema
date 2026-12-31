//! Law R: `neutral` and `neutral_manifest` exhaustively verified against the pinned Go reader
//! (`goyamlsweep` `v2_batch` + `split_batch`) over 0, 1, and 2 copies and all subsets.

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use base64::Engine as _;
use color_eyre::eyre::{self, OptionExt as _};
use helm_schema_goyaml::stages::{SplitEvent, Splitter};
use helm_schema_syntax::{
    LayoutUncertainty, ManifestChunk, OptionalSpan, Skeleton, SkeletonSegment, Span, YamlOwnership,
    first_document_ownership, first_document_ownership_with_error_line, neutral,
    neutral_block_text, neutral_group_parent, neutral_manifest,
};
use indoc::indoc;
use serde_json::{Value, json};
use test_util::prelude::sim_assert_eq;

struct Oracle {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
}

impl Oracle {
    fn start() -> eyre::Result<Self> {
        let program = std::env::var_os("HELM_SCHEMA_GOYAMLSWEEP").map_or_else(
            || {
                test_util::scratch::target_dir()
                    .join(format!("goyamlsweep{}", std::env::consts::EXE_SUFFIX))
            },
            PathBuf::from,
        );
        let mut child = Command::new(program)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let input = child.stdin.take().ok_or_eyre("no oracle stdin")?;
        let output = BufReader::new(child.stdout.take().ok_or_eyre("no oracle stdout")?);
        Ok(Self {
            child,
            input: Some(input),
            output,
        })
    }

    fn request(&mut self, request: &Value) -> eyre::Result<Value> {
        let input = self.input.as_mut().ok_or_eyre("oracle closed")?;
        serde_json::to_writer(&mut *input, request)?;
        input.write_all(b"\n")?;
        input.flush()?;
        let mut line = String::new();
        if self.output.read_line(&mut line)? == 0 {
            eyre::bail!("oracle exited without a response");
        }
        Ok(serde_json::from_str(&line)?)
    }

    fn v2_batch(&mut self, inputs: &[&str]) -> eyre::Result<Vec<Value>> {
        if inputs.is_empty() {
            return Ok(Vec::new());
        }
        let encoded: Vec<String> = inputs
            .iter()
            .map(|text| base64::engine::general_purpose::STANDARD.encode(text.as_bytes()))
            .collect();
        let response = self.request(&json!({"op": "v2_batch", "data": encoded}))?;
        response
            .as_array()
            .cloned()
            .ok_or_eyre("v2_batch response is not an array")
    }

    fn split_batch(&mut self, inputs: &[&str]) -> eyre::Result<Vec<Vec<String>>> {
        if inputs.is_empty() {
            return Ok(Vec::new());
        }
        let response = self.request(&json!({"op": "split_batch", "data": inputs}))?;
        let replies = response
            .as_array()
            .ok_or_eyre("split_batch response is not an array")?;
        let mut result = Vec::with_capacity(replies.len());
        for reply in replies {
            let chunks = reply
                .as_array()
                .ok_or_eyre("split_batch entry is not an array")?
                .iter()
                .map(|item| {
                    item.as_str()
                        .map(str::to_owned)
                        .ok_or_eyre("split chunk is not a string")
                })
                .collect::<eyre::Result<Vec<_>>>()?;
            result.push(chunks);
        }
        Ok(result)
    }

    fn finish(mut self) -> eyre::Result<()> {
        self.input.take();
        let status = self.child.wait()?;
        if !status.success() {
            eyre::bail!("oracle exited {status}");
        }
        Ok(())
    }
}

impl Drop for Oracle {
    fn drop(&mut self) {
        self.input.take();
        if self.child.try_wait().is_ok_and(|status| status.is_none()) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// One scalar node extracted from Go's `probe.events`, with its structural path (sequence
/// indices wildcarded to `[*]`), role (key vs value), style, and decoded value.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ScalarPlacement {
    path: Vec<String>,
    is_key: bool,
    style: String,
    value: String,
}

enum EventFrame {
    Mapping {
        expect_key: bool,
        current_key: Option<String>,
    },
    Sequence,
}

/// Walks every non-empty scalar event in a Go `v2_batch` reply's `probe.events`, invoking
/// `visit(start_char_index, placement)` for each scalar.
fn walk_go_scalar_events(reply: &Value, mut visit: impl FnMut(usize, ScalarPlacement)) {
    let Some(events) = reply.pointer("/probe/events").and_then(Value::as_array) else {
        return;
    };
    let mut stack: Vec<EventFrame> = Vec::new();
    for event in events {
        let kind = event
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match kind {
            "mapping_start" => stack.push(EventFrame::Mapping {
                expect_key: true,
                current_key: None,
            }),
            "sequence_start" => stack.push(EventFrame::Sequence),
            "mapping_end" | "sequence_end" => {
                stack.pop();
                if let Some(EventFrame::Mapping {
                    expect_key,
                    current_key,
                }) = stack.last_mut()
                {
                    *expect_key = true;
                    *current_key = None;
                }
            }
            "scalar" => {
                if let Some((start_idx, placement)) = decode_scalar_event(event, &mut stack) {
                    visit(start_idx, placement);
                }
            }
            _ => {}
        }
    }
}

fn decode_scalar_event(
    event: &Value,
    stack: &mut [EventFrame],
) -> Option<(usize, ScalarPlacement)> {
    let value = event
        .get("value")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let style = event
        .get("style")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let start_idx = usize::try_from(
        event
            .pointer("/start/index")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    )
    .unwrap_or(0);
    let end_idx = usize::try_from(
        event
            .pointer("/end/index")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    )
    .unwrap_or(0);
    let is_implicit_null = value.is_empty() && start_idx == end_idx;
    let mut path = Vec::new();
    for frame in stack.iter() {
        match frame {
            EventFrame::Mapping {
                expect_key: _,
                current_key: Some(key),
            } => path.push(key.clone()),
            EventFrame::Mapping {
                expect_key: _,
                current_key: None,
            } => {}
            EventFrame::Sequence => path.push("[*]".to_owned()),
        }
    }
    let is_key = match stack.last_mut() {
        Some(EventFrame::Mapping {
            expect_key,
            current_key,
        }) => {
            if *expect_key {
                *current_key = Some(value.clone());
                *expect_key = false;
                path.push(value.clone());
                true
            } else {
                *expect_key = true;
                *current_key = None;
                false
            }
        }
        _ => false,
    };
    (!is_implicit_null).then_some((
        start_idx,
        ScalarPlacement {
            path,
            is_key,
            style,
            value,
        },
    ))
}

/// Extracts every non-empty scalar placement from a Go `v2_batch` reply.
/// Returns `None` if Go rejected the document with a parse/decode error.
fn go_scalar_placements(reply: &Value) -> eyre::Result<Option<Vec<ScalarPlacement>>> {
    let err = reply
        .pointer("/v2/error")
        .ok_or_eyre("missing /v2/error in oracle reply")?;
    if !err.is_null() {
        return Ok(None);
    }
    let mut placements = Vec::new();
    walk_go_scalar_events(reply, |_, placement| placements.push(placement));
    Ok(Some(placements))
}

fn parse_owned(text: &str) -> eyre::Result<YamlOwnership> {
    first_document_ownership(Skeleton {
        text: text.to_owned(),
        segments: Vec::new(),
    })
    .map_err(|err| eyre::eyre!("expected valid YAML skeleton ({err:?}):\n{text:?}"))
}

/// Splits `text` using the exact `Splitter` stage and records `(scope, offset, ownership)` for
/// each non-empty chunk, matching Helm's `SplitManifests`.
fn parse_manifest_chunks(text: &str) -> eyre::Result<Vec<(Span, usize, YamlOwnership)>> {
    // Replicate `manifest_chunk_ranges` + `chunk_skeleton` by finding chunk spans in `text`.
    let mut splitter = Splitter::default();
    let mut raw_chunks = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        for event in splitter.push(ch) {
            match event {
                SplitEvent::Text(chunk) => current.push_str(&chunk),
                SplitEvent::End => raw_chunks.push(std::mem::take(&mut current)),
            }
        }
    }
    for event in splitter.finish() {
        match event {
            SplitEvent::Text(chunk) => current.push_str(&chunk),
            SplitEvent::End => raw_chunks.push(std::mem::take(&mut current)),
        }
    }
    let mut parsed = Vec::new();
    for scope in helm_schema_syntax::split_manifest_ranges(text) {
        let slice = text.get(scope.start..scope.end).unwrap_or_default();
        let trimmed = slice.trim_start_matches(helm_schema_goyaml::stages::is_space);
        if trimmed.is_empty() {
            continue;
        }
        let offset = scope.end - trimmed.len();
        let owned = parse_owned(trimmed)?;
        parsed.push((scope, offset, owned));
    }
    sim_assert_eq!(have: parsed.len(), want: raw_chunks.len(), "chunk count for {text:?}");
    Ok(parsed)
}

/// Renders a marked document by repeating each group `counts[i]` times. `groups` holds a group
/// before the ones inside it.
fn render_with_counts(text: &str, groups: &[Span], counts: &[usize]) -> String {
    fn render(text: &str, within: Span, groups: &[(Span, usize)], out: &mut String) {
        let mut at = within.start;
        let mut rest = groups;
        while let Some((&(span, count), behind)) = rest.split_first() {
            let inside = behind.partition_point(|(other, _)| other.start < span.end);
            let (inside, behind) = behind.split_at(inside);
            out.push_str(text.get(at..span.start).unwrap_or_default());
            for _ in 0..count {
                render(text, span, inside, out);
            }
            at = span.end;
            rest = behind;
        }
        out.push_str(text.get(at..within.end).unwrap_or_default());
    }
    let groups: Vec<(Span, usize)> = groups.iter().copied().zip(counts.iter().copied()).collect();
    let mut out = String::new();
    render(text, Span::new(0, text.len()), &groups, &mut out);
    out
}

/// How the lines of a block scalar are compared.
#[derive(Clone, Copy)]
enum BlockLines {
    Exactly,
    /// Only paths are certified, not values: the spaces of an optional region can end the last
    /// line of a block scalar before it.
    WithoutTrailingSpaces,
    /// The region is a piece of a block scalar's text.
    NotAtAll,
}

impl BlockLines {
    fn compared(self, placement: &ScalarPlacement) -> ScalarPlacement {
        let mut placement = placement.clone();
        if matches!(placement.style.as_str(), "literal" | "folded") {
            match self {
                Self::Exactly => {}
                Self::WithoutTrailingSpaces => {
                    placement.value = placement
                        .value
                        .split('\n')
                        .map(|line| line.trim_end_matches(' '))
                        .collect::<Vec<_>>()
                        .join("\n");
                }
                Self::NotAtAll => placement.value.clear(),
            }
        }
        placement
    }
}

/// Which regions a certificate accepts, and what it promises about block scalars.
struct Certificate<'a> {
    accepts: &'a dyn Fn(Span, bool) -> bool,
    /// Whether one loop may print both regions, in any order.
    one_loop: &'a dyn Fn(Span, Span) -> bool,
    block_lines: BlockLines,
}

/// How often each region is printed: a region inside others as often as all of them together.
fn printed_counts(groups: &[Span], counts: &[usize]) -> Vec<usize> {
    groups
        .iter()
        .map(|group| {
            groups
                .iter()
                .zip(counts)
                .filter(|(outer, _)| outer.start <= group.start && group.end <= outer.end)
                .map(|(_, count)| count)
                .product()
        })
        .collect()
}

/// Checks Law R for one single-document variant against the baseline full-parse Go placements.
///
/// Every placement from `base_outside` (nodes outside every group) and `base_by_group[g]`
/// (multiplied by how often `g` is printed) must match the multiset of Go's placements on `variant`.
fn check_variant_against_base(
    label: &str,
    variant: &str,
    reply: &Value,
    base_outside: &[ScalarPlacement],
    base_by_group: &[Vec<ScalarPlacement>],
    counts: &[usize],
    block_lines: BlockLines,
) -> eyre::Result<()> {
    let Some(actual) = go_scalar_placements(reply)? else {
        // Go rejected this variant; Law R requires every accepted parse to preserve paths.
        return Ok(());
    };
    let mut expected: BTreeMap<ScalarPlacement, usize> = BTreeMap::new();
    for item in base_outside {
        *expected.entry(block_lines.compared(item)).or_default() += 1;
    }
    for (group_items, &count) in base_by_group.iter().zip(counts) {
        if count > 0 {
            for item in group_items {
                *expected.entry(block_lines.compared(item)).or_default() += count;
            }
        }
    }
    let mut got: BTreeMap<ScalarPlacement, usize> = BTreeMap::new();
    for item in &actual {
        *got.entry(block_lines.compared(item)).or_default() += 1;
    }
    if got != expected {
        eyre::bail!(
            "Law R violation in {label} (counts={counts:?}):\nvariant:\n{variant:?}\nexpected: {expected:?}\ngot:      {got:?}"
        );
    }
    Ok(())
}

/// Partitions baseline Go placements into outside-all-groups vs per-group using each event's
/// character offset in the full document.
fn partition_base_placements(
    text: &str,
    groups: &[Span],
    reply: &Value,
) -> (Vec<ScalarPlacement>, Vec<Vec<ScalarPlacement>>) {
    let byte_to_char =
        |byte_offset: usize| text.get(..byte_offset).map_or(0, |s| s.chars().count());
    let char_groups: Vec<(usize, usize)> = groups
        .iter()
        .map(|span| (byte_to_char(span.start), byte_to_char(span.end)))
        .collect();
    let mut outside = Vec::new();
    let mut by_group: Vec<Vec<ScalarPlacement>> = vec![Vec::new(); groups.len()];
    walk_go_scalar_events(reply, |start_idx, placement| {
        if let Some((g_idx, _)) = char_groups
            .iter()
            .enumerate()
            .filter(|&(_, &(ga, gb))| ga <= start_idx && start_idx < gb)
            .min_by_key(|&(_, &(ga, gb))| gb - ga)
        {
            if let Some(slot) = by_group.get_mut(g_idx) {
                slot.push(placement);
            }
        } else {
            outside.push(placement);
        }
    });
    (outside, by_group)
}

fn extract_marked_groups(marked: &str) -> eyre::Result<(String, Vec<Span>)> {
    let mut text = String::new();
    let mut groups: Vec<Span> = Vec::new();
    let mut open = Vec::new();
    let mut remaining = marked;
    while let Some(at) = remaining
        .find("[[")
        .into_iter()
        .chain(remaining.find("]]"))
        .min()
    {
        let (piece, bracket) = remaining.split_at(at);
        text.push_str(piece);
        if bracket.starts_with("[[") {
            open.push(groups.len());
            groups.push(Span::new(text.len(), text.len()));
        } else {
            let group = open
                .pop()
                .and_then(|index: usize| groups.get_mut(index))
                .ok_or_eyre("]] without [[")?;
            group.end = text.len();
        }
        remaining = bracket.get(2..).unwrap_or_default();
    }
    eyre::ensure!(open.is_empty(), "missing ]]");
    text.push_str(remaining);
    Ok((text, groups))
}

struct GroupVerificationCounts {
    accepted: usize,
    refused: usize,
    variants: usize,
    interleavings: usize,
}

fn verify_doc_groups_against_go(
    oracle: &mut Oracle,
    label: &str,
    text: &str,
    owned: &YamlOwnership,
    groups: &[Span],
    base_reply: &Value,
    check_interleavings: bool,
) -> eyre::Result<GroupVerificationCounts> {
    verify_certified_groups_against_go(
        oracle,
        label,
        text,
        groups,
        base_reply,
        check_interleavings,
        &Certificate {
            accepts: &|span, repeatable| neutral(owned, span, repeatable),
            one_loop: &|one, other| {
                let parent = neutral_group_parent(owned, one);
                parent.is_some() && parent == neutral_group_parent(owned, other)
            },
            block_lines: BlockLines::Exactly,
        },
    )
}

fn verify_certified_groups_against_go(
    oracle: &mut Oracle,
    label: &str,
    text: &str,
    groups: &[Span],
    base_reply: &Value,
    check_interleavings: bool,
    certificate: &Certificate<'_>,
) -> eyre::Result<GroupVerificationCounts> {
    let (base_outside, base_by_group) = partition_base_placements(text, groups, base_reply);
    let mut accepted_once = Vec::new();
    let mut accepted_repeat = Vec::new();
    let mut refused = 0_usize;
    for (idx, &span) in groups.iter().enumerate() {
        if (certificate.accepts)(span, false) {
            accepted_once.push(idx);
        } else {
            refused += 1;
        }
        if (certificate.accepts)(span, true) {
            accepted_repeat.push(idx);
        }
    }
    let mut batch_texts = Vec::new();
    let mut batch_counts = Vec::new();
    for mask in 0..(1_usize << accepted_once.len()) {
        let mut counts = vec![1_usize; groups.len()];
        for (bit, &group_idx) in accepted_once.iter().enumerate() {
            if let Some(slot) = counts.get_mut(group_idx) {
                *slot = usize::from((mask & (1 << bit)) != 0);
            }
        }
        batch_texts.push(render_with_counts(text, groups, &counts));
        batch_counts.push(counts);
    }
    for &group_idx in &accepted_repeat {
        let mut counts = vec![1_usize; groups.len()];
        if let Some(slot) = counts.get_mut(group_idx) {
            *slot = 2;
        }
        batch_texts.push(render_with_counts(text, groups, &counts));
        batch_counts.push(counts);
    }
    if check_interleavings && accepted_repeat.len() >= 2 {
        let mut counts = vec![1_usize; groups.len()];
        for &group_idx in &accepted_repeat {
            if let Some(slot) = counts.get_mut(group_idx) {
                *slot = 2;
            }
        }
        batch_texts.push(render_with_counts(text, groups, &counts));
        batch_counts.push(counts);
    }
    let refs: Vec<&str> = batch_texts.iter().map(String::as_str).collect();
    let replies = oracle.v2_batch(&refs)?;
    for ((variant, counts), reply) in batch_texts.iter().zip(&batch_counts).zip(&replies) {
        check_variant_against_base(
            label,
            variant,
            reply,
            &base_outside,
            &base_by_group,
            &printed_counts(groups, counts),
            certificate.block_lines,
        )?;
    }
    let interleavings = if check_interleavings {
        verify_adjacent_interleavings(
            oracle,
            label,
            text,
            groups,
            &base_outside,
            &base_by_group,
            certificate,
        )?
    } else {
        0
    };
    Ok(GroupVerificationCounts {
        accepted: accepted_once.len(),
        refused,
        variants: batch_texts.len(),
        interleavings,
    })
}

/// Prints two bodies of one loop, which stand one behind the other, in both orders.
fn verify_adjacent_interleavings(
    oracle: &mut Oracle,
    label: &str,
    text: &str,
    groups: &[Span],
    base_outside: &[ScalarPlacement],
    base_by_group: &[Vec<ScalarPlacement>],
    certificate: &Certificate<'_>,
) -> eyre::Result<usize> {
    let mut checked = 0_usize;
    for &one in groups {
        for (index, &other) in groups.iter().enumerate() {
            if one.end != other.start
                || !(certificate.accepts)(one, true)
                || !(certificate.accepts)(other, true)
                || !(certificate.one_loop)(one, other)
            {
                continue;
            }
            let piece = |span: Span| text.get(span.start..span.end).unwrap_or_default();
            let interleaved = [
                piece(Span::new(0, one.start)),
                piece(other),
                piece(one),
                piece(other),
                piece(Span::new(other.end, text.len())),
            ]
            .concat();
            let mut counts = vec![1_usize; groups.len()];
            if let Some(slot) = counts.get_mut(index) {
                *slot = 2;
            }
            let reply = oracle
                .v2_batch(&[interleaved.as_str()])?
                .into_iter()
                .next()
                .ok_or_eyre("missing interleaved reply")?;
            check_variant_against_base(
                label,
                &interleaved,
                &reply,
                base_outside,
                base_by_group,
                &printed_counts(groups, &counts),
                certificate.block_lines,
            )?;
            checked += 1;
        }
    }
    Ok(checked)
}

#[test]
fn ownership_error_reports_go_yaml_line_number() {
    let broken = indoc! {"
        a: 1
        b: [
        c: 2
    "};
    let err = first_document_ownership_with_error_line(Skeleton {
        text: broken.to_owned(),
        segments: Vec::new(),
    })
    .expect_err("unterminated flow sequence must fail parse");
    assert!(
        err.line.is_some_and(|line| line >= 2),
        "expected go-yaml error line >= 2, got {err:?}"
    );
}

/// go-yaml names no position for a character it forbids. Whoever looks for the arm that printed it
/// needs one.
#[test]
fn ownership_error_says_where_a_forbidden_character_stands() {
    for text in [
        indoc! {"
        a: 1
        \u{c}
        b: 2
    "},
        indoc! {"
        \u{e4}: 1
        b: \u{7}
    "},
    ] {
        let err = first_document_ownership_with_error_line(Skeleton {
            text: text.to_owned(),
            segments: Vec::new(),
        })
        .expect_err("a control character must fail parse");
        sim_assert_eq!(have: err.offset, want: text.find(['\u{c}', '\u{7}']), "{text:?}");
    }
}

/// Only the caller knows what a hole prints, so a key a hole can complete to the merge key `<<` is
/// returned with the layout. A key spelled `<<` by literal bytes leaves the layout uncertain.
#[test]
fn a_computed_key_over_a_collection_is_left_to_the_caller() {
    let computed = |before: &str, after: &str| {
        let hole = Span::new(before.len(), before.len() + "00000000".len());
        let text = format!("{before}00000000{after}");
        let segments = [
            (Span::new(0, hole.start), false),
            (hole, true),
            (Span::new(hole.end, text.len()), false),
        ]
        .into_iter()
        .enumerate()
        .map(|(piece, (range, placeholder))| SkeletonSegment {
            range,
            piece,
            placeholder,
        })
        .collect();
        first_document_ownership(Skeleton { text, segments }).map(|owned| {
            owned
                .computed_keys
                .iter()
                .filter_map(|&index| Some(owned.nodes.get(index)?.span))
                .collect::<Vec<_>>()
        })
    };
    sim_assert_eq!(have: computed("a: 1\n", ":\n  b: 2\n"), want: Ok(vec![Span::new(5, 13)]));
    sim_assert_eq!(have: computed("a: 1\n<", ": {b: 2}\n"), want: Ok(vec![Span::new(5, 14)]));
    sim_assert_eq!(have: computed("a: 1\n", ": 2\n"), want: Ok(Vec::new()));
    sim_assert_eq!(have: computed("a: 1\nx", ":\n  b: 2\n"), want: Ok(Vec::new()));
    sim_assert_eq!(have: computed("a: 1\n\"", "\":\n  b: 2\n"), want: Ok(Vec::new()));
    sim_assert_eq!(
        have: computed("<<:\n  b: ", "\n"),
        want: Err(LayoutUncertainty::MergeKey)
    );
}

const ADVERSARIAL_SINGLE_DOC_CASES: &[(&str, &str, bool, bool)] = &[
    // --- Positive cases ---
    (
        "sibling-mapping-bof",
        indoc! {"
            [[a: v1
            ]]b: v2
        "},
        true,
        true,
    ),
    (
        "sibling-mapping-middle",
        indoc! {"
            a: v1
            [[b: v2
            ]]c: v3
        "},
        true,
        true,
    ),
    (
        "sibling-mapping-eof-no-lf",
        indoc! {"
            a: v1
            [[b: v2]]"},
        true,
        false,
    ),
    (
        "sibling-mapping-eof-trailing-comment",
        indoc! {"
            a:
              x: v1
            [[  y: v2
            ]]# trailing comment
        "},
        true,
        true,
    ),
    (
        "first-entry-of-nested-mapping",
        indoc! {"
            spec:
            [[  a: v1
            ]]  b: v2
            next: v3
        "},
        true,
        true,
    ),
    (
        "sole-entry-of-nested-mapping",
        indoc! {"
            spec:
            [[  a: v1
            ]]next: v2
        "},
        true,
        true,
    ),
    (
        "indentless-sequence-item",
        indoc! {"
            args:
            [[- v1
            ]]- v2
            name: app
        "},
        true,
        true,
    ),
    (
        "sole-indentless-sequence-item",
        indoc! {"
            args:
            [[- v1
            ]]name: app
        "},
        true,
        true,
    ),
    (
        "compact-sequence-mapping-item",
        indoc! {"
            env:
            [[- name: F1
              value: v1
            ]]- name: F2
              value: v2
        "},
        true,
        true,
    ),
    (
        "comment-only-between-pairs",
        indoc! {"
            a: v1
            [[# comment
            ]]b: v2
        "},
        true,
        true,
    ),
    (
        "shifted-indent-mapping-pair-optional",
        indoc! {"
            data:
              [[A: v1
              ]]B: v2
        "},
        true,
        true,
    ),
    (
        "shifted-indent-sequence-item-repeatable",
        indoc! {"
            items:
              [[- v1
              ]]- v2
        "},
        true,
        true,
    ),
    (
        "block-scalar-with-trailing-blank-line",
        indoc! {"
            spec:
              a: 1
            [[  command:
              - sh
              - |
                echo hi
            ]]
              image: nginx
        "},
        true,
        false,
    ),
    (
        "nested-block-scalar-strip-in-span",
        indoc! {"
            a: v1
            [[b: |-
              hello
            ]]c: v2
        "},
        true,
        true,
    ),
    (
        "standalone-scalar-under-open-pair",
        indoc! {"
            port:
            [[  v1
            ]]next: v2
        "},
        true,
        false,
    ),
    (
        "helm-trim-lf-to-lf-sibling-pair",
        indoc! {"
            a: v1[[
            b: v2]]
            c: v3
        "},
        true,
        true,
    ),
    (
        "helm-trim-lf-to-eof-range-item",
        indoc! {"
            args:
              - --flag=v1[[
              - --flag=v2]]"},
        true,
        true,
    ),
    (
        "helm-trim-lf-to-lf-block-scalar-strip",
        indoc! {"
            a: v1[[
            b: |-
              hello]]
            c: v2
        "},
        true,
        true,
    ),
    // --- Negative cases (MUST refuse) ---
    // Alone the region could be missing, but not together with one that begins at the line break
    // behind it: `c` would continue the line of `a`.
    (
        "helm-trim-lf-to-lf-ends-behind-a-line-break",
        indoc! {"
            a: v1[[
            b: |+
              hello
            ]]
            c: v2
        "},
        false,
        false,
    ),
    (
        "open-slot-pair-captures-deeper-child",
        indoc! {"
            spec:
            [[  affinity:
            ]]    podAntiAffinity: {}
              replicas: 1
        "},
        false,
        false,
    ),
    (
        "open-slot-item-captures-deeper-child",
        indoc! {"
            items:
            [[- 
            ]]  k: v1
        "},
        false,
        false,
    ),
    (
        "plain-scalar-continuation",
        indoc! {"
            port: foo
            [[  bar
            ]]next: v1
        "},
        false,
        false,
    ),
    (
        "block-scalar-interior-line",
        indoc! {"
            note: |
              line1
            [[  line2
            ]]  line3
            next: v1
        "},
        false,
        false,
    ),
    (
        "blank-line-after-keep-block-scalar",
        indoc! {"
            note: |+
              line1
            [[
            ]]next: v1
        "},
        false,
        false,
    ),
    (
        "repeatable-leading-blank-with-keep-block-scalar",
        indoc! {"
            a: v1
            [[
            b: |+
              line1
            ]]c: v2
        "},
        true,
        false,
    ),
    (
        "keep-block-scalar-before-block-with-trailing-blank",
        indoc! {"
            a: |+
              keep
            [[b: |
              drop
            ]]
            c: v2
        "},
        false,
        false,
    ),
    (
        "repeatable-block-scalar-with-trailing-blank-line",
        indoc! {"
            items:
              - name: a
            [[  - script: |
                  echo hi
            ]]
              - name: b
        "},
        true,
        false,
    ),
    (
        "flow-sequence-element",
        indoc! {"
            arr: [
              a,
            [[  b,
            ]]  c
            ]
        "},
        false,
        false,
    ),
    (
        "flow-mapping-entry",
        indoc! {"
            obj: {
              a: 1,
            [[  b: 2,
            ]]  c: 3
            }
        "},
        false,
        false,
    ),
    (
        "multiline-double-quoted-scalar",
        indoc! {r#"
            s: "hello
            [[  middle
            ]]  world"
        "#},
        false,
        false,
    ),
    (
        "multi-level-reparenting-pairs",
        indoc! {"
            outer:
              y: v1
            [[  x: v2
            a:
            ]]b: v3
        "},
        false,
        false,
    ),
    (
        "mid-line-comment-swallow-astra2",
        indoc! {"
            - # note[[ extra
            ]]  {}
        "},
        false,
        false,
    ),
    (
        "document-end-marker",
        indoc! {"
            a: v1
            [[b: v2
            ]]...
        "},
        false,
        false,
    ),
    (
        "yaml-directive",
        indoc! {"
            %YAML 1.1
            ---
            a: v1
            [[b: v2
            ]]c: v3
        "},
        false,
        false,
    ),
    (
        "implicit-second-doc-lower-indent-fuzz3",
        indoc! {r#"
                k96: "q96"
            [[    k97: {a97: v97}
            k98: [v98]
            ]]k99: v99
        "#},
        false,
        false,
    ),
    (
        "bare-cr-hazard",
        concat!("a: v1\r\n", "[[b: v2\r\n", "]]c: v3\r\n"),
        false,
        false,
    ),
    // Astra S1 v2 Finding 4: unfinished scalars, block scalars, and flow collections at EOF
    (
        "eof-plain-scalar-continuation",
        concat!("key:\n", "[[  first\n", "]]  - last"),
        false,
        false,
    ),
    (
        "eof-seq-plain-scalar-continuation",
        concat!("key:\n", "-\n", "[[- first\n", "]]  - last"),
        false,
        false,
    ),
    (
        "eof-flow-sequence-closing-bracket",
        concat!("key: |2\n", "  base\n", "[[next: [one,\n", "]]  ]"),
        false,
        false,
    ),
    (
        "eof-block-scalar-body-after-span",
        concat!("key:\n", "[[  |2\n", "]]    - last"),
        false,
        false,
    ),
    (
        "eof-double-quoted-scalar-tail",
        concat!("msg:\n", "[[    \"hello\n", "]]    tail\""),
        false,
        false,
    ),
    // Astra S1 v2 Finding 5a: block scalar absorbs exposed indented comment after removal/repeat
    (
        "block-scalar-exposes-indented-comment",
        indoc! {"
            key: |2
              base
            [[next: ok
            ]]  # outside
            last: ok
        "},
        false,
        false,
    ),
    (
        "repeatable-block-scalar-absorbs-copy2-header-comment",
        indoc! {"
            [[    # header
              key: |2
                base
            ]]"},
        true,
        false,
    ),
];

#[test]
fn law_r_adversarial_single_document() -> eyre::Result<()> {
    let mut oracle = Oracle::start()?;
    let mut verify_inputs: Vec<String> = Vec::new();
    let mut verify_meta: Vec<(&str, Span, usize)> = Vec::new();
    let mut base_texts: Vec<String> = Vec::new();
    let mut base_meta: Vec<(&str, Span)> = Vec::new();

    for &(name, marked, want_once, want_repeat) in ADVERSARIAL_SINGLE_DOC_CASES {
        let (text, groups) = extract_marked_groups(marked)?;
        let &span = groups.first().ok_or_eyre("missing single group")?;
        let owned = parse_owned(&text)?;
        let got_once = neutral(&owned, span, false);
        let got_repeat = neutral(&owned, span, true);
        sim_assert_eq!(have: got_once, want: want_once, "{name} (repeatable=false)");
        sim_assert_eq!(have: got_repeat, want: want_repeat, "{name} (repeatable=true)");
        if got_once || got_repeat {
            base_texts.push(text.clone());
            base_meta.push((name, span));
            if got_once {
                verify_inputs.push(render_with_counts(&text, &[span], &[0]));
                verify_meta.push((name, span, 0));
            }
            if got_repeat {
                verify_inputs.push(render_with_counts(&text, &[span], &[2]));
                verify_meta.push((name, span, 2));
            }
        }
    }

    let base_refs: Vec<&str> = base_texts.iter().map(String::as_str).collect();
    let base_replies = oracle.v2_batch(&base_refs)?;
    let mut partitioned: BTreeMap<&str, (Vec<ScalarPlacement>, Vec<Vec<ScalarPlacement>>)> =
        BTreeMap::new();
    for ((text, &(name, span)), reply) in base_texts.iter().zip(&base_meta).zip(&base_replies) {
        partitioned.insert(name, partition_base_placements(text, &[span], reply));
    }

    let var_refs: Vec<&str> = verify_inputs.iter().map(String::as_str).collect();
    let var_replies = oracle.v2_batch(&var_refs)?;
    for ((variant, &(name, _, count)), reply) in
        verify_inputs.iter().zip(&verify_meta).zip(&var_replies)
    {
        let (outside, by_group) = partitioned
            .get(name)
            .ok_or_eyre("missing partitioned baseline")?;
        check_variant_against_base(
            name,
            variant,
            reply,
            outside,
            by_group,
            &[count],
            BlockLines::Exactly,
        )?;
    }

    oracle.finish()?;
    Ok(())
}

const ADVERSARIAL_MANIFEST_CASES: &[(&str, &str, bool, bool)] = &[
    // Spaces that end a line
    (
        "spaces-open-the-region",
        indoc! {"
            kind: A
            items:
              - a[[ \x20
              - b]]
              - c
        "},
        true,
        true,
    ),
    (
        "spaces-behind-the-region",
        indoc! {"
            kind: A
            items:
              - a[[
              - b]] \x20
              - c
        "},
        true,
        true,
    ),
    (
        "only-spaces-behind-a-key",
        indoc! {"
            kind: A
            items:[[  ]]\x20
              - a
        "},
        true,
        true,
    ),
    (
        "spaces-behind-spaces",
        indoc! {"
            kind: A
            items:
              - a [[\x20
              - b]]\x20
              - c
        "},
        true,
        true,
    ),
    (
        "spaces-behind-spaces-of-their-own-line",
        indoc! {"
            kind: A
            items:
              - a
              [[\x20
              - b]]
              - c
        "},
        false,
        false,
    ),
    (
        "spaces-behind-a-comment",
        indoc! {"
            kind: A
            # a[[\x20
            items: 1]]\x20
            k: 2
        "},
        true,
        true,
    ),
    (
        "spaces-on-a-line-of-their-own",
        indoc! {"
            a: 1
            [[ \x20
            b: 2]]
            c: 3
        "},
        false,
        false,
    ),
    (
        "spaces-inside-a-quoted-scalar",
        indoc! {"
            a: \"x[[ \x20
              y]]\"
            b: 1
        "},
        false,
        false,
    ),
    // Positive multi-doc cases
    (
        "trailing-optional-doc",
        indoc! {"
            kind: Service
            name: s1
            [[---
            kind: ConfigMap
            name: c1
            ]]"},
        true,
        true,
    ),
    (
        "leading-optional-doc",
        indoc! {"
            [[kind: ConfigMap
            name: c1
            ---
            ]]kind: Service
            name: s1
        "},
        true,
        true,
    ),
    (
        "middle-optional-doc-before-sep",
        indoc! {"
            kind: Service
            name: s1
            [[---
            kind: ConfigMap
            name: c1
            ]]---
            kind: Secret
            name: sec1
        "},
        true,
        true,
    ),
    (
        "single-chunk-inside-multidoc",
        indoc! {"
            kind: Service
            name: s1
            ---
            kind: ConfigMap
            [[a: v1
            ]]b: v2
        "},
        true,
        true,
    ),
    (
        "helm-trim-lf-to-lf-optional-doc",
        indoc! {"
            kind: Service
            name: s1[[
            ---
            kind: ConfigMap
            name: c1]]
        "},
        true,
        true,
    ),
    (
        "helm-trim-lf-to-eof-optional-doc",
        indoc! {"
            kind: Service
            name: s1[[
            ---
            kind: ConfigMap
            name: c1]]"},
        true,
        true,
    ),
    // Negative multi-doc cases (MUST refuse)
    (
        "two-seps-merges-neighbors-on-zero",
        indoc! {"
            kind: Service
            name: s1
            [[---
            kind: ConfigMap
            name: c1
            ---
            ]]kind: Secret
            name: sec1
        "},
        false,
        false,
    ),
    (
        "mid-sep-merges-copies-on-repeat",
        indoc! {"
            [[kind: ConfigMap
            name: c1
            ---
            kind: Secret
            name: sec1
            ]]"},
        true,
        false,
    ),
    (
        "selected-sep-partial-chunk",
        indoc! {"
            apiVersion: v1
            kind: ConfigMap
            [[data: {}
            ---
            ]]metadata:
              name: x
        "},
        false,
        false,
    ),
    (
        "leading-indent-trim-hazard",
        indoc! {"
            [[# header
            ]]  second: v2
              third: v3
        "},
        false,
        false,
    ),
    (
        "repeatable-indented-first-line-trim-hazard",
        indoc! {"
            [[  a: v1
            ]]"},
        true,
        false,
    ),
    (
        "leading-lf-whole-chunk-at-lf",
        indoc! {"
            [[
            - name: fixed
              child: v1]]
        "},
        true,
        true,
    ),
    (
        "multi-leading-lf-whole-chunk-at-lf",
        indoc! {"
            [[

            - name: fixed
              child: v1]]
        "},
        true,
        false,
    ),
    (
        "leading-lf-prefix-pair-at-lf",
        indoc! {"
            [[
            a: v1]]
            b: v2
        "},
        true,
        true,
    ),
    // Helm before 4.3 took the whitespace behind a separator with it, also the next line's
    // indentation. Helm 4.3.3 takes only the blanks of the separator's own line.
    (
        "double-sep-keeps-the-indentation-on-zero",
        concat!("a: 1\n", "[[---\nx: 1\n", "]]---\n", "  b:\n", "  c: 3"),
        true,
        true,
    ),
    // Beside another region like it, both together can take every separator away.
    (
        "separator-of-its-own",
        indoc! {"
            a: 1
            [[---
            ]]---
            b: 2
        "},
        false,
        false,
    ),
    (
        "separators-at-both-ends",
        indoc! {"
            a: 1
            [[---
            x: 1
            ---
            ]]---
            b: 2
        "},
        false,
        false,
    ),
    // Helm SplitManifests & `---key:` lines
    (
        "inline-sep-prefix-merges-docs-on-zero",
        indoc! {"
            a: 1
            ---b: 2
            [[---
            ]]c: 3
        "},
        false,
        false,
    ),
    (
        "comment-chunk-between-separators",
        indoc! {"
            a: 1
            ---
            [[# comment
            ]]---
              b: 2
        "},
        true,
        true,
    ),
    // Helm 4.3.3 retains `\n` before `---`, so a clipped block scalar at EOF changes its decoded
    // value between 0 and 1 trailing LFs, while a stripped block scalar (`|-`) drops all of them.
    (
        "clipped-block-scalar-optional-trailing-document",
        indoc! {"
            apiVersion: v1
            metadata:
              name: demo
            kind: |
              ConfigMap[[
            ---
            x: 1]]"},
        false,
        false,
    ),
    (
        "stripped-block-scalar-optional-trailing-document",
        indoc! {"
            apiVersion: v1
            metadata:
              name: demo
            kind: |-
              ConfigMap[[
            ---
            x: 1]]"},
        true,
        true,
    ),
];

fn verify_manifest_variant_against_base(
    name: &str,
    text: &str,
    chunks: &[ManifestChunk<'_>],
    span: Span,
    count: usize,
    base_docs: &[Vec<ScalarPlacement>],
    docs: &[Vec<ScalarPlacement>],
) {
    if text
        .get(span.start..span.end)
        .is_some_and(|s| s.lines().any(|line| line.starts_with("---")))
    {
        if count == 0 {
            for doc in docs {
                assert!(
                    base_docs.contains(doc),
                    "Law R manifest violation ({name}, count=0): mutated chunk {doc:?} not in base {base_docs:?}"
                );
            }
        } else if count == 2 {
            for doc in base_docs {
                assert!(
                    docs.contains(doc),
                    "Law R manifest violation ({name}, count=2): base chunk {doc:?} lost in {docs:?}"
                );
            }
        }
        return;
    }
    let covers_whole_chunk = chunks.iter().any(|chunk| {
        let trimmed_end = chunk.offset
            + text
                .get(chunk.offset..chunk.scope.end)
                .map_or(0, |s| s.trim_end().len());
        span.start <= chunk.offset && trimmed_end <= span.end
    });
    let expected_docs = if count == 0 && covers_whole_chunk {
        base_docs.len().saturating_sub(1)
    } else {
        base_docs.len()
    };
    sim_assert_eq!(
        have: docs.len(),
        want: expected_docs,
        "single-chunk span chunk count ({name}, count={count})"
    );
    if count == 0 && covers_whole_chunk {
        for doc in docs {
            assert!(
                base_docs.contains(doc),
                "Law R manifest violation ({name}, count=0): mutated surviving chunk {doc:?} not in base {base_docs:?}"
            );
        }
        return;
    }
    for (chunk, (base_doc, var_doc)) in chunks.iter().zip(base_docs.iter().zip(docs.iter())) {
        let overlaps = chunk.scope.start < span.end && span.start < chunk.scope.end;
        if !overlaps {
            sim_assert_eq!(
                have: var_doc,
                want: base_doc,
                "outside chunk must be identical ({name}, count={count})"
            );
        } else if count == 0 {
            for placement in var_doc {
                assert!(
                    base_doc.contains(placement),
                    "Law R manifest violation ({name}, count=0): mutated placement {placement:?} not in base {base_doc:?}"
                );
            }
        } else if count == 2 {
            for placement in base_doc {
                assert!(
                    var_doc.contains(placement),
                    "Law R manifest violation ({name}, count=2): base placement {placement:?} lost in {var_doc:?}"
                );
            }
        }
    }
}

#[test]
fn law_r_adversarial_manifest() -> eyre::Result<()> {
    let mut oracle = Oracle::start()?;
    for &(name, marked, want_once, want_repeat) in ADVERSARIAL_MANIFEST_CASES {
        let (text, groups) = extract_marked_groups(marked)?;
        let &span = groups.first().ok_or_eyre("missing single group")?;
        let parsed = parse_manifest_chunks(&text)?;
        let chunks: Vec<ManifestChunk<'_>> = parsed
            .iter()
            .map(|(scope, offset, ownership)| ManifestChunk {
                scope: *scope,
                offset: *offset,
                ownership,
            })
            .collect();
        let got_once = neutral_manifest(&text, &chunks, span, false);
        let got_repeat = neutral_manifest(&text, &chunks, span, true);
        sim_assert_eq!(have: got_once, want: want_once, "{name} (repeatable=false)");
        sim_assert_eq!(have: got_repeat, want: want_repeat, "{name} (repeatable=true)");
        if !got_once && !got_repeat {
            continue;
        }
        let mut variants = vec![(1_usize, text.clone())];
        if got_once {
            variants.push((0, render_with_counts(&text, &[span], &[0])));
        }
        if got_repeat {
            variants.push((2, render_with_counts(&text, &[span], &[2])));
        }
        let var_refs: Vec<&str> = variants.iter().map(|(_, s)| s.as_str()).collect();
        let split_results = oracle.split_batch(&var_refs)?;
        let all_chunks: Vec<&str> = split_results
            .iter()
            .flat_map(|list| list.iter().map(String::as_str))
            .collect();
        let mut reply_iter = oracle.v2_batch(&all_chunks)?.into_iter();
        let mut per_variant: Vec<(usize, Vec<Vec<ScalarPlacement>>)> = Vec::new();
        for ((count, _), split_chunks) in variants.iter().zip(&split_results) {
            let mut chunk_placements = Vec::new();
            for _ in split_chunks {
                let reply = reply_iter
                    .next()
                    .ok_or_eyre("missing v2 reply for split chunk")?;
                if let Some(placements) = go_scalar_placements(&reply)? {
                    chunk_placements.push(placements);
                }
            }
            per_variant.push((*count, chunk_placements));
        }
        let base_docs = &per_variant.first().ok_or_eyre("missing base variant")?.1;
        for (count, docs) in per_variant.iter().skip(1) {
            verify_manifest_variant_against_base(
                name, &text, &chunks, span, *count, base_docs, docs,
            );
        }
    }
    oracle.finish()?;
    Ok(())
}

const MULTI_REGION_TEMPLATES: &[(&str, &str)] = &[
    (
        "four-sibling-pairs",
        indoc! {"
            head: h0
            [[p1: v1
            ]][[p2: v2
            ]][[p3: v3
            ]][[p4: v4
            ]]tail: t0
        "},
    ),
    (
        "nested-mapping-and-sequence",
        indoc! {"
            apiVersion: apps/v1
            kind: Deployment
            spec:
              replicas: 1
              annotations:
            [[    k1: v1
            ]][[    k2: v2
            ]]  containers:
              - name: app
                args:
            [[    - a1
            ]][[    - a2
            ]]    image: nginx
        "},
    ),
    (
        "indentless-sequence-mixed",
        indoc! {"
            spec:
              args:
            [[  - a1
            ]][[  - a2
            ]][[  - a3
            ]]  name: app
        "},
    ),
    (
        "compact-items-with-nested-maps",
        indoc! {"
            env:
            [[- name: E1
              value: v1
            ]][[- name: E2
              valueFrom:
                secretKeyRef:
                  name: s1
            ]][[- name: E3
              value: v3
            ]]tail: done
        "},
    ),
    (
        "mixed-open-slot-and-siblings",
        indoc! {"
            spec:
            [[  f1: v1
            ]][[  affinity:
            ]]    nodeAffinity: {}
            [[  f2: v2
            ]]  replicas: 3
        "},
    ),
    (
        "mixed-plain-continuation-and-siblings",
        indoc! {"
            spec:
            [[  f1: v1
            ]]  note: hello
            [[    world
            ]][[  f2: v2
            ]]  end: ok
        "},
    ),
    (
        "mixed-block-scalars-and-comments",
        indoc! {"
            spec:
            [[  # note 1
            ]][[  s1: |-
                alpha
                beta
            ]]  s2: |
                line1
            [[    line2
            ]][[  k3: v3
            ]]  end: ok
        "},
    ),
    (
        "mixed-flow-and-block",
        indoc! {r#"
            spec:
            [[  flow1: {a: 1, b: [2, 3]}
            ]]  flow2: [
                x,
            [[    y,
            ]]    z
              ]
            [[  k2: 'single'
            ]][[  k3: "double"
            ]]  end: ok
        "#},
    ),
    (
        "nested-optional-collections-under-open-pairs",
        indoc! {"
            spec:
              labels:
            [[    l1: v1
            ]]  env:
            [[    - name: N1
            ]]  ports:
            [[    - containerPort: 80
            ]]  name: app
        "},
    ),
    (
        "multi-body-same-parent-pairs",
        indoc! {"
            spec:
            [[  a1: v1
              a2: v2
            ]][[  b1: w1
              b2: w2
            ]]  end: ok
        "},
    ),
    (
        "multi-body-same-parent-items",
        indoc! {"
            items:
            [[- k1: v1
            ]][[- k2: v2
            ]]- k3: v3
        "},
    ),
    (
        "different-parent-groups-in-one-doc",
        indoc! {"
            meta:
            [[  m1: v1
            ]]spec:
            [[  s1: v2
            ]]status:
            [[  st1: v3
            ]]"},
    ),
];

/// Generates diverse block-YAML templates with 3–4 marked regions, checks every subset (`2^k`)
/// of `neutral`-accepted regions AND every 2-copy variant of `neutral(..., true)` regions AND
/// multi-body repeat interleavings (`B2 + B1`) directly against Go `v2_batch`.
#[test]
fn law_r_generated_subsets_and_copies_against_go_oracle() -> eyre::Result<()> {
    let mut oracle = Oracle::start()?;
    let mut accepted_groups_total = 0_usize;
    let mut refused_groups_total = 0_usize;
    let mut checked_variants_total = 0_usize;
    let mut checked_interleavings_total = 0_usize;

    for &(name, marked) in MULTI_REGION_TEMPLATES {
        let (text, groups) = extract_marked_groups(marked)?;
        let owned = parse_owned(&text)?;
        let base_reply = oracle
            .v2_batch(&[text.as_str()])?
            .into_iter()
            .next()
            .ok_or_eyre("missing base reply")?;
        let counts = verify_doc_groups_against_go(
            &mut oracle,
            name,
            &text,
            &owned,
            &groups,
            &base_reply,
            true,
        )?;
        accepted_groups_total += counts.accepted;
        refused_groups_total += counts.refused;
        checked_variants_total += counts.variants;
        checked_interleavings_total += counts.interleavings;
    }

    assert!(
        accepted_groups_total >= 20,
        "expected >= 20 accepted groups, got {accepted_groups_total}"
    );
    assert!(
        refused_groups_total >= 4,
        "expected >= 4 refused groups, got {refused_groups_total}"
    );
    assert!(
        checked_variants_total >= 80,
        "expected >= 80 checked variants, got {checked_variants_total}"
    );
    assert!(
        checked_interleavings_total >= 4,
        "expected >= 4 checked multi-body interleavings, got {checked_interleavings_total}"
    );
    oracle.finish()?;
    Ok(())
}

struct FuzzRng(u64);
impl FuzzRng {
    fn next(&mut self) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        usize::try_from(self.0 >> 33).unwrap_or(0)
    }
    fn pick(&mut self, bound: usize) -> usize {
        self.next() % bound
    }
}

fn generate_fuzz_doc(rng: &mut FuzzRng, doc_id: usize) -> (String, Vec<Span>) {
    let line_count = 6 + rng.pick(6);
    let mut lines: Vec<String> = Vec::with_capacity(line_count);
    let mut depth: usize = 0;
    let mut in_seq = false;
    let mut open_slot = false;
    for line_idx in 0..line_count {
        let id = doc_id * 32 + line_idx;
        if open_slot {
            open_slot = false;
            if rng.pick(4) != 0 {
                depth = (depth + 1).min(3);
                in_seq = rng.pick(3) == 0;
            }
        } else if depth > 0 && rng.pick(3) == 0 {
            depth -= 1;
            in_seq = false;
        }
        let indent = "  ".repeat(depth);
        let line = if in_seq {
            match rng.pick(5) {
                0..=1 => format!("{indent}- v{id}\n"),
                2 => format!("{indent}- k{id}: v{id}\n"),
                3 => {
                    let sub = "  ".repeat(depth + 1);
                    format!("{indent}- k{id}: v{id}\n{sub}m{id}: w{id}\n")
                }
                _ => format!("{indent}# seq comment {id}\n"),
            }
        } else {
            match rng.pick(12) {
                0..=3 => format!("{indent}k{id}: v{id}\n"),
                4..=5 => {
                    open_slot = true;
                    format!("{indent}k{id}:\n")
                }
                6 => format!("{indent}k{id}: \"q{id}\"\n"),
                7 => format!("{indent}k{id}: 's{id}'\n"),
                8 => format!("{indent}# comment {id}\n"),
                9 => format!("{indent}k{id}: {{a{id}: v{id}}}\n"),
                10 => format!("{indent}k{id}: [v{id}]\n"),
                _ => {
                    let header = if rng.pick(2) == 0 { "|-" } else { "|+" };
                    format!("{indent}k{id}: {header}\n{indent}  b{id}\n")
                }
            }
        };
        lines.push(line);
    }
    let mut offsets = Vec::with_capacity(lines.len() + 1);
    let mut text = String::new();
    for line in &lines {
        offsets.push(text.len());
        text.push_str(line);
    }
    offsets.push(text.len());

    let mut groups = Vec::new();
    let mut cursor = 0_usize;
    while cursor < lines.len() && groups.len() < 3 {
        cursor += rng.pick(2);
        if cursor >= lines.len() {
            break;
        }
        let len = 1 + rng.pick((lines.len() - cursor).min(3));
        if let (Some(&start), Some(&end)) = (offsets.get(cursor), offsets.get(cursor + len)) {
            groups.push(Span::new(start, end));
        }
        cursor += len;
    }
    (text, groups)
}

/// Regions that begin at a line break, with spaces before that break or behind the region.
#[test]
fn law_r_fuzzed_regions_with_trailing_spaces_against_go_oracle() -> eyre::Result<()> {
    let mut oracle = Oracle::start()?;
    let mut rng = FuzzRng(0x0b1a_2c5b_9e37_79b9);
    let mut accepted = 0_usize;
    let mut variants = 0_usize;
    let mut texts = [
        indoc! {"
            items:
              - |
                b[[ \x20
              - c]]
              - d
        "},
        indoc! {"
            items:
              - a[[
              - |
                b]] \x20
              - d
        "},
        indoc! {"
            items:
              - a[[\x20
              - |-
                b]][[ \x20
              - >
                c]]\x20
              - d
        "},
    ]
    .into_iter()
    .map(extract_marked_groups)
    .collect::<eyre::Result<Vec<_>>>()?;
    let marked = texts.len();
    for doc_id in 0..240_usize {
        let (plain, lines) = generate_fuzz_doc(&mut rng, doc_id);
        let mut text = String::new();
        let mut groups = Vec::new();
        let mut at = 0_usize;
        for line in lines.iter().filter(|line| line.start > 0) {
            let (start, end) = (line.start - 1, line.end - 1);
            if start < at {
                continue;
            }
            text.push_str(plain.get(at..start).unwrap_or_default());
            text.push_str(&" ".repeat(rng.pick(2)));
            let open = text.len();
            text.push_str(&" ".repeat(rng.pick(3)));
            text.push_str(plain.get(start..end).unwrap_or_default());
            groups.push(Span::new(open, text.len()));
            text.push_str(&" ".repeat(rng.pick(3)));
            at = end;
        }
        text.push_str(plain.get(at..).unwrap_or_default());
        if !groups.is_empty() {
            texts.push((text, groups));
        }
    }
    for (index, (text, groups)) in texts.iter().enumerate() {
        if parse_owned(text).is_err() {
            continue;
        }
        let reply = oracle.v2_batch(&[text.as_str()])?;
        let base = reply.first().ok_or_eyre("missing base reply")?;
        if !base.pointer("/v2/error").is_some_and(Value::is_null) {
            continue;
        }
        let parsed = parse_manifest_chunks(text)?;
        let chunks: Vec<ManifestChunk<'_>> = parsed
            .iter()
            .map(|(scope, offset, ownership)| ManifestChunk {
                scope: *scope,
                offset: *offset,
                ownership,
            })
            .collect();
        let counts = verify_certified_groups_against_go(
            &mut oracle,
            &format!("text {index}"),
            text,
            groups,
            base,
            false,
            &Certificate {
                accepts: &|span, repeatable| neutral_manifest(text, &chunks, span, repeatable),
                one_loop: &|_, _| false,
                block_lines: BlockLines::WithoutTrailingSpaces,
            },
        )?;
        if index < marked {
            sim_assert_eq!(have: counts.refused, want: 0, "{text:?}");
        }
        accepted += counts.accepted;
        variants += counts.variants;
    }
    assert!(accepted >= 60, "accepted regions: {accepted}");
    assert!(variants >= 200, "checked variants: {variants}");
    oracle.finish()
}

/// Deterministic PRNG generating 120 varied block-YAML documents (mappings, nested maps,
/// indentless sequences, compact items, open slots, comments, plain/quoted/block scalars,
/// flow collections, blank lines) with 3 marked groups each, checking EVERY subset and 2-copy
/// variant of `neutral`-accepted groups against the pinned Go reader.
#[test]
fn law_r_fuzzed_block_yaml_against_go_oracle() -> eyre::Result<()> {
    let mut oracle = Oracle::start()?;
    let mut rng = FuzzRng(0x5eed_cafe_1234_5678);
    let mut valid_docs = 0_usize;
    let mut accepted = 0_usize;
    let mut refused = 0_usize;
    let mut checked_variants = 0_usize;

    for doc_id in 0..180_usize {
        if valid_docs >= 120 {
            break;
        }
        let (text, groups) = generate_fuzz_doc(&mut rng, doc_id);
        let Ok(owned) = first_document_ownership(Skeleton {
            text: text.clone(),
            segments: Vec::new(),
        }) else {
            continue;
        };
        let base_reply = oracle
            .v2_batch(&[text.as_str()])?
            .into_iter()
            .next()
            .ok_or_eyre("missing base reply")?;
        if !base_reply.pointer("/v2/error").is_some_and(Value::is_null) || groups.is_empty() {
            continue;
        }
        valid_docs += 1;
        let label = format!("fuzz-doc-{doc_id}");
        let counts = verify_doc_groups_against_go(
            &mut oracle,
            &label,
            &text,
            &owned,
            &groups,
            &base_reply,
            false,
        )?;
        accepted += counts.accepted;
        refused += counts.refused;
        checked_variants += counts.variants;
    }

    assert!(
        valid_docs >= 40,
        "expected >= 40 valid generated docs, got {valid_docs}"
    );
    assert!(
        accepted >= 20,
        "expected >= 20 accepted fuzz groups, got {accepted}"
    );
    assert!(
        refused >= 10,
        "expected >= 10 refused fuzz groups, got {refused}"
    );
    assert!(
        checked_variants >= 100,
        "expected >= 100 checked fuzz variants, got {checked_variants}"
    );
    oracle.finish()?;
    Ok(())
}

/// Pieces of block scalars and which of them can be missing. Where one cannot, the Go reader finds
/// another key once it is left out.
/// `[[…]]` marks a span, `true` that one of the certificates allows it to be missing.
const UNION_CASES: &[(&str, &str, &[bool])] = &[
    (
        "keys-between-a-line-and-optional-spaces",
        indoc! {"
            k: a[[
            b: 1
            ]][[\x20
            ]]after: 2
        "},
        &[false, true],
    ),
    (
        "pieces-that-end-inside-a-line",
        indoc! {"
            data:
              nats.conf: |
                routes = [[[
                  a,]][[
                  b]][[,c]]
                ]
              next: 1
        "},
        &[true, true, true],
    ),
    (
        "piece-behind-a-blank-line",
        indoc! {"
            a: |
              x
            [[
              y]]z: 1
            b: 1
        "},
        &[false],
    ),
    (
        "piece-behind-an-optional-line-after-a-blank-one",
        indoc! {"
            a: |
              x
            [[
              y]][[
              z]]w: 1
            b: 1
        "},
        &[true, false],
    ),
    (
        "piece-behind-the-header",
        indoc! {"
            a: |[[
              y]]z: 1
            b: 1
        "},
        &[false],
    ),
    (
        "piece-that-holds-an-indentation",
        indoc! {"
            a: |
              x
            [[  ]]y
            b: 1
        "},
        &[false],
    ),
    (
        "choice-of-the-first-line",
        indoc! {"
            a: |[[
              one
                two]][[
              three]]
              four
            b: 1
        "},
        &[true, true],
    ),
    (
        "piece-that-ends-behind-a-line-break",
        indoc! {"
            a: |
              x[[y
            ]]  z
            b: 1
        "},
        &[false],
    ),
    (
        "piece-with-the-line-break-behind-the-scalar",
        indoc! {"
            a: |
              x[[
              y
            ]]b: 1
        "},
        &[false],
    ),
    (
        "last-line-behind-an-optional-line-break",
        indoc! {"
            a: |
              x[[ # c
            ]][[  y
            ]]b: 1
        "},
        &[false, true],
    ),
    (
        "optional-last-lines",
        indoc! {"
            a: |
              x
            [[  y
            ]][[  z
            ]]b: 1
        "},
        &[true, true],
    ),
    (
        "optional-last-line-inside-optional-lines",
        indoc! {"
            a: |
              x
            [[  y
            [[  z
            ]]]]b: 1
        "},
        &[true, true],
    ),
    (
        "optional-line-inside-a-piece-that-ends-the-scalar",
        indoc! {"
            a: |
              x[[ # c
            [[  z
            ]]]]b: 1
        "},
        &[false, true],
    ),
    (
        "piece-that-ends-behind-a-line-break-before-a-key",
        indoc! {"
            a:
              k: |
                x[[ # c
            ]][[
              l: 1
            ]]b: 1
        "},
        &[false, true],
    ),
    (
        "lines-between-two-line-breaks-before-a-key",
        indoc! {"
            a:
              k: |
                x[[
                y
            ]][[
              l: 1
            ]]b: 1
        "},
        &[false, true],
    ),
    (
        "keys-between-two-line-breaks-behind-a-comment",
        indoc! {"
            a:
              k: v # c[[
              l: 1
            ]][[
              m: 1
            ]]b: 1
        "},
        &[false, true],
    ),
    (
        "keys-behind-a-line-that-stays",
        indoc! {"
            a:
              k: v # c[[
              l: 1]][[
              m: 1]]
            b: 1
        "},
        &[true, true],
    ),
    (
        "line-that-ends-with-another-line-break",
        indoc! {"
            a: |
              x\r[[
              y
            ]]b: 1
        "},
        &[false],
    ),
];

/// The layout takes a span for optional if either certificate allows it, so both together have to
/// keep the document in every combination.
#[test]
fn spans_of_either_certificate_can_be_missing_in_any_combination() -> eyre::Result<()> {
    let mut oracle = Oracle::start()?;
    let mut rng = FuzzRng(0x5eed_b10c_7e27_0001);
    let mut texts = Vec::new();
    for (label, marked, want) in UNION_CASES {
        let (text, groups) = extract_marked_groups(marked)?;
        texts.push(((*label).to_owned(), text, groups, Some(*want)));
    }
    for index in 0..12_000_usize {
        let marked = random_document_with_a_block_scalar(&mut rng);
        let (text, groups) = extract_marked_groups(&marked)?;
        texts.push((format!("text {index}"), text, groups, None));
    }
    let (mut accepted, mut variants, mut interleavings) = (0_usize, 0_usize, 0_usize);
    let mut both_certificates = 0_usize;
    for (label, text, groups, want) in &texts {
        let owned = parse_owned(text);
        let reply = oracle.v2_batch(&[text.as_str()])?;
        let base = reply.first().ok_or_eyre("missing base reply")?;
        let read = go_scalar_placements(base)?.is_some();
        let Some(owned) = owned.ok().filter(|_| read) else {
            eyre::ensure!(want.is_none(), "{label} is not read: {text:?}");
            continue;
        };
        let chunks = [ManifestChunk {
            scope: Span::new(0, text.len()),
            offset: 0,
            ownership: &owned,
        }];
        let block_text = |repeatable: bool| {
            let optional: Vec<OptionalSpan> = groups
                .iter()
                .map(|&span| OptionalSpan { span, repeatable })
                .collect();
            neutral_block_text(&owned, &optional)
        };
        let (once, repeated) = (block_text(false), block_text(true));
        let in_block = |span: Span, repeatable: bool| {
            groups
                .iter()
                .position(|group| *group == span)
                .and_then(|index| if repeatable { &repeated } else { &once }.get(index))
                == Some(&true)
        };
        let beside = |span: Span| neutral_manifest(text, &chunks, span, false);
        let accepts = |span: Span, repeatable: bool| {
            in_block(span, repeatable) || neutral_manifest(text, &chunks, span, repeatable)
        };
        if let Some(want) = want {
            let have: Vec<bool> = groups.iter().map(|&span| accepts(span, false)).collect();
            sim_assert_eq!(have: have.as_slice(), want: *want, "{label}");
        }
        both_certificates += usize::from(
            once.contains(&true)
                && groups
                    .iter()
                    .any(|&span| !in_block(span, false) && beside(span)),
        );
        let counts = verify_certified_groups_against_go(
            &mut oracle,
            label,
            text,
            groups,
            base,
            true,
            &Certificate {
                accepts: &accepts,
                one_loop: &|one, other| {
                    let parent = |span| neutral_group_parent(&owned, span);
                    match (in_block(one, true), in_block(other, true)) {
                        (true, true) => true,
                        (false, false) => {
                            parent(one).is_none()
                                || parent(other).is_none()
                                || parent(one) == parent(other)
                        }
                        (true, false) => parent(other).is_none(),
                        (false, true) => parent(one).is_none(),
                    }
                },
                block_lines: BlockLines::NotAtAll,
            },
        )?;
        accepted += counts.accepted;
        variants += counts.variants;
        interleavings += counts.interleavings;
    }
    assert!(accepted >= 3000, "accepted spans: {accepted}");
    assert!(variants >= 10_000, "checked variants: {variants}");
    assert!(
        interleavings >= 100,
        "loop bodies in both orders: {interleavings}"
    );
    assert!(
        both_certificates >= 250,
        "texts that need both: {both_certificates}"
    );
    oracle.finish()
}

/// Helm splits a file into its documents before anything reads them. Whichever spans the
/// certificates allow to be missing, the separator behind their document still begins a line.
#[test]
fn a_separator_survives_every_combination_of_missing_spans() -> eyre::Result<()> {
    const BEHIND: &str = indoc! {"
        ---
        last: 1
    "};
    let mut oracle = Oracle::start()?;
    let mut rng = FuzzRng(0x5eed_5e9a_7a70_0001);
    let (mut variants, mut at_the_separator) = (0_usize, 0_usize);
    for index in 0..12_000_usize {
        let marked = random_document_with_a_block_scalar(&mut rng);
        // Half of the time the block scalar and what stands beside it end the document.
        let marked = marked
            .strip_suffix("after: 2\n")
            .filter(|_| index % 2 == 0)
            .unwrap_or(&marked);
        let (text, groups) = extract_marked_groups(&format!("{marked}{BEHIND}"))?;
        let Ok(parsed) = parse_manifest_chunks(&text) else {
            continue;
        };
        let chunks: Vec<ManifestChunk<'_>> = parsed
            .iter()
            .map(|(scope, offset, ownership)| ManifestChunk {
                scope: *scope,
                offset: *offset,
                ownership,
            })
            .collect();
        let [first, _last] = chunks.as_slice() else {
            continue;
        };
        sim_assert_eq!(have: first.offset, want: 0, "{text:?}");
        let optional: Vec<OptionalSpan> = groups
            .iter()
            .map(|&span| OptionalSpan {
                span,
                repeatable: false,
            })
            .collect();
        let accepted: Vec<bool> = neutral_block_text(first.ownership, &optional)
            .into_iter()
            .zip(&groups)
            .map(|(in_block, &span)| in_block || neutral_manifest(&text, &chunks, span, false))
            .collect();
        let printed: Vec<String> = combinations(&accepted)
            .iter()
            .map(|counts| render_with_counts(&text, &groups, counts))
            .collect();
        let texts: Vec<&str> = printed.iter().map(String::as_str).collect();
        for (printed, documents) in texts.iter().zip(oracle.split_batch(&texts)?) {
            eyre::ensure!(
                documents.last().map(|last| last.trim()) == Some("last: 1"),
                "the separator is lost: {marked:?} printed as {printed:?}"
            );
        }
        variants += texts.len();
        at_the_separator += groups
            .iter()
            .zip(&accepted)
            .filter(|(span, accepted)| **accepted && span.end + BEHIND.len() == text.len())
            .count();
    }
    assert!(variants >= 10_000, "checked variants: {variants}");
    assert!(
        at_the_separator >= 100,
        "allowed spans in front of the separator: {at_the_separator}"
    );
    oracle.finish()
}

/// An optional region can hold separators, alone or around documents of its own. Whichever of the
/// allowed ones are missing, every other line stays in its document.
#[test]
fn missing_separators_join_no_documents() -> eyre::Result<()> {
    let mut oracle = Oracle::start()?;
    let mut rng = FuzzRng(0x5eed_5e9a_7a70_0002);
    let (mut variants, mut allowed_separators) = (0_usize, 0_usize);
    for _ in 0..12_000_usize {
        let marked = random_documents_with_optional_regions(&mut rng);
        let (text, groups) = extract_marked_groups(&marked)?;
        let Ok(parsed) = parse_manifest_chunks(&text) else {
            continue;
        };
        let chunks: Vec<ManifestChunk<'_>> = parsed
            .iter()
            .map(|(scope, offset, ownership)| ManifestChunk {
                scope: *scope,
                offset: *offset,
                ownership,
            })
            .collect();
        let accepted: Vec<bool> = groups
            .iter()
            .map(|&span| neutral_manifest(&text, &chunks, span, false))
            .collect();
        allowed_separators += groups
            .iter()
            .zip(&accepted)
            .filter(|(span, accepted)| {
                **accepted
                    && text
                        .get(span.start..span.end)
                        .is_some_and(|region| region.contains("---"))
            })
            .count();
        let printed: Vec<String> = combinations(&accepted)
            .iter()
            .map(|counts| render_with_counts(&text, &groups, counts))
            .collect();
        let texts: Vec<&str> = std::iter::once(text.as_str())
            .chain(printed.iter().map(String::as_str))
            .collect();
        let replies = oracle.split_batch(&texts)?;
        let (complete, replies) = replies.split_first().ok_or_eyre("missing base reply")?;
        for (printed, documents) in printed.iter().zip(replies) {
            let left: Vec<String> = complete
                .iter()
                .map(|document| {
                    document
                        .lines()
                        .filter(|line| printed.contains(*line))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .filter(|document| !document.is_empty())
                .collect();
            let documents: Vec<String> = documents
                .iter()
                .map(|document| document.trim().to_owned())
                .collect();
            sim_assert_eq!(have: documents, want: left, "{marked:?} printed as {printed:?}");
        }
        variants += printed.len();
    }
    assert!(variants >= 10_000, "checked variants: {variants}");
    assert!(
        allowed_separators >= 1000,
        "allowed regions with a separator: {allowed_separators}"
    );
    oracle.finish()
}

/// Two to four regions among lines, comments and separators. They begin and end in front of a line
/// or behind its text, and blanks can stand in front of everything.
fn random_documents_with_optional_regions(rng: &mut FuzzRng) -> String {
    loop {
        let in_front = rng.pick(2) == 0;
        let mut open = false;
        let mut mark = |rng: &mut FuzzRng| {
            let mut marks = String::new();
            if open && rng.pick(2) == 0 {
                marks.push_str("]]");
                open = false;
            }
            if !open && rng.pick(2) == 0 {
                marks.push_str("[[");
                open = true;
            }
            marks
        };
        let mut text = match rng.pick(10) {
            0 => " ".to_owned(),
            1 => "\n".to_owned(),
            2 => "[[ ]] ".to_owned(),
            3 => indoc! {"
                [[\x20
                ]]"}
            .to_owned(),
            _ => String::new(),
        };
        for index in 0..4 + rng.pick(6) {
            let line = match rng.pick(9) {
                0..=2 => "---".to_owned(),
                3 => "--- ".to_owned(),
                4 => format!("--- # c{index}"),
                5 => format!("---k{index}: 1"),
                6 => format!("# c{index}"),
                _ => format!("k{index}: 1"),
            };
            let marks = mark(rng);
            let (front, behind) = if in_front {
                (marks.as_str(), "")
            } else {
                ("", marks.as_str())
            };
            text.extend([front, line.as_str(), behind, "\n"]);
        }
        if open {
            text.push_str("]]");
        }
        if (2..=4).contains(&text.matches("[[").count()) {
            return text;
        }
    }
}

/// Every way to leave out some of the spans that are allowed to be missing, as copies per span.
fn combinations(allowed: &[bool]) -> Vec<Vec<usize>> {
    allowed.iter().fold(vec![Vec::new()], |all, &allowed| {
        all.into_iter()
            .flat_map(|counts: Vec<usize>| {
                let choices = if allowed { 0..=1_usize } else { 1..=1 };
                choices.map(move |count| [counts.as_slice(), &[count]].concat())
            })
            .collect()
    })
}

/// A document with a block scalar at some place, and the places between two of its words.
fn random_text_with_a_block_scalar(rng: &mut FuzzRng) -> (String, Vec<usize>) {
    /// What stands before the block scalar, its column, a neighbour of it, and the end.
    const PLACES: &[(&str, usize, &str, &str)] = &[
        (
            indoc! {"
            before: 1 # c
            key:\x20"},
            0,
            "key: 1",
            "after: 2\n",
        ),
        (
            indoc! {"
            before: 1
            key:
              -\x20"},
            2,
            "  - x",
            "after: 2\n",
        ),
        (
            indoc! {"
                before: 1
                key:
                  m: x # c
                  n:\x20"},
            2,
            "  key: 1",
            "after: 2\n",
        ),
        (
            indoc! {"
                before: 1
                key:
                  m:
                    n:\x20"},
            4,
            "    key: x",
            "after: 2\n",
        ),
    ];
    const HEADERS: &[&str] = &[
        "|", "|", "|-", "|+", ">", ">-", ">+", "|1", "|2", "|2-", "|4", ">2+", "| # c",
    ];
    const WORDS: &[&str] = &[
        "a", "b: c", "- d", "# e", "\"f", "{g", "key: |", "x # y", "? z", "*i", "&j k", ": n", "}",
        ",", "", "\t", "o\tp",
    ];
    const LINE_BREAKS: &[&str] = &["\r", "\r\n", "\u{85}", "\u{2028}", "\u{2029}"];
    const COMMENTS: &[&str] = &["", "# end\n", "  # end\n"];
    let pick = |rng: &mut FuzzRng, items: &[&'static str]| {
        items
            .get(rng.pick(items.len()))
            .copied()
            .unwrap_or_default()
    };
    let (before, column, neighbour, after) = PLACES
        .get(rng.pick(PLACES.len()))
        .copied()
        .unwrap_or_default();
    let mut text = format!("{before}{}\n", pick(rng, HEADERS));
    let mut words = vec![text.len() - 1];
    let indent = column + 1 + rng.pick(4);
    for line in 0..=rng.pick(4) {
        if line > 0 && rng.pick(3) == 0 {
            text.push_str(&" ".repeat(rng.pick(indent + 3)));
        } else {
            let deeper = if line == 0 { 0 } else { rng.pick(5) };
            text.push_str(&" ".repeat(indent + deeper));
            text.push_str(pick(rng, WORDS));
            words.push(text.len());
            text.push_str(pick(rng, WORDS));
        }
        let other_break = rng.pick(20) == 0;
        text.push_str(if other_break {
            pick(rng, LINE_BREAKS)
        } else {
            "\n"
        });
    }
    text.push_str(pick(rng, COMMENTS));
    for index in 0..rng.pick(3) {
        if rng.pick(2) == 0 {
            text.push('\n');
        }
        text.push_str(&neighbour.replace("key", &format!("key{index}")));
        words.push(text.len());
        text.push_str(if rng.pick(3) == 0 { " # c\n" } else { "\n" });
    }
    if rng.pick(3) == 0 {
        text.push('\n');
    }
    text.push_str(after);
    (text, words)
}

/// A block scalar at some place of a document, with optional spans anywhere, beside and inside each
/// other.
fn random_document_with_a_block_scalar(rng: &mut FuzzRng) -> String {
    let (text, words) = random_text_with_a_block_scalar(rng);
    // Choices of a template mostly begin and end at a line break or between two words, and
    // sometimes inside the indentation of the line behind them.
    let breaks: Vec<usize> = text
        .match_indices('\n')
        .flat_map(|(at, _)| [at, at + 1])
        .collect();
    let indentations: Vec<usize> = text.match_indices(' ').map(|(at, _)| at).collect();
    let anywhere: Vec<usize> = text
        .char_indices()
        .map(|(at, _)| at)
        .chain([text.len()])
        .collect();
    let mut spans: Vec<Span> = Vec::new();
    for _ in 0..=rng.pick(6) {
        let mut cut = |from: usize| {
            let places = match rng.pick(8) {
                0 => &anywhere,
                1 | 2 => &words,
                3 => &indentations,
                _ => &breaks,
            };
            // Mostly a near place: a span over half the document is seldom allowed.
            let near = places.partition_point(|&at| at < from);
            let reach = if from == 0 { places.len() } else { 5 };
            places.get(near + rng.pick(reach)).copied()
        };
        let start = match spans.last() {
            // Where one choice ends, the next one often begins.
            Some(last) if last.end % 2 == 0 => last.end,
            _ => cut(0).unwrap_or_default(),
        };
        let span = Span::new(start, cut(start + 1).unwrap_or(text.len()));
        let nests = |other: &Span| {
            span.end <= other.start
                || other.end <= span.start
                || span.start <= other.start && other.end <= span.end
                || other.start <= span.start && span.end <= other.end
        };
        if span.start < span.end && !spans.contains(&span) && spans.iter().all(nests) {
            spans.push(span);
        }
    }
    let mut marked = String::new();
    for at in anywhere {
        for _ in spans.iter().filter(|span| span.end == at) {
            marked.push_str("]]");
        }
        for _ in spans.iter().filter(|span| span.start == at) {
            marked.push_str("[[");
        }
        marked.extend(text.get(at..).and_then(|rest| rest.chars().next()));
    }
    marked
}
