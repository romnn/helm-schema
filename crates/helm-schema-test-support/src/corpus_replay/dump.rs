use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path};

use super::{ReplayError, read};
use crate::manifest::{self, CompanionFile, Manifest, ManifestEntry};

pub(super) struct VerifiedDump {
    pub(super) manifest: Manifest,
    pub(super) manifest_sha256: String,
    pub(super) skipped_keys: BTreeSet<String>,
}

/// Rechecks immutable historical dumps without requiring their source build to
/// equal this replay tool's build. Recipe inputs, registry membership, artifact
/// bytes and Helm-ready derivations remain checked; recorded build provenance
/// stays bound by the manifest digest in the output.
/// Partial mode checks every present artifact and reports the missing registry keys.
pub(super) fn verify(directory: &Path, allow_partial: bool) -> Result<VerifiedDump, ReplayError> {
    if directory.join(manifest::LOCK_FILE).exists() {
        return Err(ReplayError::Input(format!(
            "producer still owns {}",
            directory.display()
        )));
    }
    let path = directory.join(manifest::MANIFEST_FILE);
    let bytes = read(&path)?;
    let manifest: Manifest =
        serde_json::from_slice(&bytes).map_err(|source| ReplayError::Json { path, source })?;
    let manifest_sha256 = crate::source_digest::sha256_hex(&bytes);
    if manifest.harness_version != manifest::HARNESS_VERSION {
        return Err(ReplayError::Input(
            "unsupported producer manifest version".into(),
        ));
    }
    let specs = crate::registry::registry();
    let entries: BTreeMap<_, _> = manifest
        .artifacts
        .iter()
        .map(|entry| (entry.key.as_str(), entry))
        .collect();
    if entries.len() != manifest.artifacts.len() || (!allow_partial && entries.len() != specs.len())
    {
        return Err(ReplayError::Input(
            "incomplete or duplicate producer registry".into(),
        ));
    }
    let registered = specs
        .iter()
        .map(|spec| spec.id.key())
        .collect::<BTreeSet<_>>();
    if let Some(key) = entries.keys().find(|key| !registered.contains(**key)) {
        return Err(ReplayError::Input(format!(
            "unregistered producer artifact {key}"
        )));
    }
    let mut skipped_keys = BTreeSet::new();
    let mut inputs = manifest::InputDigester::new(test_util::workspace_testdata());
    let mut listed = BTreeSet::from([manifest::MANIFEST_FILE.to_owned()]);
    for spec in specs {
        let key = spec.id.key();
        let Some(entry) = entries.get(key.as_str()) else {
            skipped_keys.insert(key);
            continue;
        };
        safe_path(&entry.file)?;
        listed.insert(entry.file.clone());
        let bytes = read(&directory.join(&entry.file))?;
        if entry.mismatch(&spec).is_some()
            || inputs.digest(&spec.recipe)? != entry.inputs_sha256
            || !entry.matches_bytes(&bytes)
        {
            return Err(ReplayError::Input(format!(
                "producer recipe, inputs or bytes differ for {key}"
            )));
        }
        entry.verify_companions(directory, &spec, &bytes, &mut listed)?;
    }
    verify_listed_files(directory, &listed)?;
    Ok(VerifiedDump {
        manifest,
        manifest_sha256,
        skipped_keys,
    })
}

fn verify_listed_files(directory: &Path, listed: &BTreeSet<String>) -> Result<(), ReplayError> {
    let mut files = Vec::new();
    crate::source_digest::collect_files(directory, &mut files, &|_| true).map_err(|source| {
        ReplayError::Io {
            path: directory.into(),
            source,
        }
    })?;
    for path in files {
        let relative = path
            .strip_prefix(directory)
            .map_err(|err| ReplayError::Input(err.to_string()))?
            .to_string_lossy()
            .replace('\\', "/");
        if !listed.contains(&relative) {
            return Err(ReplayError::Input(format!(
                "unregistered producer file {relative}"
            )));
        }
    }
    Ok(())
}

fn safe_path(path: &str) -> Result<(), ReplayError> {
    if Path::new(path)
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
        && !path.is_empty()
    {
        Ok(())
    } else {
        Err(ReplayError::Input(format!("unsafe producer path {path}")))
    }
}

/// Verifies the exact artifact read by a worker, even if another process races the initial check.
pub(super) fn artifact(directory: &Path, entry: &ManifestEntry) -> Result<Vec<u8>, ReplayError> {
    safe_path(&entry.file)?;
    let path = directory.join(&entry.file);
    let bytes = read(&path)?;
    if !entry.matches_bytes(&bytes) {
        return Err(manifest::ProvenanceError::ArtifactBytes { path }.into());
    }
    Ok(bytes)
}

pub(super) fn companion(directory: &Path, file: &CompanionFile) -> Result<Vec<u8>, ReplayError> {
    safe_path(&file.file)?;
    let path = directory.join(&file.file);
    let bytes = read(&path)?;
    if *file != CompanionFile::new(file.file.clone(), &bytes) {
        return Err(manifest::ProvenanceError::ArtifactBytes { path }.into());
    }
    Ok(bytes)
}

pub(super) fn unchanged(directory: &Path, digest: &str) -> Result<(), ReplayError> {
    if directory.join(manifest::LOCK_FILE).exists()
        || crate::source_digest::sha256_hex(&read(&directory.join(manifest::MANIFEST_FILE))?)
            != digest
    {
        return Err(ReplayError::Input(format!(
            "producer changed during replay: {}",
            directory.display()
        )));
    }
    Ok(())
}
