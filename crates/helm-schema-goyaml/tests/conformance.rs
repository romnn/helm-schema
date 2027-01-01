//! Fuzz-corpus conformance with the pinned Go reader.
//!
//! `fuzz_corpus_matches_go` replays an exported fuzz corpus through goyamlsweep and shrinks
//! every disagreement. Shrunk disagreements and the oracle's replies are committed to
//! `fixtures/goyaml-conformance.toml`, which the other tests replay without Go.

mod oracle;
#[path = "common/stage.rs"]
mod stage;
#[path = "common/wire.rs"]
mod wire;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use color_eyre::eyre::{self, OptionExt as _};
use helm_schema_goyaml::{Event, Reader, read_document};
use indoc::formatdoc;
use serde::Deserialize;
use serde_json::{Value, json};
use test_util::prelude::sim_assert_eq;

use oracle::Oracle;
use stage::stage_stream;
use wire::{compare, encoded};

const REGRESSIONS: &str = include_str!("fixtures/goyaml-conformance.toml");

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Regressions {
    #[serde(default)]
    yaml: Vec<YamlCase>,
    #[serde(default)]
    stages: Vec<StageCase>,
    #[serde(default)]
    merge: Vec<MergeCase>,
}

/// A reader input and the oracle's `read` reply.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct YamlCase {
    name: String,
    note: String,
    /// Base64 bytes.
    input: String,
    oracle: String,
}

/// A stage input and the oracle's `stages` reply.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StageCase {
    name: String,
    note: String,
    text: String,
    width: usize,
    oracle: String,
}

/// Two inputs that differ only in a one-line ASCII comment lead, read through the same text.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MergeCase {
    name: String,
    note: String,
    lead_a: usize,
    lead_b: usize,
    /// Text both readers read before the merge point.
    body: String,
    /// The shared continuation.
    suffix: String,
    /// Whether the oracle's replies show that the phase is observable.
    phase_dependent: bool,
    oracle_a: String,
    oracle_b: String,
}

fn regressions() -> eyre::Result<Regressions> {
    Ok(toml::from_str(REGRESSIONS)?)
}

fn lead(len: usize) -> String {
    format!("#{}\n", "a".repeat(len))
}

/// Compares the port's first-document diagnostic text with Go's `yaml:` error.
fn message_mismatch(input: &[u8], oracle: &Value) -> Option<String> {
    let ours = read_document(input).err()?;
    let theirs = oracle.pointer("/v2/error/message")?.as_str()?;
    let theirs = theirs.strip_prefix("yaml: ").unwrap_or(theirs);
    // `decode.go:111` prefixes the line unless it is zero.
    let ours = match ours.line() {
        0 => ours.to_string(),
        line => format!("line {line}: {ours}"),
    };
    (ours != theirs).then(|| format!("port message {ours:?}; Go {theirs:?}"))
}

/// Classifies a disagreement by the first observation that differs.
fn yaml_mismatch(input: &[u8], oracle: &Value) -> Option<(String, String)> {
    if let Err(err) = compare(input, oracle, true) {
        let detail = err.to_string();
        let category = [
            ("port error", "error"),
            ("port tree", "tree"),
            ("port events", "events"),
            ("port document end", "end"),
            ("target Generic", "sigs"),
            ("target Map", "map"),
            ("target Array", "array"),
            ("target Head", "head"),
        ]
        .into_iter()
        .find_map(|(needle, name)| detail.contains(needle).then_some(name))
        .unwrap_or("other");
        return Some((category.to_owned(), detail));
    }
    message_mismatch(input, oracle).map(|detail| {
        let theirs = oracle
            .pointer("/v2/error/message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let problem = theirs
            .strip_prefix("yaml: ")
            .unwrap_or(theirs)
            .split(": ")
            .find(|part| !part.starts_with("line "))
            .unwrap_or_default();
        let words: Vec<&str> = problem.split_whitespace().take(3).collect();
        (format!("message:{}", words.join("_")), detail)
    })
}

fn stage_mismatch(text: &str, width: usize, oracle: &Value) -> Option<(String, String)> {
    let actual = stage_stream(text, width);
    let fields: Vec<&str> = ["split", "indent", "nindent", "trim", "quote", "strip"]
        .into_iter()
        .filter(|field| actual.get(*field) != oracle.get(*field))
        .collect();
    (!fields.is_empty()).then(|| {
        (
            fields.join("+"),
            format!("text {text:?} width {width}: port {actual}; Go {oracle}"),
        )
    })
}

/// Every recorded reader disagreement now matches the recorded Go reply.
#[test]
fn recorded_reader_results_match_go() -> eyre::Result<()> {
    let Regressions { yaml, .. } = regressions()?;
    for YamlCase {
        name,
        note,
        input,
        oracle,
    } in &yaml
    {
        let input = base64::engine::general_purpose::STANDARD.decode(input)?;
        let oracle: Value = serde_json::from_str(oracle)?;
        sim_assert_eq!(have: yaml_mismatch(&input, &oracle), want: None, "case {name}: {note}");
    }
    eprintln!("recorded reader cases={}", yaml.len());
    Ok(())
}

/// Every recorded stage disagreement now matches the recorded Go reply.
#[test]
fn recorded_stage_results_match_go() -> eyre::Result<()> {
    let Regressions { stages, .. } = regressions()?;
    for StageCase {
        name,
        note,
        text,
        width,
        oracle,
    } in &stages
    {
        let oracle: Value = serde_json::from_str(oracle)?;
        sim_assert_eq!(have: stage_mismatch(text, *width, &oracle), want: None, "case {name}: {note}");
    }
    eprintln!("recorded stage cases={}", stages.len());
    Ok(())
}

fn events(input: &[u8]) -> Vec<Event> {
    let mut reader = Reader::default();
    let mut events = Vec::new();
    let mut sink = |event: &Event| {
        events.push(event.clone());
        Ok(())
    };
    if reader.push_bytes(input, &mut sink).is_ok() {
        let _finished = reader.finish(&mut sink);
    }
    events
}

/// The guarded merge rule forgets the 512-byte phase only where Go cannot observe it.
///
/// For each recorded pair, both inputs match Go, the merge keys after the shared body differ,
/// and `phase_free` merges them exactly when Go's replies agree.
/// The phase-dependent pairs are the phase judgment's counterexamples: a U+FEFF queued before
/// the merge point becomes the decoded-buffer head in only one alignment.
#[test]
fn merge_rule_forgets_only_unobservable_phases() -> eyre::Result<()> {
    let Regressions { merge, .. } = regressions()?;
    let mut dependent = 0;
    for MergeCase {
        name,
        note,
        lead_a,
        lead_b,
        body,
        suffix,
        phase_dependent,
        oracle_a,
        oracle_b,
    } in &merge
    {
        let oracle_a: Value = serde_json::from_str(oracle_a)?;
        let oracle_b: Value = serde_json::from_str(oracle_b)?;
        let input_a = format!("{}{body}{suffix}", lead(*lead_a));
        let input_b = format!("{}{body}{suffix}", lead(*lead_b));
        sim_assert_eq!(have: yaml_mismatch(input_a.as_bytes(), &oracle_a), want: None, "case {name} A");
        sim_assert_eq!(have: yaml_mismatch(input_b.as_bytes(), &oracle_b), want: None, "case {name} B");
        sim_assert_eq!(
            have: oracle_a.get("v2") != oracle_b.get("v2"),
            want: *phase_dependent,
            "case {name}: Go phase dependence; {note}"
        );
        let control = |lead_len: usize| {
            let mut reader = Reader::default();
            let prefix = format!("{}{body}", lead(lead_len));
            reader
                .push_bytes(prefix.as_bytes(), &mut |_| Ok(()))
                .map(|()| reader.control())
        };
        let (control_a, control_b) = (control(*lead_a)?, control(*lead_b)?);
        assert!(
            control_a != control_b,
            "case {name}: the phases must differ"
        );
        let merged =
            control_a.phase_free().is_some() && control_a.phase_free() == control_b.phase_free();
        sim_assert_eq!(
            have: merged,
            want: !phase_dependent,
            "case {name}: guarded merge of {control_a:?} and {control_b:?}"
        );
        if *phase_dependent {
            dependent += 1;
            assert!(
                events(input_a.as_bytes()) != events(input_b.as_bytes()),
                "case {name}: the port must reproduce the phase dependence"
            );
        }
    }
    assert!(
        dependent >= 2,
        "both phase-judgment counterexamples are recorded"
    );
    eprintln!("merge pairs={} phase-dependent={dependent}", merge.len());
    Ok(())
}

#[derive(Debug, Deserialize)]
struct Export {
    yaml: Vec<String>,
    stages: Vec<ExportStage>,
}

#[derive(Debug, Deserialize)]
struct ExportStage {
    text: String,
    width: usize,
}

struct Disagreement {
    category: String,
    detail: String,
    input: Vec<u8>,
}

const BATCH: usize = 512;

/// Disagreement classes documented in `fuzz/known-issues/README.md`; reported, not failed.
const KNOWN_GAPS: &[&str] = &[
    // Go appends the key's `%#v` rendering, whose order for mixed key types follows fmt's
    // pointer-ordered type sort; kind, line and acceptance agree.
    "yaml/message:invalid_map_key",
];

fn replay_yaml(inputs: &[Vec<u8>]) -> eyre::Result<Vec<Disagreement>> {
    let workers = std::env::var("GOYAML_CONFORMANCE_JOBS")
        .ok()
        .and_then(|jobs| jobs.parse().ok())
        .unwrap_or(4_usize)
        .clamp(1, 4);
    let share = inputs.len().div_ceil(workers).max(1);
    std::thread::scope(|scope| {
        let handles: Vec<_> = inputs
            .chunks(share)
            .map(|slice| {
                scope.spawn(move || -> eyre::Result<Vec<Disagreement>> {
                    let mut oracle = Oracle::start()?;
                    let mut found = Vec::new();
                    for batch in slice.chunks(BATCH) {
                        let reply = oracle.request(&json!({"op":"read_batch","data":batch.iter().map(|input| encoded(input)).collect::<Vec<_>>()}))?;
                        let replies = reply.as_array().ok_or_eyre("oracle batch is not an array")?;
                        sim_assert_eq!(have: replies.len(), want: batch.len());
                        for (input, reply) in batch.iter().zip(replies) {
                            if let Some((category, detail)) = yaml_mismatch(input, reply) {
                                found.push(Disagreement {
                                    category,
                                    detail,
                                    input: input.clone(),
                                });
                            }
                        }
                    }
                    oracle.finish()?;
                    Ok(found)
                })
            })
            .collect();
        let mut found = Vec::new();
        for handle in handles {
            found.extend(
                handle
                    .join()
                    .map_err(|_| eyre::eyre!("replay worker panicked"))??,
            );
        }
        Ok(found)
    })
}

fn read_reply(oracle: &mut Oracle, input: &[u8]) -> eyre::Result<Value> {
    oracle.request(&json!({"op":"read","data":encoded(input)}))
}

/// Greedy delta debugging that keeps the disagreement's category.
fn shrink(
    input: &[u8],
    mut same: impl FnMut(&[u8]) -> eyre::Result<bool>,
) -> eyre::Result<Vec<u8>> {
    let mut current = input.to_vec();
    let mut width = current.len().div_ceil(2).max(1);
    loop {
        let mut progressed = false;
        let mut start = 0;
        while start < current.len() {
            let end = (start + width).min(current.len());
            let mut candidate = current.clone();
            candidate.drain(start..end);
            if same(&candidate)? {
                current = candidate;
                progressed = true;
            } else {
                start += width;
            }
        }
        if !progressed {
            if width == 1 {
                return Ok(current);
            }
            width = width.div_ceil(2);
        }
    }
}

/// A TOML basic string: JSON escapes are valid TOML escapes, except that TOML also forbids a raw DEL.
fn toml_string(text: &str) -> String {
    Value::String(text.to_owned())
        .to_string()
        .replace('\u{7f}', "\\u007F")
}

struct StageDisagreement {
    category: String,
    detail: String,
    text: String,
    width: usize,
}

fn replay_stages(
    oracle: &mut Oracle,
    stages: &[ExportStage],
) -> eyre::Result<Vec<StageDisagreement>> {
    let mut by_width: BTreeMap<usize, Vec<&str>> = BTreeMap::new();
    for ExportStage { text, width } in stages {
        by_width.entry(*width).or_default().push(text);
    }
    let mut found = Vec::new();
    for (width, texts) in &by_width {
        for batch in texts.chunks(BATCH) {
            let reply = oracle.request(&json!({"op":"stages_batch","width":width,"data":batch}))?;
            let replies = reply.as_array().ok_or_eyre("stage batch is not an array")?;
            sim_assert_eq!(have: replies.len(), want: batch.len());
            for (text, reply) in batch.iter().zip(replies) {
                if let Some((category, detail)) = stage_mismatch(text, *width, reply) {
                    found.push(StageDisagreement {
                        category,
                        detail,
                        text: (*text).to_owned(),
                        width: *width,
                    });
                }
            }
        }
    }
    found.sort_by_key(|disagreement| disagreement.text.len());
    Ok(found)
}

/// How many disagreements of one category are shrunk and reported.
const SHRUNK_PER_CATEGORY: usize = 4;

/// Shrinks the first disagreements of each category and renders them as fixture entries.
fn report(
    oracle: &mut Oracle,
    found: &[Disagreement],
    stage_found: &[StageDisagreement],
) -> eyre::Result<String> {
    let mut report = String::new();
    let mut shrunk: BTreeMap<String, usize> = BTreeMap::new();
    for Disagreement {
        category,
        detail,
        input,
    } in found
    {
        let seen = shrunk.entry(format!("yaml/{category}")).or_default();
        if *seen >= SHRUNK_PER_CATEGORY {
            continue;
        }
        *seen += 1;
        let small = shrink(input, |candidate| {
            let reply = read_reply(oracle, candidate)?;
            Ok(yaml_mismatch(candidate, &reply).is_some_and(|(found, _)| found == *category))
        })?;
        let reply = read_reply(oracle, &small)?;
        let detail =
            yaml_mismatch(&small, &reply).map_or_else(|| detail.clone(), |(_, detail)| detail);
        writeln!(
            report,
            "{}",
            formatdoc! {"
                [[yaml]]
                name = {name}
                note = {note}
                input = {input}
                oracle = {oracle}
            ",
                name = toml_string(&format!("{category}-{seen}")),
                note = toml_string(&detail),
                input = toml_string(&encoded(&small)),
                oracle = toml_string(&reply.to_string()),
            }
        )?;
    }
    for StageDisagreement {
        category,
        detail,
        text,
        width,
    } in stage_found
    {
        let seen = shrunk.entry(format!("stages/{category}")).or_default();
        if *seen >= SHRUNK_PER_CATEGORY {
            continue;
        }
        *seen += 1;
        let small = shrink(text.as_bytes(), |candidate| {
            let Ok(candidate) = std::str::from_utf8(candidate) else {
                return Ok(false);
            };
            let reply = oracle.request(&json!({"op":"stages","text":candidate,"width":width}))?;
            Ok(stage_mismatch(candidate, *width, &reply)
                .is_some_and(|(found, _)| found == *category))
        })?;
        let small = String::from_utf8(small)?;
        let reply = oracle.request(&json!({"op":"stages","text":small,"width":width}))?;
        let detail = stage_mismatch(&small, *width, &reply)
            .map_or_else(|| detail.clone(), |(_, detail)| detail);
        writeln!(
            report,
            "{}",
            formatdoc! {"
                [[stages]]
                name = {name}
                note = {note}
                text = {text}
                width = {width}
                oracle = {oracle}
            ",
                name = toml_string(&format!("{category}-{seen}")),
                note = toml_string(&detail),
                text = toml_string(&small),
                oracle = toml_string(&reply.to_string()),
            }
        )?;
    }
    Ok(report)
}

/// Replays an exported fuzz corpus through goyamlsweep and writes shrunk disagreements.
///
/// `GOYAML_CONFORMANCE_INPUTS` names the export from the fuzz crate's `export` example;
/// `GOYAML_CONFORMANCE_OUT` receives regression entries for `fixtures/goyaml-conformance.toml`;
/// `GOYAML_CONFORMANCE_JOBS` caps the oracle workers (default and maximum 4).
#[test]
fn fuzz_corpus_matches_go() -> eyre::Result<()> {
    let scratch = test_util::scratch::ScratchDir::new("goyaml-conformance")?;
    let (Export { yaml, stages }, out) =
        if let Some(inputs) = std::env::var_os("GOYAML_CONFORMANCE_INPUTS") {
            let out = std::env::var_os("GOYAML_CONFORMANCE_OUT")
                .ok_or_eyre("GOYAML_CONFORMANCE_OUT is unset")?;
            (
                serde_json::from_slice(&std::fs::read(inputs)?)?,
                PathBuf::from(out),
            )
        } else {
            let Regressions { yaml, stages, .. } = regressions()?;
            let mut reader_cases = vec!["YTogW2IsIGNdCg==".into(), "YTogW2IsCg==".into()];
            reader_cases.extend(yaml.into_iter().map(|case| case.input));
            let stage_cases = stages
                .into_iter()
                .map(|case| ExportStage {
                    text: case.text,
                    width: case.width,
                })
                .collect();
            (
                Export {
                    yaml: reader_cases,
                    stages: stage_cases,
                },
                scratch.path().join("report.toml"),
            )
        };
    let yaml: Vec<Vec<u8>> = yaml
        .iter()
        .map(|input| base64::engine::general_purpose::STANDARD.decode(input))
        .collect::<Result<_, _>>()?;
    let mut found = replay_yaml(&yaml)?;
    found.sort_by_key(|disagreement| disagreement.input.len());
    let mut oracle = Oracle::start()?;
    let stage_found = replay_stages(&mut oracle, &stages)?;
    let mut by_category: BTreeMap<String, usize> = BTreeMap::new();
    for Disagreement { category, .. } in &found {
        *by_category.entry(format!("yaml/{category}")).or_default() += 1;
    }
    for StageDisagreement { category, .. } in &stage_found {
        *by_category.entry(format!("stages/{category}")).or_default() += 1;
    }
    let report = report(&mut oracle, &found, &stage_found)?;
    oracle.finish()?;
    std::fs::write(Path::new(&out), report)?;
    eprintln!(
        "conformance replay: reader inputs={} stage inputs={} disagreements={by_category:?}",
        yaml.len(),
        stages.len()
    );
    let open: BTreeMap<_, _> = by_category
        .into_iter()
        .filter(|(category, _)| !KNOWN_GAPS.contains(&category.as_str()))
        .collect();
    sim_assert_eq!(have: open, want: BTreeMap::new(), "fuzz corpus disagreements with Go");
    Ok(())
}
