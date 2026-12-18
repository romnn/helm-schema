//! Pinned generator output for charts absent from a comparison commit's corpus.

use std::fs;
use std::path::Path;
use std::process::Command;

use color_eyre::eyre::{self, OptionExt as _, WrapErr as _};
use helm_schema_test_support::manifest::InputDigester;
use helm_schema_test_support::registry::{self, ArtifactTarget};
use helm_schema_test_support::source_digest::sha256_hex;
use serde::Deserialize;
use serde_json::Value;
use test_util::prelude::sim_assert_eq;

/// The intake directory, relative to the workspace root.
const INTAKE_DIR: &str = "testdata/acceptance-intake";

/// An intake baseline path that leaves the intake directory once resolved.
#[derive(Debug, thiserror::Error)]
enum IntakePathError {
    #[error("intake baseline {file} resolves outside {INTAKE_DIR}")]
    Escapes { file: String },
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    reference: String,
    fixture: String,
    file: String,
    sha256: String,
    inputs_sha256: String,
    recipe: Value,
    generator_sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Intake {
    version: u32,
    entries: Vec<Entry>,
}

pub(super) fn read_baseline(reference: &str, fixture: &str) -> eyre::Result<Vec<u8>> {
    let object = format!("{reference}:{fixture}");
    let output = Command::new("git").args(["show", &object]).output()?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    // Only a genuinely absent path may use intake data; invalid refs and Git failures remain errors.
    let tree = Command::new("git")
        .args(["ls-tree", "--name-only", reference, "--", fixture])
        .output()?;
    // Tests expect this error, so it stays a returned error.
    // ast-grep-ignore: no-eyre-ensure-in-test-files
    eyre::ensure!(
        tree.status.success() && tree.stdout.is_empty(),
        "cannot read baseline {object}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let commit = Command::new("git")
        .args(["rev-parse", "--verify", &format!("{reference}^{{commit}}")])
        .output()?;
    // Tests expect this error, so it stays a returned error.
    // ast-grep-ignore: no-eyre-ensure-in-test-files
    eyre::ensure!(
        commit.status.success(),
        "invalid baseline commit {reference}"
    );
    let commit = std::str::from_utf8(&commit.stdout)?.trim();
    let root = test_util::workspace_root();
    let intake = load(&root.join(INTAKE_DIR).join("manifest.json"))?;
    let entry = select(&intake.entries, commit, fixture)?;
    read_entry(entry, &root)
}

fn load(path: &Path) -> eyre::Result<Intake> {
    let intake: Intake = serde_json::from_slice(
        &fs::read(path).wrap_err_with(|| format!("read intake baselines {}", path.display()))?,
    )?;
    sim_assert_eq!(
        have: intake.version,
        want: 1,
        "unsupported intake baseline version {}",
        intake.version
    );
    Ok(intake)
}

fn select<'a>(entries: &'a [Entry], reference: &str, fixture: &str) -> eyre::Result<&'a Entry> {
    let mut matches = entries
        .iter()
        .filter(|entry| entry.reference == reference && entry.fixture == fixture);
    let entry = matches
        .next()
        .ok_or_else(|| eyre::eyre!("no pinned intake baseline for {reference}:{fixture}"))?;
    // Tests expect this error, so it stays a returned error.
    // ast-grep-ignore: no-eyre-ensure-in-test-files
    eyre::ensure!(
        matches.next().is_none(),
        "duplicate intake baseline for {reference}:{fixture}"
    );
    Ok(entry)
}

fn read_entry(entry: &Entry, root: &Path) -> eyre::Result<Vec<u8>> {
    let Entry {
        reference,
        fixture,
        file,
        sha256,
        inputs_sha256,
        recipe,
        generator_sha256,
    } = entry;
    // Tests expect this error, so it stays a returned error.
    // ast-grep-ignore: no-eyre-ensure-in-test-files
    eyre::ensure!(
        reference.len() == 40 && reference.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "intake baseline must name a full commit"
    );
    // Tests expect this error, so it stays a returned error.
    // ast-grep-ignore: no-eyre-ensure-in-test-files
    eyre::ensure!(
        generator_sha256.len() == 64
            && generator_sha256
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit()),
        "intake baseline must pin the generator binary"
    );
    // Tests expect this error, so it stays a returned error.
    // ast-grep-ignore: no-eyre-ensure-in-test-files
    eyre::ensure!(
        registry::is_safe_relative_path(file)
            && file
                .strip_prefix(INTAKE_DIR)
                .is_some_and(|rest| rest.starts_with('/')),
        "unsafe intake baseline path {file}"
    );
    let spec = registry::registry()
        .into_iter()
        .find(|spec| spec.target == ArtifactTarget::Fixture(fixture.clone()))
        .ok_or_eyre("intake baseline fixture is not registered")?;
    // Tests expect this error, so it stays a returned error.
    // ast-grep-ignore: no-eyre-ensure-in-test-files
    eyre::ensure!(
        spec.recipe.describe() == *recipe,
        "stale intake baseline recipe for {fixture}"
    );
    let inputs = InputDigester::new(root.join("testdata")).digest(&spec.recipe)?;
    // Tests expect this error, so it stays a returned error.
    // ast-grep-ignore: no-eyre-ensure-in-test-files
    eyre::ensure!(
        inputs == *inputs_sha256,
        "stale intake baseline inputs for {fixture}"
    );
    let bytes = read_contained(root, file)?;
    // Tests expect this error, so it stays a returned error.
    // ast-grep-ignore: no-eyre-ensure-in-test-files
    eyre::ensure!(
        sha256_hex(&bytes) == *sha256,
        "intake baseline bytes changed for {fixture}"
    );
    Ok(bytes)
}

/// Reads `file` only when its resolved path stays inside the clone's own
/// intake directory, whatever symlinks the lexical path passes through.
fn read_contained(root: &Path, file: &str) -> eyre::Result<Vec<u8>> {
    let canonical = |path: &Path| {
        path.canonicalize()
            .wrap_err_with(|| format!("resolve {}", path.display()))
    };
    let root = canonical(root)?;
    let intake = canonical(&root.join(INTAKE_DIR))?;
    let resolved = canonical(&root.join(file))?;
    if intake != root.join(INTAKE_DIR) || resolved == intake || !resolved.starts_with(&intake) {
        return Err(IntakePathError::Escapes {
            file: file.to_owned(),
        }
        .into());
    }
    fs::read(&resolved).wrap_err_with(|| format!("read intake baseline {file}"))
}

#[cfg(test)]
mod tests;
