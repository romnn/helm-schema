//! Ranks typed losses that reached census documents the candidate schema still accepts.
//!
//! The producer writes one loss report per whole-chart artifact
//! (`internal/<artifact>.losses.json`, see [`crate::manifest::losses_file`]). Each lists, per
//! values path, the distinct site and reason combinations and their first event ordinals.
//! A document matches losses recorded on its own path, on an ancestor, or on a descendant.
//! A `*` segment matches any one segment.
//! Its first loss is the earliest match in the first non-empty tier, searching the path and its
//! non-root ancestors first, then descendants, then the root.
//! The sole-loss and pair rankings count distinct sites across all tiers and reasons.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use helm_schema_core::{Segment, ValuesPath};
use serde::{Deserialize, Serialize};

use crate::corpus_replay::{self, ReplayError};
use crate::manifest::{MANIFEST_FILE, Manifest};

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
    /// The candidate schema or saved document could not be replayed.
    #[error(transparent)]
    Replay(#[from] ReplayError),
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
    /// Digest of the document as serialized by replay, when the census records it.
    pub replay_sha256: Option<String>,
    /// Evidence file relative to the replay snapshot.
    pub document_path: PathBuf,
    /// Field containing the coalesced document when saved inside a verdict file.
    pub document_field: Option<String>,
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

/// The ranked loss counts over a census.
#[derive(Debug, Default, Serialize)]
pub struct Histogram {
    /// Census documents the candidate schema still accepts.
    pub documents: usize,
    /// Census documents the candidate schema rejects.
    pub rejected: usize,
    /// Rejected documents per chart, ranked by count.
    pub rejected_charts: Vec<(String, usize)>,
    /// Rejected documents per first-loss site and reason, including unresolved documents.
    pub rejected_sites: Vec<(String, usize)>,
    /// Documents of charts without a loss report.
    pub without_report: usize,
    /// Documents no loss reached.
    pub unresolved: usize,
    /// Per first-loss site, ranked by documents.
    pub sites: Vec<SiteRow>,
    /// Per site, the documents it reached in any tier.
    pub exposure: Vec<(String, usize)>,
    /// Sites that reached documents alone, ranked by document count.
    pub sole_loss: Vec<(String, usize)>,
    /// Unordered pairs that reached documents with exactly two sites, ranked by document count.
    pub pairs: Vec<([String; 2], usize)>,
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

/// Ranks the census documents from `evidence` that the schemas in `dump` still accept.
///
/// # Errors
///
/// Returns an error when an input cannot be read, a saved digest differs, or a schema cannot compile.
pub fn join(dump: &Path, census: &Path, evidence: &Path) -> Result<Histogram, JoinError> {
    let manifest: Manifest = corpus_replay::json(&dump.join(MANIFEST_FILE))?;
    let census: Census = corpus_replay::json(census)?;
    let mut by_chart = BTreeMap::<String, Vec<CensusDocument>>::new();
    for document in census.documents {
        by_chart
            .entry(document.chart.clone())
            .or_default()
            .push(document);
    }
    let mut counts = JoinCounts::default();
    for (chart, documents) in by_chart {
        let key = format!("chart/{chart}");
        let entry = manifest
            .artifacts
            .iter()
            .find(|entry| entry.key == key)
            .ok_or_else(|| ReplayError::Input(format!("candidate missing {key}")))?;
        let schema = corpus_replay::candidate_schema(dump, entry)?;
        let validator = corpus_replay::compile(&schema, &key)?;
        let losses = entry
            .losses
            .as_ref()
            .map(|file| corpus_replay::companion_json::<LossReport>(dump, file))
            .transpose()?
            .map(|report| ChartLosses::new(report.paths));
        for document in &documents {
            let value = corpus_replay::saved_document(
                evidence,
                &document.document_path,
                document.document_field.as_deref(),
            )?;
            if let Some(expected) = &document.replay_sha256
                && corpus_replay::document_digest(&value, &document.document_path)? != *expected
            {
                return Err(ReplayError::Input(format!(
                    "saved document digest differs: {}",
                    document.document_path.display()
                ))
                .into());
            }
            counts.record(document, losses.as_ref(), validator.is_valid(&value));
        }
    }
    Ok(counts.finish())
}

#[derive(Default)]
struct JoinCounts {
    histogram: Histogram,
    rows: BTreeMap<String, SiteCounts>,
    exposure: BTreeMap<String, usize>,
    sole_loss: BTreeMap<String, usize>,
    pairs: BTreeMap<[String; 2], usize>,
    unresolved_charts: BTreeMap<String, usize>,
    rejected_charts: BTreeMap<String, usize>,
    rejected_sites: BTreeMap<String, usize>,
}

#[derive(Default)]
struct SiteCounts {
    row: SiteRow,
    charts: BTreeMap<String, usize>,
}

impl JoinCounts {
    fn record(&mut self, document: &CensusDocument, losses: Option<&ChartLosses>, accepted: bool) {
        let path: Vec<Segment> = document
            .values_path
            .as_deref()
            .map(|path| ValuesPath::parse(path).segments().cloned().collect())
            .unwrap_or_default();
        let first = losses.and_then(|losses| losses.first_loss(&path));
        let chart = &document.chart;
        if !accepted {
            self.histogram.rejected += 1;
            *self.rejected_charts.entry(chart.clone()).or_default() += 1;
            let key = first.map_or_else(|| "Unresolved".to_owned(), |(_, loss)| loss.label());
            *self.rejected_sites.entry(key).or_default() += 1;
            return;
        }

        self.histogram.documents += 1;
        self.histogram
            .per_document
            .push(DocumentLoss::new(document, first));
        if let Some(losses) = losses {
            self.record_exposure(losses.exposures(&path));
        } else {
            self.histogram.without_report += 1;
        }
        let Some((tier, loss)) = first else {
            self.histogram.unresolved += 1;
            *self.unresolved_charts.entry(chart.clone()).or_default() += 1;
            return;
        };
        let SiteCounts { row, charts } = self.rows.entry(loss.label()).or_default();
        row.documents += 1;
        *row.tiers.entry(format!("{tier:?}")).or_default() += 1;
        *charts.entry(chart.clone()).or_default() += 1;
        let witnessed = row.witnesses.iter().any(|known| known.chart == *chart);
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

    fn record_exposure(&mut self, sites: BTreeSet<&str>) {
        for &site in &sites {
            *self.exposure.entry(site.to_owned()).or_default() += 1;
        }
        let mut sites = sites.into_iter();
        match (sites.next(), sites.next(), sites.next()) {
            (Some(site), None, None) => *self.sole_loss.entry(site.to_owned()).or_default() += 1,
            (Some(first), Some(second), None) => {
                *self
                    .pairs
                    .entry([first.to_owned(), second.to_owned()])
                    .or_default() += 1;
            }
            _ => {}
        }
    }

    fn finish(self) -> Histogram {
        let Self {
            mut histogram,
            rows,
            exposure,
            sole_loss,
            pairs,
            unresolved_charts,
            rejected_charts,
            rejected_sites,
        } = self;
        for (site, SiteCounts { mut row, charts }) in rows {
            row.site = site;
            row.charts = ranked(charts, 3);
            histogram.sites.push(row);
        }
        histogram.sites.sort_by(|left, right| {
            right
                .documents
                .cmp(&left.documents)
                .then_with(|| left.site.cmp(&right.site))
        });
        histogram.exposure = ranked(exposure, usize::MAX);
        histogram.sole_loss = ranked(sole_loss, usize::MAX);
        histogram.pairs = ranked(pairs, usize::MAX);
        histogram.unresolved_charts = ranked(unresolved_charts, 10);
        histogram.rejected_charts = ranked(rejected_charts, usize::MAX);
        histogram.rejected_sites = ranked(rejected_sites, usize::MAX);
        histogram
    }
}

impl ReportedLoss {
    fn label(&self) -> String {
        format!("{} [{}]", self.site, self.reason)
    }
}

impl DocumentLoss {
    fn new(document: &CensusDocument, first: Option<(Tier, &ReportedLoss)>) -> DocumentLoss {
        DocumentLoss {
            chart: document.chart.clone(),
            document_sha256: document.document_sha256.clone(),
            values_path: document.values_path.clone(),
            first_loss: first.map(|(_, loss)| loss.label()),
            tier: first.map(|(tier, _)| tier),
            at: first.map(|(_, loss)| loss.at.clone()),
        }
    }
}

fn ranked<K: Ord>(counts: BTreeMap<K, usize>, limit: usize) -> Vec<(K, usize)> {
    let mut counts = counts.into_iter().collect::<Vec<_>>();
    counts.sort_by(|(left_key, left_count), (right_key, right_count)| {
        right_count
            .cmp(left_count)
            .then_with(|| left_key.cmp(right_key))
    });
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
            "{} still-open documents, {} rejected by the candidate. Of the still-open documents, {resolved} were reached by a typed loss and {} were unresolved ({:.1}%), including {} in charts without a report.\n",
            self.documents,
            self.rejected,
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
        write_ranking(&mut out, "Site exposure (any tier)", &self.exposure);
        write_ranking(&mut out, "Unresolved chart", &self.unresolved_charts);
        write_ranking(&mut out, "Sole-loss site", &self.sole_loss);
        let _ = writeln!(out, "\n| Pair site 1 | Pair site 2 | Documents |");
        let _ = writeln!(out, "|---|---|---:|");
        for ([first, second], count) in &self.pairs {
            let _ = writeln!(out, "| {first} | {second} | {count} |");
        }
        write_ranking(&mut out, "Rejected by chart", &self.rejected_charts);
        write_ranking(
            &mut out,
            "Rejected by first loss [reason]",
            &self.rejected_sites,
        );
        out
    }
}

fn write_ranking(out: &mut String, heading: &str, counts: &[(String, usize)]) {
    let _ = writeln!(out, "\n| {heading} | Documents |");
    let _ = writeln!(out, "|---|---:|");
    for (name, count) in counts {
        let _ = writeln!(out, "| {name} | {count} |");
    }
}
