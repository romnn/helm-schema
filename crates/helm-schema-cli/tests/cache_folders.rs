//! A cache folder is a folder the user names, so it may hold anything.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use color_eyre::eyre::{self, WrapErr as _};
use helm_schema_k8s::{CACHE_LAYOUT_VERSION, LAYOUT_MARKER_FILENAME};
use indoc::indoc;
use test_util::prelude::sim_assert_eq;
use test_util::scratch::ScratchDir;

const CHART_YAML: &str = indoc! {"
    apiVersion: v2
    name: app
    version: 0.1.0
"};

/// One resource for each cache: a built-in kind and a custom one.
const TEMPLATE: &str = indoc! {"
    apiVersion: v1
    kind: Service
    metadata:
      name: {{ .Values.name }}
    ---
    apiVersion: monitoring.coreos.com/v1
    kind: ServiceMonitor
    metadata:
      name: {{ .Values.name }}
"};

fn write(path: &Path, contents: &str) -> eyre::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, contents).wrap_err_with(|| format!("write {}", path.display()))
}

/// Every file under `dir` with its bytes.
fn files(dir: &Path) -> eyre::Result<BTreeMap<PathBuf, Vec<u8>>> {
    let mut found = BTreeMap::new();
    for entry in fs::read_dir(dir).wrap_err_with(|| format!("read {}", dir.display()))? {
        let path = entry?.path();
        if path.is_dir() {
            found.extend(files(&path)?);
        } else {
            let bytes = fs::read(&path)?;
            found.insert(path, bytes);
        }
    }
    Ok(found)
}

/// A project folder whose folder names look like a Kubernetes version and an API group.
fn project(dir: &Path) -> eyre::Result<PathBuf> {
    write(&dir.join(".git/HEAD"), "ref: refs/heads/main\n")?;
    write(&dir.join("notes.txt"), "mine\n")?;
    write(&dir.join("v1.2/notes.txt"), "mine too\n")?;
    Ok(dir.to_path_buf())
}

#[test]
fn a_cache_folder_keeps_every_file_it_did_not_write() -> eyre::Result<()> {
    let scratch = ScratchDir::new("cache-folders")?;
    let chart = scratch.path().join("chart");
    write(&chart.join("Chart.yaml"), CHART_YAML)?;
    write(&chart.join("values.yaml"), "name: app\n")?;
    write(&chart.join("templates/all.yaml"), TEMPLATE)?;

    for way in ["flag", "environment"] {
        let kubernetes = project(&scratch.path().join(way).join("kubernetes"))?;
        let custom = project(&scratch.path().join(way).join("custom"))?;
        let mut expected = files(&scratch.path().join(way))?;
        for root in [&kubernetes, &custom] {
            expected.insert(
                root.join(LAYOUT_MARKER_FILENAME),
                format!("{CACHE_LAYOUT_VERSION}\n").into_bytes(),
            );
        }

        let mut command = Command::new(env!("CARGO_BIN_EXE_helm-schema"));
        command.arg(&chart).args(["--no-config", "--offline"]);
        if way == "flag" {
            command
                .arg("--k8s-schema-cache-dir")
                .arg(&kubernetes)
                .arg("--crd-catalog-cache-dir")
                .arg(&custom);
        } else {
            command
                .env("HELM_SCHEMA_K8S_SCHEMA_CACHE", &kubernetes)
                .env("HELM_SCHEMA_CRD_SCHEMA_CACHE", &custom);
        }
        let output = command.output().wrap_err("run helm-schema")?;
        eyre::ensure!(
            output.status.success(),
            "helm-schema failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        sim_assert_eq!(have: files(&scratch.path().join(way))?, want: expected, "{way}");
    }
    Ok(())
}
