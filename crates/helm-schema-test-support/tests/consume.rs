//! A produced artifact is evidence only for the build, checkout and complete
//! registry it was produced from.
//!
//! Producing all 203 artifacts takes minutes, so these tests forge a complete
//! manifest: one real, cheap IR artifact, and placeholder files for every other
//! registered entry. The structural checks see a complete corpus; each test then
//! breaks one provenance fact the consumer must check.

use std::path::Path;

use color_eyre::eyre::{self, OptionExt as _, WrapErr as _};
use helm_schema_json_schema_walk::parse_definition_reference;
use helm_schema_test_support::acceptance::screen;
use helm_schema_test_support::consume::consume_from;
use helm_schema_test_support::generate;
use helm_schema_test_support::manifest::{
    self, BuildProvenance, HARNESS_VERSION, LOCK_FILE, MANIFEST_FILE, Manifest, ManifestEntry,
    ProvenanceError,
};
use helm_schema_test_support::registry::{self, ArtifactId, ArtifactTarget, IrId};
use serde_json::{Value, json};
use test_util::prelude::sim_assert_eq;
use test_util::scratch::ScratchDir;

const ID: ArtifactId = ArtifactId::Ir(IrId::NatsService);

/// Writes a complete manifest whose only real artifact is [`ID`].
fn forge(out: &Path) -> eyre::Result<Manifest> {
    let real = generate::produce_entries(&[ID.spec()], out, 1, false)?
        .pop()
        .ok_or_eyre("no entry produced")?;
    let mut artifacts = Vec::new();
    for spec in registry::registry() {
        if spec.id == ID {
            artifacts.push(real.clone());
            continue;
        }
        let entry = ManifestEntry::new(&spec, "0".repeat(64), b"{}");
        std::fs::write(out.join(&entry.file), b"{}").wrap_err("write placeholder")?;
        artifacts.push(entry);
    }
    let manifest = Manifest {
        harness_version: HARNESS_VERSION,
        build: BuildProvenance::compiled(),
        producer_binary_sha256: "forged".to_string(),
        testdata: manifest::testdata_location(),
        artifacts,
    };
    write_manifest(out, &manifest)?;
    Ok(manifest)
}

fn write_manifest(out: &Path, manifest: &Manifest) -> eyre::Result<()> {
    std::fs::write(
        out.join(MANIFEST_FILE),
        serde_json::to_vec_pretty(manifest)?,
    )
    .wrap_err("write manifest")
}

/// Forges a manifest, applies `tamper`, and returns the consumer's typed refusal.
fn refusal(
    tamper: impl FnOnce(&Path, &mut Manifest) -> eyre::Result<()>,
) -> eyre::Result<ProvenanceError> {
    let out = ScratchDir::new("consume")?;
    let mut manifest = forge(out.path())?;
    tamper(out.path(), &mut manifest)?;
    write_manifest(out.path(), &manifest)?;
    match consume_from(Some(out.path()), &ID.spec()) {
        Ok(_) => eyre::bail!("a tampered corpus was accepted"),
        Err(error) => error
            .downcast::<ProvenanceError>()
            .map_err(|error| eyre::eyre!("untyped refusal: {error:?}")),
    }
}

fn entry_mut<'m>(manifest: &'m mut Manifest, key: &str) -> eyre::Result<&'m mut ManifestEntry> {
    manifest
        .artifacts
        .iter_mut()
        .find(|entry| entry.key == key)
        .ok_or_eyre("forged manifest lacks the entry")
}

/// The registry field a consumer names after `tamper` edits [`ID`]'s entry.
fn mismatched_field(tamper: fn(&mut ManifestEntry)) -> eyre::Result<&'static str> {
    let error = refusal(|_, manifest| {
        tamper(entry_mut(manifest, &ID.key())?);
        Ok(())
    })?;
    match error {
        ProvenanceError::EntryMismatch { field, .. } => Ok(field),
        other => eyre::bail!("expected an entry mismatch, got {other}"),
    }
}

#[test]
fn complete_manifest_serves_the_verified_artifact() -> eyre::Result<()> {
    let out = ScratchDir::new("consume")?;
    forge(out.path())?;
    let produced = consume_from(Some(out.path()), &ID.spec())?;
    let local = consume_from(None, &ID.spec())?;
    sim_assert_eq!(have: produced, want: local);
    Ok(())
}

#[test]
fn one_entry_manifest_is_incomplete() -> eyre::Result<()> {
    let error = refusal(|_, manifest| {
        manifest.artifacts.retain(|entry| entry.key == ID.key());
        Ok(())
    })?;
    let ProvenanceError::Incomplete { missing } = error else {
        eyre::bail!("expected an incomplete manifest, got {error}");
    };
    sim_assert_eq!(have: missing.len(), want: 204);
    Ok(())
}

#[test]
fn duplicate_and_unregistered_entries_are_refused() -> eyre::Result<()> {
    let error = refusal(|_, manifest| {
        let first = manifest.artifacts.first().cloned().ok_or_eyre("empty")?;
        manifest.artifacts.push(first);
        Ok(())
    })?;
    let ProvenanceError::Unexpected { keys } = error else {
        eyre::bail!("expected a duplicate refusal, got {error}");
    };
    sim_assert_eq!(have: keys, want: vec!["chart/airflow".to_string()]);

    let error = refusal(|_, manifest| {
        manifest.artifacts.first_mut().ok_or_eyre("empty")?.key = "chart/unregistered".to_string();
        Ok(())
    })?;
    eyre::ensure!(
        matches!(error, ProvenanceError::Unexpected { .. }),
        "expected an unregistered refusal, got {error}"
    );
    Ok(())
}

#[test]
fn entries_must_agree_with_the_registry() -> eyre::Result<()> {
    sim_assert_eq!(
        have: mismatched_field(|entry| entry.kind = "chart".to_string())?,
        want: "kind"
    );
    sim_assert_eq!(have: mismatched_field(|entry| entry.fixture = None)?, want: "fixture");
    sim_assert_eq!(have: mismatched_field(|entry| entry.recipe = Value::Null)?, want: "recipe");
    Ok(())
}

#[test]
fn stale_producer_build_is_refused() -> eyre::Result<()> {
    let error = refusal(|_, manifest| {
        manifest.build.source_sha256 = "0".repeat(64);
        Ok(())
    })?;
    eyre::ensure!(
        matches!(error, ProvenanceError::StaleProducer { .. }),
        "expected a stale producer, got {error}"
    );
    let error = refusal(|_, manifest| {
        manifest.build.profile = "release".to_string();
        Ok(())
    })?;
    eyre::ensure!(
        matches!(error, ProvenanceError::StaleProducer { .. }),
        "expected a stale producer, got {error}"
    );
    Ok(())
}

#[test]
fn harness_version_and_location_are_bound() -> eyre::Result<()> {
    let error = refusal(|_, manifest| {
        manifest.harness_version = HARNESS_VERSION + 1;
        Ok(())
    })?;
    eyre::ensure!(
        matches!(error, ProvenanceError::HarnessVersion { .. }),
        "expected a harness refusal, got {error}"
    );
    let error = refusal(|_, manifest| {
        manifest.testdata = "/elsewhere/testdata".to_string();
        Ok(())
    })?;
    eyre::ensure!(
        matches!(error, ProvenanceError::Location { .. }),
        "expected a location refusal, got {error}"
    );
    Ok(())
}

#[test]
fn changed_inputs_or_bytes_are_refused() -> eyre::Result<()> {
    let error = refusal(|_, manifest| {
        entry_mut(manifest, &ID.key())?.inputs_sha256 = "0".repeat(64);
        Ok(())
    })?;
    eyre::ensure!(
        matches!(error, ProvenanceError::StaleInputs { .. }),
        "expected stale inputs, got {error}"
    );

    // Same size, other content.
    let error = refusal(|out, manifest| {
        let path = out.join(&entry_mut(manifest, &ID.key())?.file);
        let mut bytes = std::fs::read(&path)?;
        *bytes.last_mut().ok_or_eyre("empty artifact")? = b' ';
        std::fs::write(&path, bytes)?;
        Ok(())
    })?;
    eyre::ensure!(
        matches!(error, ProvenanceError::ArtifactBytes { .. }),
        "expected changed bytes, got {error}"
    );

    // Any other registered artifact missing makes the corpus incomplete.
    let error = refusal(|out, manifest| {
        let entry = manifest.artifacts.first().ok_or_eyre("empty")?;
        std::fs::remove_file(out.join(&entry.file))?;
        Ok(())
    })?;
    eyre::ensure!(
        matches!(error, ProvenanceError::ArtifactBytes { .. }),
        "expected a missing artifact, got {error}"
    );
    Ok(())
}

#[test]
fn full_verification_rechecks_every_artifacts_inputs() -> eyre::Result<()> {
    let out = ScratchDir::new("consume")?;
    let manifest = forge(out.path())?;
    let Err(error) = manifest::verify_all(out.path(), &manifest) else {
        eyre::bail!("placeholder artifacts passed full verification");
    };
    eyre::ensure!(
        matches!(error, ProvenanceError::StaleInputs { .. }),
        "expected the first placeholder to fail its inputs, got {error}"
    );
    Ok(())
}

#[test]
fn stale_compiled_producer_refuses_to_produce() -> eyre::Result<()> {
    let out = ScratchDir::new("consume")?;
    let mut stale = BuildProvenance::compiled();
    stale.source_sha256 = "0".repeat(64);
    let Err(error) = generate::produce(out.path(), 1, &stale, false) else {
        eyre::bail!("a stale producer produced");
    };
    eyre::ensure!(
        matches!(
            error.downcast_ref::<ProvenanceError>(),
            Some(ProvenanceError::StaleBuild { .. })
        ),
        "expected a stale build, got {error:?}"
    );
    sim_assert_eq!(have: std::fs::read_dir(out.path())?.count(), want: 0);
    Ok(())
}

#[test]
fn producer_refuses_an_owned_output_directory() -> eyre::Result<()> {
    let out = ScratchDir::new("consume")?;
    std::fs::write(out.path().join(LOCK_FILE), b"")?;
    let Err(error) = generate::produce(out.path(), 1, &BuildProvenance::compiled(), false) else {
        eyre::bail!("the producer ignored another run's lock");
    };
    eyre::ensure!(
        format!("{error:#}").contains("another producer owns"),
        "{error:#}"
    );
    Ok(())
}

#[test]
#[should_panic(expected = "the locally generated artifact differs from its fixture")]
fn local_generation_compares_with_the_committed_fixture() {
    // Register the NATS service IR under the surveyor HPA fixture.
    let mut spec = ID.spec();
    spec.target = ArtifactTarget::Fixture(
        "crates/helm-schema-ir/tests/fixtures/surveyor_hpa.ir.json".to_string(),
    );
    let _ignored = consume_from(None, &spec);
}

#[test]
fn helm_ready_companions_keep_verdicts_and_name_their_source_definitions() -> eyre::Result<()> {
    let out = ScratchDir::new("consume")?;
    let spec = ArtifactId::FinalPolicy(registry::PolicyId::Full).spec();
    let entry = generate::produce_entries(&[spec.clone(), ID.spec()], out.path(), 1, true)?;
    let [schema_entry, ir_entry] = entry.as_slice() else {
        eyre::bail!("two entries expected");
    };
    sim_assert_eq!(have: ir_entry.helm_ready.as_ref(), want: None);
    let helm_ready = schema_entry
        .helm_ready
        .as_ref()
        .ok_or_eyre("schema artifacts get Helm-ready companions")?;
    sim_assert_eq!(
        have: [&helm_ready.schema.file, &helm_ready.defs_map.file],
        want: [
            "internal/helm-schema.final-output.full.helm.schema.json",
            "internal/helm-schema.final-output.full.defs-map.json",
        ]
    );

    let artifact_bytes = std::fs::read(out.path().join(&schema_entry.file))?;
    let artifact: Value = serde_json::from_slice(&artifact_bytes)?;
    let compact_bytes = std::fs::read(out.path().join(&helm_ready.schema.file))?;
    let compact: Value = serde_json::from_slice(&compact_bytes)?;
    let readable_names: std::collections::BTreeMap<String, String> =
        serde_json::from_slice(&std::fs::read(out.path().join(&helm_ready.defs_map.file))?)?;
    // A compact schema already under Helm's limit keeps its readable definition names untouched.
    assert!(compact_bytes.len() < artifact_bytes.len());
    sim_assert_eq!(have: compact, want: artifact.clone());
    sim_assert_eq!(have: readable_names, want: std::collections::BTreeMap::new());

    // Even the shared form exceeds the limit, so the writer keeps its smallest spelling.
    let mut oversized = artifact;
    oversized
        .as_object_mut()
        .ok_or_eyre("schema object expected")?
        .insert(
            "$comment".to_string(),
            Value::String("x".repeat(helm_schema_json_schema_minify::HELM_MAX_CHART_FILE_BYTES)),
        );
    let [shortened_file, map_file] =
        manifest::helm_ready_files(&spec, &serde_json::to_vec(&oversized)?)?
            .ok_or_eyre("oversized schema artifact gets Helm-ready companions")?;
    let shortened: Value = serde_json::from_slice(&shortened_file.bytes)?;
    assert!(shortened_file.bytes == screen::helm_ready(&oversized)?);
    sim_assert_eq!(have: shortened.get("$ref"), want: Some(&json!("#d-root")));
    let shortened_names: std::collections::BTreeMap<String, String> =
        serde_json::from_slice(&map_file.bytes)?;
    let short = shortened
        .pointer("/definitions/d-root/allOf/3/if/$id")
        .and_then(Value::as_str)
        .and_then(|id| id.strip_prefix('#'))
        .ok_or_eyre("the shipped host guard needs a name")?;
    let source = oversized
        .pointer("/allOf/3/if/$ref")
        .and_then(Value::as_str)
        .and_then(parse_definition_reference)
        .ok_or_eyre("the original host guard needs a definition")?;
    sim_assert_eq!(have: shortened_names.get(short), want: Some(&source.name));

    let original = jsonschema::validator_for(&oversized)?;
    let shipped = jsonschema::validator_for(&screen::parse_helm_ready(&shortened_file.bytes)?)?;
    for (version, valid) in [
        (json!("v1.0"), true),
        (json!("1.0"), false),
        (Value::Null, false),
    ] {
        let values = json!({
            "dynamic":{}, "guard":{}, "local":{}, "requiredText":"x", "version":version
        });
        sim_assert_eq!(have: original.is_valid(&values), want: valid);
        sim_assert_eq!(have: shipped.is_valid(&values), want: valid);
    }
    let invalid_host = json!({
        "dynamic":{}, "guard":{}, "local":{}, "requiredText":"x", "version":"v1.0", "host":1
    });
    assert!(!original.is_valid(&invalid_host));
    assert!(!shipped.is_valid(&invalid_host));
    Ok(())
}
