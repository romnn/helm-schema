//! `helm-schema lint` and `helm-schema template`: the real Helm on a chart
//! copy whose root schema has short `definitions` keys.
//!
//! Run `task test:integration` to build Helm 4.3.3 and put it on `PATH`.
//! The CLI parity test also needs `mise install http:helm-upstream`.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use color_eyre::eyre::{self, OptionExt as _, WrapErr as _};
use helm_schema::output::{HELM_MAX_CHART_FILE_BYTES, shorten_definition_names};
use serde_json::{Map, Value, json};
use test_util::prelude::sim_assert_eq;
use test_util::scratch::ScratchDir;

const HELM_SCHEMA_BIN: &str = env!("CARGO_BIN_EXE_helm-schema");

/// A fresh copy of the fixture chart under a directory whose name has a
/// space, and an empty `TMPDIR` for the wrapper.
struct Case {
    dir: ScratchDir,
}

impl Case {
    fn new() -> eyre::Result<Self> {
        let version = Command::new("helm")
            .args(["version", "--short"])
            .output()
            .wrap_err("run `task build:helmsweep` and add .cache/helm/bin to PATH")?;
        let version = String::from_utf8(version.stdout)?;
        eyre::ensure!(
            version.starts_with("v4.3.3"),
            "these tests need Helm v4.3.3 on PATH, found {version:?}"
        );
        let dir = ScratchDir::new("helm wrapper")?;
        copy_dir(&fixture("chart"), &dir.path().join("wrapped"))?;
        std::fs::create_dir(dir.path().join("tmp"))?;
        Ok(Self { dir })
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.dir.path().join(relative)
    }

    fn chart(&self) -> PathBuf {
        self.path("wrapped")
    }

    /// `helm-schema <command> <chart>`, with `HELM` unset.
    fn wrapper(&self, command: &str) -> Command {
        let mut wrapper = Command::new(HELM_SCHEMA_BIN);
        wrapper
            .args([OsStr::new(command), self.chart().as_os_str()])
            .env("TMPDIR", self.path("tmp"))
            .env_remove("HELM");
        wrapper
    }

    /// `helm <command> <chart>` on the original chart.
    fn helm(&self, command: &str) -> Command {
        let mut helm = Command::new("helm");
        helm.args([OsStr::new(command), self.chart().as_os_str()]);
        helm
    }

    fn edit_schema(&self, edit: impl FnOnce(&mut Value)) -> eyre::Result<()> {
        let path = self.chart().join("values.schema.json");
        let mut schema: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        edit(&mut schema);
        std::fs::write(&path, serde_json::to_vec_pretty(&schema)?)?;
        Ok(())
    }

    /// Forces the reversible `#/definitions/<short>` fallback path (using Draft-06,
    /// without Draft-07 plain-name anchors) so pointer-translation tests exercise
    /// `helm.rs`'s stream relay.
    fn require_shortening(&self) -> eyre::Result<()> {
        self.edit_schema(|schema| {
            schema["$schema"] = json!("http://json-schema.org/draft-06/schema#");
            schema["$comment"] = json!("");
            let size = schema.to_string().len();
            schema["$comment"] = json!("x".repeat(HELM_MAX_CHART_FILE_BYTES + 1 - size));
        })
    }

    /// Every scratch copy is gone.
    fn assert_clean(&self) -> eyre::Result<()> {
        sim_assert_eq!(have: std::fs::read_dir(self.path("tmp"))?.count(), want: 0);
        Ok(())
    }
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/helm-wrapper")
        .join(name)
}

fn copy_dir(from: &Path, to: &Path) -> eyre::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &to.join(entry.file_name()))?;
        } else {
            std::fs::copy(entry.path(), to.join(entry.file_name()))?;
        }
    }
    Ok(())
}

fn run(command: &mut Command) -> eyre::Result<Output> {
    command.output().wrap_err_with(|| format!("{command:?}"))
}

fn text(bytes: &[u8]) -> eyre::Result<String> {
    Ok(String::from_utf8(bytes.to_vec())?)
}

#[test]
fn patched_helm_matches_upstream() -> eyre::Result<()> {
    let testdata = test_util::workspace_testdata();
    let scratch = ScratchDir::new("helm-parity")?;
    for (name, wrong_value) in [
        ("dict-config", "not-a-chart-value=1"),
        ("nats", "nameOverride.not-a-string=1"),
    ] {
        let chart = scratch.path().join(name);
        copy_dir(&testdata.join("charts").join(name), &chart)?;
        std::fs::copy(
            testdata
                .join("chart-corpus-schemas")
                .join(format!("{name}.schema.json")),
            chart.join("values.schema.json"),
        )?;

        for command in ["template", "lint"] {
            for (extra, expected_code) in [(&[][..], 0), (&["--set", wrong_value][..], 1)] {
                let invoke = |binary| {
                    let mut helm = Command::new(binary);
                    helm.arg(command);
                    if command == "template" {
                        helm.arg("parity");
                    }
                    run(helm
                        .arg(&chart)
                        .args(["--kube-version", "1.29.0"])
                        .args(extra))
                };
                let patched = invoke("helm")?;
                let upstream = invoke("helm-upstream")?;
                let case = format!("{name} {command} {extra:?}");
                sim_assert_eq!(have: upstream.status.code(), want: Some(expected_code), "{case}: {upstream:?}");
                sim_assert_eq!(have: patched.status.code(), want: upstream.status.code(), "{case}: {patched:?}");
                if expected_code == 1 {
                    assert!(
                        (text(&upstream.stdout)? + &text(&upstream.stderr)?)
                            .contains("values don't meet the specifications of the schema"),
                        "{case}: {upstream:?}"
                    );
                }

                // Helm can report sibling schema errors in a different order each run.
                let messages = |bytes: &[u8]| -> eyre::Result<String> {
                    let output = text(bytes)?;
                    if expected_code == 0 {
                        return Ok(output);
                    }
                    let mut lines: Vec<_> = output.lines().collect();
                    lines.sort_unstable();
                    Ok(lines.join("\n"))
                };
                sim_assert_eq!(have: messages(&patched.stdout)?, want: messages(&upstream.stdout)?, "{case} stdout");
                sim_assert_eq!(have: messages(&patched.stderr)?, want: messages(&upstream.stderr)?, "{case} stderr");
            }
        }
    }
    Ok(())
}

#[test]
fn lint_and_template_run_on_a_shortened_copy() -> eyre::Result<()> {
    let case = Case::new()?;
    std::fs::create_dir(case.chart().join("charts"))?;
    let chart_yaml = case.chart().join("Chart.yaml");
    let declared = std::fs::read_to_string(&chart_yaml)?
        + indoc::indoc! {"
            dependencies:
              - name: dep
                version: 0.1.0
        "};
    std::fs::write(&chart_yaml, declared)?;
    let packaged = run(Command::new("helm")
        .arg("package")
        .arg(fixture("dep"))
        .arg("--destination")
        .arg(case.chart().join("charts")))?;
    eyre::ensure!(packaged.status.success(), "{packaged:?}");
    let archive = case.chart().join("charts/dep-0.1.0.tgz");
    let schema = case.chart().join("values.schema.json");
    let before = (std::fs::read(&archive)?, std::fs::read(&schema)?);

    let lint = run(&mut case.wrapper("lint"))?;
    sim_assert_eq!(have: lint.status.code(), want: Some(0));
    assert!(text(&lint.stdout)?.contains("1 chart(s) linted, 0 chart(s) failed"));

    // `.helmignore`, `templates/tests` and the packaged dependency are
    // copied: the rendering matches Helm's on the original chart.
    let template = run(&mut case.wrapper("template"))?;
    let direct = run(&mut case.helm("template"))?;
    sim_assert_eq!(have: template.status.code(), want: Some(0));
    sim_assert_eq!(have: text(&template.stdout)?, want: text(&direct.stdout)?);
    for rendered in [
        "message: \"hello\"",
        "release-name-test",
        "release-name-dep",
    ] {
        assert!(text(&template.stdout)?.contains(rendered), "{rendered}");
    }

    let after = (std::fs::read(&archive)?, std::fs::read(&schema)?);
    assert!(before == after, "the original chart is unchanged");
    case.assert_clean()
}

#[test]
fn rendered_manifests_are_relayed_byte_for_byte() -> eyre::Result<()> {
    let case = Case::new()?;
    // A value that spells a short definition reference is data, not a
    // diagnostic: `template` output keeps it.
    let literal = ["--set-literal", "message=#/definitions/1"];
    for command in ["lint", "template"] {
        let wrapped = run(case.wrapper(command).args(literal))?;
        let direct = run(case.helm(command).args(literal))?;
        sim_assert_eq!(have: wrapped.status.code(), want: Some(0), "{command}: {wrapped:?}");
        if command == "template" {
            assert!(text(&direct.stdout)?.contains("message: \"#/definitions/1\""));
            sim_assert_eq!(have: text(&wrapped.stdout)?, want: text(&direct.stdout)?);
        }
    }
    case.assert_clean()
}

#[test]
fn a_read_only_schema_is_replaced_in_the_copy() -> eyre::Result<()> {
    let case = Case::new()?;
    let schema = case.chart().join("values.schema.json");
    let mut read_only = std::fs::metadata(&schema)?.permissions();
    read_only.set_readonly(true);
    std::fs::set_permissions(&schema, read_only.clone())?;
    let bytes = std::fs::read(&schema)?;

    let lint = run(&mut case.wrapper("lint"))?;
    sim_assert_eq!(have: lint.status.code(), want: Some(0), "{lint:?}");
    sim_assert_eq!(have: std::fs::metadata(&schema)?.permissions(), want: read_only);
    assert!(
        std::fs::read(&schema)? == bytes,
        "the original schema is unchanged"
    );
    case.assert_clean()
}

#[test]
fn bad_values_end_with_helms_status() -> eyre::Result<()> {
    let case = Case::new()?;
    for command in ["lint", "template"] {
        let wrapped = run(case.wrapper(command).args(["--set", "message=5"]))?;
        let direct = run(case.helm(command).args(["--set", "message=5"]))?;
        assert!(!direct.status.success(), "{command}: {direct:?}");
        sim_assert_eq!(have: wrapped.status.code(), want: direct.status.code(), "{command}");
        if command == "template" {
            sim_assert_eq!(have: text(&wrapped.stderr)?, want: text(&direct.stderr)?);
        }
    }
    case.assert_clean()
}

#[test]
fn schema_errors_name_readable_definitions() -> eyre::Result<()> {
    let case = Case::new()?;
    // Helm 4.2.3 reports value errors by instance path; a schema that does
    // not compile is reported by definition.
    case.edit_schema(|schema| {
        schema["definitions"]["values/message"]["pattern"] = json!("^(?=x)");
    })?;
    case.require_shortening()?;
    let shortened = case.path("shortened");
    copy_dir(&case.chart(), &shortened)?;
    let shorten = run(Command::new(HELM_SCHEMA_BIN)
        .arg("shorten")
        .arg(case.chart().join("values.schema.json"))
        .arg(shortened.join("values.schema.json")))?;
    eyre::ensure!(shorten.status.success(), "{shorten:?}");

    for command in ["lint", "template"] {
        let direct = run(Command::new("helm").arg(command).arg(&shortened))?;
        let direct_out = text(&direct.stdout)? + &text(&direct.stderr)?;
        assert!(
            direct_out.contains("at '/definitions/1/pattern'"),
            "{command}: {direct_out}"
        );

        let wrapped = run(&mut case.wrapper(command))?;
        let wrapped_out = text(&wrapped.stdout)? + &text(&wrapped.stderr)?;
        assert!(
            wrapped_out.contains("at '/definitions/values~1message/pattern'")
                && !wrapped_out.contains("at '/definitions/1/pattern'"),
            "{command}: {wrapped_out}"
        );
        sim_assert_eq!(have: wrapped.status.code(), want: direct.status.code(), "{command}");
        if command == "template" {
            sim_assert_eq!(
                have: text(&wrapped.stderr)?,
                want: text(&direct.stderr)?.replace("/definitions/1/pattern", "/definitions/values~1message/pattern")
            );
        }
    }
    case.assert_clean()
}

/// Helm before 4.3.0 refused a chart file of more than 5 MiB; Helm 4.3.3 lints it.
#[test]
fn oversized_schemas_pass_directly_and_through_the_wrapper() -> eyre::Result<()> {
    let case = Case::new()?;
    case.edit_schema(|schema| {
        let mut definitions = Map::new();
        let mut properties = Map::new();
        for index in 0..800 {
            let name = format!("values/{index}/{}", "x".repeat(4000));
            properties.insert(
                format!("p{index}"),
                json!({ "$ref": format!("#/definitions/{}", name.replace('/', "~1")) }),
            );
            definitions.insert(name, json!({ "type": "string" }));
        }
        schema["definitions"] = Value::Object(definitions);
        schema["properties"] = Value::Object(properties);
    })?;
    let size = std::fs::metadata(case.chart().join("values.schema.json"))?.len();
    assert!(size > 5 * 1024 * 1024, "{size} bytes");

    let direct = run(&mut case.helm("lint"))?;
    sim_assert_eq!(have: direct.status.code(), want: Some(0), "{direct:?}");
    let wrapped = run(&mut case.wrapper("lint"))?;
    sim_assert_eq!(have: wrapped.status.code(), want: Some(0), "{wrapped:?}");
    case.assert_clean()
}

/// Helm before 4.3.0 refuses a chart file of more than 5,242,880 bytes. The limit is per
/// file and counts the final newline.
#[test]
fn definitions_get_names_exactly_where_helm_refuses_the_pointers() -> eyre::Result<()> {
    let case = Case::new()?;
    let readable = case.path("readable.json");
    let installed = case.chart().join("values.schema.json");
    let mut schema: Value = serde_json::from_slice(&std::fs::read(&installed)?)?;
    schema["$comment"] = json!("");
    for index in 0..20 {
        schema["properties"][format!("p{index}")] =
            json!({ "$ref": "#/definitions/values~1message" });
    }
    let with_pointers = shorten_definition_names(&schema).schema;
    let unpadded = with_pointers.to_string().len() + 1;

    // `HELM_MAX_CHART_FILE_BYTES` stays at 5 MiB so shortened output still fits Helm before 4.3.0;
    // Helm 4.3.3 itself accepts both the pointer form and the plain-name form above 5 MiB.
    for (size, fits_pre_430_limit) in [
        (HELM_MAX_CHART_FILE_BYTES - 1, true),
        (HELM_MAX_CHART_FILE_BYTES, true),
        (HELM_MAX_CHART_FILE_BYTES + 1, false),
    ] {
        let padding = json!("x".repeat(size - unpadded));
        let mut pointers = with_pointers.clone();
        pointers["$comment"] = padding.clone();
        std::fs::write(&installed, format!("{pointers}\n"))?;
        sim_assert_eq!(have: std::fs::metadata(&installed)?.len(), want: u64::try_from(size)?);
        let direct = run(&mut case.helm("template"))?;
        assert!(direct.status.success(), "{size} bytes: {direct:?}");

        schema["$comment"] = padding;
        std::fs::write(&readable, serde_json::to_vec(&schema)?)?;
        let shorten = run(Command::new(HELM_SCHEMA_BIN)
            .args(["shorten", "--compact"])
            .args([&readable, &installed]))?;
        eyre::ensure!(shorten.status.success(), "{shorten:?}");
        let written: Value = serde_json::from_slice(&std::fs::read(&installed)?)?;
        sim_assert_eq!(
            have: &written["properties"]["p0"]["$ref"],
            want: if fits_pre_430_limit { "#/definitions/1" } else { "#a" },
            "{size} bytes"
        );
        let shortened = run(&mut case.helm("template"))?;
        assert!(shortened.status.success(), "{size} bytes: {shortened:?}");
    }
    case.assert_clean()
}

/// Twenty thousand references fit Helm's limit by plain name only.
#[test]
fn helm_judges_named_definitions_like_pointers() -> eyre::Result<()> {
    let case = Case::new()?;
    case.edit_schema(|schema| {
        let definitions = &mut schema["definitions"];
        definitions["values/count"] = json!({ "type": "integer", "minimum": 1 });
        definitions["values/tree"] = json!({
            "additionalProperties": false,
            "properties": {
                "count": { "$ref": "#/definitions/values~1count" },
                "tree": { "$ref": "#/definitions/values~1tree" }
            }
        });
        definitions["values/alias"] = json!({ "$ref": "#/definitions/values~1count" });
        let properties = &mut schema["properties"];
        properties["tree"] = json!({ "$ref": "#/definitions/values~1tree" });
        properties["alias"] = json!({ "$ref": "#/definitions/values~1alias" });
        properties["below"] = json!({ "$ref": "#/definitions/values~1tree/properties/count" });
        for index in 0..20_000 {
            properties[format!("p{index}")] = json!({ "$ref": "#/definitions/values~1count" });
        }
        schema["$comment"] = json!("");
        let pointers = shorten_definition_names(schema).schema.to_string().len();
        schema["$comment"] = json!("x".repeat(HELM_MAX_CHART_FILE_BYTES + 100_000 - pointers));
    })?;
    let schema: Value =
        serde_json::from_slice(&std::fs::read(case.chart().join("values.schema.json"))?)?;
    let installed = shorten_definition_names(&schema).schema;
    sim_assert_eq!(have: &installed["properties"]["p0"], want: &json!({ "$ref": "#a" }));
    assert!(installed.to_string().len() < HELM_MAX_CHART_FILE_BYTES);

    let good = "message=ok,p0=1,p19999=2,alias=3,below=4,tree.tree.count=5";
    let bad = "message=5,p0=0,p19999=text,alias=0,below=text,tree.tree.tree.count=0,tree.other=1";
    for command in ["lint", "template"] {
        let accepted = run(case.wrapper(command).args(["--set", good]))?;
        sim_assert_eq!(have: accepted.status.code(), want: Some(0), "{command}: {accepted:?}");
        let refused = run(case.wrapper(command).args(["--set", bad]))?;
        sim_assert_eq!(have: refused.status.code(), want: Some(1), "{command}: {refused:?}");
        let output = text(&refused.stdout)? + &text(&refused.stderr)?;
        for location in [
            "/message",
            "/p0",
            "/p19999",
            "/alias",
            "/below",
            "/tree/tree/tree/count",
            "/tree",
        ] {
            assert!(
                output.contains(&format!("at '{location}'")),
                "{command} {location}: {output}"
            );
        }
    }

    // Helm reports a schema that does not compile by definition.
    case.edit_schema(|schema| {
        schema["definitions"]["values/message"]["pattern"] = json!("^(?=x)");
    })?;
    let wrapped = run(&mut case.wrapper("template"))?;
    let stderr = text(&wrapped.stderr)?;
    assert!(
        stderr.contains("at '/definitions/values~1message/pattern'"),
        "{stderr}"
    );
    case.assert_clean()
}

#[test]
fn charts_without_a_schema_run_as_given() -> eyre::Result<()> {
    let case = Case::new()?;
    std::fs::remove_file(case.chart().join("values.schema.json"))?;
    let lint = run(&mut case.wrapper("lint"))?;
    sim_assert_eq!(have: lint.status.code(), want: Some(0));
    let linting = format!("==> Linting {}", case.chart().display());
    assert!(text(&lint.stdout)?.contains(&linting), "{lint:?}");
    case.assert_clean()
}

#[test]
fn invalid_schema_json_is_refused_before_helm_runs() -> eyre::Result<()> {
    let case = Case::new()?;
    std::fs::write(case.chart().join("values.schema.json"), "{")?;
    let lint = run(&mut case.wrapper("lint"))?;
    assert!(!lint.status.success());
    sim_assert_eq!(have: text(&lint.stdout)?, want: String::new());
    assert!(text(&lint.stderr)?.contains("ParseSchema"), "{lint:?}");
    case.assert_clean()
}

#[test]
fn a_scratch_root_inside_the_chart_is_refused() -> eyre::Result<()> {
    let case = Case::new()?;
    let inside = case.chart().join("tmp");
    std::fs::create_dir(&inside)?;
    let lint = run(case.wrapper("lint").env("TMPDIR", &inside))?;
    assert!(!lint.status.success());
    assert!(
        text(&lint.stderr)?.contains("ScratchInsideChart"),
        "{lint:?}"
    );
    sim_assert_eq!(have: std::fs::read_dir(&inside)?.count(), want: 0);
    Ok(())
}

#[test]
fn helm_arguments_pass_verbatim_from_the_callers_directory() -> eyre::Result<()> {
    let case = Case::new()?;
    std::fs::write(case.path("override values.yaml"), "message: from-values\n")?;
    std::fs::write(case.path("message.txt"), "from-file")?;
    for (args, rendered) in [
        (
            ["--", "-f", "override values.yaml"],
            "message: \"from-values\"",
        ),
        (
            ["--set-file", "message=message.txt", "--"],
            "message: \"from-file\"",
        ),
    ] {
        let template = run(case
            .wrapper("template")
            .args(args)
            .current_dir(case.path("")))?;
        sim_assert_eq!(have: template.status.code(), want: Some(0), "{template:?}");
        assert!(text(&template.stdout)?.contains(rendered), "{template:?}");
    }

    let help = run(case.wrapper("lint").args(["--help"]))?;
    sim_assert_eq!(have: help.status.code(), want: Some(0));
    assert!(text(&help.stdout)?.contains("helm lint PATH"), "{help:?}");

    let unknown = run(case.wrapper("lint").args(["--", "--no-such-flag"]))?;
    let direct = run(case.helm("lint").args(["--no-such-flag"]))?;
    sim_assert_eq!(have: unknown.status.code(), want: direct.status.code());
    sim_assert_eq!(have: text(&unknown.stderr)?, want: text(&direct.stderr)?);
    case.assert_clean()
}

#[cfg(unix)]
mod unix {
    use std::io::{BufRead as _, BufReader};
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    use std::os::unix::process::ExitStatusExt as _;
    use std::path::PathBuf;
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::time::{Duration, Instant};

    use color_eyre::eyre::{self, OptionExt as _};
    use test_util::prelude::sim_assert_eq;

    use super::{Case, run, text};

    fn fake_helm(case: &Case, name: &str, script: &str) -> eyre::Result<PathBuf> {
        let path = case.path(name);
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n"))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
        Ok(path)
    }

    #[test]
    fn helm_is_found_by_flag_then_environment_then_path() -> eyre::Result<()> {
        let case = Case::new()?;
        let flag = fake_helm(&case, "flag-helm", "echo flag; exit 42")?;
        let env = fake_helm(&case, "env-helm", "echo env; exit 43")?;

        let by_flag = run(Command::new(super::HELM_SCHEMA_BIN)
            .arg("lint")
            .arg("--helm")
            .arg(&flag)
            .arg(case.chart())
            .env("TMPDIR", case.path("tmp"))
            .env("HELM", &env))?;
        sim_assert_eq!(have: (by_flag.status.code(), text(&by_flag.stdout)?), want: (Some(42), "flag\n".to_string()));

        let by_env = run(case.wrapper("lint").env("HELM", &env))?;
        sim_assert_eq!(have: (by_env.status.code(), text(&by_env.stdout)?), want: (Some(43), "env\n".to_string()));

        let missing = run(case.wrapper("lint").env("HELM", case.path("missing")))?;
        assert!(!missing.status.success());
        assert!(text(&missing.stderr)?.contains("Spawn"), "{missing:?}");
        case.assert_clean()
    }

    #[test]
    fn busy_streams_relay_byte_exact() -> eyre::Result<()> {
        let case = Case::new()?;
        case.require_shortening()?;
        let helm = fake_helm(
            &case,
            "busy-helm",
            indoc::indoc! {r#"
                i=0
                while [ $i -lt 10000 ]; do
                  echo "out $i #/definitions/1"
                  echo "err $i #/definitions/1" >&2
                  i=$((i+1))
                done
                printf 'crlf #/definitions/1\r\n\377 last #/definitions/1'
                exit 7
            "#},
        )?;
        let output = run(case.wrapper("lint").env("HELM", helm))?;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        for index in 0..10000 {
            stdout.extend(format!("out {index} #/definitions/values~1message\n").bytes());
            stderr.extend(format!("err {index} #/definitions/values~1message\n").bytes());
        }
        stdout.extend(
            b"crlf #/definitions/values~1message\r\n\xff last #/definitions/values~1message",
        );
        sim_assert_eq!(have: output.status.code(), want: Some(7));
        assert!(output.stdout == stdout, "stdout differs");
        assert!(output.stderr == stderr, "stderr differs");
        case.assert_clean()
    }

    #[test]
    fn a_signal_stops_helm_removes_the_copy_and_ends_the_wrapper() -> eyre::Result<()> {
        let case = Case::new()?;
        let helm = fake_helm(&case, "slow-helm", "echo started; exec sleep 60")?;
        let mut wrapper = case
            .wrapper("lint")
            .env("HELM", helm)
            .stdout(Stdio::piped())
            .spawn()?;
        let stdout = wrapper.stdout.take().ok_or_eyre("stdout is piped")?;
        let mut started = String::new();
        BufReader::new(stdout).read_line(&mut started)?;
        sim_assert_eq!(have: started, want: "started\n".to_string());

        let kill = run(Command::new("kill").args(["-TERM", &wrapper.id().to_string()]))?;
        eyre::ensure!(kill.status.success(), "{kill:?}");
        sim_assert_eq!(have: wrapper.wait()?.signal(), want: Some(15));
        case.assert_clean()
    }

    #[test]
    fn a_signal_ends_the_wrapper_while_its_output_is_blocked() -> eyre::Result<()> {
        let case = Case::new()?;
        let big = case.path("big.yaml");
        std::fs::write(&big, format!("message: {}\n", "x".repeat(1_000_000)))?;
        let mut wrapper = case
            .wrapper("template")
            .arg("-f")
            .arg(&big)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        // Nothing reads stdout, so relaying blocks once the pipe is full.
        std::thread::sleep(Duration::from_secs(2));
        let kill = run(Command::new("kill").args(["-TERM", &wrapper.id().to_string()]))?;
        eyre::ensure!(kill.status.success(), "{kill:?}");
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = wrapper.try_wait()? {
                break Some(status);
            }
            if Instant::now() > deadline {
                wrapper.kill()?;
                wrapper.wait()?;
                break None;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        sim_assert_eq!(have: status.and_then(|status| status.signal()), want: Some(15));
        case.assert_clean()
    }

    #[test]
    fn a_signal_ends_the_wrapper_after_helm_closes_its_streams() -> eyre::Result<()> {
        let case = Case::new()?;
        let helm = fake_helm(
            &case,
            "silent-helm",
            "echo closing; exec >&- 2>&-; sleep 60",
        )?;
        let mut wrapper = case
            .wrapper("lint")
            .env("HELM", helm)
            .stdout(Stdio::piped())
            .spawn()?;
        let mut stdout = BufReader::new(wrapper.stdout.take().ok_or_eyre("stdout is piped")?);
        stdout.read_line(&mut String::new())?;
        // Helm has closed both streams but keeps running.
        std::thread::sleep(Duration::from_millis(500));
        run(Command::new("kill").args(["-TERM", &wrapper.id().to_string()]))?;
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = wrapper.try_wait()? {
                break Some(status);
            }
            if Instant::now() > deadline {
                wrapper.kill()?;
                wrapper.wait()?;
                break None;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        sim_assert_eq!(have: status.and_then(|status| status.signal()), want: Some(15));
        case.assert_clean()
    }

    #[test]
    fn helm_status_survives_a_fast_exit_and_a_failed_cleanup() -> eyre::Result<()> {
        let case = Case::new()?;
        // Helm ends at once; a signal right after it races its exit.
        let fast = fake_helm(&case, "fast-helm", "echo started; exit 5")?;
        let mut wrapper = case
            .wrapper("lint")
            .env("HELM", fast)
            .stdout(Stdio::piped())
            .spawn()?;
        let stdout = wrapper.stdout.take().ok_or_eyre("stdout is piped")?;
        BufReader::new(stdout).read_line(&mut String::new())?;
        run(Command::new("kill").args(["-TERM", &wrapper.id().to_string()]))?;
        let status = wrapper.wait()?;
        assert!(
            status.signal() == Some(15) || status.code() == Some(5),
            "{status:?}"
        );
        case.assert_clean()?;

        // Helm leaves a directory in the copy that cannot be emptied.
        let locking = fake_helm(&case, "locking-helm", r#"chmod 555 "$2/templates"; exit 3"#)?;
        let locked = run(case.wrapper("lint").env("HELM", &locking))?;
        unlock_scratch(&case)?;
        sim_assert_eq!(have: locked.status.code(), want: Some(3));
        assert!(
            text(&locked.stderr)?.contains("failed to remove the scratch directory"),
            "{locked:?}"
        );

        // The report is best effort: a closed stderr does not replace the status.
        let mut closed = case
            .wrapper("lint")
            .env("HELM", &locking)
            .stderr(Stdio::piped())
            .spawn()?;
        drop(closed.stderr.take());
        let closed = closed.wait()?;
        unlock_scratch(&case)?;
        sim_assert_eq!(have: closed.code(), want: Some(3));

        // Nor does a signal wait for a stderr no one reads.
        let flooding = fake_helm(
            &case,
            "flooding-helm",
            indoc::indoc! {r#"
                chmod 555 "$2/templates"
                i=0
                while [ $i -lt 100000 ]; do echo "flooding stderr $i" >&2; i=$((i+1)); done
                sleep 60
            "#},
        )?;
        let flooded = case
            .wrapper("lint")
            .env("HELM", flooding)
            .stderr(Stdio::piped())
            .spawn()?;
        std::thread::sleep(Duration::from_secs(2));
        let status = terminate(flooded)?;
        unlock_scratch(&case)?;
        sim_assert_eq!(have: status.and_then(|status| status.signal()), want: Some(15));
        Ok(())
    }

    /// Makes the copies a locking Helm left behind removable again.
    fn unlock_scratch(case: &Case) -> eyre::Result<()> {
        for entry in std::fs::read_dir(case.path("tmp"))? {
            let templates = entry?.path().join("wrapped/templates");
            std::fs::set_permissions(&templates, std::fs::Permissions::from_mode(0o755))?;
        }
        Ok(())
    }

    /// Sends SIGTERM to `wrapper`; its status if it ends within 10 seconds.
    fn terminate(mut wrapper: Child) -> eyre::Result<Option<ExitStatus>> {
        run(Command::new("kill").args(["-TERM", &wrapper.id().to_string()]))?;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = wrapper.try_wait()? {
                return Ok(Some(status));
            }
            if Instant::now() > deadline {
                wrapper.kill()?;
                wrapper.wait()?;
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn links_are_copied_as_their_targets_and_cycles_are_refused() -> eyre::Result<()> {
        let case = Case::new()?;
        let outside = case.path("outside.yaml");
        std::fs::write(
            &outside,
            indoc::indoc! {"
                apiVersion: v1
                kind: ConfigMap
                metadata:
                  name: linked
            "},
        )?;
        let link = case.chart().join("templates/linked.yaml");
        symlink(&outside, &link)?;
        let template = run(&mut case.wrapper("template"))?;
        sim_assert_eq!(have: template.status.code(), want: Some(0), "{template:?}");
        assert!(text(&template.stdout)?.contains("name: linked"));
        assert!(std::fs::symlink_metadata(&link)?.file_type().is_symlink());

        symlink("..", case.chart().join("templates/loop"))?;
        let cycle = run(&mut case.wrapper("template"))?;
        assert!(!cycle.status.success());
        assert!(text(&cycle.stderr)?.contains("LinkCycle"), "{cycle:?}");
        std::fs::remove_file(case.chart().join("templates/loop"))?;

        symlink("missing.yaml", case.chart().join("templates/dangling.yaml"))?;
        let dangling = run(&mut case.wrapper("template"))?;
        assert!(!dangling.status.success());
        assert!(text(&dangling.stderr)?.contains("Copy"), "{dangling:?}");
        case.assert_clean()
    }
}

#[test]
fn helm_reads_shared_names_only_in_draft_seven_schema_positions() -> eyre::Result<()> {
    let case = Case::new()?;
    let rule = json!({"type":"string","maxLength":32});
    let padding = "x".repeat(HELM_MAX_CHART_FILE_BYTES / 2);
    let schema = json!({
        "$schema":"http://json-schema.org/draft-07/schema#",
        "definitions":{
            "text":rule,
            "alias":{"$ref":"#/definitions/link"},
            "link":{"properties":{
                "data":{"type":"integer"},
                "next":{"$ref":"#/definitions/link"},
                "other":{"$ref":"#/definitions/alias"}
            }}
        },
        "properties":{
            "start":{"$ref":"#/definitions/alias"},
            "value":{"properties":{"name":{"$ref":"#/definitions/text"},"alias":{"$ref":"#/definitions/text"}}},
            "first":{"const":padding}, "second":{"const":padding}
        },
        "unevaluatedProperties":rule, "dependentSchemas":{"value": rule}, "contentSchema":rule,
        "unevaluatedItems":rule, "prefixItems":[rule]
    });
    let installed = case.chart().join("values.schema.json");
    let output = helm_schema::output::serialize_default_schema_json(&schema)?;
    assert!(output.shared && output.bytes.len() <= HELM_MAX_CHART_FILE_BYTES);
    std::fs::write(&installed, output.bytes)?;
    for mode in ["lint", "template"] {
        let good = run(case.helm(mode).args([
            "--set",
            "value.name=ok,value.alias=ok,start.next.data=0,start.other.data=1",
        ]))?;
        eyre::ensure!(good.status.success(), "{mode}: {good:?}");
        let bad = run(case.helm(mode).args(["--set", "value.name=1"]))?;
        assert!(!bad.status.success());
        assert!((text(&bad.stdout)? + &text(&bad.stderr)?).contains("/value/name"));
        for key in ["next", "other"] {
            let nested = run(case
                .helm(mode)
                .args(["--set", &format!("start.{key}.data=false")]))?;
            assert!(!nested.status.success());
            assert!(
                (text(&nested.stdout)? + &text(&nested.stderr)?)
                    .contains(&format!("/start/{key}/data"))
            );
        }
    }
    case.assert_clean()
}

#[test]
fn wrapper_preserves_values_paths_named_like_definitions() -> eyre::Result<()> {
    let case = Case::new()?;
    case.edit_schema(|schema| {
        *schema = json!({
            "$schema":"http://json-schema.org/draft-07/schema#",
            "definitions":{"number":{"type":"integer"}},
            "properties":{"#":{"properties":{"definitions":{"properties":{"1":{"$ref":"#/definitions/number"}}}}}}
        });
    })?;
    case.require_shortening()?;
    let values = case.path("values.json");
    std::fs::write(&values, r##"{"#":{"definitions":{"1":"wrong"}}}"##)?;
    for mode in ["lint", "template"] {
        let result = run(case.wrapper(mode).arg("-f").arg(&values))?;
        let message = text(&result.stdout)? + &text(&result.stderr)?;
        assert!(message.contains("at '/#/definitions/1'"), "{message}");
        assert!(!message.contains("at '/#/definitions/number'"));
    }
    case.assert_clean()
}

/// Builds an oversized Draft-07 schema whose pretty form exceeds 5 MiB while its
/// compact-readable form still fits, exercising `properties.$id`/`$ref`, literal
/// data keywords, and a shared definition whose first use sits inside another
/// definition via depth-48 emission.
fn oversized_first_use_edge_case_schema() -> Value {
    let mut deep_first =
        json!({ "properties": { "portFirst": { "$ref": "#/definitions/values~1deep.port" } } });
    let mut deep_second =
        json!({ "properties": { "portSecond": { "$ref": "#/definitions/values~1deep.port" } } });
    for level in (0..50).rev() {
        deep_first = json!({ "properties": { format!("a{level:02}"): deep_first } });
        deep_second = json!({ "properties": { format!("b{level:02}"): deep_second } });
    }
    let mut properties = Map::new();
    properties.insert(
        "$id".to_owned(),
        json!({ "$ref": "#/definitions/values~1nonempty.label" }),
    );
    properties.insert(
        "$ref".to_owned(),
        json!({ "$ref": "#/definitions/values~1nonempty.label" }),
    );
    properties.insert(
        "labelCopy".to_owned(),
        json!({ "$ref": "#/definitions/values~1nonempty.label" }),
    );
    properties.insert(
        "rootPort".to_owned(),
        json!({ "$ref": "#/definitions/values~1positive.port" }),
    );
    properties.insert(
        "literalConst".to_owned(),
        json!({ "const": { "$id": "#a", "$ref": "#a", "type": "boolean" } }),
    );
    properties.insert(
        "literalEnum".to_owned(),
        json!({ "enum": [{ "$id": "#a", "type": "boolean" }, "ok"] }),
    );
    properties.insert(
        "literalDefault".to_owned(),
        json!({ "type": "object", "default": { "$id": "#ghost", "$ref": "#ghost" } }),
    );
    properties.insert(
        "literalExamples".to_owned(),
        json!({ "type": "object", "examples": [{ "$id": "#ghost", "$ref": "#ghost" }] }),
    );
    properties.insert("deepFirst".to_owned(), deep_first);
    properties.insert("deepSecond".to_owned(), deep_second);
    // Enough repeated references plus comment padding to push pretty JSON past 5 MiB while
    // compact-readable still fits below 5 MiB, verifying the automatic ladder jumps straight to first-use.
    for index in 0..2_000 {
        properties.insert(
            format!("svc_{index:04}"),
            json!({
                "allOf": [
                    { "$ref": "#/definitions/values~1positive.port" },
                    { "description": "Port kept when first-use fits." }
                ]
            }),
        );
    }
    json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "$comment": "x".repeat(4_850_000),
        "description": "Root description kept when first-use fits.",
        "definitions": {
            "values/positive.port": {
                "type": "integer",
                "minimum": 1,
                "maximum": 65_535
            },
            "values/deep.port": {
                "type": "integer",
                "minimum": 1024,
                "maximum": 65_535
            },
            "values/nonempty.label": {
                "type": "string",
                "minLength": 2,
                "maxLength": 32
            }
        },
        "properties": properties
    })
}

fn nested_deep_second(port: i64) -> Value {
    let mut value = json!({ "portSecond": port });
    for level in (0..50).rev() {
        value = json!({ format!("b{level:02}"): value });
    }
    value
}

fn assert_wrapped_root_with_depth_defs(shipped: &Value) -> eyre::Result<()> {
    let root_keys: Vec<&str> = shipped
        .as_object()
        .ok_or_eyre("root object expected")?
        .keys()
        .map(String::as_str)
        .collect();
    sim_assert_eq!(have: root_keys, want: vec!["$ref", "$schema", "definitions"]);
    sim_assert_eq!(have: shipped.get("$ref"), want: Some(&json!("#d-root")));
    let defs = shipped
        .get("definitions")
        .and_then(Value::as_object)
        .ok_or_eyre("expected wrapped root and depth-break definitions")?;
    let depth_defs: serde_json::Map<String, Value> = defs
        .iter()
        .filter(|(key, _)| key.as_str() != "d-root")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let defs_text = serde_json::to_string(&depth_defs)?;
    // `values/deep.port` is used only below depth 48, so its `$id` lives inside a definition.
    assert!(defs_text.contains(r#""minimum":1024"#), "{defs_text}");
    assert!(defs_text.contains(r##""$ref":"#"##), "{defs_text}");
    Ok(())
}

/// Real Helm 4.3.3 checks all four delivery-ladder guarantees end to end:
/// direct jump from oversized pretty JSON to first-use with descriptions,
/// reader-safe edge cases (`properties.$id`, literal data keywords, definition
/// inside definition via depth break), identical verdicts to the readable schema,
/// and deterministic stability under small edits.
#[test]
fn helm_validates_first_use_delivery_ladder_edge_cases_and_stability() -> eyre::Result<()> {
    let case = Case::new()?;
    let readable = oversized_first_use_edge_case_schema();
    let pretty_bytes = serde_json::to_vec_pretty(&readable)?;
    let compact_readable_bytes = serde_json::to_vec(&readable)?;
    assert!(pretty_bytes.len() >= HELM_MAX_CHART_FILE_BYTES);
    assert!(compact_readable_bytes.len() < HELM_MAX_CHART_FILE_BYTES);

    // Direct jump to first-use with descriptions, strictly smaller than compact-readable.
    let first = helm_schema::output::serialize_default_schema_json(&readable)?;
    let second = helm_schema::output::serialize_default_schema_json(&readable)?;
    assert!(first.compacted && first.shared && !first.omitted_descriptions);
    assert!(first.bytes.len() < compact_readable_bytes.len());
    sim_assert_eq!(have: first.bytes, want: second.bytes);

    let shipped: Value = serde_json::from_slice(&first.bytes)?;
    assert_wrapped_root_with_depth_defs(&shipped)?;

    // Adding a new repeated rule keeps existing anchor names identical.
    let mut edited = readable;
    let added = json!({
        "type": "object",
        "properties": { "retries": { "type": "integer", "minimum": 0, "maximum": 10 } }
    });
    for index in 0..10 {
        edited["properties"][format!("zzzAdded_{index:02}")] = added.clone();
    }
    let edited_out = helm_schema::output::serialize_default_schema_json(&edited)?;
    let edited_shipped: Value = serde_json::from_slice(&edited_out.bytes)?;
    for pointer in [
        "/definitions/d-root/properties/$id/$id",
        "/definitions/d-root/properties/$ref/$ref",
        "/definitions/d-root/properties/rootPort/$id",
        "/definitions/d-root/properties/svc_0000/allOf/0/$ref",
    ] {
        assert!(shipped.pointer(pointer).is_some(), "missing {pointer}");
        sim_assert_eq!(
            have: edited_shipped.pointer(pointer),
            want: shipped.pointer(pointer),
            "{pointer}"
        );
    }

    // Real Helm 4.3.3 agrees between the readable schema and the first-use schema.
    let good_doc = json!({
        "$id": "ok",
        "$ref": "ok",
        "labelCopy": "ok",
        "rootPort": 443,
        "literalConst": { "$id": "#a", "$ref": "#a", "type": "boolean" },
        "literalEnum": "ok",
        "deepSecond": nested_deep_second(8080),
        "svc_0000": 80,
        "svc_1999": 8443
    });
    let cases = [
        ("good", good_doc, true, ""),
        ("bad_dollar_id", json!({ "$id": "x" }), false, "/$id"),
        ("bad_dollar_ref", json!({ "$ref": 123 }), false, "/$ref"),
        (
            "bad_label_copy",
            json!({ "labelCopy": "x" }),
            false,
            "/labelCopy",
        ),
        (
            "bad_root_port",
            json!({ "rootPort": 70_000 }),
            false,
            "/rootPort",
        ),
        (
            "bad_deep_def",
            json!({ "deepSecond": nested_deep_second(80) }),
            false,
            "/deepSecond/",
        ),
        ("bad_svc", json!({ "svc_1999": 0 }), false, "/svc_1999"),
    ];

    let installed = case.chart().join("values.schema.json");
    let values_file = case.path("values.json");
    for (name, doc, accepted, expected_path) in &cases {
        std::fs::write(&values_file, serde_json::to_vec(doc)?)?;
        std::fs::write(&installed, &pretty_bytes)?;
        let readable_run = run(case.helm("template").arg("-f").arg(&values_file))?;
        std::fs::write(&installed, &first.bytes)?;
        let first_use_run = run(case.helm("template").arg("-f").arg(&values_file))?;
        let first_use_lint = run(case.helm("lint").arg("-f").arg(&values_file))?;

        sim_assert_eq!(have: readable_run.status.success(), want: *accepted, "readable {name}");
        sim_assert_eq!(have: first_use_run.status.success(), want: *accepted, "first-use template {name}");
        sim_assert_eq!(have: first_use_lint.status.success(), want: *accepted, "first-use lint {name}");
        if !accepted {
            let output = text(&first_use_run.stderr)?;
            assert!(output.contains(expected_path), "{name}: {output}");
        }
    }
    case.assert_clean()
}
