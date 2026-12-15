//! Provable ASCII output-domain transfer and constant folding for Go RE2 `regexReplaceAll` /
//! `regexReplaceAllLiteral` and ASCII string transforms (`lower`, `upper`, `trim`, `trunc`,
//! `trimPrefix`, `trimSuffix`, `replace`).
//!
//! When a Go RE2 replacement pattern has no look-around assertions, cannot match the empty string,
//! and substitutes a literal ASCII string (no `$` capture expansion), every character matching the
//! pattern on its own is guaranteed to be replaced wherever it occurs. Combined with an optional
//! input `StringDomain`, DFA reachability proves a sound portable ASCII full-match language for
//! the output.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::ops::RangeInclusive;

use ahash::{AHashMap, AHashSet};
use regex_automata::{
    Anchored, Input,
    dfa::{Automaton, dense},
    util::primitives::StateID,
};

use crate::pattern_dialect::{portable_ascii_pattern, re2_to_rust_pattern};
use crate::text_preimage::regex_character_class;

/// Maximum reachable DFA states explored during alphabet and boundary extraction.
const MAX_DFA_STATES: usize = 2048;
/// Maximum per-thread memoized `regex_replace_output_domain` entries.
const MAX_CACHE_ENTRIES: usize = 512;

/// Provable portable ASCII full-match language and length bounds for a string transform output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegexReplaceDomain {
    /// Portable ASCII full-match regex pattern covering every possible output string.
    pub pattern: String,
    /// Provable minimum output byte length.
    pub min_bytes: usize,
    /// Provable maximum output byte length (`usize::MAX` when unbounded).
    pub max_bytes: usize,
}

/// Pure Go/Sprig string transform over a known ASCII `StringDomain`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AsciiStringTransform<'a> {
    /// Go `strings.ToLower`.
    Lower,
    /// Go `strings.ToUpper`.
    Upper,
    /// Go `strings.TrimSpace` (ASCII whitespace: `\t`, `\n`, `\x0b`, `\x0c`, `\r`, `' '`).
    Trim,
    /// Sprig `trunc`: positive keeps leading bytes, negative keeps trailing bytes, zero yields `""`.
    Truncate(i64),
    /// Go `strings.TrimPrefix`.
    TrimPrefix(&'a str),
    /// Go `strings.TrimSuffix`.
    TrimSuffix(&'a str),
    /// Go `strings.ReplaceAll`.
    Replace {
        /// Needle replaced non-overlapping left to right.
        from: &'a str,
        /// Literal replacement text.
        to: &'a str,
    },
}

type CacheKey = (String, String, bool, Option<(String, usize, usize)>);

thread_local! {
    static DOMAIN_CACHE: RefCell<AHashMap<CacheKey, Option<RegexReplaceDomain>>> = RefCell::default();
}

/// Evaluates Go RE2 `regexReplaceAll` / `regexReplaceAllLiteral` on an ASCII constant subject when
/// the pattern stays in the exact Go RE2 subset (without empty-string matches or `$` expansion).
///
/// Returns `None` when the pattern is invalid, outside the exact Go RE2 subset, can match `""`,
/// expands `$` references, uses non-ASCII text, or would exceed `max_output_bytes`.
#[must_use]
#[tracing::instrument(skip_all)]
pub fn regex_replace_constant(
    pattern: &str,
    subject: &str,
    replacement: &str,
    literal_replacement: bool,
    max_output_bytes: usize,
) -> Option<String> {
    if (!literal_replacement && replacement.contains('$'))
        || !subject.is_ascii()
        || !replacement.is_ascii()
        || pattern.len() > 4 * 1024
        || subject.len() > max_output_bytes
        || replacement.len() > 256
    {
        return None;
    }
    let printed = re2_to_rust_pattern(pattern, true)?;
    let compiled = regex::RegexBuilder::new(&printed)
        .unicode(true)
        .crlf(false)
        .size_limit(256 * 1024)
        .dfa_size_limit(1024 * 1024)
        .build()
        .ok()?;
    if compiled.is_match("") {
        return None;
    }
    let mut output = String::with_capacity(subject.len().min(max_output_bytes));
    let mut cursor = 0_usize;
    for found in compiled.find_iter(subject) {
        if found.start() == found.end() {
            return None;
        }
        let prefix = subject.get(cursor..found.start())?;
        let next_len = output
            .len()
            .checked_add(prefix.len())?
            .checked_add(replacement.len())?;
        if next_len > max_output_bytes {
            return None;
        }
        output.push_str(prefix);
        output.push_str(replacement);
        cursor = found.end();
    }
    let tail = subject.get(cursor..)?;
    if output.len().checked_add(tail.len())? > max_output_bytes {
        return None;
    }
    output.push_str(tail);
    Some(output)
}

/// Computes a sound portable ASCII full-match [`RegexReplaceDomain`] for Go RE2
/// `regexReplaceAll` / `regexReplaceAllLiteral`, or `None` when no useful ASCII bound is proved.
///
/// Soundness requires:
/// - `replacement` is ASCII and taken literally (`literal_replacement` or `!replacement.contains('$')`);
/// - `pattern` is valid Go RE2 (exact ASCII Perl classes, no Unicode case folding, no Rust-only
///   extensions);
/// - for character elimination, `pattern` has zero look-around assertions and cannot match `""`;
/// - for anchored or empty-matching valid Go RE2 patterns over a known ASCII `subject_domain`,
///   output characters stay within `subject_chars ∪ replacement_bytes`.
#[must_use]
#[tracing::instrument(skip_all)]
pub fn regex_replace_output_domain(
    pattern: &str,
    replacement: &str,
    literal_replacement: bool,
    subject_domain: Option<(&str, usize, usize)>,
) -> Option<RegexReplaceDomain> {
    if (!literal_replacement && replacement.contains('$'))
        || !replacement.is_ascii()
        || pattern.len() > 4 * 1024
        || replacement.len() > 256
    {
        return None;
    }
    let key: CacheKey = (
        pattern.to_owned(),
        replacement.to_owned(),
        literal_replacement,
        subject_domain.map(|(pat, min, max)| (pat.to_owned(), min, max)),
    );
    DOMAIN_CACHE.with(|cache| {
        if let Some(cached) = cache.borrow().get(&key) {
            return cached.clone();
        }
        let computed = compute_domain(pattern, replacement, subject_domain);
        let mut entries = cache.borrow_mut();
        if entries.len() >= MAX_CACHE_ENTRIES {
            entries.clear();
        }
        entries.insert(key, computed.clone());
        computed
    })
}

/// Propagates a known ASCII `StringDomain` through a pure Go/Sprig string transform.
///
/// Returns `None` when the input domain cannot be certified as pure ASCII or when the transform
/// produces a non-ASCII or unconstrained output alphabet.
#[must_use]
#[tracing::instrument(skip_all)]
pub fn transform_string_domain(
    pattern: &str,
    min_bytes: usize,
    max_bytes: usize,
    transform: AsciiStringTransform<'_>,
) -> Option<RegexReplaceDomain> {
    match transform {
        AsciiStringTransform::Lower | AsciiStringTransform::Upper => {
            let case: fn(&u8) -> u8 = if transform == AsciiStringTransform::Lower {
                u8::to_ascii_lowercase
            } else {
                u8::to_ascii_uppercase
            };
            let mut summary = ascii_subject_summary(pattern)?;
            for bytes in [&mut summary.chars, &mut summary.first, &mut summary.last] {
                *bytes = bytes.iter().map(case).collect();
            }
            let effective_min = effective_min_bytes(&summary, min_bytes);
            preserve_domain(&summary, effective_min, max_bytes)
        }
        AsciiStringTransform::Trim => transform_trim(pattern, min_bytes, max_bytes),
        AsciiStringTransform::Truncate(width) => {
            transform_truncate(pattern, min_bytes, max_bytes, width)
        }
        AsciiStringTransform::TrimSuffix(suffix) => {
            transform_trim_suffix(pattern, min_bytes, max_bytes, suffix)
        }
        AsciiStringTransform::TrimPrefix(prefix) => {
            transform_trim_prefix(pattern, min_bytes, max_bytes, prefix)
        }
        AsciiStringTransform::Replace { from, to } => {
            transform_replace(pattern, min_bytes, max_bytes, from, to)
        }
    }
}

fn preserve_domain(
    summary: &AsciiSubjectSummary,
    effective_min: usize,
    max_bytes: usize,
) -> Option<RegexReplaceDomain> {
    build_domain_result(
        &summary.chars,
        (effective_min >= 1 && !summary.first.is_empty()).then_some(&summary.first),
        (effective_min >= 1 && !summary.last.is_empty()).then_some(&summary.last),
        effective_min,
        max_bytes,
    )
}

fn transform_trim(pattern: &str, min_bytes: usize, max_bytes: usize) -> Option<RegexReplaceDomain> {
    let summary = ascii_subject_summary(pattern)?;
    let effective_min = effective_min_bytes(&summary, min_bytes);
    if !summary.chars.iter().copied().any(is_go_ascii_whitespace) {
        return preserve_domain(&summary, effective_min, max_bytes);
    }
    let first_preserved = effective_min >= 1
        && !summary.first.is_empty()
        && !summary.first.iter().copied().any(is_go_ascii_whitespace);
    let last_preserved = effective_min >= 1
        && !summary.last.is_empty()
        && !summary.last.iter().copied().any(is_go_ascii_whitespace);
    let new_min = usize::from(first_preserved || last_preserved);
    build_domain_result(
        &summary.chars,
        first_preserved.then_some(&summary.first),
        last_preserved.then_some(&summary.last),
        new_min,
        max_bytes,
    )
}

fn transform_truncate(
    pattern: &str,
    min_bytes: usize,
    max_bytes: usize,
    width: i64,
) -> Option<RegexReplaceDomain> {
    if width == 0 {
        return Some(RegexReplaceDomain {
            pattern: String::new(),
            min_bytes: 0,
            max_bytes: 0,
        });
    }
    let summary = ascii_subject_summary(pattern)?;
    let effective_min = effective_min_bytes(&summary, min_bytes);
    let limit = usize::try_from(width.unsigned_abs()).ok()?;
    let new_min = effective_min.min(limit);
    let new_max = max_bytes.min(limit);
    let first_preserved =
        new_min >= 1 && !summary.first.is_empty() && (width > 0 || max_bytes <= limit);
    let last_preserved =
        new_min >= 1 && !summary.last.is_empty() && (width < 0 || max_bytes <= limit);
    build_domain_result(
        &summary.chars,
        first_preserved.then_some(&summary.first),
        last_preserved.then_some(&summary.last),
        new_min,
        new_max,
    )
}

fn transform_trim_suffix(
    pattern: &str,
    min_bytes: usize,
    max_bytes: usize,
    suffix: &str,
) -> Option<RegexReplaceDomain> {
    let summary = ascii_subject_summary(pattern)?;
    let effective_min = effective_min_bytes(&summary, min_bytes);
    if suffix.is_empty()
        || suffix
            .as_bytes()
            .last()
            .is_some_and(|byte| !summary.last.contains(byte))
    {
        return preserve_domain(&summary, effective_min, max_bytes);
    }
    let min_from_len = effective_min.saturating_sub(suffix.len());
    let first_preserved = !summary.first.is_empty()
        && (min_from_len >= 1
            || (effective_min >= 1
                && suffix
                    .as_bytes()
                    .first()
                    .is_some_and(|byte| !summary.first.contains(byte))));
    let new_min = if first_preserved {
        min_from_len.max(1)
    } else {
        min_from_len
    };
    build_domain_result(
        &summary.chars,
        first_preserved.then_some(&summary.first),
        None,
        new_min,
        max_bytes,
    )
}

fn transform_trim_prefix(
    pattern: &str,
    min_bytes: usize,
    max_bytes: usize,
    prefix: &str,
) -> Option<RegexReplaceDomain> {
    let summary = ascii_subject_summary(pattern)?;
    let effective_min = effective_min_bytes(&summary, min_bytes);
    if prefix.is_empty()
        || prefix
            .as_bytes()
            .first()
            .is_some_and(|byte| !summary.first.contains(byte))
    {
        return preserve_domain(&summary, effective_min, max_bytes);
    }
    let min_from_len = effective_min.saturating_sub(prefix.len());
    let last_preserved = !summary.last.is_empty()
        && (min_from_len >= 1
            || (effective_min >= 1
                && prefix
                    .as_bytes()
                    .last()
                    .is_some_and(|byte| !summary.last.contains(byte))));
    let new_min = if last_preserved {
        min_from_len.max(1)
    } else {
        min_from_len
    };
    build_domain_result(
        &summary.chars,
        None,
        last_preserved.then_some(&summary.last),
        new_min,
        max_bytes,
    )
}

fn transform_replace(
    pattern: &str,
    min_bytes: usize,
    max_bytes: usize,
    from: &str,
    to: &str,
) -> Option<RegexReplaceDomain> {
    if !to.is_ascii() {
        return None;
    }
    let summary = ascii_subject_summary(pattern)?;
    let effective_min = effective_min_bytes(&summary, min_bytes);
    if from.is_empty() {
        let mut out_chars = summary.chars;
        out_chars.extend(to.bytes());
        let new_max = if to.is_empty() { max_bytes } else { usize::MAX };
        return build_domain_result(&out_chars, None, None, effective_min, new_max);
    }
    let mut out_chars = summary.chars;
    if let [single] = from.as_bytes() {
        out_chars.remove(single);
    }
    out_chars.extend(to.bytes());
    let first_preserved = effective_min >= 1
        && !summary.first.is_empty()
        && from
            .as_bytes()
            .first()
            .is_some_and(|byte| !summary.first.contains(byte));
    let last_preserved = effective_min >= 1
        && !summary.last.is_empty()
        && from
            .as_bytes()
            .last()
            .is_some_and(|byte| !summary.last.contains(byte));
    let new_min = if to.len() >= from.len() {
        effective_min
    } else {
        usize::from(first_preserved || last_preserved)
    };
    let new_max = if to.len() <= from.len() {
        max_bytes
    } else {
        usize::MAX
    };
    build_domain_result(
        &out_chars,
        first_preserved.then_some(&summary.first),
        last_preserved.then_some(&summary.last),
        new_min,
        new_max,
    )
}

fn is_go_ascii_whitespace(byte: u8) -> bool {
    matches!(byte, b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r' | b' ')
}

fn effective_min_bytes(summary: &AsciiSubjectSummary, min_bytes: usize) -> usize {
    if summary.can_be_empty {
        0
    } else {
        min_bytes.max(1)
    }
}

fn compute_domain(
    pattern: &str,
    replacement: &str,
    subject_domain: Option<(&str, usize, usize)>,
) -> Option<RegexReplaceDomain> {
    if let Some(pattern_dfa) = compile_go_re2_pattern_dfa(pattern)
        && let Ok(pat_start) =
            pattern_dfa.start_state_forward(&Input::new(b"").anchored(Anchored::Yes))
        && !pattern_dfa.is_quit_state(pat_start)
        && !pattern_dfa.is_match_state(pattern_dfa.next_eoi_state(pat_start))
    {
        if let Some((subj_pat, subj_min, subj_max)) = subject_domain
            && let Some(refined) = domain_with_subject(
                &pattern_dfa,
                pat_start,
                replacement,
                subj_pat,
                subj_min,
                subj_max,
            )
        {
            return Some(refined);
        }
        return domain_for_any_utf8(&pattern_dfa, pat_start, replacement);
    }

    // Even when a valid Go RE2 pattern uses `^`/`$` anchors or can match `""`,
    // literal replacement over a known ASCII subject can only emit characters from
    // `subject_chars ∪ replacement_bytes`.
    let (subj_pat, _, subj_max) = subject_domain?;
    let printed = re2_to_rust_pattern(pattern, true)?;
    let _ = regex::RegexBuilder::new(&printed)
        .unicode(true)
        .crlf(false)
        .size_limit(256 * 1024)
        .dfa_size_limit(1024 * 1024)
        .build()
        .ok()?;
    let summary = ascii_subject_summary(subj_pat)?;
    let mut out_chars = summary.chars;
    out_chars.extend(replacement.bytes());
    let max_bytes = if replacement.is_empty() {
        subj_max
    } else {
        usize::MAX
    };
    build_domain_result(&out_chars, None, None, 0, max_bytes)
}

fn domain_with_subject(
    pattern_dfa: &dense::DFA<Vec<u32>>,
    pat_start: StateID,
    replacement: &str,
    subj_pat: &str,
    subj_min: usize,
    subj_max: usize,
) -> Option<RegexReplaceDomain> {
    let summary = ascii_subject_summary(subj_pat)?;
    let pat_graph = explore_dfa_live(pattern_dfa, pat_start)?;

    let mut out_chars = BTreeSet::new();
    for &byte in &summary.chars {
        if !dfa_matches_single_ascii(pattern_dfa, pat_start, byte)? {
            out_chars.insert(byte);
        }
    }
    out_chars.extend(replacement.bytes());

    let effective_min = effective_min_bytes(&summary, subj_min);
    let first_preserved = effective_min >= 1
        && !summary.first.is_empty()
        && summary.first.iter().all(|&byte| {
            let next = pattern_dfa.next_state(pat_start, byte);
            !pattern_dfa.is_quit_state(next) && !pat_graph.live.contains(&next)
        });
    let last_preserved = effective_min >= 1
        && !summary.last.is_empty()
        && summary
            .last
            .iter()
            .all(|&byte| !pat_graph.match_end_bytes.contains(&byte));

    let min_bytes = usize::from(first_preserved || last_preserved);
    let max_bytes = if replacement.len() <= 1 {
        subj_max
    } else {
        usize::MAX
    };

    build_domain_result(
        &out_chars,
        first_preserved.then_some(&summary.first),
        last_preserved.then_some(&summary.last),
        min_bytes,
        max_bytes,
    )
}

fn domain_for_any_utf8(
    pattern_dfa: &dense::DFA<Vec<u32>>,
    pat_start: StateID,
    replacement: &str,
) -> Option<RegexReplaceDomain> {
    if !dfa_matches_all_non_ascii_utf8(pattern_dfa, pat_start) {
        return None;
    }
    let mut out_chars = BTreeSet::new();
    for byte in 0..=127_u8 {
        if !dfa_matches_single_ascii(pattern_dfa, pat_start, byte)? {
            out_chars.insert(byte);
        }
    }
    out_chars.extend(replacement.bytes());
    build_domain_result(&out_chars, None, None, 0, usize::MAX)
}

fn build_domain_result(
    out_chars: &BTreeSet<u8>,
    first_chars: Option<&BTreeSet<u8>>,
    last_chars: Option<&BTreeSet<u8>>,
    min_bytes: usize,
    max_bytes: usize,
) -> Option<RegexReplaceDomain> {
    if min_bytes > max_bytes {
        return None;
    }
    if out_chars.is_empty() || max_bytes == 0 {
        return Some(RegexReplaceDomain {
            pattern: String::new(),
            min_bytes: 0,
            max_bytes: 0,
        });
    }
    if out_chars.len() == 128 && first_chars.is_none() && last_chars.is_none() && min_bytes == 0 {
        return None;
    }
    let out_cc = ascii_byte_class(out_chars)?;
    let (pattern, pattern_min) = match (first_chars, last_chars) {
        (Some(first), Some(last)) => {
            let first_cc = ascii_byte_class(first)?;
            let last_cc = ascii_byte_class(last)?;
            if min_bytes >= 2 {
                (format!("{first_cc}{out_cc}*{last_cc}"), 2)
            } else {
                (format!("{first_cc}(?:{out_cc}*{last_cc})?"), 1)
            }
        }
        (Some(first), None) => {
            let first_cc = ascii_byte_class(first)?;
            (format!("{first_cc}{out_cc}*"), 1)
        }
        (None, Some(last)) => {
            let last_cc = ascii_byte_class(last)?;
            (format!("{out_cc}*{last_cc}"), 1)
        }
        (None, None) => {
            if min_bytes >= 1 {
                (format!("{out_cc}+"), 1)
            } else {
                (format!("{out_cc}*"), 0)
            }
        }
    };
    if !portable_ascii_pattern(&pattern) {
        return None;
    }
    let min_bytes = min_bytes.max(pattern_min).min(max_bytes);
    Some(RegexReplaceDomain {
        pattern,
        min_bytes,
        max_bytes,
    })
}

fn ascii_byte_class(bytes: &BTreeSet<u8>) -> Option<String> {
    regex_character_class(bytes.iter().copied().map(char::from))
}

struct AsciiSubjectSummary {
    chars: BTreeSet<u8>,
    first: BTreeSet<u8>,
    last: BTreeSet<u8>,
    can_be_empty: bool,
}

fn ascii_subject_summary(pattern: &str) -> Option<AsciiSubjectSummary> {
    if !portable_ascii_pattern(pattern) {
        return None;
    }
    let dfa = dense::Builder::new()
        .syntax(
            regex_automata::util::syntax::Config::new()
                .unicode(false)
                .utf8(false)
                .crlf(true),
        )
        .configure(
            dense::Config::new()
                .dfa_size_limit(Some(256 * 1024))
                .determinize_size_limit(Some(1024 * 1024)),
        )
        .build(&format!(r"\A(?:{pattern})\z"))
        .ok()?;
    let start = dfa
        .start_state_forward(&Input::new(b"").anchored(Anchored::Yes))
        .ok()?;
    let graph = explore_dfa_live(&dfa, start)?;
    if !graph.live.contains(&start) {
        return None;
    }
    let mut chars = BTreeSet::new();
    let mut first = BTreeSet::new();
    let mut last = BTreeSet::new();
    for &state in &graph.live {
        for byte in 0..=u8::MAX {
            let next = dfa.next_state(state, byte);
            if !graph.live.contains(&next) {
                continue;
            }
            if !byte.is_ascii() {
                return None;
            }
            chars.insert(byte);
            if state == start {
                first.insert(byte);
            }
            if dfa.is_match_state(dfa.next_eoi_state(next)) {
                last.insert(byte);
            }
        }
    }
    Some(AsciiSubjectSummary {
        chars,
        first,
        last,
        can_be_empty: dfa.is_match_state(dfa.next_eoi_state(start)),
    })
}

struct LiveDfa {
    live: AHashSet<StateID>,
    /// Bytes `b` for which some live state transitions on `b` directly into an EOI-match state.
    match_end_bytes: BTreeSet<u8>,
}

fn explore_dfa_live(dfa: &dense::DFA<Vec<u32>>, start: StateID) -> Option<LiveDfa> {
    if dfa.is_quit_state(start) {
        return None;
    }
    let mut seen = AHashSet::new();
    let mut pending = Vec::new();
    let mut preds: AHashMap<StateID, Vec<StateID>> = AHashMap::new();
    let mut accepting = Vec::new();

    if !dfa.is_dead_state(start) {
        seen.insert(start);
        pending.push(start);
    }

    while let Some(state) = pending.pop() {
        if dfa.is_quit_state(state) {
            return None;
        }
        if dfa.is_match_state(dfa.next_eoi_state(state)) {
            accepting.push(state);
        }
        for byte in 0..=u8::MAX {
            let next = dfa.next_state(state, byte);
            if dfa.is_quit_state(next) {
                return None;
            }
            if dfa.is_dead_state(next) {
                continue;
            }
            let pred_list = preds.entry(next).or_default();
            if pred_list.last() != Some(&state) && !pred_list.contains(&state) {
                pred_list.push(state);
            }
            if seen.insert(next) {
                if seen.len() > MAX_DFA_STATES {
                    return None;
                }
                pending.push(next);
            }
        }
    }

    let mut live = AHashSet::new();
    let mut back = accepting;
    for &state in &back {
        live.insert(state);
    }
    while let Some(state) = back.pop() {
        if let Some(prevs) = preds.get(&state) {
            for &prev in prevs {
                if live.insert(prev) {
                    back.push(prev);
                }
            }
        }
    }

    let mut match_end_bytes = BTreeSet::new();
    for &state in &live {
        for byte in 0..=u8::MAX {
            let next = dfa.next_state(state, byte);
            if live.contains(&next) && dfa.is_match_state(dfa.next_eoi_state(next)) {
                match_end_bytes.insert(byte);
            }
        }
    }

    Some(LiveDfa {
        live,
        match_end_bytes,
    })
}

fn dfa_matches_single_ascii(dfa: &dense::DFA<Vec<u32>>, start: StateID, byte: u8) -> Option<bool> {
    let next = dfa.next_state(start, byte);
    if dfa.is_quit_state(next) {
        return None;
    }
    Some(dfa.is_match_state(dfa.next_eoi_state(next)))
}

fn dfa_matches_all_non_ascii_utf8(dfa: &dense::DFA<Vec<u32>>, start: StateID) -> bool {
    let step_range =
        |states: &BTreeSet<StateID>, range: RangeInclusive<u8>| -> Option<BTreeSet<StateID>> {
            let mut next = BTreeSet::new();
            for &state in states {
                for byte in range.clone() {
                    let dst = dfa.next_state(state, byte);
                    if dfa.is_quit_state(dst) || dfa.is_dead_state(dst) {
                        return None;
                    }
                    next.insert(dst);
                }
            }
            Some(next)
        };
    let all_match_eoi = |states: &BTreeSet<StateID>| {
        !states.is_empty()
            && states
                .iter()
                .all(|&state| dfa.is_match_state(dfa.next_eoi_state(state)))
    };
    let init = BTreeSet::from([start]);
    let sequences: &[&[RangeInclusive<u8>]] = &[
        // 2-byte UTF-8: U+0080..=U+07FF
        &[0xC2..=0xDF, 0x80..=0xBF],
        // 3-byte UTF-8: U+0800..=U+FFFF excluding surrogates U+D800..=U+DFFF (includes U+FFFD)
        &[0xE0..=0xE0, 0xA0..=0xBF, 0x80..=0xBF],
        &[0xE1..=0xEC, 0x80..=0xBF, 0x80..=0xBF],
        &[0xED..=0xED, 0x80..=0x9F, 0x80..=0xBF],
        &[0xEE..=0xEF, 0x80..=0xBF, 0x80..=0xBF],
        // 4-byte UTF-8: U+10000..=U+10FFFF
        &[0xF0..=0xF0, 0x90..=0xBF, 0x80..=0xBF, 0x80..=0xBF],
        &[0xF1..=0xF3, 0x80..=0xBF, 0x80..=0xBF, 0x80..=0xBF],
        &[0xF4..=0xF4, 0x80..=0x8F, 0x80..=0xBF, 0x80..=0xBF],
    ];
    sequences.iter().all(|ranges| {
        let mut states = init.clone();
        for range in *ranges {
            let Some(next) = step_range(&states, range.clone()) else {
                return false;
            };
            states = next;
        }
        all_match_eoi(&states)
    })
}

fn compile_go_re2_pattern_dfa(pattern: &str) -> Option<dense::DFA<Vec<u32>>> {
    let printed = re2_to_rust_pattern(pattern, false)?;

    dense::Builder::new()
        .syntax(
            regex_automata::util::syntax::Config::new()
                .unicode(true)
                .utf8(true),
        )
        .configure(
            dense::Config::new()
                .dfa_size_limit(Some(256 * 1024))
                .determinize_size_limit(Some(1024 * 1024)),
        )
        .build(&format!(r"\A(?:{printed})\z"))
        .ok()
}

#[cfg(test)]
#[path = "tests/regex_replace_domain.rs"]
mod tests;
