//! Typed losses of precision, reported beside the analysis and never read by it.
//!
//! A [`Lost`] names the mechanism that gave up exactness ([`LossSite`]) and why
//! ([`LossReason`]), at the source line that did so. Values carry the loss that erased their
//! lineage, relationship views carry the losses behind their unknown coverage, and the layout
//! builder keeps the losses behind its unknown layouts. A consumer that meets one records it with
//! the input paths it affects.
//!
//! Recording happens only inside [`collect`]; elsewhere it does nothing. No analysis decision
//! reads a loss, and equality of the carriers ignores them, so constraints, schemas and verdicts
//! are identical with and without collection.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::rc::{Rc, Weak};

use ahash::AHashMap;
use helm_schema_core::ValuesPath;
use serde::Serialize;

/// The mechanism at which an exact fact became unknown coverage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum LossSite {
    /// An operation kept only its operands' input influences instead of their lineage.
    FlatInfluence(FlatOp),
    /// A catalog function without an executed transfer.
    UncataloguedCall(&'static str),
    /// A map member selected by a key the analysis does not know.
    ComputedKey,
    /// An `include` or `template` whose target name is not known.
    HelperTarget,
    /// A helper call beyond the recursion bound.
    HelperRecursion,
    /// A `tpl` program that is not a known literal.
    OpaqueTpl,
    /// A read whose facts hold only where an opaque `tpl` program is assumed to hold no action.
    AssumedActionFree,
    /// A template action the parser could not read, whose effect is unknown.
    UnparsedAction,
    /// An assignment to, or a control action outside, a scope the analysis does not know.
    UnknownVariable,
    /// A requirement whose liveness is approximate, so its demand is not exported.
    RequirementGuard,
    /// A requirement subject with more alternatives than the requirement visits.
    RequirementAlternatives,
    /// A requirement on a map the template constructed, which no input path names.
    ConstructedMap,
    /// A placement's relationship query exhausted its work allowance.
    PlacementBudget,
    /// A placement's relationship query exceeded its nesting bound.
    PlacementDepth,
    /// A placed value has more exact alternatives than the placement visits.
    PlacementAlternatives,
    /// A placed map whose unwritten keys come from a layered construction the query cannot follow.
    LayeredMap,
    /// A placed choice whose decision has no certified guards keeps only what both arms share.
    UncertifiedChoice,
    /// A placed value's influences carry no recorded loss site.
    UnlabeledInfluence,
    /// A placed value reaches an object the heap widened.
    WidenedObject,
    /// A placed value reaches a heap field an unknown write left unknown.
    UnknownField,
    /// A placed value reaches an object that is not a known map.
    UnknownObject,
    /// A placed map without an input region whose remainder stays open.
    OpenMap,
    /// A member of split text, whose segments are not tracked as inputs.
    SplitText,
    /// A placed alias of an input whose omitted members cannot be stated.
    AliasOmission,
    /// A placed member of composed text.
    ComposedText,
    /// Placed text produced by unknown code.
    UnknownText,
    /// Placed text repeated by a range summary.
    RepeatedText,
    /// A file's YAML layout exceeded the bound on layout contexts.
    LayoutOverflow,
    /// A file's YAML layout exhausted its work allowance.
    LayoutBudget,
    /// The YAML reader could not take a layout's next text.
    LayoutUnreadable,
    /// A layout's serialized holes could not be completed into documents.
    LayoutUnresolved,
    /// A layout whose local selections cannot be attributed to its documents.
    LayoutSelections,
    /// A contained span whose layout was omitted to preserve its siblings.
    LayoutLocalDegradation,
    /// An earlier mapping pair whose placement an omitted span may overwrite.
    LayoutLocalOverwrite,
    /// Rendered text past the output bound became unknown text.
    OutputBound,
    /// The heap widened an object past an allocation bound.
    HeapBound,
    /// The lexical transfer could not prove a scalar token preserved its boundaries.
    UnpreservedScalar,
    /// A placed relationship whose transform no destination demand can be pulled back through.
    NoPullback(FlatOp),
}

/// The operation family whose result kept only flat input influences.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum FlatOp {
    Arithmetic,
    CallAlternatives,
    Capability,
    Comparison,
    Concat,
    Decode,
    DeepCopy,
    Descriptor,
    Dictionary,
    Dig,
    FieldAccess,
    FrameJoin,
    HeapJoin,
    HostMethod,
    Index,
    Indent,
    Join,
    Keys,
    Length,
    List,
    LoopSummary,
    Merge,
    MergeLayer,
    NumericCast,
    PickOmit,
    Pluck,
    Printf,
    Quote,
    Range,
    Selector,
    SemverCompare,
    Semver,
    SequenceEdge,
    SequenceEdit,
    Serialize,
    SetUnset,
    Slice,
    Snapshot,
    Split,
    StringMatch,
    StringSlice,
    TextCapture,
    TextEdit,
    Without,
}

/// Why a site gave up exactness.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum LossReason {
    /// The mechanism has no exact transfer for this shape.
    Unmodeled,
    /// The input is code or data the analysis cannot read.
    Opaque,
    /// A local analysis bound was reached (ADR 0072 §10).
    Bound(BoundReason),
}

/// The analysis bound a widening reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum BoundReason {
    ObjectClasses,
    ObjectFields,
    StringSlots,
    OutputTerms,
    BudgetPredicate,
    BudgetNodes,
    ExecutionAlternatives,
    LoopMembers,
    PlacementWork,
    Depth,
    Alternatives,
    LayoutContexts,
    LayoutWork,
    CallDepth,
}

/// One loss of precision at one source line.
#[derive(Debug, PartialEq, Eq, Hash)]
pub(crate) struct Lost {
    pub(crate) site: LossSite,
    pub(crate) reason: LossReason,
    pub(crate) file: &'static str,
    pub(crate) line: u32,
}

/// A static [`Lost`] for the calling line: `lost!(flat Printf)`, `lost!(pullback Decode)`,
/// `lost!(ComputedKey)`, `lost!(PlacementBudget, PlacementWork)` (a bound) or
/// `lost!(OpaqueTpl, Opaque)`.
macro_rules! lost {
    (flat $op:ident) => {
        $crate::losses::lost!(@
            $crate::losses::LossSite::FlatInfluence($crate::losses::FlatOp::$op),
            $crate::losses::LossReason::Unmodeled
        )
    };
    (flat $op:ident, $bound:ident) => {
        $crate::losses::lost!(@
            $crate::losses::LossSite::FlatInfluence($crate::losses::FlatOp::$op),
            $crate::losses::LossReason::Bound($crate::losses::BoundReason::$bound)
        )
    };
    (pullback $op:ident) => {
        $crate::losses::lost!(@
            $crate::losses::LossSite::NoPullback($crate::losses::FlatOp::$op),
            $crate::losses::LossReason::Unmodeled
        )
    };
    ($site:ident) => {
        $crate::losses::lost!(@
            $crate::losses::LossSite::$site,
            $crate::losses::LossReason::Unmodeled
        )
    };
    ($site:ident, Opaque) => {
        $crate::losses::lost!(@
            $crate::losses::LossSite::$site,
            $crate::losses::LossReason::Opaque
        )
    };
    ($site:ident, $bound:ident) => {
        $crate::losses::lost!(@
            $crate::losses::LossSite::$site,
            $crate::losses::LossReason::Bound($crate::losses::BoundReason::$bound)
        )
    };
    (@ $site:expr, $reason:expr) => {
        const {
            &$crate::losses::Lost {
                site: $site,
                reason: $reason,
                file: file!(),
                line: line!(),
            }
        }
    };
}
pub(crate) use lost;

/// A loss behind a relationship view's unknown coverage, with the input paths it erased when
/// the site knows them; otherwise the placement attributes it to the whole placed value.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LostPart<'a> {
    pub(crate) lost: &'static Lost,
    pub(crate) paths: Option<&'a BTreeSet<ValuesPath>>,
    /// The values path a read through unknown storage named for the lost value.
    pub(crate) read: Option<&'a ValuesPath>,
}

/// The losses a carrier records: empty, without allocating, unless collection is on.
pub(crate) fn parts<'a>(
    lost: &'static Lost,
    paths: Option<&'a BTreeSet<ValuesPath>>,
) -> Vec<LostPart<'a>> {
    read_parts(lost, paths, None)
}

/// [`parts`] for a value a read through unknown storage named `read`.
pub(crate) fn read_parts<'a>(
    lost: &'static Lost,
    paths: Option<&'a BTreeSet<ValuesPath>>,
    read: Option<&'a ValuesPath>,
) -> Vec<LostPart<'a>> {
    if enabled() {
        vec![LostPart { lost, paths, read }]
    } else {
        Vec::new()
    }
}

/// A view's losses never grow past this many entries; later ones repeat earlier causes.
const MAX_PARTS: usize = 16;

/// Appends `more` to `parts`, keeping the first occurrence of each.
pub(crate) fn join_parts<'a>(parts: &mut Vec<LostPart<'a>>, more: Vec<LostPart<'a>>) {
    for part in more {
        if parts.len() >= MAX_PARTS {
            return;
        }
        if !parts.iter().any(|known| {
            known.lost.site == part.lost.site
                && known.lost.reason == part.lost.reason
                && match (known.paths, part.paths) {
                    (Some(left), Some(right)) => std::ptr::eq(left, right),
                    (None, None) => true,
                    (Some(_), None) | (None, Some(_)) => false,
                }
        }) {
            parts.push(part);
        }
    }
}

/// The losses one placement met, recorded against their own paths or `whole` when they have none.
pub(crate) fn record_parts(parts: &[LostPart<'_>], whole: impl FnOnce() -> BTreeSet<ValuesPath>) {
    if parts.is_empty() || !enabled() {
        return;
    }
    let mut whole = Some(whole);
    let mut payload = None;
    for LostPart { lost, paths, read } in parts {
        if let Some(paths) = paths {
            record(lost, paths.iter().chain(*read));
        } else {
            if let Some(whole) = whole.take() {
                payload = Some(whole());
            }
            if let Some(payload) = &payload {
                record(lost, payload.iter());
            }
        }
    }
}

/// The unknown input regions writes produced, by allocation, with the loss that wrote them.
///
/// Storing a [`Weak`] reference lets each region's `BTreeSet` drop as soon as the analysis drops
/// its last strong `Rc`, while keeping the `RcBox` address unrecycled until dead entries are
/// pruned.
type Regions = AHashMap<*const BTreeSet<ValuesPath>, (Weak<BTreeSet<ValuesPath>>, &'static Lost)>;

const REGION_PRUNE_FLOOR: usize = 1024;

/// Records a new widened region and attributes later reads through it to `lost`.
pub(crate) fn record_region(region: &Rc<BTreeSet<ValuesPath>>, lost: &'static Lost) {
    record(lost, region.iter());
    note_region(region, lost);
}

/// Notes that `region` was written unknown by `lost`, so later reads through it name their cause.
pub(crate) fn note_region(region: &Rc<BTreeSet<ValuesPath>>, lost: &'static Lost) {
    LOG.with(|log| {
        if let Some(log) = log.borrow_mut().as_mut() {
            if log.regions.len() >= log.next_region_prune {
                log.prune_dead_regions();
            }
            log.regions
                .entry(Rc::as_ptr(region))
                .or_insert_with(|| (Rc::downgrade(region), lost));
        }
    });
}

/// The loss that wrote `region` unknown, while collecting.
pub(crate) fn region_cause(region: &Rc<BTreeSet<ValuesPath>>) -> Option<&'static Lost> {
    LOG.with(|log| {
        log.borrow().as_ref().and_then(|log| {
            log.regions
                .get(&Rc::as_ptr(region))
                .filter(|(weak, _)| weak.strong_count() > 0)
                .map(|(_, lost)| *lost)
        })
    })
}

/// Drops dead region entries after an analysis phase releases its values.
pub(crate) fn prune_regions() {
    LOG.with(|log| {
        if let Some(log) = log.borrow_mut().as_mut() {
            log.prune_dead_regions();
            if log.regions.is_empty() {
                log.regions.shrink_to_fit();
            }
        }
    });
}

thread_local! {
    static LOG: RefCell<Option<LossLog>> = const { RefCell::new(None) };
    static CALLS: RefCell<AHashMap<String, &'static Lost>> = RefCell::new(AHashMap::new());
}

/// The loss of a catalog call without an executed transfer, named after its function.
///
/// Names are interned once per thread; the catalog bounds them.
pub(crate) fn uncatalogued_call(function: &str) -> &'static Lost {
    CALLS.with(|calls| {
        if let Some(lost) = calls.borrow().get(function) {
            return *lost;
        }
        let name: &'static str = Box::leak(function.to_owned().into_boxed_str());
        let lost: &'static Lost = Box::leak(Box::new(Lost {
            site: LossSite::UncataloguedCall(name),
            reason: LossReason::Unmodeled,
            file: file!(),
            line: line!(),
        }));
        calls.borrow_mut().insert(function.to_owned(), lost);
        lost
    })
}

/// Whether losses are being collected on this thread.
pub(crate) fn enabled() -> bool {
    LOG.with(|log| log.borrow().is_some())
}

/// Records `lost` against every path in `paths`.
pub(crate) fn record<'p>(lost: &'static Lost, paths: impl IntoIterator<Item = &'p ValuesPath>) {
    LOG.with(|log| {
        if let Some(log) = log.borrow_mut().as_mut() {
            log.record(lost, paths);
        }
    });
}

/// Records `lost` against the paths `paths` computes, which runs only while collecting.
pub(crate) fn record_with(lost: &'static Lost, paths: impl FnOnce() -> BTreeSet<ValuesPath>) {
    if enabled() {
        record(lost, paths().iter());
    }
}

#[derive(Debug)]
struct LossLog {
    events: u64,
    paths: AHashMap<ValuesPath, Vec<PathLoss>>,
    sites: BTreeMap<(LossSite, LossReason), SiteTotal>,
    regions: Regions,
    next_region_prune: usize,
}

impl Default for LossLog {
    fn default() -> Self {
        Self {
            events: 0,
            paths: AHashMap::new(),
            sites: BTreeMap::new(),
            regions: AHashMap::new(),
            next_region_prune: REGION_PRUNE_FLOOR,
        }
    }
}

#[derive(Debug)]
struct PathLoss {
    site: LossSite,
    reason: LossReason,
    first: u64,
    file: &'static str,
    line: u32,
    count: u64,
}

#[derive(Debug, Default)]
struct SiteTotal {
    events: u64,
    witness: Option<(&'static str, u32)>,
}

impl LossLog {
    fn record<'p>(&mut self, lost: &'static Lost, paths: impl IntoIterator<Item = &'p ValuesPath>) {
        let Lost {
            site,
            reason,
            file,
            line,
        } = *lost;
        let ordinal = self.events;
        self.events += 1;
        let total = self.sites.entry((site, reason)).or_default();
        total.events += 1;
        total.witness.get_or_insert((file, line));
        for path in paths {
            let losses = self.paths.entry(path.clone()).or_default();
            if let Some(known) = losses
                .iter_mut()
                .find(|known| known.site == site && known.reason == reason)
            {
                known.count += 1;
            } else {
                losses.push(PathLoss {
                    site,
                    reason,
                    first: ordinal,
                    file,
                    line,
                    count: 1,
                });
            }
        }
    }

    fn prune_dead_regions(&mut self) {
        self.regions.retain(|_, (weak, _)| weak.strong_count() > 0);
        self.next_region_prune = self.regions.len().saturating_mul(2).max(REGION_PRUNE_FLOOR);
    }

    fn report(self) -> LossReport {
        let Self {
            events,
            paths,
            sites,
            regions: _,
            next_region_prune: _,
        } = self;
        let paths = paths
            .into_iter()
            .map(|(path, losses)| {
                let losses = losses
                    .into_iter()
                    .map(
                        |PathLoss {
                             site,
                             reason,
                             first,
                             file,
                             line,
                             count,
                         }| ReportedLoss {
                            site: site.to_string(),
                            reason: reason.to_string(),
                            first,
                            at: format!("{file}:{line}"),
                            count,
                        },
                    )
                    .collect();
                (path.encode(), losses)
            })
            .collect();
        let sites = sites
            .into_iter()
            .map(
                |((site, reason), SiteTotal { events, witness })| ReportedSite {
                    site: site.to_string(),
                    reason: reason.to_string(),
                    events,
                    at: witness.map(|(file, line)| format!("{file}:{line}")),
                },
            )
            .collect();
        LossReport {
            events,
            sites,
            paths,
        }
    }
}

/// The losses one analysis recorded: per values path, each distinct loss that reached it in
/// first-occurrence order.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct LossReport {
    /// Recorded loss events.
    pub events: u64,
    /// Every distinct loss with its event count and first source line.
    pub sites: Vec<ReportedSite>,
    /// The losses that reached each encoded values path.
    pub paths: BTreeMap<String, Vec<ReportedLoss>>,
}

/// One distinct loss over the whole analysis.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ReportedSite {
    /// The [`LossSite`], spelled `Name` or `Name(detail)`.
    pub site: String,
    /// The [`LossReason`], spelled `Name` or `Bound(name)`.
    pub reason: String,
    /// Recorded events.
    pub events: u64,
    /// The first recording source line, `file:line`.
    pub at: Option<String>,
}

/// One distinct loss that reached a values path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ReportedLoss {
    /// The [`LossSite`].
    pub site: String,
    /// The [`LossReason`].
    pub reason: String,
    /// The ordinal of the first event that reached the path; smaller is earlier.
    pub first: u64,
    /// The source line of that first event, `file:line`.
    pub at: String,
    /// Events that reached the path.
    pub count: u64,
}

/// Runs `analysis` with loss collection on and returns its result with the losses it recorded.
///
/// Collection is per thread and restored afterwards, also when `analysis` unwinds.
#[must_use]
pub fn collect<T>(analysis: impl FnOnce() -> T) -> (T, LossReport) {
    struct Restore(Option<LossLog>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let previous = self.0.take();
            LOG.with(|log| *log.borrow_mut() = previous);
        }
    }
    let previous = LOG.with(|log| log.borrow_mut().replace(LossLog::default()));
    let restore = Restore(previous);
    let result = analysis();
    let log = LOG.with(|log| log.borrow_mut().take()).unwrap_or_default();
    drop(restore);
    (result, log.report())
}

impl fmt::Display for LossSite {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FlatInfluence(op) => write!(formatter, "FlatInfluence({op:?})"),
            Self::UncataloguedCall(function) => write!(formatter, "UncataloguedCall({function})"),
            Self::NoPullback(op) => write!(formatter, "NoPullback({op:?})"),
            Self::ComputedKey
            | Self::HelperTarget
            | Self::HelperRecursion
            | Self::OpaqueTpl
            | Self::AssumedActionFree
            | Self::UnparsedAction
            | Self::UnknownVariable
            | Self::RequirementGuard
            | Self::RequirementAlternatives
            | Self::ConstructedMap
            | Self::PlacementBudget
            | Self::PlacementDepth
            | Self::PlacementAlternatives
            | Self::LayeredMap
            | Self::UncertifiedChoice
            | Self::UnlabeledInfluence
            | Self::WidenedObject
            | Self::UnknownField
            | Self::UnknownObject
            | Self::OpenMap
            | Self::SplitText
            | Self::AliasOmission
            | Self::ComposedText
            | Self::UnknownText
            | Self::RepeatedText
            | Self::LayoutOverflow
            | Self::LayoutBudget
            | Self::LayoutUnreadable
            | Self::LayoutUnresolved
            | Self::LayoutSelections
            | Self::LayoutLocalDegradation
            | Self::LayoutLocalOverwrite
            | Self::OutputBound
            | Self::HeapBound
            | Self::UnpreservedScalar => write!(formatter, "{self:?}"),
        }
    }
}

impl fmt::Display for LossReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unmodeled => formatter.write_str("Unmodeled"),
            Self::Opaque => formatter.write_str("Opaque"),
            Self::Bound(bound) => write!(formatter, "Bound({bound:?})"),
        }
    }
}

#[cfg(test)]
#[path = "tests/losses.rs"]
mod tests;
