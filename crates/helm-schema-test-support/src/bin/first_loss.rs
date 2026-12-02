//! Ranks typed losses for census documents the candidate schema still accepts.

use std::path::PathBuf;

use helm_schema_test_support::first_loss::{self, JoinError};

const USAGE: &str = "first_loss --dump <producer dump> --census <census.json> --evidence <snapshot> --out <directory>";

fn main() -> Result<(), JoinError> {
    let mut dump = None;
    let mut census = None;
    let mut evidence = None;
    let mut out = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--help" {
            println!("{USAGE}");
            return Ok(());
        }
        let value = args.next().ok_or_else(|| JoinError::Usage(USAGE.into()))?;
        match arg.as_str() {
            "--dump" => dump = Some(PathBuf::from(value)),
            "--census" => census = Some(PathBuf::from(value)),
            "--evidence" => evidence = Some(PathBuf::from(value)),
            "--out" => out = Some(PathBuf::from(value)),
            _ => return Err(JoinError::Usage(USAGE.into())),
        }
    }
    let missing = || JoinError::Usage(USAGE.into());
    let (dump, census, evidence, out) = (
        dump.ok_or_else(missing)?,
        census.ok_or_else(missing)?,
        evidence.ok_or_else(missing)?,
        out.ok_or_else(missing)?,
    );
    let histogram = first_loss::join(&dump, &census, &evidence)?;
    std::fs::create_dir_all(&out).map_err(|source| JoinError::Io {
        path: out.clone(),
        source,
    })?;
    let path = out.join("first-loss.json");
    let mut bytes = serde_json::to_vec_pretty(&histogram).map_err(|source| JoinError::Json {
        path: path.clone(),
        source,
    })?;
    bytes.push(b'\n');
    std::fs::write(&path, bytes).map_err(|source| JoinError::Io { path, source })?;
    let path = out.join("first-loss-documents.json");
    let mut bytes =
        serde_json::to_vec_pretty(&histogram.per_document).map_err(|source| JoinError::Json {
            path: path.clone(),
            source,
        })?;
    bytes.push(b'\n');
    std::fs::write(&path, bytes).map_err(|source| JoinError::Io { path, source })?;
    let path = out.join("first-loss.md");
    std::fs::write(&path, histogram.markdown()).map_err(|source| JoinError::Io { path, source })?;
    println!(
        "documents={} rejected={} unresolved={} without_report={} sites={}",
        histogram.documents,
        histogram.rejected,
        histogram.unresolved,
        histogram.without_report,
        histogram.sites.len()
    );
    Ok(())
}
