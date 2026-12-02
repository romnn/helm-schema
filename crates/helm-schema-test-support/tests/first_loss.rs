//! The first-loss join ranks a document's losses by tier, then by first occurrence.

use std::collections::BTreeMap;
use std::path::Path;

use color_eyre::eyre::{self, OptionExt as _};
use helm_schema_core::{Segment, ValuesPath};
use helm_schema_test_support::first_loss::{self, ChartLosses, ReportedLoss, Tier};
use helm_schema_test_support::{manifest, registry, source_digest};
use serde_json::json;
use test_util::prelude::sim_assert_eq;

fn loss(site: &str, first: u64) -> ReportedLoss {
    ReportedLoss {
        site: site.to_owned(),
        reason: "Unmodeled".to_owned(),
        first,
        at: "x.rs:1".to_owned(),
        count: 1,
    }
}

fn segments(path: &str) -> Vec<Segment> {
    ValuesPath::parse(path).segments().cloned().collect()
}

fn losses() -> ChartLosses {
    ChartLosses::new(BTreeMap::from([
        (String::new(), vec![loss("OpaqueTpl", 0)]),
        ("a".to_owned(), vec![loss("LayoutOverflow", 5)]),
        ("a.b".to_owned(), vec![loss("FlatInfluence(Printf)", 9)]),
        ("a.b.c".to_owned(), vec![loss("ComposedText", 1)]),
        ("list.*.name".to_owned(), vec![loss("ComputedKey", 7)]),
    ]))
}

#[test]
fn covering_losses_rank_before_descendants_and_the_root() -> eyre::Result<()> {
    let losses = losses();
    let (tier, first) = losses
        .first_loss(&segments("a.b"))
        .ok_or_eyre("a.b has losses")?;
    sim_assert_eq!(have: (tier, first.site.as_str()), want: (Tier::Covering, "LayoutOverflow"));
    let (tier, first) = losses
        .first_loss(&segments("a.x"))
        .ok_or_eyre("a.x is covered by a")?;
    sim_assert_eq!(have: (tier, first.site.as_str()), want: (Tier::Covering, "LayoutOverflow"));
    let (tier, first) = losses
        .first_loss(&segments("other"))
        .ok_or_eyre("the root covers every path")?;
    sim_assert_eq!(have: (tier, first.site.as_str()), want: (Tier::Root, "OpaqueTpl"));
    Ok(())
}

#[test]
fn a_member_segment_matches_a_sequence_index() -> eyre::Result<()> {
    let losses = losses();
    let (tier, first) = losses
        .first_loss(&segments("list.0.name"))
        .ok_or_eyre("list.*.name covers list.0.name")?;
    sim_assert_eq!(have: (tier, first.site.as_str()), want: (Tier::Covering, "ComputedKey"));
    let (tier, first) = losses
        .first_loss(&segments("list"))
        .ok_or_eyre("list has a descendant loss")?;
    sim_assert_eq!(have: (tier, first.site.as_str()), want: (Tier::Descendant, "ComputedKey"));
    Ok(())
}

#[test]
fn exposures_list_every_site_in_any_tier() {
    let sites = losses()
        .exposures(&segments("a.b"))
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    sim_assert_eq!(
        have: sites,
        want: vec![
            "ComposedText".to_owned(),
            "FlatInfluence(Printf)".to_owned(),
            "LayoutOverflow".to_owned(),
            "OpaqueTpl".to_owned(),
        ]
    );
}

fn write(path: &Path, value: &serde_json::Value) -> eyre::Result<()> {
    std::fs::create_dir_all(path.parent().ok_or_eyre("no parent")?)?;
    std::fs::write(path, serde_json::to_vec(value)?)?;
    Ok(())
}

fn write_dump(dump: &Path, charts: &[&str], schema: &serde_json::Value) -> eyre::Result<()> {
    let specs = registry::registry();
    let bytes = serde_json::to_vec(schema)?;
    let mut artifacts = Vec::new();
    for chart in charts {
        let key = format!("chart/{chart}");
        let spec = specs
            .iter()
            .find(|spec| spec.id.key() == key)
            .ok_or_eyre("chart fixture missing")?;
        let mut entry = manifest::ManifestEntry::new(spec, String::new(), &bytes);
        std::fs::write(dump.join(&entry.file), &bytes)?;
        let [schema, defs_map] =
            manifest::helm_ready_files(spec, &bytes)?.ok_or_eyre("chart companions missing")?;
        for file in [&schema, &defs_map] {
            std::fs::write(dump.join(&file.file), &file.bytes)?;
        }
        entry.helm_ready = Some(manifest::HelmReadyFiles {
            schema: manifest::CompanionFile::new(schema.file, &schema.bytes),
            defs_map: manifest::CompanionFile::new(defs_map.file, &defs_map.bytes),
        });
        if let Some(file) = manifest::losses_file(spec)
            && dump.join(&file).is_file()
        {
            let bytes = std::fs::read(dump.join(&file))?;
            entry.losses = Some(manifest::CompanionFile::new(file, &bytes));
        }
        artifacts.push(entry);
    }
    let manifest = manifest::Manifest {
        harness_version: manifest::HARNESS_VERSION,
        build: manifest::BuildProvenance::compiled(),
        producer_binary_sha256: String::new(),
        testdata: String::new(),
        artifacts,
    };
    std::fs::write(
        dump.join(manifest::MANIFEST_FILE),
        serde_json::to_vec(&manifest)?,
    )?;
    Ok(())
}

#[test]
fn the_join_counts_unresolved_documents_and_charts_without_reports() -> eyre::Result<()> {
    let scratch = test_util::scratch::ScratchDir::new("first-loss-join")?;
    let dump = scratch.path().join("dump");
    write(
        &dump.join("internal/helm-schema.cli.chart-corpus.mailhog.losses.json"),
        &json!({
            "chart": "chart/mailhog",
            "events": 1,
            "sites": [],
            "paths": {"a": [{"site": "ComputedKey", "reason": "Unmodeled", "first": 0, "at": "x.rs:1", "count": 1}]},
        }),
    )?;
    write_dump(&dump, &["mailhog", "dex"], &json!(true))?;
    write(&scratch.path().join("coalesced.json"), &json!({}))?;
    let census = scratch.path().join("census.json");
    write(
        &census,
        &json!({"documents": [
            {"chart": "mailhog", "document_sha256": "aa", "values_path": "a.b", "document_path": "coalesced.json"},
            {"chart": "mailhog", "document_sha256": "bb", "values_path": "z", "document_path": "coalesced.json"},
            {"chart": "dex", "document_sha256": "cc", "values_path": "a", "document_path": "coalesced.json"},
        ]}),
    )?;
    let histogram = first_loss::join(&dump, &census, scratch.path())?;
    sim_assert_eq!(
        have: (histogram.documents, histogram.unresolved, histogram.without_report),
        want: (3, 2, 1)
    );
    sim_assert_eq!(
        have: histogram
            .sites
            .iter()
            .map(|row| (row.site.as_str(), row.documents))
            .collect::<Vec<_>>(),
        want: vec![("ComputedKey [Unmodeled]", 1)]
    );
    Ok(())
}

#[test]
fn the_join_ranks_exact_sets_of_one_or_two_sites_among_accepted_documents() -> eyre::Result<()> {
    let scratch = test_util::scratch::ScratchDir::new("sole-loss-join")?;
    let dump = scratch.path().join("dump");
    let repeated_site = ReportedLoss {
        reason: "Bound(KeySlots)".to_owned(),
        count: 2,
        ..loss("ComputedKey", 1)
    };
    write(
        &dump.join("internal/helm-schema.cli.chart-corpus.mailhog.losses.json"),
        &json!({
            "paths": {
                "": [loss("ComputedKey", 0)],
                "single": [repeated_site],
                "pair.covered": [loss("LayoutOverflow", 3)],
                "triple": [loss("LayoutOverflow", 4), loss("OpaqueTpl", 5)]
            }
        }),
    )?;
    write_dump(
        &dump,
        &["mailhog"],
        &json!({"properties": {"ok": {"const": true}}}),
    )?;
    write(&scratch.path().join("coalesced.json"), &json!({"ok": true}))?;
    let rejected = json!({"ok": false});
    let digest = source_digest::sha256_hex(&serde_json::to_vec(&rejected)?);
    write(
        &scratch.path().join("schema-verdicts.json"),
        &json!({"document": rejected}),
    )?;
    let census = scratch.path().join("census.json");
    write(
        &census,
        &json!({"documents": [
            {"chart": "mailhog", "document_sha256": "aa", "values_path": "single", "document_path": "coalesced.json"},
            {"chart": "mailhog", "document_sha256": "bb", "values_path": "pair.covered", "document_path": "coalesced.json"},
            {"chart": "mailhog", "document_sha256": "cc", "values_path": "pair", "document_path": "coalesced.json"},
            {"chart": "mailhog", "document_sha256": "dd", "values_path": "triple", "document_path": "coalesced.json"},
            {"chart": "mailhog", "document_sha256": "ee", "values_path": "single", "document_path": "schema-verdicts.json",
                "document_field": "document", "replay_sha256": digest}
        ]}),
    )?;
    let histogram = first_loss::join(&dump, &census, scratch.path())?;
    let report = serde_json::to_value(&histogram)?;
    sim_assert_eq!(have: (histogram.documents, histogram.rejected), want: (4, 1));
    sim_assert_eq!(have: report["rejected_charts"], want: json!([["mailhog", 1]]));
    sim_assert_eq!(
        have: report["rejected_sites"],
        want: json!([["ComputedKey [Bound(KeySlots)]", 1]])
    );
    assert!(
        histogram
            .per_document
            .iter()
            .all(|row| row.document_sha256 != "ee")
    );
    sim_assert_eq!(have: report["sole_loss"], want: json!([["ComputedKey", 1]]));
    sim_assert_eq!(
        have: report["pairs"],
        want: json!([[["ComputedKey", "LayoutOverflow"], 2]])
    );
    let markdown = histogram.markdown();
    assert!(markdown.contains("| ComputedKey | 1 |\n"));
    assert!(markdown.contains("| ComputedKey | LayoutOverflow | 2 |\n"));
    Ok(())
}
