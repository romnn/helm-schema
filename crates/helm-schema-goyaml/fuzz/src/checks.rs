//! The in-process properties every fuzz target asserts.
//!
//! Each check panics with the input on a violation, which libFuzzer records as a crash.

use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

use helm_schema_goyaml::stages::{self, is_space};
use helm_schema_goyaml::{
    ErrorKind, Reader, Target, decode_events, has_json_key_collisions, read_document, to_json,
    unmarshal, values_map,
};
use regex::Regex;

use crate::cases::{ChunkCase, MergeCase, StageCase};
use crate::run::{self, Session, without_indexes, without_scalar_text};

/// Reads arbitrary bytes through every whole-input entry point.
///
/// The cloned-event path, the owned fast path and a syntax-only reader must agree, and every
/// conversion of a decoded value must return instead of panicking.
///
/// # Panics
///
/// Panics with the input when any two paths disagree.
pub fn check_read(input: &[u8]) {
    let document = read_document(input);
    let fast = unmarshal(input);
    similar_asserts::assert_eq!(
        document.as_ref().map(|document| &document.value),
        fast.as_ref(),
        "read_document and unmarshal disagree on {input:?}"
    );
    let whole = run::bytes(Reader::default(), input, &[]);
    // Node-graph failures surface only through read_document's own event consumer.
    match &document {
        Err(err) if err.kind() == ErrorKind::Decode => {}
        Err(err) => similar_asserts::assert_eq!(
            whole.error.as_ref(),
            Some(err),
            "the event reader and read_document disagree on {input:?}"
        ),
        Ok(_) => similar_asserts::assert_eq!(
            whole.error,
            None,
            "only the event reader failed on {input:?}"
        ),
    }
    if let Ok(document) = &document {
        similar_asserts::assert_eq!(
            whole.events(),
            document.events,
            "read_document events differ from the reader's on {input:?}"
        );
        similar_asserts::assert_eq!(
            decode_events(&document.events).as_ref(),
            Ok(&document.value),
            "decode_events disagrees with read_document on {input:?}"
        );
        for target in [Target::Generic, Target::Map, Target::Array, Target::Head] {
            let _converted = to_json(&document.value, target);
        }
        let _collides = has_json_key_collisions(&document.value);
        let _values = values_map(&document.value);
        let _tagged = document.value.tagged();
    }
    let syntax = run::bytes(Reader::syntax_only(), input, &[]);
    similar_asserts::assert_eq!(
        without_scalar_text(syntax.items.clone()),
        without_scalar_text(whole.items.clone()),
        "syntax-only items differ on {input:?}"
    );
    similar_asserts::assert_eq!(
        (&syntax.error, syntax.done, syntax.end, &syntax.control),
        (&whole.error, whole.done, whole.end, &whole.control),
        "syntax-only outcome differs on {input:?}"
    );
}

/// Feeds one input whole, in random byte partitions, by character and in random string
/// partitions.
///
/// Byte partitions must agree exactly, and so must string partitions with character steps.
/// Between bytes and characters, everything must agree except syntax delivered before a reader
/// error: the byte path scans nothing until three bytes select the encoding, so its provisional
/// syntax is a prefix of the character path's. Go itself reports no syntax for such inputs,
/// because it validates the raw window before scanning, and both paths retract theirs.
///
/// # Panics
///
/// Panics with the input and partition when two paths disagree.
pub fn check_chunks(case: ChunkCase<'_>) {
    let ChunkCase { input, mut rng } = case;
    let whole = run::bytes(Reader::default(), input, &[]);
    let cuts = rng.cuts(input.len());
    let chunked = run::bytes(Reader::default(), input, &cuts);
    similar_asserts::assert_eq!(chunked, whole, "byte partition {cuts:?} of {input:?}");
    let Ok(text) = std::str::from_utf8(input) else {
        return;
    };
    let stepped = run::steps(Reader::default(), text);
    let cuts = rng.cuts(input.len());
    let pushed = run::strs(Reader::default(), text, &cuts);
    similar_asserts::assert_eq!(pushed, stepped, "string partition {cuts:?} of {input:?}");
    similar_asserts::assert_eq!(
        (&stepped.error, stepped.done, stepped.end, &stepped.control),
        (&whole.error, whole.done, whole.end, &whole.control),
        "character steps and bytes end differently on {input:?}"
    );
    let reader_failed = whole
        .error
        .as_ref()
        .is_some_and(|err| err.kind() == ErrorKind::Reader);
    if reader_failed {
        assert!(
            stepped.items.starts_with(&whole.items),
            "byte syntax is not a prefix of character syntax on {input:?}: {:?} vs {:?}",
            whole.items,
            stepped.items
        );
    } else {
        similar_asserts::assert_eq!(stepped.items, whole.items, "character steps of {input:?}");
    }
}

/// Counts of merge-key outcomes, shared by the fuzz target and the corpus export.
pub struct MergeStats {
    /// Cases examined.
    pub cases: AtomicU64,
    /// Merges whose controls differed only in a forgettable phase, with a permitted continuation.
    pub checked: AtomicU64,
    /// Phase-free controls agreed but the continuation was not permitted or BOM-free.
    pub excluded_continuation: AtomicU64,
}

/// Process-wide merge-key counters.
pub static MERGE_STATS: MergeStats = MergeStats {
    cases: AtomicU64::new(0),
    checked: AtomicU64::new(0),
    excluded_continuation: AtomicU64::new(0),
};

/// How one merge-key case was classified.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeVerdict {
    /// The merge keys were already equal, phase included.
    Identical,
    /// The keys differ beyond a phase the rule may forget.
    Distinct,
    /// The keys agree once the phase is forgotten, but the phase already changed what the two
    /// readers produced before the merge point. Keys omit payloads, so such readers are not
    /// equal except for the phase, and the rule makes no claim about them.
    DivergedBeforeMerge,
    /// The rule permits forgetting the phase, but the continuation is not permitted and BOM-free.
    ExcludedContinuation,
    /// The rule held and both readers reported identical results.
    Checked,
}

/// Whether go-yaml's reader permits `character` (`readerc.go:91`), excluding U+FEFF.
#[must_use]
pub fn permitted_without_bom(character: char) -> bool {
    character != '\u{feff}'
        && matches!(u32::from(character), 0x09 | 0x0a | 0x0d | 0x20..=0x7e | 0x85 | 0xa0..=0xd7ff | 0xe000..=0xfffd | 0x0001_0000..=0x0010_ffff)
}

/// Results that two merged readers must share, with absolute character indexes removed.
#[derive(Debug, PartialEq, Eq)]
pub struct Relative {
    items: Vec<run::Item>,
    error: Option<helm_schema_goyaml::Error>,
    done: bool,
    end: Option<(usize, usize)>,
    value: Option<Result<helm_schema_goyaml::Value, helm_schema_goyaml::Error>>,
}

/// Projects an outcome to the results two merged readers must share.
#[must_use]
pub fn relative(outcome: run::Outcome) -> Relative {
    let value = outcome
        .error
        .is_none()
        .then(|| decode_events(&outcome.events()));
    Relative {
        items: without_indexes(outcome.items),
        error: outcome.error,
        done: outcome.done,
        end: outcome.end.map(|mark| (mark.line, mark.column)),
        value,
    }
}

/// Feeds the merge case's two prefixes, then the shared continuation, and classifies it.
#[must_use]
pub fn merge_outcomes(case: &MergeCase) -> (MergeVerdict, Relative, Relative) {
    let MergeCase {
        lead_a,
        lead_b,
        body,
        suffix,
        cuts,
    } = case;
    let mut a = Session::new(Reader::default());
    let mut b = Session::new(Reader::default());
    a.push_bytes(&[lead_a.as_slice(), body].concat());
    b.push_bytes(&[lead_b.as_slice(), body].concat());
    let (control_a, control_b) = (a.control(), b.control());
    // Finishing a copy at the merge point flushes the payload of any token still in progress.
    let history = |session: &Session| relative(session.clone().finish());
    let verdict = if control_a == control_b {
        MergeVerdict::Identical
    } else if control_a.phase_free().is_none() || control_a.phase_free() != control_b.phase_free() {
        MergeVerdict::Distinct
    } else if history(&a) != history(&b) {
        MergeVerdict::DivergedBeforeMerge
    } else if std::str::from_utf8(suffix).is_ok_and(|text| text.chars().all(permitted_without_bom))
    {
        MergeVerdict::Checked
    } else {
        MergeVerdict::ExcludedContinuation
    };
    a.push_bytes(suffix);
    let mut begin = 0;
    for end in run::partition(suffix.len(), cuts) {
        b.push_bytes(suffix.get(begin..end).unwrap_or_default());
        begin = end;
    }
    (verdict, relative(a.finish()), relative(b.finish()))
}

/// Two readers equal except for the validation phase must report identical results whenever
/// the guarded merge rule permits forgetting that phase.
///
/// Equal except for the phase means equal phase-free keys and identical results so far,
/// compared by finishing a copy of each reader at the merge point.
///
/// # Panics
///
/// Panics with the case when the rule merges two readers whose results differ.
pub fn check_merge(case: &MergeCase) -> MergeVerdict {
    MERGE_STATS.cases.fetch_add(1, Ordering::Relaxed);
    let (verdict, a, b) = merge_outcomes(case);
    match verdict {
        MergeVerdict::Checked => {
            similar_asserts::assert_eq!(
                a,
                b,
                "merge rule violated: lead {} vs {} bytes, body {:?}, suffix {:?}",
                case.lead_a.len(),
                case.lead_b.len(),
                String::from_utf8_lossy(&case.body),
                String::from_utf8_lossy(&case.suffix)
            );
            let checked = MERGE_STATS.checked.fetch_add(1, Ordering::Relaxed) + 1;
            if checked.is_power_of_two() {
                eprintln!(
                    "merge_key: cases={} rule-satisfying merges checked={checked} excluded continuations={}",
                    MERGE_STATS.cases.load(Ordering::Relaxed),
                    MERGE_STATS.excluded_continuation.load(Ordering::Relaxed)
                );
            }
        }
        MergeVerdict::ExcludedContinuation => {
            MERGE_STATS
                .excluded_continuation
                .fetch_add(1, Ordering::Relaxed);
        }
        MergeVerdict::Identical | MergeVerdict::Distinct | MergeVerdict::DivergedBeforeMerge => {}
    }
    verdict
}

// Helm `pkg/release/v1/util/manifest.go:37`; Go's `\s` is `[\t\n\f\r ]`, unlike Rust's ASCII class.
static SEPARATOR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|[\t\n\x0C\r ]*\n)---[\t\n\x0C\r ]*").unwrap_or_else(|err| panic!("{err}"))
});

/// Helm v4.2.3's `SplitManifests` (`pkg/release/v1/util/manifest.go:50-70`) over Go's
/// `regexp.Split(s, -1)` (`regexp.go:1243-1272`).
#[must_use]
pub fn go_split_manifests(text: &str) -> Vec<String> {
    let text = text.trim_start_matches(is_space);
    let mut docs = Vec::new();
    if text.is_empty() {
        docs.push("");
    } else {
        let (mut begin, mut end) = (0, 0);
        for found in SEPARATOR.find_iter(text) {
            end = found.start();
            if found.end() != 0 {
                docs.push(text.get(begin..end).unwrap_or_default());
            }
            begin = found.end();
        }
        if end != text.len() {
            docs.push(text.get(begin..).unwrap_or_default());
        }
    }
    docs.into_iter()
        .filter(|doc| !doc.trim_matches(is_space).is_empty())
        .map(|doc| doc.trim_start_matches(is_space).to_owned())
        .collect()
}

/// Inverts Go's `strconv.Quote` escapes; `None` for anything Quote cannot produce.
#[must_use]
pub fn go_unquote(quoted: &str) -> Option<String> {
    let inner = quoted.strip_prefix('"')?.strip_suffix('"')?;
    let mut output = String::new();
    let mut chars = inner.chars();
    while let Some(character) = chars.next() {
        match character {
            '"' => return None,
            '\\' => {}
            character => {
                output.push(character);
                continue;
            }
        }
        let digits = match chars.next()? {
            'a' => {
                output.push('\u{7}');
                continue;
            }
            'b' => {
                output.push('\u{8}');
                continue;
            }
            'f' => {
                output.push('\u{c}');
                continue;
            }
            'n' => {
                output.push('\n');
                continue;
            }
            'r' => {
                output.push('\r');
                continue;
            }
            't' => {
                output.push('\t');
                continue;
            }
            'v' => {
                output.push('\u{b}');
                continue;
            }
            escaped @ ('\\' | '"') => {
                output.push(escaped);
                continue;
            }
            'x' => 2,
            'u' => 4,
            'U' => 8,
            _ => return None,
        };
        let hex: String = chars.by_ref().take(digits).collect();
        if hex.len() != digits {
            return None;
        }
        output.push(char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?);
    }
    Some(output)
}

/// Compares Helm's and Sprig's text stages with their Go definitions.
///
/// # Panics
///
/// Panics with the text when a stage differs from its definition.
pub fn check_stages(case: &StageCase) {
    let StageCase { width, text } = case;
    let width = *width;
    let pad = " ".repeat(width);
    let indented = format!("{pad}{}", text.replace('\n', &format!("\n{pad}")));
    similar_asserts::assert_eq!(
        stages::indent(width, text),
        indented,
        "indent {width} of {text:?}"
    );
    similar_asserts::assert_eq!(
        stages::nindent(width, text),
        format!("\n{indented}"),
        "nindent {width} of {text:?}"
    );
    similar_asserts::assert_eq!(
        stages::trim(text),
        text.trim_matches(is_space),
        "trim of {text:?}"
    );
    similar_asserts::assert_eq!(
        stages::strip_no_value(text),
        text.replace("<no value>", ""),
        "strip of {text:?}"
    );
    let quoted = stages::quote(text);
    similar_asserts::assert_eq!(
        go_unquote(&quoted).as_deref(),
        Some(text.as_str()),
        "quote of {text:?} gave {quoted:?}"
    );
    similar_asserts::assert_eq!(
        stages::split_manifests(text),
        go_split_manifests(text),
        "split of {text:?}"
    );
}
