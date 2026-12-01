//! Ranks open false-acceptance documents by the first typed loss that reached their values path.
//!
//! The producer writes one loss report per whole-chart artifact
//! (`internal/<artifact>.losses.json`, see [`crate::manifest::losses_file`]). Each lists, per
//! values path, the distinct losses that reached it with the ordinal of their first event. A
//! document matches the losses recorded on its own path, on an ancestor (the loss covered the
//! whole region) or on a descendant (the loss covered part of it); a `*` segment matches any one
//! segment. Its first loss is the earliest match in the first non-empty tier of: the path or a
//! strict ancestor other than the root, a descendant, the root.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use helm_schema_core::{Segment, ValuesPath};
use serde::{Deserialize, Serialize};

/// Why the join could not run.
#[derive(Debug, thiserror::Error)]
pub enum JoinError {
    /// A file could not be read or written.
    #[error("{path}: {source}")]
    Io {
        /// The path.
        path: PathBuf,
        /// The underlying error.
        source: std::io::Error,
    },
    /// A file is not the expected JSON.
    #[error("{path}: {source}")]
    Json {
        /// The path.
        path: PathBuf,
        /// The underlying error.
        source: serde_json::Error,
    },
    /// The command line is incomplete.
    #[error("{0}")]
    Usage(String),
}

/// The census fields the join reads.
#[derive(Debug, Deserialize)]
struct Census {
    documents: Vec<CensusDocument>,
}

/// One open false-acceptance document.
#[derive(Clone, Debug, Deserialize)]
pub struct CensusDocument {
    /// The corpus chart directory.
    pub chart: String,
    /// The document's identity.
    pub document_sha256: String,
    /// The values path its probe changed; absent for a whole-document probe.
    pub values_path: Option<String>,
}

/// One chart's loss report as the producer writes it.
#[derive(Debug, Deserialize)]
struct LossReport {
    paths: BTreeMap<String, Vec<ReportedLoss>>,
}

/// One distinct loss that reached a values path.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct ReportedLoss {
    /// The loss site.
    pub site: String,
    /// The loss reason.
    pub reason: String,
    /// The ordinal of its first event on the path.
    pub first: u64,
    /// The source line of that event.
    pub at: String,
    /// Its events on the path.
    pub count: u64,
}

/// How a loss path relates to a document's values path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub enum Tier {
    /// The path itself or a strict ancestor other than the root.
    Covering,
    /// A strict descendant.
    Descendant,
    /// The values root.
    Root,
}

/// A chart's losses, indexed for matching.
#[derive(Debug, Default)]
pub struct ChartLosses {
    paths: Vec<(Vec<Segment>, Vec<ReportedLoss>)>,
}

impl ChartLosses {
    /// Indexes the report's encoded paths.
    #[must_use]
    pub fn new(report: BTreeMap<String, Vec<ReportedLoss>>) -> ChartLosses {
        ChartLosses {
            paths: report
                .into_iter()
                .map(|(path, losses)| {
                    (
                        ValuesPath::parse(&path).segments().cloned().collect(),
                        losses,
                    )
                })
                .collect(),
        }
    }

    /// The earliest loss in the first tier that matches `path`, or `None` when none does.
    #[must_use]
    pub fn first_loss(&self, path: &[Segment]) -> Option<(Tier, &ReportedLoss)> {
        let mut best: Option<(Tier, &ReportedLoss)> = None;
        for (loss_path, losses) in &self.paths {
            let Some(tier) = relate(loss_path, path) else {
                continue;
            };
            for loss in losses {
                let better = best.is_none_or(|(known_tier, known)| {
                    (tier, loss.first) < (known_tier, known.first)
                });
                if better {
                    best = Some((tier, loss));
                }
            }
        }
        best
    }

    /// Every distinct site that reached `path` in any tier.
    #[must_use]
    pub fn exposures(&self, path: &[Segment]) -> BTreeSet<&str> {
        self.paths
            .iter()
            .filter(|(loss_path, _)| relate(loss_path, path).is_some())
            .flat_map(|(_, losses)| losses.iter().map(|loss| loss.site.as_str()))
            .collect()
    }
}

/// How `loss` relates to `document`, or `None` when they are disjoint.
fn relate(loss: &[Segment], document: &[Segment]) -> Option<Tier> {
    let shared = loss.len().min(document.len());
    let same = loss
        .iter()
        .zip(document)
        .take(shared)
        .all(|(loss, document)| matches_segment(loss, document));
    if !same {
        return None;
    }
    if loss.is_empty() {
        Some(Tier::Root)
    } else if loss.len() <= document.len() {
        Some(Tier::Covering)
    } else {
        Some(Tier::Descendant)
    }
}

/// A loss's `*` segment stands for any member; a document's numeric segment is a sequence index.
fn matches_segment(loss: &Segment, document: &Segment) -> bool {
    match (loss, document) {
        (Segment::EachMember, Segment::Literal(_) | Segment::EachMember) => true,
        (Segment::Literal(loss), Segment::Literal(document)) => loss == document,
        (Segment::Literal(_), Segment::EachMember) => false,
    }
}

/// The ranked first-loss histogram over a census.
#[derive(Debug, Default, Serialize)]
pub struct Histogram {
    /// Documents joined.
    pub documents: usize,
    /// Documents of charts without a loss report.
    pub without_report: usize,
    /// Documents no loss reached.
    pub unresolved: usize,
    /// Per first-loss site, ranked by documents.
    pub sites: Vec<SiteRow>,
    /// Per site, the documents it reached in any tier.
    pub exposure: Vec<(String, usize)>,
    /// Unresolved documents per chart.
    pub unresolved_charts: Vec<(String, usize)>,
    /// Each document's first loss, in census order per chart; written to its own file.
    #[serde(skip)]
    pub per_document: Vec<DocumentLoss>,
}

/// One document's first loss, `None` when no loss reached it.
#[derive(Clone, Debug, Serialize)]
pub struct DocumentLoss {
    /// The chart.
    pub chart: String,
    /// The document identity.
    pub document_sha256: String,
    /// The document's values path.
    pub values_path: Option<String>,
    /// `site [reason]` of its first loss.
    pub first_loss: Option<String>,
    /// The tier of that loss's path.
    pub tier: Option<Tier>,
    /// The source line of its first event.
    pub at: Option<String>,
}

/// One first-loss site.
#[derive(Debug, Default, Serialize)]
pub struct SiteRow {
    /// `site [reason]`.
    pub site: String,
    /// Documents whose first loss this is.
    pub documents: usize,
    /// Of those, documents per tier.
    pub tiers: BTreeMap<String, usize>,
    /// Charts with the most such documents.
    pub charts: Vec<(String, usize)>,
    /// Two documents, from different charts where possible.
    pub witnesses: Vec<Witness>,
}

/// A document whose first loss is a site.
#[derive(Clone, Debug, Serialize)]
pub struct Witness {
    /// The chart.
    pub chart: String,
    /// The document identity.
    pub document_sha256: String,
    /// The document's values path.
    pub values_path: String,
    /// The loss path's tier.
    pub tier: Tier,
    /// The first recording source line.
    pub at: String,
}

/// Joins the census at `census` with the loss reports in `dump`.
///
/// # Errors
///
/// Returns an error when the census or a report cannot be read.
pub fn join(dump: &Path, census: &Path) -> Result<Histogram, JoinError> {
    let census: Census = read_json(census)?;
    let mut by_chart = BTreeMap::<String, Vec<CensusDocument>>::new();
    for document in census.documents {
        by_chart
            .entry(document.chart.clone())
            .or_default()
            .push(document);
    }
    let mut histogram = Histogram::default();
    let mut rows = BTreeMap::<String, SiteRow>::new();
    let mut charts = BTreeMap::<String, BTreeMap<String, usize>>::new();
    let mut exposure = BTreeMap::<String, usize>::new();
    let mut unresolved_charts = BTreeMap::<String, usize>::new();
    for (chart, documents) in by_chart {
        histogram.documents += documents.len();
        let report = dump
            .join(crate::manifest::INTERNAL_DIR)
            .join(format!("helm-schema.cli.chart-corpus.{chart}.losses.json"));
        if !report.is_file() {
            histogram.without_report += documents.len();
            histogram.unresolved += documents.len();
            *unresolved_charts.entry(chart.clone()).or_default() += documents.len();
            histogram.per_document.extend(
                documents
                    .iter()
                    .map(|document| DocumentLoss::new(document, None)),
            );
            continue;
        }
        let report: LossReport = read_json(&report)?;
        let losses = ChartLosses::new(report.paths);
        for document in documents {
            let path: Vec<Segment> = document
                .values_path
                .as_deref()
                .map(|path| ValuesPath::parse(path).segments().cloned().collect())
                .unwrap_or_default();
            for site in losses.exposures(&path) {
                *exposure.entry(site.to_owned()).or_default() += 1;
            }
            let Some((tier, loss)) = losses.first_loss(&path) else {
                histogram.unresolved += 1;
                *unresolved_charts.entry(chart.clone()).or_default() += 1;
                histogram
                    .per_document
                    .push(DocumentLoss::new(&document, None));
                continue;
            };
            let key = format!("{} [{}]", loss.site, loss.reason);
            histogram
                .per_document
                .push(DocumentLoss::new(&document, Some((tier, loss))));
            let row = rows.entry(key.clone()).or_default();
            row.documents += 1;
            *row.tiers.entry(format!("{tier:?}")).or_default() += 1;
            *charts
                .entry(key)
                .or_default()
                .entry(chart.clone())
                .or_default() += 1;
            let witnessed = row.witnesses.iter().any(|known| known.chart == chart);
            if row.witnesses.len() < 2 && !witnessed {
                row.witnesses.push(Witness {
                    chart: chart.clone(),
                    document_sha256: document.document_sha256.clone(),
                    values_path: document.values_path.clone().unwrap_or_default(),
                    tier,
                    at: loss.at.clone(),
                });
            }
        }
    }
    for (key, mut row) in rows {
        row.site.clone_from(&key);
        row.charts = ranked(charts.remove(&key).unwrap_or_default(), 3);
        histogram.sites.push(row);
    }
    histogram.sites.sort_by(|left, right| {
        right
            .documents
            .cmp(&left.documents)
            .then_with(|| left.site.cmp(&right.site))
    });
    histogram.exposure = ranked(exposure, usize::MAX);
    histogram.unresolved_charts = ranked(unresolved_charts, 10);
    Ok(histogram)
}

impl DocumentLoss {
    fn new(document: &CensusDocument, first: Option<(Tier, &ReportedLoss)>) -> DocumentLoss {
        DocumentLoss {
            chart: document.chart.clone(),
            document_sha256: document.document_sha256.clone(),
            values_path: document.values_path.clone(),
            first_loss: first.map(|(_, loss)| format!("{} [{}]", loss.site, loss.reason)),
            tier: first.map(|(tier, _)| tier),
            at: first.map(|(_, loss)| loss.at.clone()),
        }
    }
}

fn ranked(counts: BTreeMap<String, usize>, limit: usize) -> Vec<(String, usize)> {
    let mut counts = counts.into_iter().collect::<Vec<_>>();
    counts.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    counts.truncate(limit);
    counts
}

impl Histogram {
    /// The ranked histogram as Markdown tables.
    #[must_use]
    pub fn markdown(&self) -> String {
        let mut out = String::new();
        let resolved = self.documents - self.unresolved;
        let share = |count: usize| {
            if self.documents == 0 {
                0.0
            } else {
                // Document counts stay far below 2^52.
                #[expect(clippy::cast_precision_loss, reason = "counts stay below 2^52")]
                let share = 100.0 * count as f64 / self.documents as f64;
                share
            }
        };
        let _ = writeln!(
            out,
            "{} documents; {resolved} reached by a typed loss, {} unresolved ({:.1}%), {} of them in charts without a report.\n",
            self.documents,
            self.unresolved,
            share(self.unresolved),
            self.without_report,
        );
        let _ = writeln!(
            out,
            "| Rank | First loss [reason] | Documents | Share | Tiers | Top charts | Witnesses |"
        );
        let _ = writeln!(out, "|---:|---|---:|---:|---|---|---|");
        for (rank, row) in self.sites.iter().enumerate() {
            let tiers = row
                .tiers
                .iter()
                .map(|(tier, count)| format!("{tier} {count}"))
                .collect::<Vec<_>>()
                .join(", ");
            let charts = row
                .charts
                .iter()
                .map(|(chart, count)| format!("{chart} {count}"))
                .collect::<Vec<_>>()
                .join(", ");
            let witnesses = row
                .witnesses
                .iter()
                .map(|witness| {
                    format!(
                        "{} `{}` `{}` ({:?}, {})",
                        witness.chart,
                        witness
                            .document_sha256
                            .get(..12)
                            .unwrap_or(&witness.document_sha256),
                        witness.values_path,
                        witness.tier,
                        witness.at
                    )
                })
                .collect::<Vec<_>>()
                .join("; ");
            let _ = writeln!(
                out,
                "| {} | {} | {} | {:.1}% | {tiers} | {charts} | {witnesses} |",
                rank + 1,
                row.site,
                row.documents,
                share(row.documents),
            );
        }
        let _ = writeln!(out, "\n| Site exposure (any tier) | Documents |");
        let _ = writeln!(out, "|---|---:|");
        for (site, count) in &self.exposure {
            let _ = writeln!(out, "| {site} | {count} |");
        }
        let _ = writeln!(out, "\n| Unresolved chart | Documents |");
        let _ = writeln!(out, "|---|---:|");
        for (chart, count) in &self.unresolved_charts {
            let _ = writeln!(out, "| {chart} | {count} |");
        }
        out
    }
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T, JoinError> {
    let bytes = std::fs::read(path).map_err(|source| JoinError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    serde_json::from_slice(&bytes).map_err(|source| JoinError::Json {
        path: path.to_path_buf(),
        source,
    })
}
