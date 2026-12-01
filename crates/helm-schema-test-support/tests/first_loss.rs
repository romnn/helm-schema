//! The first-loss join ranks a document's losses by tier, then by first occurrence.

use std::collections::BTreeMap;
use std::path::Path;

use color_eyre::eyre::{self, OptionExt as _};
use helm_schema_core::{Segment, ValuesPath};
use helm_schema_test_support::first_loss::{self, ChartLosses, ReportedLoss, Tier};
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

#[test]
fn the_join_counts_unresolved_documents_and_charts_without_reports() -> eyre::Result<()> {
    let scratch = test_util::scratch::ScratchDir::new("first-loss-join")?;
    let dump = scratch.path().join("dump");
    write(
        &dump.join("internal/helm-schema.cli.chart-corpus.demo.losses.json"),
        &json!({
            "chart": "chart/demo",
            "events": 1,
            "sites": [],
            "paths": {"a": [{"site": "ComputedKey", "reason": "Unmodeled", "first": 0, "at": "x.rs:1", "count": 1}]},
        }),
    )?;
    let census = scratch.path().join("census.json");
    write(
        &census,
        &json!({"documents": [
            {"chart": "demo", "document_sha256": "aa", "values_path": "a.b"},
            {"chart": "demo", "document_sha256": "bb", "values_path": "z"},
            {"chart": "missing", "document_sha256": "cc", "values_path": "a"},
        ]}),
    )?;
    let histogram = first_loss::join(&dump, &census)?;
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
