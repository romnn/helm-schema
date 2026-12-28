//! Command-line argument model and invocation policy for `helm-schema`.

/// Typed command-line arguments and option validation.
pub mod cli;
mod config;
mod diag_emit;
mod invocation;

use std::collections::BTreeMap;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::atomic::AtomicUsize;

use helm_schema::chart_source::RootChartSource;
use helm_schema::diagnostics::DiagnosticSink;
use helm_schema::helm::HelmCommand;
use helm_schema::output::{
    FetchPolicy, HELM_MAX_CHART_FILE_BYTES, JsonOutputFormat, LoadBudget, PolicyInputOptions,
    serialize_default_schema_json, serialize_reversible_schema_json, shorten_definition_names,
    write_schema_json_without_metrics,
};
use helm_schema::{AnalysisSession, EngineResult};
use serde_json::Value;

pub use cli::Cli;
pub use helm_schema::generation::{GenerateOptions, SchemaProfile};
pub use helm_schema::provider::ProviderOptions;
pub use helm_schema::{CliError, flatten, schema_override};
pub use invocation::execute;

/// Run the CLI; returns Helm's status for `lint` and `template`, which the
/// process should end with. `interrupt` stops Helm once it holds a signal
/// number (see [`helm_schema::helm::run`]).
///
/// # Errors
///
/// Returns an error if chart discovery fails, a template/values file cannot be
/// read/parsed, the schema cannot be generated, output cannot be written, or
/// Helm cannot be run.
pub fn run(cli: Cli, interrupt: &AtomicUsize) -> EngineResult<Option<ExitStatus>> {
    let helm = match &cli.command {
        Some(cli::Command::Shorten(args)) => {
            return shorten(args, cli.diag.diag_format).map(|()| None);
        }
        Some(cli::Command::Lint(args)) => Some((HelmCommand::Lint, args)),
        Some(cli::Command::Template(args)) => Some((HelmCommand::Template, args)),
        None => None,
    };
    if let Some((command, args)) = helm {
        let scratch_root = std::env::var_os("TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let options = args
            .run_options(command, scratch_root)
            .ok_or_else(|| CliError::CliValidation("a chart directory is required".to_string()))?;
        return Ok(Some(helm_schema::helm::run(&options, interrupt)?));
    }
    run_inner(cli).map(|()| None)
}

fn run_inner(cli: Cli) -> EngineResult<()> {
    let Some(chart_dir_arg) = cli.chart_dir.clone() else {
        return Err(CliError::CliValidation(
            "a CHART_DIR to analyze is required".to_string(),
        ));
    };
    let run_span = tracing::info_span!(
        "helm_schema_run",
        chart_dir = %chart_dir_arg.display()
    );
    let _entered = run_span.enter();

    let mut root_source = RootChartSource::open(&chart_dir_arg, LoadBudget::default())?;
    let effective_config = config::resolve(
        &mut root_source,
        &chart_dir_arg,
        cli.config.as_deref(),
        cli.no_config,
        cli.profile,
        cli.emission,
    )?;

    let diagnostics = DiagnosticSink::new();
    if !effective_config.file_weakening.is_empty() {
        diagnostics.push(
            helm_schema::diagnostics::Diagnostic::DiscoveredConfigWeakensEmission {
                disabled_knobs: effective_config
                    .file_weakening
                    .iter()
                    .map(|knob| (*knob).to_string())
                    .collect(),
                explicit: effective_config.file_weakening_is_explicit,
            },
        );
    }
    if cli.print_effective_config {
        let stdout = std::io::stdout();
        let mut out = BufWriter::new(stdout.lock());
        out.write_all(effective_config.to_yaml()?.as_bytes())?;
        out.flush()?;
        diag_emit::emit_to_stderr(&diagnostics, cli.diag.diag_format);
        return Ok(());
    }

    let generated = (|| {
        cli.crd.validate().map_err(CliError::CliValidation)?;
        let fallback_window = cli
            .k8s
            .resolved_fallback_window()
            .map_err(CliError::CliValidation)?;
        let provider_options = ProviderOptions {
            k8s_versions: cli.k8s.k8s_version.clone(),
            k8s_version_fallback_window: fallback_window,
            k8s_schema_mirrors: cli.k8s.k8s_schema_mirror.clone(),
            k8s_schema_cache_dir: cli.k8s.k8s_schema_cache_dir.clone(),
            no_cache: cli.k8s.no_cache,
            allow_net: !cli.k8s.offline,
            disable_k8s_schemas: cli.k8s.no_k8s_schemas,
            crd_lookup_loose: matches!(cli.crd.lookup_mode(), cli::CrdVersionLookup::Loose),
            crd_catalog_mirrors: cli.crd.crd_catalog_mirror.clone(),
            crd_catalog_cache_dir: cli.crd.crd_catalog_cache_dir.clone(),
            crd_override_dir: cli.crd.crd_override_dir.clone(),
            local_schema_universe: helm_schema::provider::LocalSchemaUniverse::default(),
            crd_cache_record_source: cli.crd.crd_cache_record_source,
            api_version_guess: cli.inference.enabled(),
        };
        let opts = GenerateOptions {
            chart_source: root_source,
            include_tests: !cli.chart.exclude_tests,
            include_subchart_values: !cli.chart.no_subchart_values,
            values_files: cli.chart.values_files.clone(),
            infer_required: cli.chart.infer_required,
            emission: effective_config.selection,
            authoring: cli.chart.authoring_policy(),
            provider: provider_options,
        };
        let session = AnalysisSession::with_diagnostics(opts, diagnostics.clone());
        let policy_input_options = PolicyInputOptions {
            fetch_policy: FetchPolicy::input_assembly(!cli.k8s.offline),
            load_budget: LoadBudget::default(),
        };
        session.into_emit_with_policy_paths(
            &cli.override_schema,
            policy_input_options,
            cli.output.emit_request(),
        )
    })();
    diag_emit::emit_to_stderr(&diagnostics, cli.diag.diag_format);
    let schema = generated?;

    write_generated_schema(cli.output, &schema, cli.diag.diag_format)
}

fn write_generated_schema(
    options: cli::OutputArgs,
    schema: &Value,
    diag_format: cli::DiagFormat,
) -> EngineResult<()> {
    let json_format = options.json_format();
    let output = options.output;
    if options.output_layout == cli::OutputLayout::Auto && !options.compact && !options.shorten_defs
    {
        let serialized = if options.minimize
            && !options.keep_refs
            && !options.inline_refs
            && options.defs_map.is_none()
        {
            serialize_default_schema_json(schema)?
        } else {
            serialize_reversible_schema_json(schema)?
        };
        write_schema_bytes(output.as_deref(), &serialized.bytes)?;
        if let Some(path) = &options.defs_map {
            write_definition_map(path, &serialized.readable_names)?;
        }
        if serialized.compacted {
            let output_diagnostics = DiagnosticSink::new();
            output_diagnostics.push(
                helm_schema::diagnostics::Diagnostic::SchemaCompactedForHelm {
                    bytes: serialized.bytes.len(),
                    limit: HELM_MAX_CHART_FILE_BYTES,
                    shortened: serialized.shortened,
                    omitted_descriptions: serialized.omitted_descriptions,
                    shared: serialized.shared,
                },
            );
            diag_emit::emit_to_stderr(&output_diagnostics, diag_format);
        }
        warn_over_helm_limit(serialized.bytes.len(), serialized.shortened, diag_format);
        return Ok(());
    }
    if !options.shorten_defs && options.output_layout != cli::OutputLayout::Compact {
        let bytes = write_schema(output.as_deref(), schema, json_format)?;
        if let Some(path) = &options.defs_map {
            write_definition_map(path, &BTreeMap::new())?;
        }
        warn_over_helm_limit(bytes, false, diag_format);
        return Ok(());
    }
    let shortened = shorten_definition_names(schema);
    let bytes = write_schema(output.as_deref(), &shortened.schema, json_format)?;
    if let Some(path) = &options.defs_map {
        write_definition_map(path, &shortened.readable_names)?;
    }
    warn_over_helm_limit(bytes, shortened.shortened, diag_format);
    Ok(())
}

/// `helm-schema shorten`: the explicit rename of a readable schema's `definitions`
/// to short keys, and the map back.
fn shorten(args: &cli::ShortenArgs, diag_format: cli::DiagFormat) -> EngineResult<()> {
    let bytes = std::fs::read(&args.input).map_err(|source| CliError::ReadSchema {
        path: args.input.clone(),
        source,
    })?;
    let schema: Value = serde_json::from_slice(&bytes).map_err(|source| CliError::ParseSchema {
        path: args.input.clone(),
        source,
    })?;
    let shortened = shorten_definition_names(&schema);
    let written = write_schema(Some(&args.output), &shortened.schema, args.json_format())?;
    if let Some(path) = &args.map {
        write_definition_map(path, &shortened.readable_names)?;
    }
    warn_over_helm_limit(written, shortened.shortened, diag_format);
    Ok(())
}

/// Writes `schema` to `path`, or to standard output; returns the bytes written.
fn write_schema(
    path: Option<&Path>,
    schema: &Value,
    format: JsonOutputFormat,
) -> EngineResult<usize> {
    let mut bytes = Vec::new();
    write_schema_json_without_metrics(&mut bytes, schema, format)?;
    write_schema_bytes(path, &bytes)?;
    Ok(bytes.len())
}

fn write_schema_bytes(path: Option<&Path>, bytes: &[u8]) -> EngineResult<()> {
    let Some(path) = path else {
        let stdout = std::io::stdout();
        let mut out = BufWriter::new(stdout.lock());
        out.write_all(bytes)?;
        out.flush()?;
        return Ok(());
    };
    let mut out = BufWriter::new(create_output_file(path)?);
    out.write_all(bytes)
        .map_err(|source| CliError::WriteOutput {
            path: path.to_path_buf(),
            source,
        })?;
    out.flush().map_err(|err| CliError::WriteOutput {
        path: path.to_path_buf(),
        source: err,
    })?;
    Ok(())
}

/// Writes the map from each short `definitions` key to its readable name.
fn write_definition_map(
    path: &Path,
    readable_names: &BTreeMap<String, String>,
) -> EngineResult<()> {
    let mut bytes = serde_json::to_vec_pretty(readable_names)?;
    bytes.push(b'\n');
    let mut out = create_output_file(path)?;
    out.write_all(&bytes)
        .map_err(|source| CliError::WriteOutput {
            path: path.to_path_buf(),
            source,
        })
}

/// Warns when Helm would refuse a schema of `bytes` bytes.
fn warn_over_helm_limit(bytes: usize, shortened: bool, format: cli::DiagFormat) {
    if bytes <= HELM_MAX_CHART_FILE_BYTES {
        return;
    }
    let diagnostics = DiagnosticSink::new();
    diagnostics.push(
        helm_schema::diagnostics::Diagnostic::SchemaExceedsHelmFileLimit {
            bytes,
            limit: HELM_MAX_CHART_FILE_BYTES,
            shortened,
        },
    );
    diag_emit::emit_to_stderr(&diagnostics, format);
}

fn create_output_file(path: &Path) -> EngineResult<std::fs::File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| CliError::CreateOutputDir {
            path: parent.to_path_buf(),
            source: err,
        })?;
    }
    std::fs::File::create(path).map_err(|err| CliError::WriteOutput {
        path: path.to_path_buf(),
        source: err,
    })
}

#[cfg(test)]
#[path = "tests/output_map.rs"]
mod output_map;
