//! Exports fuzz corpora as reader and stage inputs for the Go replay, and replays the merge-key
//! corpus through the merge rule.
//!
//! Usage: `export <out.json> <target>=<corpus-dir>...`, where `<target>` names the fuzz target
//! that produced the directory. The output feeds `GOYAML_CONFORMANCE_INPUTS` of the
//! `fuzz_corpus_matches_go` test in `crates/helm-schema-goyaml/tests/conformance.rs`.

use std::collections::{BTreeMap, BTreeSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;

use arbitrary::{Arbitrary as _, Unstructured};
use base64::Engine as _;
use helm_schema_goyaml_fuzz::cases::{ChunkCase, MergeCase, StageCase};
use helm_schema_goyaml_fuzz::checks::{MergeVerdict, check_merge};
use helm_schema_goyaml_fuzz::structured::Stream;
use serde_json::json;

/// The stage width used for reader inputs, matching the `structured` target.
const READER_STAGE_WIDTH: usize = 2;

/// Adds a reader input, and its text as a stage input when it is UTF-8.
fn add_reader(
    input: Vec<u8>,
    yaml: &mut BTreeSet<Vec<u8>>,
    stages: &mut BTreeSet<(String, usize)>,
) {
    if let Ok(text) = std::str::from_utf8(&input) {
        stages.insert((text.to_owned(), READER_STAGE_WIDTH));
    }
    yaml.insert(input);
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let out = args
        .next()
        .ok_or("usage: export <out.json> <target>=<dir>...")?;
    let mut yaml = BTreeSet::new();
    let mut stages = BTreeSet::new();
    let mut files: BTreeMap<String, usize> = BTreeMap::new();
    let mut verdicts: BTreeMap<String, usize> = BTreeMap::new();
    let mut violations = Vec::new();
    for arg in args {
        let (target, dir) = arg.split_once('=').ok_or("expected <target>=<dir>")?;
        let mut paths: Vec<_> = std::fs::read_dir(Path::new(dir))?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<Result<_, _>>()?;
        paths.sort();
        for path in paths {
            let data = std::fs::read(&path)?;
            *files.entry(target.to_owned()).or_default() += 1;
            match target {
                "read" => add_reader(data, &mut yaml, &mut stages),
                "chunk_invariance" => {
                    add_reader(
                        ChunkCase::decode(&data).input.to_vec(),
                        &mut yaml,
                        &mut stages,
                    );
                }
                "merge_key" => {
                    let case = MergeCase::decode(&data);
                    add_reader(case.input_a(), &mut yaml, &mut stages);
                    add_reader(case.input_b(), &mut yaml, &mut stages);
                    match catch_unwind(AssertUnwindSafe(|| check_merge(&case))) {
                        Ok(verdict) => {
                            let name = match verdict {
                                MergeVerdict::Identical => "identical",
                                MergeVerdict::Distinct => "distinct",
                                MergeVerdict::DivergedBeforeMerge => "diverged-before-merge",
                                MergeVerdict::ExcludedContinuation => "excluded-continuation",
                                MergeVerdict::Checked => "checked",
                            };
                            *verdicts.entry(name.to_owned()).or_default() += 1;
                        }
                        Err(_) => violations.push(path.display().to_string()),
                    }
                }
                "stages" => {
                    let StageCase { width, text } = StageCase::decode(&data);
                    stages.insert((text, width));
                }
                "structured" => {
                    let Ok(stream) = Stream::arbitrary_take_rest(Unstructured::new(&data)) else {
                        continue;
                    };
                    add_reader(stream.print(), &mut yaml, &mut stages);
                }
                other => return Err(format!("unknown target {other}").into()),
            }
        }
    }
    let export = json!({
        "yaml": yaml.iter().map(|input| base64::engine::general_purpose::STANDARD.encode(input)).collect::<Vec<_>>(),
        "stages": stages.iter().map(|(text, width)| json!({"text": text, "width": width})).collect::<Vec<_>>(),
    });
    std::fs::write(&out, serde_json::to_vec(&export)?)?;
    eprintln!(
        "exported reader inputs={} stage inputs={} from files={files:?}; merge verdicts={verdicts:?}; merge violations={violations:?}",
        yaml.len(),
        stages.len()
    );
    Ok(())
}
