use std::fs;
use std::path::Path;

use color_eyre::eyre::{self, WrapErr as _};
use helm_schema_test_support::helm::invocation::{Cacheability, HelmRunner, TemplateRequest};
use serde_json::Value;
use test_util::scratch::ScratchDir;

#[derive(Debug, Clone, Copy)]
pub struct HelmValidationSample<'a> {
    pub name: &'a str,
    pub values_yaml: Option<&'a str>,
}

pub fn assert_generated_schema_accepts_helm_samples_for_path(
    chart_relative_path: &str,
    schema: &Value,
    samples: &[HelmValidationSample<'_>],
) -> eyre::Result<()> {
    let root = ScratchDir::new("helm_samples")?;
    let runner = HelmRunner::new(root.path(), false)?;
    let staged = runner.staging_dir()?;
    copy_chart_tree(
        &helm_schema_test_support::generate::chart_dir(chart_relative_path),
        &staged,
    )?;
    let bytes = helm_schema::output::serialize_default_schema_json(schema)?.bytes;
    fs::write(staged.join("values.schema.json"), bytes)?;
    // The sample files are also visible through the chart's .Files.
    for sample in samples {
        if let Some(yaml) = sample.values_yaml {
            let name = sanitize_sample_name(sample.name);
            fs::write(staged.join(format!("{name}.values.yaml")), yaml)?;
        }
    }
    let chart = runner.publish_tree(&staged)?;
    let policy = Cacheability::bypass("check every sample".to_string());
    let mut failures = Vec::new();
    for (index, sample) in samples.iter().enumerate() {
        let request = TemplateRequest {
            chart: &chart,
            values: sample.values_yaml.unwrap_or_default().as_bytes(),
            namespace: "default",
            // Helm 4.3.3 takes its default from client-go v0.37.
            kubernetes_version: "1.37.0",
        };
        let case = root.path().join(index.to_string());
        fs::create_dir(&case)?;
        let lint = runner.lint(&request, &case, "lint", &policy)?;
        let render =
            runner.template_with_schema(&request, "test-release", &case, "template", &policy)?;
        for (command, output) in [("lint", lint), ("template", render)] {
            if output.exit_code != 0 {
                failures.push(format!(
                    "helm {command} refused sample '{}' for {chart_relative_path} (exit {})\nstdout:\n{}\nstderr:\n{}",
                    sample.name,
                    output.exit_code,
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                ));
            }
        }
    }
    eyre::ensure!(failures.is_empty(), "{}", failures.join("\n"));
    Ok(())
}

fn copy_chart_tree(from: &Path, to: &Path) -> eyre::Result<()> {
    fs::create_dir_all(to).wrap_err("create chart destination dir")?;
    for entry in fs::read_dir(from).wrap_err("read chart source dir")? {
        let entry = entry.wrap_err("read chart source entry")?;
        let file_type = entry.file_type().wrap_err("read chart source file type")?;
        let source = entry.path();
        let dest = to.join(entry.file_name());
        if file_type.is_dir() {
            copy_chart_tree(&source, &dest)?;
        } else if file_type.is_file() {
            fs::copy(&source, &dest).wrap_err("copy chart file")?;
        }
    }
    Ok(())
}

fn sanitize_sample_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
        } else {
            out.push('-');
        }
    }
    while out.contains("--") {
        out = out.replace("--", "-");
    }
    out.trim_matches('-').to_string()
}
