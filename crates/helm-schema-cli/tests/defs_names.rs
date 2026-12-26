//! Readable `definitions` names in committed schemas and explicit shortening with a name map.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use clap::Parser as _;
use color_eyre::eyre::{self, OptionExt as _, WrapErr as _};
use helm_schema::output::HELM_MAX_CHART_FILE_BYTES;
use helm_schema_cli::Cli;
use helm_schema_json_schema_minify::{rename_definitions, shorten_definition_names};
use serde_json::{Value, json};
use test_util::prelude::sim_assert_eq;
use test_util::scratch::ScratchDir;

const HELM_SCHEMA_BIN: &str = env!("CARGO_BIN_EXE_helm-schema");

/// Every committed schema fixture that went through the output pipeline.
fn schema_fixtures() -> eyre::Result<Vec<PathBuf>> {
    let testdata = test_util::workspace_testdata();
    let mut fixtures = Vec::new();
    for dir in [
        "chart-corpus-schemas",
        "final-output-schemas",
        "emission-profile-schemas/lean",
    ] {
        for entry in std::fs::read_dir(testdata.join(dir)).wrap_err_with(|| dir.to_string())? {
            let path = entry?.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                fixtures.push(path);
            }
        }
    }
    fixtures.sort();
    Ok(fixtures)
}

fn read_json(path: &Path) -> eyre::Result<Value> {
    let bytes = std::fs::read(path).wrap_err_with(|| format!("read {}", path.display()))?;
    serde_json::from_slice(&bytes).wrap_err_with(|| format!("parse {}", path.display()))
}

fn definition_names(schema: &Value) -> Vec<String> {
    schema
        .get("definitions")
        .and_then(Value::as_object)
        .map(|definitions| definitions.keys().cloned().collect())
        .unwrap_or_default()
}

/// Whether `name` looks like a content hash, a private handle, or a short key.
fn is_unreadable(name: &str) -> bool {
    let hex_tail =
        |text: &str| text.len() == 12 && text.bytes().all(|byte| byte.is_ascii_hexdigit());
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let hashed = name.strip_prefix('h').is_some_and(hex_tail)
        || name
            .rsplit_once('_')
            .is_some_and(|(_, tail)| hex_tail(tail));
    let handle = ["providerSchema", "providerShared"]
        .iter()
        .any(|prefix| name.strip_prefix(prefix).is_some_and(digits))
        || name.starts_with("providerSource_");
    // `t` is the generator's own name for its Helm-truthiness definition.
    let short = name != "t"
        && (1..=3).contains(&name.len())
        && name.bytes().all(|byte| byte.is_ascii_alphanumeric());
    hashed || handle || short
}

#[test]
fn committed_fixtures_carry_readable_definition_names() -> eyre::Result<()> {
    let mut unreadable = BTreeMap::new();
    let mut checked = 0;
    for path in schema_fixtures()? {
        let names = definition_names(&read_json(&path)?);
        checked += names.len();
        let bad = names
            .into_iter()
            .filter(|name| is_unreadable(name))
            .take(5)
            .collect::<Vec<_>>();
        if !bad.is_empty() {
            unreadable.insert(path.display().to_string(), bad);
        }
    }
    assert!(checked > 10_000, "only {checked} definition names checked");
    sim_assert_eq!(have: unreadable, want: BTreeMap::new());
    Ok(())
}

#[test]
fn unreadable_name_shapes_are_recognized() {
    for name in [
        "h0d6da7ea663d",
        "providerSchema_2d8986a10330",
        "providerSource_k8s_0123456789ab",
        "providerShared12",
        "1b",
        "Zz",
    ] {
        assert!(is_unreadable(name), "{name}");
    }
    for name in [
        "t",
        "helm-double-quoted-safe",
        "values/agents.containers",
        "k8s/io.k8s.api.core.v1.Probe",
        "values/@allOf(3)@then.web",
    ] {
        assert!(!is_unreadable(name), "{name}");
    }
}

/// Charts whose schemas still have to come under the limit. Helm refuses larger files up to 4.2.
const KNOWN_LARGER_THAN_THE_LIMIT: [&str; 2] =
    ["kube-prometheus-stack.schema.json", "oncall.schema.json"];

#[test]
fn the_five_largest_fixtures_shorten_under_the_helm_limit() -> eyre::Result<()> {
    let paths = if let Some(directory) =
        std::env::var_os(helm_schema_test_support::consume::ARTIFACTS_ENV)
    {
        let directory = PathBuf::from(directory);
        helm_schema_test_support::manifest::load(&directory)?
            .artifacts
            .into_iter()
            .filter(|entry| {
                entry.fixture.is_some()
                    && matches!(entry.kind.as_str(), "chart" | "final-policy" | "lean")
            })
            .map(|entry| directory.join(entry.file))
            .collect()
    } else {
        schema_fixtures()?
    };
    let mut sized = Vec::new();
    for path in paths {
        sized.push((std::fs::metadata(&path)?.len(), path));
    }
    sized.sort();
    for (readable_bytes, path) in sized.iter().rev().take(5) {
        let readable = read_json(path)?;
        let shortened = shorten_definition_names(&readable);
        let mut shipped = serde_json::to_vec(&shortened.schema)?;
        shipped.push(b'\n');
        let known_larger = KNOWN_LARGER_THAN_THE_LIMIT
            .iter()
            .any(|chart| path.to_string_lossy().ends_with(chart));
        sim_assert_eq!(
            have: shipped.len() <= HELM_MAX_CHART_FILE_BYTES,
            want: !known_larger,
            "{} shortens from {readable_bytes} to {} bytes",
            path.display(),
            shipped.len()
        );
        sim_assert_eq!(
            have: shortened.readable_names.len(),
            want: definition_names(&readable).len()
        );
        let mut restored = shortened.schema;
        rename_definitions(&mut restored, &shortened.readable_names);
        sim_assert_eq!(have: restored, want: readable);
    }
    Ok(())
}

fn run(args: &[&str]) -> eyre::Result<std::process::Output> {
    let output = Command::new(HELM_SCHEMA_BIN)
        .args(args)
        .output()
        .wrap_err("run helm-schema")?;
    eyre::ensure!(
        output.status.success(),
        "helm-schema {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

fn path_arg(path: &Path) -> eyre::Result<&str> {
    path.to_str().ok_or_eyre("UTF-8 path expected")
}

fn readable_schema(padding: usize) -> Value {
    json!({
        "definitions": {
            "values/web.securityContext": { "type": "object" },
            "k8s/io.k8s.api.core.v1.Probe": { "type": "object" }
        },
        "description": "x".repeat(padding),
        "properties": {
            "web": { "properties": { "securityContext": { "$ref": "#/definitions/values~1web.securityContext" } } },
            "probe": { "$ref": "#/definitions/k8s~1io.k8s.api.core.v1.Probe" },
            "probe2": { "$ref": "#/definitions/k8s~1io.k8s.api.core.v1.Probe" }
        },
        "type": "object"
    })
}

#[test]
fn shorten_writes_short_keys_and_the_map_back() -> eyre::Result<()> {
    let dir = ScratchDir::new("defs_names")?;
    let input = dir.path().join("values.schema.json");
    let output = dir.path().join("helm.schema.json");
    let map = dir.path().join("defs-map.json");
    let readable = readable_schema(0);
    std::fs::write(&input, serde_json::to_vec_pretty(&readable)?)?;

    let result = run(&[
        "shorten",
        path_arg(&input)?,
        path_arg(&output)?,
        "--map",
        path_arg(&map)?,
        "--compact",
    ])?;

    sim_assert_eq!(have: String::from_utf8_lossy(&result.stderr).into_owned(), want: String::new());
    let shortened = read_json(&output)?;
    let readable_names: BTreeMap<String, String> = serde_json::from_value(read_json(&map)?)?;
    sim_assert_eq!(
        have: readable_names.clone(),
        want: BTreeMap::from([
            ("1".to_string(), "k8s/io.k8s.api.core.v1.Probe".to_string()),
            ("2".to_string(), "values/web.securityContext".to_string()),
        ])
    );
    sim_assert_eq!(
        have: definition_names(&shortened),
        want: vec!["1".to_string(), "2".to_string()]
    );
    let mut restored = shortened;
    rename_definitions(&mut restored, &readable_names);
    sim_assert_eq!(have: restored, want: readable);
    Ok(())
}

/// A comment longer than Helm's limit makes the shortener name the definitions
/// of every schema, not only of the few that need it.
#[test]
fn every_committed_schema_comes_back_from_named_definitions() -> eyre::Result<()> {
    let padding = "x".repeat(HELM_MAX_CHART_FILE_BYTES);
    let mut named = 0;
    for path in schema_fixtures()? {
        let mut readable = read_json(&path)?;
        readable["$comment"] = json!(padding);
        let shortened = shorten_definition_names(&readable);
        for (key, body) in shortened.schema["definitions"]
            .as_object()
            .into_iter()
            .flatten()
        {
            // Draft-07 ignores an `$id` beside a `$ref`, and a boolean has no place for one.
            let can_carry_a_name = body.is_object() && body.get("$ref").is_none();
            sim_assert_eq!(
                have: body.get("$id").cloned(),
                want: can_carry_a_name.then(|| json!(format!("#{key}"))),
                "{}: {key}",
                path.display()
            );
            named += usize::from(can_carry_a_name);
        }

        let mut restored = shortened.schema;
        rename_definitions(&mut restored, &shortened.readable_names);
        // A schema has megabytes, so a failure names the file, not the difference.
        assert!(restored == readable, "{} changed", path.display());
    }
    assert!(named > 10_000, "only {named} definitions named");
    Ok(())
}

#[test]
fn oversized_output_keeps_its_bytes_and_warns() -> eyre::Result<()> {
    let dir = ScratchDir::new("defs_names")?;
    let input = dir.path().join("values.schema.json");
    let output = dir.path().join("helm.schema.json");
    std::fs::write(
        &input,
        serde_json::to_vec_pretty(&readable_schema(HELM_MAX_CHART_FILE_BYTES))?,
    )?;

    let result = run(&["shorten", path_arg(&input)?, path_arg(&output)?])?;

    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        stderr.contains("even with short definition names")
            && stderr.contains(&format!(
                "over Helm before 4.3.0's {HELM_MAX_CHART_FILE_BYTES}-byte"
            )),
        "unexpected stderr: {stderr}"
    );
    let shortened = shorten_definition_names(&read_json(&input)?);
    let mut want = serde_json::to_vec_pretty(&shortened.schema)?;
    want.push(b'\n');
    sim_assert_eq!(have: std::fs::read(&output)?, want: want);
    Ok(())
}

#[test]
fn small_generated_schemas_stay_readable_and_explicit_shortening_writes_the_map() -> eyre::Result<()>
{
    let dir = ScratchDir::new("defs_names")?;
    let chart = test_util::workspace_testdata().join("fixture-charts/full-fixture");
    let readable_path = dir.path().join("readable.json");
    let shortened_path = dir.path().join("shortened.json");
    let map = dir.path().join("defs-map.json");
    let override_path = dir.path().join("override.json");
    // Name transport needs a retained definition independently of inferred contracts.
    std::fs::write(&override_path, serde_json::to_vec(&readable_schema(0))?)?;
    let common = [
        "--offline",
        "--no-k8s-schemas",
        "--no-config",
        "--keep-refs",
        "--override-schema",
        path_arg(&override_path)?,
    ];

    let mut readable_args = vec![path_arg(&chart)?, "-o", path_arg(&readable_path)?];
    readable_args.extend(common);
    run(&readable_args)?;
    let mut shortened_args = vec![
        path_arg(&chart)?,
        "-o",
        path_arg(&shortened_path)?,
        "--shorten-defs",
        "--defs-map",
        path_arg(&map)?,
    ];
    shortened_args.extend(common);
    run(&shortened_args)?;

    let readable = read_json(&readable_path)?;
    let names = definition_names(&readable);
    assert!(!names.is_empty(), "the fixture chart has definitions");
    assert!(
        names.iter().all(|name| !is_unreadable(name)),
        "readable by default: {names:?}"
    );
    let readable_names: BTreeMap<String, String> = serde_json::from_value(read_json(&map)?)?;
    sim_assert_eq!(
        have: readable_names.values().cloned().collect::<BTreeSet<_>>(),
        want: names.into_iter().collect::<BTreeSet<_>>()
    );
    let mut restored = read_json(&shortened_path)?;
    rename_definitions(&mut restored, &readable_names);
    sim_assert_eq!(have: restored, want: readable);
    Ok(())
}

#[test]
fn definition_name_options_parse() -> eyre::Result<()> {
    let cli = Cli::try_parse_from(["helm-schema", "/tmp/chart", "--defs-names", "destination"])?;
    sim_assert_eq!(have: cli.output.defs_names, want: helm_schema_cli::cli::DefsNames::Destination);
    assert!(!cli.output.shorten_defs);

    let map_without_shortening =
        Cli::try_parse_from(["helm-schema", "/tmp/chart", "--defs-map", "/tmp/map.json"])?;
    sim_assert_eq!(have: map_without_shortening.output.output_layout, want: helm_schema_cli::cli::OutputLayout::Auto);

    let shorten = Cli::try_parse_from(["helm-schema", "shorten", "in.json", "out.json"])?;
    assert!(
        matches!(
            shorten.command,
            Some(helm_schema_cli::cli::Command::Shorten(_))
        ),
        "{shorten:?}"
    );
    sim_assert_eq!(have: shorten.chart_dir, want: None);
    assert!(
        Cli::try_parse_from(["helm-schema"]).is_err(),
        "a chart directory is required without a command"
    );
    Ok(())
}

#[test]
fn helm_logs_are_translated_by_lint_and_template_not_expand_defs() -> eyre::Result<()> {
    let expand = Cli::try_parse_from([
        "helm-schema",
        "expand-defs",
        "--map",
        "defs-map.json",
        "helm.log",
        "helm.readable.log",
    ]);
    assert!(expand.is_err(), "{expand:?}");
    let help = Command::new(HELM_SCHEMA_BIN).arg("--help").output()?;
    let help = String::from_utf8(help.stdout)?;
    assert!(!help.contains("expand-defs"), "{help}");
    assert!(
        help.contains("  lint ") && help.contains("  template "),
        "{help}"
    );
    Ok(())
}
