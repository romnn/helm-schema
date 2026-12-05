//! Permanent differential law: [`Draft07DagValidator`] must match upstream
//! `jsonschema` (`is_valid` and `collect_violations`) on every committed corpus
//! schema's probe set.
//!
//! Charts are processed strictly one at a time, streaming small document
//! batches and dropping each chart's schemas, probe battery, and staged inputs
//! before loading the next so peak RSS stays well below 3 GiB even when run
//! inside `task test:integration` alongside other tests.
//!
//! By default, every schema's defaults (both full and `.helm-ready` `#/d/`
//! spellings), every lint-lane document (`.helm-ready` `#/d/` spelling,
//! matching `LintSchemas`), every guard/composite probe, and a deterministic
//! sample of template-lane probes per heavy chart are checked side-by-side
//! against `jsonschema::validator_for`. Set `HELM_SCHEMA_DAG_VALIDATOR_FULL=1`
//! to check the entire corpus probe set without sampling.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError, mpsc};
use std::time::Instant;

use color_eyre::eyre::{self, OptionExt as _, WrapErr as _};
use helm_schema_test_support::acceptance::dag_validator::Draft07DagValidator;
use helm_schema_test_support::acceptance::discovery::{
    HelmChartDir, ProbeInstance, read_coalesced_defaults, sparse_override_for_composed,
    structural_probe_battery_with_coverage,
};
use helm_schema_test_support::acceptance::screen::helm_ready;
use helm_schema_test_support::helm::adjudication::ValuesViolationKey;
use helm_schema_test_support::registry::{self, ArtifactTarget};
use jsonschema::Validator;
use serde_json::{Map, Value};
use test_util::helm_values::{AcceptanceDocument, AcceptanceInputs, ValuesError};

/// Opt-in environment variable that disables per-chart sampling and checks
/// every discovered template and lint-lane document across all corpus schemas.
const FULL_MODE_ENV: &str = "HELM_SCHEMA_DAG_VALIDATOR_FULL";

/// Optional override for the per-chart template probe sample cap.
const SAMPLE_CAP_ENV: &str = "HELM_SCHEMA_DAG_VALIDATOR_SAMPLE_CAP";

/// Deterministic per-chart cap on template-lane probes in default mode, chosen
/// so every chart with <= 350 probes is checked exhaustively, every heavy chart
/// checks all defaults, lint-lane documents, guard/composite probes, and a
/// deterministic 350-probe sample (~58k total document checks across 167
/// schemas), and the debug integration run finishes under ~2 min with peak
/// memory footprint <= ~1.5 GiB.
const DEFAULT_TEMPLATE_SAMPLE_CAP: usize = 350;

/// Schemas at or above this raw byte size run strictly one chart at a time
/// (with intra-chart batch parallelism across worker threads) so peak RSS stays
/// well below 3 GiB inside `task test:integration`. Smaller schemas run across
/// bounded chart workers, each still dropping one chart completely before
/// loading the next.
const HEAVY_SCHEMA_BYTES: u64 = 8 * 1024 * 1024;

/// Maximum rejecting documents per heavy schema (`>= HEAVY_SCHEMA_BYTES`)
/// checked against upstream `jsonschema::Validator::iter_errors` in default
/// sampled mode (un-memoized `iter_errors` on giant schemas is slow in debug
/// builds). Smaller schemas and `HELM_SCHEMA_DAG_VALIDATOR_FULL=1` check every
/// rejecting document.
const DEFAULT_HEAVY_VIOLATION_CAP: usize = 8;

/// Small bounded batch size for streaming composed documents to validator threads
/// so peak RSS stays bounded by one active schema and a handful of documents.
const BATCH_SIZE: usize = 16;

/// Minimum document count before fanning out across worker threads for a phase.
const PARALLEL_THRESHOLD: usize = 32;

struct CorpusSchema {
    key: String,
    chart_relative_path: String,
    fixture_path: PathBuf,
    schema_bytes_len: u64,
}

struct CompiledPair {
    schema_label: String,
    dag: Draft07DagValidator,
    reference: Validator,
    violation_budget: AtomicUsize,
}

struct CheckItem {
    probe_name: String,
    document: Value,
}

struct ChartCounts {
    full: usize,
    helm_ready: usize,
    violations: usize,
}

#[derive(Clone, Copy)]
struct RunConfig {
    full_mode: bool,
    sample_cap: usize,
    workers: usize,
}

fn corpus_schemas() -> eyre::Result<Vec<CorpusSchema>> {
    let root = test_util::workspace_root();
    let mut schemas = Vec::new();
    for spec in registry::registry() {
        let ArtifactTarget::Fixture(relative_fixture) = spec.target else {
            continue;
        };
        let Some(chart_relative_path) = spec.recipe.chart() else {
            continue;
        };
        let fixture_path = root.join(&relative_fixture);
        let schema_bytes_len = std::fs::metadata(&fixture_path)
            .wrap_err_with(|| format!("stat {}", fixture_path.display()))?
            .len();
        schemas.push(CorpusSchema {
            key: spec.id.key(),
            chart_relative_path: chart_relative_path.to_owned(),
            fixture_path,
            schema_bytes_len,
        });
    }
    schemas.sort_by(|left, right| {
        right
            .schema_bytes_len
            .cmp(&left.schema_bytes_len)
            .then_with(|| left.key.cmp(&right.key))
    });
    eyre::ensure!(!schemas.is_empty(), "no committed corpus schemas found");
    Ok(schemas)
}

fn is_always_checked_template_probe(name: &str) -> bool {
    name == "defaults"
        || name == "all declared keys deleted"
        || name.starts_with("guard ")
        || name.starts_with("composite ")
        || name.contains("[targeted:")
}

fn select_probe_indices(
    probes: &[(String, ProbeInstance)],
    full_mode: bool,
    sample_cap: usize,
) -> Vec<usize> {
    if full_mode || probes.len() <= sample_cap {
        return (0..probes.len()).collect();
    }
    let mut selected = Vec::with_capacity(sample_cap);
    let mut pool = Vec::new();
    for (index, (name, _)) in probes.iter().enumerate() {
        if is_always_checked_template_probe(name) {
            selected.push(index);
        } else {
            pool.push(index);
        }
    }
    let remaining = sample_cap.saturating_sub(selected.len());
    if remaining >= pool.len() {
        selected.extend(pool);
    } else if remaining > 0 {
        // Deterministic even stride across the remaining probes in battery order.
        for step in 0..remaining {
            let pick = (step * pool.len()) / remaining;
            if let Some(&index) = pool.get(pick) {
                selected.push(index);
            }
        }
    }
    selected.sort_unstable();
    selected.dedup();
    selected
}

fn compose_template_probe(
    inputs: &AcceptanceInputs,
    defaults: &Value,
    probe: &ProbeInstance,
) -> eyre::Result<Option<Value>> {
    match probe {
        ProbeInstance::Defaults => Ok(Some(defaults.clone())),
        ProbeInstance::SparseOverride(values) => {
            match inputs.compose(values.clone(), AcceptanceDocument::Template) {
                Ok(composed) => Ok(Some(composed.root)),
                Err(ValuesError::NotValidated(_)) => Ok(None),
                Err(error) => Err(error).wrap_err_with(|| format!("compose values file {values}")),
            }
        }
        ProbeInstance::Coalesced(document) => {
            let overlay = sparse_override_for_composed(defaults, document)
                .unwrap_or_else(|| Value::Object(Map::new()));
            match inputs.compose(overlay, AcceptanceDocument::Template) {
                Ok(composed) => Ok(Some(composed.root)),
                Err(ValuesError::NotValidated(_)) => Ok(None),
                Err(error) => Err(error).wrap_err("compose coalesced probe"),
            }
        }
        ProbeInstance::Composed {
            values: _,
            document,
        } => Ok(Some(document.clone())),
    }
}

fn try_take_violation_budget(budget: &AtomicUsize) -> bool {
    let mut current = budget.load(Ordering::Relaxed);
    while current > 0 {
        if current == usize::MAX {
            return true;
        }
        match budget.compare_exchange_weak(
            current,
            current - 1,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return true,
            Err(observed) => current = observed,
        }
    }
    false
}

fn check_verdict(pair: &CompiledPair, item: &CheckItem) -> eyre::Result<bool> {
    let dag_valid = pair.dag.is_valid(&item.document);
    let ref_valid = pair.reference.is_valid(&item.document);
    if dag_valid != ref_valid {
        let doc_json =
            serde_json::to_string(&item.document).unwrap_or_else(|_| "<unserializable>".to_owned());
        eyre::bail!(
            "Draft07DagValidator diverged from jsonschema\n\
             schema: {}\n\
             probe: {}\n\
             dag_is_valid={dag_valid} jsonschema_is_valid={ref_valid}\n\
             document: {doc_json}",
            pair.schema_label,
            item.probe_name
        );
    }
    if !dag_valid && try_take_violation_budget(&pair.violation_budget) {
        let dag_violations: BTreeSet<ValuesViolationKey> = pair
            .dag
            .collect_violations(&item.document)
            .into_iter()
            .collect();
        let ref_violations: BTreeSet<ValuesViolationKey> = pair
            .reference
            .iter_errors(&item.document)
            .map(|error| ValuesViolationKey::new(&error))
            .collect();
        if dag_violations != ref_violations {
            let doc_json = serde_json::to_string(&item.document)
                .unwrap_or_else(|_| "<unserializable>".to_owned());
            eyre::bail!(
                "Draft07DagValidator::collect_violations diverged from jsonschema\n\
                 schema: {}\n\
                 probe: {}\n\
                 dag_only={:?}\n\
                 jsonschema_only={:?}\n\
                 document: {doc_json}",
                pair.schema_label,
                item.probe_name,
                dag_violations
                    .difference(&ref_violations)
                    .collect::<Vec<_>>(),
                ref_violations
                    .difference(&dag_violations)
                    .collect::<Vec<_>>(),
            );
        }
        return Ok(true);
    }
    Ok(false)
}

fn compile_schema_pair(
    schema: &Value,
    schema_label: String,
    violation_budget: usize,
) -> eyre::Result<CompiledPair> {
    let dag = Draft07DagValidator::try_compile(schema, false)
        .ok_or_eyre("committed Draft-07 corpus schema must be eligible for Draft07DagValidator")
        .wrap_err_with(|| schema_label.clone())?;
    let reference = jsonschema::validator_for(schema)
        .map_err(|err| eyre::eyre!("compile jsonschema for {schema_label}: {err}"))?;
    Ok(CompiledPair {
        schema_label,
        dag,
        reference,
        violation_budget: AtomicUsize::new(violation_budget),
    })
}

struct StreamCounts {
    checked: usize,
    violation_checks: usize,
}

/// Validates documents produced by `produce` against one compiled schema pair,
/// fanning out across `workers` threads when `estimated_docs >= PARALLEL_THRESHOLD`.
/// Bounded channel backpressure keeps in-flight memory small and drops every
/// batch immediately after validation.
fn validate_stream<F>(
    pair: &CompiledPair,
    estimated_docs: usize,
    workers: usize,
    produce: F,
) -> eyre::Result<StreamCounts>
where
    F: FnOnce(&mut dyn FnMut(CheckItem) -> eyre::Result<bool>) -> eyre::Result<()>,
{
    if workers <= 1 || estimated_docs < PARALLEL_THRESHOLD {
        let mut checked = 0_usize;
        let mut violation_checks = 0_usize;
        produce(&mut |item| {
            if check_verdict(pair, &item)? {
                violation_checks += 1;
            }
            checked += 1;
            Ok(true)
        })?;
        return Ok(StreamCounts {
            checked,
            violation_checks,
        });
    }

    let failed = &AtomicBool::new(false);
    let checked = &AtomicUsize::new(0);
    let violation_checks = &AtomicUsize::new(0);
    let first_error: &Mutex<Option<eyre::Report>> = &Mutex::new(None);
    let (tx, rx) = mpsc::sync_channel::<Vec<CheckItem>>(workers * 2);
    let shared_rx = &Mutex::new(rx);

    let record_error = |error: eyre::Report| {
        failed.store(true, Ordering::Relaxed);
        let mut slot = first_error.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.is_none() {
            *slot = Some(error);
        }
    };
    let record_error_ref = &record_error;

    let producer_result = std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(move || {
                loop {
                    let batch = {
                        let guard = shared_rx.lock().unwrap_or_else(PoisonError::into_inner);
                        guard.recv()
                    };
                    let Ok(batch) = batch else {
                        break;
                    };
                    if failed.load(Ordering::Relaxed) {
                        continue;
                    }
                    let mut count = 0_usize;
                    let mut violations_checked = 0_usize;
                    for item in &batch {
                        match check_verdict(pair, item) {
                            Ok(did_check_violations) => {
                                if did_check_violations {
                                    violations_checked += 1;
                                }
                                count += 1;
                            }
                            Err(err) => {
                                record_error_ref(err);
                                break;
                            }
                        }
                    }
                    checked.fetch_add(count, Ordering::Relaxed);
                    violation_checks.fetch_add(violations_checked, Ordering::Relaxed);
                }
            });
        }

        let mut batch = Vec::with_capacity(BATCH_SIZE);
        let res = produce(&mut |item| {
            if failed.load(Ordering::Relaxed) {
                return Ok(false);
            }
            batch.push(item);
            if batch.len() >= BATCH_SIZE {
                let outgoing = std::mem::replace(&mut batch, Vec::with_capacity(BATCH_SIZE));
                if tx.send(outgoing).is_err() {
                    return Ok(false);
                }
            }
            Ok(true)
        });
        if res.is_ok() && !batch.is_empty() && !failed.load(Ordering::Relaxed) {
            let _ = tx.send(batch);
        }
        drop(tx);
        res
    });

    if let Some(error) = first_error
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
    {
        return Err(error);
    }
    producer_result?;
    Ok(StreamCounts {
        checked: checked.load(Ordering::Relaxed),
        violation_checks: violation_checks.load(Ordering::Relaxed),
    })
}

fn verify_template_lane(
    entry: &CorpusSchema,
    schema: &Value,
    schema_label: String,
    inputs: &AcceptanceInputs,
    defaults: &Value,
    config: RunConfig,
    violation_budget: usize,
) -> eyre::Result<StreamCounts> {
    let pair = compile_schema_pair(schema, schema_label, violation_budget)?;
    let (probes, _coverage) =
        structural_probe_battery_with_coverage(&entry.chart_relative_path, defaults, &[schema])
            .wrap_err_with(|| format!("build probe battery for {}", entry.key))?;
    let selected = select_probe_indices(&probes, config.full_mode, config.sample_cap);
    let estimated = selected.len() + 1;

    validate_stream(&pair, estimated, config.workers, |emit| {
        if !emit(CheckItem {
            probe_name: "defaults (explicit)".to_owned(),
            document: defaults.clone(),
        })? {
            return Ok(());
        }
        for index in selected {
            let Some((probe_name, probe)) = probes.get(index) else {
                continue;
            };
            let Some(document) = compose_template_probe(inputs, defaults, probe)? else {
                continue;
            };
            if !emit(CheckItem {
                probe_name: probe_name.clone(),
                document,
            })? {
                return Ok(());
            }
        }
        Ok(())
    })
}

fn verify_lint_lane(
    key: &str,
    helm_ready_schema: &Value,
    helm_ready_label: String,
    inputs: &AcceptanceInputs,
    defaults: Value,
    workers: usize,
    violation_budget: usize,
) -> eyre::Result<StreamCounts> {
    let pair = compile_schema_pair(helm_ready_schema, helm_ready_label, violation_budget)?;
    let dependency_probes = inputs
        .dependency_probes()
        .wrap_err_with(|| format!("build dependency probes for {key}"))?;
    let estimated = dependency_probes.len() * AcceptanceDocument::ALL.len() + 1;

    validate_stream(&pair, estimated, workers, |emit| {
        if !emit(CheckItem {
            probe_name: "defaults (explicit)".to_owned(),
            document: defaults,
        })? {
            return Ok(());
        }
        for probe in dependency_probes {
            let probe_label = if probe.scope.is_empty() {
                format!("lint:{:?}", probe.kind)
            } else {
                format!("lint:{:?}:{}", probe.kind, probe.scope.join("."))
            };
            for kind in AcceptanceDocument::ALL {
                let composed = match inputs.compose(probe.overlay.clone(), kind) {
                    Ok(composed) => composed.root,
                    Err(ValuesError::NotValidated(_)) => continue,
                    Err(error) => {
                        return Err(error).wrap_err_with(|| {
                            format!("compose lint probe {probe_label} ({kind:?}) for {key}")
                        });
                    }
                };
                if !emit(CheckItem {
                    probe_name: format!("{probe_label} [{kind:?}]"),
                    document: composed,
                })? {
                    return Ok(());
                }
            }
        }
        Ok(())
    })
}

fn verify_corpus_schema(entry: &CorpusSchema, config: RunConfig) -> eyre::Result<ChartCounts> {
    let schema_bytes = std::fs::read(&entry.fixture_path)
        .wrap_err_with(|| format!("read {}", entry.fixture_path.display()))?;
    let schema: Value = serde_json::from_slice(&schema_bytes)
        .wrap_err_with(|| format!("parse {}", entry.fixture_path.display()))?;
    drop(schema_bytes);

    let defaults = read_coalesced_defaults(&entry.chart_relative_path)
        .wrap_err_with(|| format!("read coalesced defaults for {}", entry.key))?;
    let chart_dir = HelmChartDir::stage(&entry.chart_relative_path)
        .wrap_err_with(|| format!("stage chart {}", entry.chart_relative_path))?;
    let inputs = AcceptanceInputs::load(chart_dir.path())
        .wrap_err_with(|| format!("load acceptance inputs for {}", entry.key))?;

    let schema_label = entry.fixture_path.display().to_string();
    let violation_budget = if config.full_mode || entry.schema_bytes_len < HEAVY_SCHEMA_BYTES {
        usize::MAX
    } else {
        DEFAULT_HEAVY_VIOLATION_CAP
    };

    // Run and drop the full-schema validator and probe battery before compiling helm-ready,
    // so at most one compiled jsonschema::Validator is ever resident in memory.
    let full = verify_template_lane(
        entry,
        &schema,
        schema_label.clone(),
        &inputs,
        &defaults,
        config,
        violation_budget,
    )?;

    let helm_ready_bytes = helm_ready(&schema)
        .wrap_err_with(|| format!("build helm-ready schema for {schema_label}"))?;
    drop(schema);
    let helm_ready_schema: Value = serde_json::from_slice(&helm_ready_bytes)
        .wrap_err_with(|| format!("parse helm-ready schema for {schema_label}"))?;
    drop(helm_ready_bytes);

    let helm_ready = verify_lint_lane(
        &entry.key,
        &helm_ready_schema,
        format!("{schema_label} (helm-ready)"),
        &inputs,
        defaults,
        config.workers,
        violation_budget,
    )?;

    Ok(ChartCounts {
        full: full.checked,
        helm_ready: helm_ready.checked,
        violations: full.violation_checks + helm_ready.violation_checks,
    })
}

fn validator_worker_count() -> usize {
    std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(4)
        .saturating_sub(3)
        .clamp(1, 8)
}

fn run_small_schemas(schemas: &[CorpusSchema], config: RunConfig) -> eyre::Result<ChartCounts> {
    if schemas.is_empty() {
        return Ok(ChartCounts {
            full: 0,
            helm_ready: 0,
            violations: 0,
        });
    }
    let chart_workers = config.workers.max(1).min(schemas.len());
    let per_chart = RunConfig {
        workers: 1,
        ..config
    };
    let next_index = &AtomicUsize::new(0);
    let failed = &AtomicBool::new(false);
    let first_error: &Mutex<Option<eyre::Report>> = &Mutex::new(None);
    let full_checks = &AtomicUsize::new(0);
    let helm_ready_checks = &AtomicUsize::new(0);
    let violation_checks = &AtomicUsize::new(0);

    std::thread::scope(|scope| {
        for _ in 0..chart_workers {
            scope.spawn(move || {
                loop {
                    if failed.load(Ordering::Relaxed) {
                        break;
                    }
                    let index = next_index.fetch_add(1, Ordering::Relaxed);
                    let Some(entry) = schemas.get(index) else {
                        break;
                    };
                    match verify_corpus_schema(entry, per_chart) {
                        Ok(counts) => {
                            full_checks.fetch_add(counts.full, Ordering::Relaxed);
                            helm_ready_checks.fetch_add(counts.helm_ready, Ordering::Relaxed);
                            violation_checks.fetch_add(counts.violations, Ordering::Relaxed);
                        }
                        Err(error) => {
                            failed.store(true, Ordering::Relaxed);
                            let mut slot =
                                first_error.lock().unwrap_or_else(PoisonError::into_inner);
                            if slot.is_none() {
                                *slot = Some(error);
                            }
                            break;
                        }
                    }
                }
            });
        }
    });

    if let Some(error) = first_error
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
    {
        return Err(error);
    }
    Ok(ChartCounts {
        full: full_checks.load(Ordering::Relaxed),
        helm_ready: helm_ready_checks.load(Ordering::Relaxed),
        violations: violation_checks.load(Ordering::Relaxed),
    })
}

#[test]
fn draft07_dag_validator_matches_jsonschema_on_every_corpus_schema() -> eyre::Result<()> {
    let started = Instant::now();
    let config = RunConfig {
        full_mode: std::env::var(FULL_MODE_ENV).is_ok_and(|value| value == "1"),
        sample_cap: std::env::var(SAMPLE_CAP_ENV)
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(DEFAULT_TEMPLATE_SAMPLE_CAP),
        workers: validator_worker_count(),
    };
    let schemas = corpus_schemas()?;
    let schema_count = schemas.len();
    let (heavy, small): (Vec<CorpusSchema>, Vec<CorpusSchema>) = schemas
        .into_iter()
        .partition(|entry| entry.schema_bytes_len >= HEAVY_SCHEMA_BYTES);

    let ChartCounts {
        full: mut total_full,
        helm_ready: mut total_helm_ready,
        violations: mut total_violations,
    } = run_small_schemas(&small, config)?;

    for entry in &heavy {
        let ChartCounts {
            full,
            helm_ready,
            violations,
        } = verify_corpus_schema(entry, config)?;
        total_full += full;
        total_helm_ready += helm_ready;
        total_violations += violations;
    }

    let total_checks = total_full + total_helm_ready;
    let mode = if config.full_mode { "full" } else { "sampled" };
    eprintln!(
        "dag_validator_differential: 0 divergences on {total_checks} document checks \
         ({total_full} full-schema + {total_helm_ready} helm-ready, {total_violations} violation-set checks) \
         across {schema_count} schemas in {:.2}s (mode={mode}, sample_cap={}, workers={}, heavy_serial={})",
        started.elapsed().as_secs_f64(),
        config.sample_cap,
        config.workers,
        heavy.len()
    );
    eyre::ensure!(total_checks > 0, "no corpus documents were checked");
    Ok(())
}
