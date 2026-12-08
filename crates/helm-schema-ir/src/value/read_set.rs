use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use ahash::{AHashMap, AHashSet};
use helm_schema_core::{Predicate, Validity, ValuesPath};

use super::guard::FastIntMap;
use super::{ReadCoverage, RuntimeRead};

fn coverage_tag(coverage: ReadCoverage) -> u8 {
    match coverage {
        ReadCoverage::ExactPath => 0,
        ReadCoverage::UnknownRegion => 1,
        ReadCoverage::DefaultFallback => 2,
        ReadCoverage::RootMergeFallback => 3,
        ReadCoverage::OpaqueValuesRoot => 4,
        ReadCoverage::SerializedInfluence => 5,
        ReadCoverage::MemberHost { allows_nil: false } => 6,
        ReadCoverage::MemberHost { allows_nil: true } => 7,
        ReadCoverage::MapArgument { allows_nil: false } => 8,
        ReadCoverage::MapArgument { allows_nil: true } => 9,
    }
}

fn coverage_bit(coverage: ReadCoverage) -> u16 {
    1_u16 << coverage_tag(coverage)
}

fn coverage_mask(coverages: &[ReadCoverage]) -> u16 {
    coverages
        .iter()
        .fold(0_u16, |mask, coverage| mask | coverage_bit(*coverage))
}

/// Persistent append/union DAG of recorded reads.
///
/// Inserts and branch unions are O(1) persistent shares; deduplication and ordering happen
/// once when a file or loop materializes its read set.
#[derive(Debug)]
enum ReadLog {
    Empty,
    One {
        coverages: u16,
        parent: Option<Rc<Self>>,
        read: Rc<RuntimeRead>,
    },
    Batch {
        coverages: u16,
        parent: Option<Rc<Self>>,
        coverage: ReadCoverage,
        paths: Box<[ValuesPath]>,
        condition: Predicate,
        validity: Option<Validity>,
    },
    Union {
        coverages: u16,
        left: Rc<Self>,
        right: Rc<Self>,
    },
}

impl ReadLog {
    fn coverages(&self) -> u16 {
        match self {
            Self::Empty => 0,
            Self::One { coverages, .. }
            | Self::Batch { coverages, .. }
            | Self::Union { coverages, .. } => *coverages,
        }
    }
}

impl Drop for ReadLog {
    fn drop(&mut self) {
        let mut pending = Vec::new();
        detach_log(self, &mut pending);
        while let Some(log) = pending.pop() {
            if let Ok(mut log) = Rc::try_unwrap(log) {
                detach_log(&mut log, &mut pending);
            }
        }
    }
}

fn detach_log(log: &mut ReadLog, pending: &mut Vec<Rc<ReadLog>>) {
    match log {
        ReadLog::Empty => {}
        ReadLog::One {
            coverages: _,
            parent,
            read: _,
        }
        | ReadLog::Batch {
            coverages: _,
            parent,
            coverage: _,
            paths: _,
            condition: _,
            validity: _,
        } => pending.extend(parent.take()),
        ReadLog::Union {
            coverages: _,
            left,
            right,
        } => {
            let empty = Rc::new(ReadLog::Empty);
            pending.push(std::mem::replace(left, Rc::clone(&empty)));
            pending.push(std::mem::replace(right, empty));
        }
    }
}

#[derive(Debug)]
struct MaterializedReads {
    witnesses: Box<[Rc<RuntimeRead>]>,
    #[cfg(test)]
    key_count: usize,
}

#[derive(Clone, Debug, Default)]
pub(super) struct ReadSet {
    log: Option<Rc<ReadLog>>,
    coverage: Option<Rc<CoverageRequest>>,
    recorded: OnceCell<Rc<MaterializedReads>>,
    resolved: OnceCell<Rc<MaterializedReads>>,
}

#[derive(Debug)]
enum CoverageRequest {
    Empty,
    Observe {
        parent: Option<Rc<Self>>,
        heap: Rc<super::HeapVersion>,
        condition: Predicate,
    },
    Union {
        yes: Rc<Self>,
        no: Rc<Self>,
    },
}

impl Drop for CoverageRequest {
    fn drop(&mut self) {
        let mut pending = Vec::new();
        detach_coverage(self, &mut pending);
        while let Some(request) = pending.pop() {
            if let Ok(mut request) = Rc::try_unwrap(request) {
                detach_coverage(&mut request, &mut pending);
            }
        }
    }
}

fn detach_coverage(request: &mut CoverageRequest, pending: &mut Vec<Rc<CoverageRequest>>) {
    match request {
        CoverageRequest::Empty => {}
        CoverageRequest::Observe {
            parent,
            heap: _,
            condition: _,
        } => pending.extend(parent.take()),
        CoverageRequest::Union { yes, no } => {
            let empty = Rc::new(CoverageRequest::Empty);
            pending.push(std::mem::replace(yes, Rc::clone(&empty)));
            pending.push(std::mem::replace(no, empty));
        }
    }
}

impl ReadSet {
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.recorded_materialized().key_count
    }

    pub(super) fn clear(&mut self) {
        self.log = None;
        self.coverage = None;
        self.recorded.take();
        self.resolved.take();
    }

    #[tracing::instrument(skip_all, level = "debug", target = "helm_schema_ir::value::read_work")]
    pub(super) fn insert(&mut self, entry: RuntimeRead) {
        if let Some(ReadLog::One {
            coverages: _,
            parent: _,
            read,
        }) = self.log.as_deref()
            && read.as_ref() == &entry
        {
            return;
        }
        self.recorded.take();
        self.resolved.take();
        let parent = self.log.take();
        let coverages =
            parent.as_deref().map_or(0, ReadLog::coverages) | coverage_bit(entry.coverage);
        self.log = Some(Rc::new(ReadLog::One {
            coverages,
            parent,
            read: Rc::new(entry),
        }));
    }

    #[tracing::instrument(skip_all, level = "debug", target = "helm_schema_ir::value::read_work")]
    pub(super) fn insert_batch(
        &mut self,
        paths: Vec<ValuesPath>,
        coverage: ReadCoverage,
        condition: &Predicate,
        validity: Option<&Validity>,
    ) {
        if paths.is_empty() {
            return;
        }
        self.recorded.take();
        self.resolved.take();
        let parent = self.log.take();
        let coverages = parent.as_deref().map_or(0, ReadLog::coverages) | coverage_bit(coverage);
        self.log = Some(Rc::new(ReadLog::Batch {
            coverages,
            parent,
            coverage,
            paths: paths.into_boxed_slice(),
            condition: condition.clone(),
            validity: validity.cloned(),
        }));
    }

    pub(super) fn insert_regions(&mut self, paths: &BTreeSet<ValuesPath>, condition: &Predicate) {
        if paths.is_empty() {
            return;
        }
        self.insert_batch(
            paths.iter().cloned().collect(),
            ReadCoverage::UnknownRegion,
            condition,
            None,
        );
    }

    pub(super) fn union(&self, other: &Self) -> Self {
        let log = match (&self.log, &other.log) {
            (Some(left), Some(right)) if Rc::ptr_eq(left, right) => Some(Rc::clone(left)),
            (Some(left), Some(right)) => Some(Rc::new(ReadLog::Union {
                coverages: left.coverages() | right.coverages(),
                left: Rc::clone(left),
                right: Rc::clone(right),
            })),
            (left, right) => left.clone().or_else(|| right.clone()),
        };
        let coverage = match (&self.coverage, &other.coverage) {
            (Some(yes), Some(no)) if !Rc::ptr_eq(yes, no) => {
                Some(Rc::new(CoverageRequest::Union {
                    yes: Rc::clone(yes),
                    no: Rc::clone(no),
                }))
            }
            (yes, no) => yes.clone().or_else(|| no.clone()),
        };
        Self {
            log,
            coverage,
            recorded: OnceCell::new(),
            resolved: OnceCell::new(),
        }
    }

    #[cfg(test)]
    pub(super) fn without_coverage(&self, coverage: ReadCoverage) -> Self {
        let recorded = self.recorded_materialized();
        if !recorded
            .witnesses
            .iter()
            .any(|read| read.coverage == coverage)
        {
            return self.clone();
        }
        let mut filtered = Self {
            log: None,
            coverage: self.coverage.clone(),
            recorded: OnceCell::new(),
            resolved: OnceCell::new(),
        };
        for read in &recorded.witnesses {
            if read.coverage != coverage {
                let parent = filtered.log.take();
                let coverages =
                    parent.as_deref().map_or(0, ReadLog::coverages) | coverage_bit(read.coverage);
                filtered.log = Some(Rc::new(ReadLog::One {
                    coverages,
                    parent,
                    read: Rc::clone(read),
                }));
            }
        }
        filtered
    }

    pub(super) fn observe_heap(&mut self, heap: Rc<super::HeapVersion>, condition: Predicate) {
        self.resolved.take();
        if let Some(request) = &self.coverage
            && let CoverageRequest::Observe {
                parent: _,
                heap: previous,
                condition: previous_condition,
            } = request.as_ref()
            && Rc::ptr_eq(previous, &heap)
            && previous_condition == &condition
        {
            return;
        }
        self.coverage = Some(Rc::new(CoverageRequest::Observe {
            parent: self.coverage.take(),
            heap,
            condition,
        }));
    }

    pub(super) fn regions<'a>(
        sets: impl IntoIterator<Item = &'a Self>,
        include: impl Fn(&Predicate) -> bool,
    ) -> RegionProjection<'a> {
        let mut include_cache = AHashMap::new();
        Self::regions_with_include_cache(sets, &include, &mut include_cache)
    }

    fn regions_with_include_cache<'a>(
        sets: impl IntoIterator<Item = &'a Self>,
        include: &impl Fn(&Predicate) -> bool,
        include_cache: &mut AHashMap<usize, bool>,
    ) -> RegionProjection<'a> {
        let mut slots: Vec<(RegionGroupKey<'a>, Vec<&'a super::HeapVersion>)> = Vec::new();
        let mut by_node: AHashMap<(usize, u64, *const super::Arena), usize> = AHashMap::new();
        let mut by_key: AHashMap<RegionGroupKey<'a>, usize> = AHashMap::new();
        let mut distinct_guard_nodes = AHashSet::new();
        let mut pending: Vec<_> = sets
            .into_iter()
            .filter_map(|reads| reads.coverage.as_deref())
            .collect();
        pending.reverse();
        let mut seen = AHashSet::new();
        while let Some(request) = pending.pop() {
            if !seen.insert(std::ptr::from_ref(request)) {
                continue;
            }
            match request {
                CoverageRequest::Empty => {}
                CoverageRequest::Observe {
                    parent,
                    heap,
                    condition,
                } => {
                    if let Some(parent) = parent {
                        pending.push(parent.as_ref());
                    }
                    let node_id = condition.node_id();
                    if !*include_cache
                        .entry(node_id)
                        .or_insert_with(|| include(condition))
                    {
                        continue;
                    }
                    let node_key = (node_id, heap.input_paths.id(), heap.arena.as_ptr());
                    if let Some(&slot_index) = by_node.get(&node_key) {
                        if let Some((_, heaps)) = slots.get_mut(slot_index) {
                            heaps.push(heap.as_ref());
                        }
                        continue;
                    }
                    let group_key = (condition, heap.input_paths.id(), heap.arena.as_ptr());
                    if let Some(&slot_index) = by_key.get(&group_key) {
                        if let Some(((representative, _, _), heaps)) = slots.get_mut(slot_index) {
                            if representative.node_id() != node_id {
                                distinct_guard_nodes.insert(condition);
                            }
                            heaps.push(heap.as_ref());
                        }
                        by_node.insert(node_key, slot_index);
                    } else {
                        let slot_index = slots.len();
                        slots.push((group_key, vec![heap.as_ref()]));
                        by_key.insert(group_key, slot_index);
                        by_node.insert(node_key, slot_index);
                    }
                }
                CoverageRequest::Union { yes, no } => {
                    pending.extend([no.as_ref(), yes.as_ref()]);
                }
            }
        }
        RegionProjection {
            groups: slots.into_iter().collect(),
            distinct_guard_nodes,
        }
    }

    fn recorded_materialized(&self) -> &Rc<MaterializedReads> {
        self.recorded
            .get_or_init(|| Rc::new(materialize_logs(self.log.as_deref(), None)))
    }

    fn projection(&self) -> &Rc<MaterializedReads> {
        self.resolved.get_or_init(|| {
            if self.coverage.is_none() {
                return Rc::clone(self.recorded_materialized());
            }
            let projected = self.project_regions(|_| true);
            Rc::clone(projected.recorded_materialized())
        })
    }

    pub(super) fn project_regions(&self, include: impl Fn(&Predicate) -> bool) -> Self {
        let mut reads = Self {
            log: self.log.clone(),
            ..Self::default()
        };
        Self::regions([self], include)
            .visit(|condition, paths| reads.insert_regions(paths, condition));
        reads
    }

    /// Collects recorded reads across all `sets`, visiting every shared log node once.
    pub(super) fn collect_recorded_all<'a>(
        sets: impl IntoIterator<Item = &'a Self>,
    ) -> Box<[Rc<RuntimeRead>]> {
        materialize_logs(sets.into_iter().filter_map(|set| set.log.as_deref()), None).witnesses
    }

    /// Retains each projection witness at its first exit, in that exit's sorted order.
    pub(super) fn collect_projection_witnesses<'a>(
        sets: impl IntoIterator<Item = &'a Self>,
        include_region: impl Fn(&Predicate) -> bool,
    ) -> Vec<Rc<RuntimeRead>> {
        let sets: Vec<&'a Self> = sets.into_iter().collect();
        if sets.is_empty() {
            return Vec::new();
        }
        let coverages = [
            ReadCoverage::ExactPath,
            ReadCoverage::UnknownRegion,
            ReadCoverage::DefaultFallback,
            ReadCoverage::SerializedInfluence,
        ];
        let allowed_mask = coverage_mask(&coverages);
        let mut interner = ProjectionInterner::default();
        let mut regions = ProjectionRegions::default();
        register_coverage_predicates(
            &sets,
            &include_region,
            &mut regions.include_cache,
            &mut interner,
        );
        let dag = ProjectionDag::build(
            sets.iter().filter_map(|set| set.log.as_deref()),
            allowed_mask,
            &mut interner,
        );
        let mut state = ProjectionWalk::new(
            interner.structural_len(),
            interner.node_len(),
            dag.links.len(),
        );
        let mut seen_exit_pairs: AHashSet<(Option<usize>, usize)> = AHashSet::new();
        let mut witnesses = Vec::new();
        let mut ordered = Vec::new();

        for (exit, set) in sets.iter().enumerate() {
            let root_log_id = set
                .log
                .as_deref()
                .filter(|log| log.coverages() & allowed_mask != 0)
                .and_then(|log| dag.ids.get(&std::ptr::from_ref(log)).copied());
            let cov_ptr = set
                .coverage
                .as_deref()
                .map_or(0, |cov| std::ptr::from_ref(cov) as usize);
            if !seen_exit_pairs.insert((root_log_id, cov_ptr)) {
                continue;
            }
            if let Some(root_id) = root_log_id {
                state.walk_log(exit, root_id, &dag, &mut ordered);
            }
            if cov_ptr != 0 {
                regions.emit_exit(
                    exit,
                    set,
                    &include_region,
                    &mut interner,
                    &mut state,
                    &mut ordered,
                );
            }
            ordered.sort_unstable();
            witnesses.append(&mut ordered);
        }
        witnesses
    }

    /// Collects recorded reads whose coverage is in `coverages`, visiting every shared node once.
    pub(super) fn collect_recorded_coverages<'a>(
        sets: impl IntoIterator<Item = &'a Self>,
        coverages: &[ReadCoverage],
    ) -> Box<[Rc<RuntimeRead>]> {
        materialize_logs(
            sets.into_iter().filter_map(|set| set.log.as_deref()),
            Some(coverages),
        )
        .witnesses
    }

    /// The recorded reads of `coverage`, in order. A heap observation projects only
    /// [`ReadCoverage::UnknownRegion`] reads, so other coverages need no projection.
    pub(super) fn recorded(&self, coverage: ReadCoverage) -> Vec<&RuntimeRead> {
        if self
            .log
            .as_deref()
            .is_none_or(|log| log.coverages() & coverage_bit(coverage) == 0)
        {
            return Vec::new();
        }
        let witnesses = &self.recorded_materialized().witnesses;
        let start = witnesses.partition_point(|read| read.coverage < coverage);
        witnesses
            .get(start..)
            .unwrap_or_default()
            .iter()
            .take_while(|read| read.coverage == coverage)
            .map(Rc::as_ref)
            .collect()
    }

    pub(super) fn iter(&self) -> ReadIter<'_> {
        ReadIter(self.projection().witnesses.iter())
    }

    pub(super) fn iter_recorded(&self) -> ReadIter<'_> {
        ReadIter(self.recorded_materialized().witnesses.iter())
    }
}

enum ReadWitnesses {
    Single(Rc<RuntimeRead>),
    Multiple(Vec<Rc<RuntimeRead>>),
}

fn push_read_witness(entries: &mut ReadEntries, read: Rc<RuntimeRead>) {
    let key = (read.coverage, read.path.clone(), read.condition.clone());
    match entries.entry(key) {
        std::collections::hash_map::Entry::Vacant(slot) => {
            slot.insert(ReadWitnesses::Single(read));
        }
        std::collections::hash_map::Entry::Occupied(mut slot) => match slot.get_mut() {
            ReadWitnesses::Single(existing) => {
                if existing.validity != read.validity {
                    let first = Rc::clone(existing);
                    let mut list = vec![first, read];
                    list.sort_unstable_by(|left, right| left.validity.cmp(&right.validity));
                    *slot.get_mut() = ReadWitnesses::Multiple(list);
                }
            }
            ReadWitnesses::Multiple(existing) => {
                if let Err(position) =
                    existing.binary_search_by(|known| known.validity.cmp(&read.validity))
                {
                    existing.insert(position, read);
                }
            }
        },
    }
}

/// Collects log entries in chronological post-order (parents before children), pruning
/// sub-DAGs whose coverage bitmask cannot match `allowed_mask`.
fn collect_log_order<'a>(
    roots: impl IntoIterator<Item = &'a ReadLog>,
    allowed_mask: Option<u16>,
) -> Vec<&'a ReadLog> {
    let mut stack: Vec<(&'a ReadLog, bool)> = roots
        .into_iter()
        .filter(|log| allowed_mask.is_none_or(|mask| log.coverages() & mask != 0))
        .map(|log| (log, false))
        .collect();
    stack.reverse();
    let mut visited = AHashSet::new();
    let mut order: Vec<&'a ReadLog> = Vec::new();
    while let Some((log, expanded)) = stack.pop() {
        if expanded {
            order.push(log);
            continue;
        }
        if allowed_mask.is_some_and(|mask| log.coverages() & mask == 0)
            || !visited.insert(std::ptr::from_ref(log))
        {
            continue;
        }
        match log {
            ReadLog::Empty => {}
            ReadLog::One {
                coverages: _,
                parent,
                read: _,
            }
            | ReadLog::Batch {
                coverages: _,
                parent,
                coverage: _,
                paths: _,
                condition: _,
                validity: _,
            } => {
                stack.push((log, true));
                if let Some(parent) = parent {
                    stack.push((parent.as_ref(), false));
                }
            }
            ReadLog::Union {
                coverages: _,
                left,
                right,
            } => {
                stack.push((right.as_ref(), false));
                stack.push((left.as_ref(), false));
            }
        }
    }
    order
}

fn register_coverage_predicates<'a>(
    sets: &[&'a ReadSet],
    include_region: &impl Fn(&Predicate) -> bool,
    include_cache: &mut AHashMap<usize, bool>,
    interner: &mut ProjectionInterner,
) {
    let mut pending: Vec<&'a CoverageRequest> = sets
        .iter()
        .filter_map(|set| set.coverage.as_deref())
        .collect();
    let mut visited: AHashSet<*const CoverageRequest> = AHashSet::new();
    while let Some(request) = pending.pop() {
        if !visited.insert(std::ptr::from_ref(request)) {
            continue;
        }
        match request {
            CoverageRequest::Empty => {}
            CoverageRequest::Observe {
                parent,
                heap: _,
                condition,
            } => {
                if let Some(parent) = parent {
                    pending.push(parent.as_ref());
                }
                let node_id = condition.node_id();
                if *include_cache
                    .entry(node_id)
                    .or_insert_with(|| include_region(condition))
                {
                    let _ = interner.register_predicate(condition);
                }
            }
            CoverageRequest::Union { yes, no } => {
                pending.extend([no.as_ref(), yes.as_ref()]);
            }
        }
    }
}

#[derive(Clone, Copy)]
struct ProjectionReadKey {
    coverage: ReadCoverage,
    path_id: u32,
    pred_ord: u32,
    cond_node: usize,
    validity_id: u32,
    has_validity: u8,
    validity_key: u64,
}

struct RegionGroupEntry<'a> {
    condition: &'a Predicate,
    pred_ord: u32,
    cond_node: usize,
    paths: Rc<BTreeSet<ValuesPath>>,
}

struct InternedPathSet {
    _keep_alive: Rc<BTreeSet<ValuesPath>>,
    path_ids: Box<[u32]>,
}

#[derive(Default)]
struct ProjectionRegions<'a> {
    include_cache: AHashMap<usize, bool>,
    groups_by_cov: AHashMap<usize, Box<[RegionGroupEntry<'a>]>>,
    interned_path_sets: AHashMap<*const BTreeSet<ValuesPath>, InternedPathSet>,
    emitted_groups: AHashSet<(usize, *const BTreeSet<ValuesPath>)>,
}

impl<'a> ProjectionRegions<'a> {
    fn emit_exit(
        &mut self,
        exit: usize,
        set: &'a ReadSet,
        include_region: &impl Fn(&Predicate) -> bool,
        interner: &mut ProjectionInterner,
        state: &mut ProjectionWalk,
        ordered: &mut Vec<Rc<RuntimeRead>>,
    ) {
        let Some(coverage) = set.coverage.as_deref() else {
            return;
        };
        let cov_ptr = std::ptr::from_ref(coverage) as usize;
        let include_cache = &mut self.include_cache;
        let groups = self.groups_by_cov.entry(cov_ptr).or_insert_with(|| {
            let mut cached = Vec::new();
            ReadSet::regions_with_include_cache([set], include_region, include_cache).visit_rc(
                |condition, paths| {
                    if !paths.is_empty() {
                        let (pred_ord, cond_node) = interner.register_predicate(condition);
                        cached.push(RegionGroupEntry {
                            condition,
                            pred_ord,
                            cond_node,
                            paths,
                        });
                    }
                },
            );
            cached.into_boxed_slice()
        });
        for group in groups.iter() {
            let paths_ptr = Rc::as_ptr(&group.paths);
            let single_node = !interner.pred_has_multi_node(group.pred_ord);
            if single_node && self.emitted_groups.contains(&(group.cond_node, paths_ptr)) {
                continue;
            }
            let path_set =
                self.interned_path_sets
                    .entry(paths_ptr)
                    .or_insert_with(|| InternedPathSet {
                        _keep_alive: Rc::clone(&group.paths),
                        path_ids: group
                            .paths
                            .iter()
                            .map(|path| interner.intern_path(path))
                            .collect::<Vec<_>>()
                            .into_boxed_slice(),
                    });
            for &path_id in &path_set.path_ids {
                let (ord, node_ord) = interner.intern_key(ProjectionReadKey {
                    coverage: ReadCoverage::UnknownRegion,
                    path_id,
                    pred_ord: group.pred_ord,
                    cond_node: group.cond_node,
                    validity_id: 0,
                    has_validity: 0,
                    validity_key: 0,
                });
                if state.should_emit(exit, ord, node_ord)
                    && let Some(path) = interner.path(path_id)
                {
                    ordered.push(Rc::new(RuntimeRead {
                        coverage: ReadCoverage::UnknownRegion,
                        path: path.clone(),
                        condition: group.condition.clone(),
                        validity: None,
                    }));
                }
            }
            if single_node {
                self.emitted_groups.insert((group.cond_node, paths_ptr));
            }
        }
    }
}

struct IndexedRead {
    ord: usize,
    node_ord: usize,
    read: Rc<RuntimeRead>,
}

#[derive(Default)]
struct ProjectionInterner {
    pred_by_node: FastIntMap<usize, u32>,
    pred_ordinals: AHashMap<Predicate, u32>,
    pred_sole_node: Vec<Option<usize>>,
    pred_has_multi_node: Vec<bool>,
    path_ids: AHashMap<ValuesPath, u32>,
    paths: Vec<ValuesPath>,
    validity_ids: AHashMap<Validity, u32>,
    structural_ordinals: FastIntMap<(u8, u32, u32, u32), usize>,
    node_ordinals: FastIntMap<(u8, u32, usize, u8, u64), usize>,
    read_ptr_cache: FastIntMap<usize, (usize, usize)>,
    ord_sole_node: Vec<Option<usize>>,
    ord_is_multi: Vec<bool>,
    ord_unknown_pred: Vec<Option<u32>>,
}

impl ProjectionInterner {
    fn structural_len(&self) -> usize {
        self.structural_ordinals.len()
    }

    fn node_len(&self) -> usize {
        self.node_ordinals.len()
    }

    fn path(&self, id: u32) -> Option<&ValuesPath> {
        usize::try_from(id).ok().and_then(|idx| self.paths.get(idx))
    }

    fn pred_has_multi_node(&self, pred_ord: u32) -> bool {
        usize::try_from(pred_ord)
            .ok()
            .and_then(|idx| self.pred_has_multi_node.get(idx).copied())
            .unwrap_or(false)
    }

    fn is_ord_multi(&self, ord: usize) -> bool {
        self.ord_is_multi.get(ord).copied().unwrap_or(false)
            || self
                .ord_unknown_pred
                .get(ord)
                .copied()
                .flatten()
                .is_some_and(|pred_ord| self.pred_has_multi_node(pred_ord))
    }

    fn register_predicate(&mut self, condition: &Predicate) -> (u32, usize) {
        let cond_node = condition.node_id();
        let pred_ord = if let Some(&ord) = self.pred_by_node.get(&cond_node) {
            ord
        } else {
            let ord = if let Some(&existing) = self.pred_ordinals.get(condition) {
                existing
            } else {
                let next = u32::try_from(self.pred_ordinals.len()).unwrap_or(u32::MAX);
                self.pred_ordinals.insert(condition.clone(), next);
                next
            };
            self.pred_by_node.insert(cond_node, ord);
            if let Ok(idx) = usize::try_from(ord) {
                if idx >= self.pred_sole_node.len() {
                    self.pred_sole_node.resize(idx + 1, None);
                    self.pred_has_multi_node.resize(idx + 1, false);
                }
                if let Some(sole) = self.pred_sole_node.get_mut(idx) {
                    match *sole {
                        None => *sole = Some(cond_node),
                        Some(existing) if existing != cond_node => {
                            if let Some(flag) = self.pred_has_multi_node.get_mut(idx) {
                                *flag = true;
                            }
                        }
                        Some(_) => {}
                    }
                }
            }
            ord
        };
        (pred_ord, cond_node)
    }

    fn intern_path(&mut self, path: &ValuesPath) -> u32 {
        if let Some(&id) = self.path_ids.get(path) {
            return id;
        }
        let id = u32::try_from(self.paths.len()).unwrap_or(u32::MAX);
        let owned = path.clone();
        self.paths.push(owned.clone());
        self.path_ids.insert(owned, id);
        id
    }

    fn intern_validity(&mut self, validity: Option<&Validity>) -> (u32, u8, u64) {
        let Some(validity) = validity else {
            return (0, 0, 0);
        };
        let id = if let Some(&existing) = self.validity_ids.get(validity) {
            existing
        } else {
            let next = u32::try_from(self.validity_ids.len() + 1).unwrap_or(u32::MAX);
            self.validity_ids.insert(validity.clone(), next);
            next
        };
        (id, 1, validity.key())
    }

    fn intern_key(&mut self, key: ProjectionReadKey) -> (usize, usize) {
        let ProjectionReadKey {
            coverage,
            path_id,
            pred_ord,
            cond_node,
            validity_id,
            has_validity,
            validity_key,
        } = key;
        let cov_tag = coverage_tag(coverage);
        let next_ord = self.structural_ordinals.len();
        let ord = *self
            .structural_ordinals
            .entry((cov_tag, path_id, pred_ord, validity_id))
            .or_insert(next_ord);
        let next_node = self.node_ordinals.len();
        let node_ord = *self
            .node_ordinals
            .entry((cov_tag, path_id, cond_node, has_validity, validity_key))
            .or_insert(next_node);
        if ord >= self.ord_sole_node.len() {
            self.ord_sole_node.resize(ord + 1, None);
            self.ord_is_multi.resize(ord + 1, false);
            self.ord_unknown_pred.resize(ord + 1, None);
        }
        if let Some(sole) = self.ord_sole_node.get_mut(ord) {
            match *sole {
                None => *sole = Some(node_ord),
                Some(existing) if existing != node_ord => {
                    if let Some(flag) = self.ord_is_multi.get_mut(ord) {
                        *flag = true;
                    }
                }
                Some(_) => {}
            }
        }
        if coverage == ReadCoverage::UnknownRegion
            && has_validity == 0
            && let Some(slot) = self.ord_unknown_pred.get_mut(ord)
        {
            *slot = Some(pred_ord);
        }
        (ord, node_ord)
    }

    fn intern(&mut self, read: &Rc<RuntimeRead>) -> (usize, usize) {
        let ptr = Rc::as_ptr(read) as usize;
        if let Some(&pair) = self.read_ptr_cache.get(&ptr) {
            return pair;
        }
        let (pred_ord, cond_node) = self.register_predicate(&read.condition);
        let path_id = self.intern_path(&read.path);
        let (validity_id, has_validity, validity_key) =
            self.intern_validity(read.validity.as_ref());
        let pair = self.intern_key(ProjectionReadKey {
            coverage: read.coverage,
            path_id,
            pred_ord,
            cond_node,
            validity_id,
            has_validity,
            validity_key,
        });
        self.read_ptr_cache.insert(ptr, pair);
        pair
    }
}

#[derive(Clone, Copy)]
enum ProjectionLogLink {
    Leaf {
        parent: Option<usize>,
    },
    Union {
        left: Option<usize>,
        right: Option<usize>,
    },
}

struct ProjectionDag {
    ids: AHashMap<*const ReadLog, usize>,
    links: Vec<ProjectionLogLink>,
    records: Vec<IndexedRead>,
    record_offsets: Vec<usize>,
    has_multi: Vec<bool>,
}

impl ProjectionDag {
    fn node_records(&self, id: usize) -> &[IndexedRead] {
        let Some(&start) = self.record_offsets.get(id) else {
            return &[];
        };
        let Some(&end) = self.record_offsets.get(id + 1) else {
            return &[];
        };
        self.records.get(start..end).unwrap_or_default()
    }

    fn build<'a>(
        roots: impl IntoIterator<Item = &'a ReadLog>,
        allowed_mask: u16,
        interner: &mut ProjectionInterner,
    ) -> Self {
        let mut stack: Vec<(&'a ReadLog, bool)> = roots
            .into_iter()
            .filter(|log| log.coverages() & allowed_mask != 0)
            .map(|log| (log, false))
            .collect();
        stack.reverse();
        let mut visited = AHashSet::new();
        let mut ids: AHashMap<*const ReadLog, usize> = AHashMap::new();
        let mut links = Vec::new();
        let mut records = Vec::new();
        let mut record_offsets = vec![0_usize];
        while let Some((log, expanded)) = stack.pop() {
            if expanded {
                let id = links.len();
                let link = match log {
                    ReadLog::Empty => ProjectionLogLink::Leaf { parent: None },
                    ReadLog::One { parent, .. } | ReadLog::Batch { parent, .. } => {
                        let parent_id = parent
                            .as_deref()
                            .filter(|child| child.coverages() & allowed_mask != 0)
                            .and_then(|child| ids.get(&std::ptr::from_ref(child)).copied());
                        ProjectionLogLink::Leaf { parent: parent_id }
                    }
                    ReadLog::Union { left, right, .. } => {
                        let left_id = (left.coverages() & allowed_mask != 0)
                            .then(|| ids.get(&std::ptr::from_ref(left.as_ref())).copied())
                            .flatten();
                        let right_id = (right.coverages() & allowed_mask != 0)
                            .then(|| ids.get(&std::ptr::from_ref(right.as_ref())).copied())
                            .flatten();
                        ProjectionLogLink::Union {
                            left: left_id,
                            right: right_id,
                        }
                    }
                };
                if let ReadLog::Batch { paths, .. } = log {
                    records.reserve(paths.len());
                }
                visit_log_reads(log, Some(allowed_mask), |read| {
                    let (ord, node_ord) = interner.intern(&read);
                    records.push(IndexedRead {
                        ord,
                        node_ord,
                        read,
                    });
                });
                links.push(link);
                record_offsets.push(records.len());
                ids.insert(std::ptr::from_ref(log), id);
                continue;
            }
            if log.coverages() & allowed_mask == 0 || !visited.insert(std::ptr::from_ref(log)) {
                continue;
            }
            match log {
                ReadLog::Empty => {}
                ReadLog::One { parent, .. } | ReadLog::Batch { parent, .. } => {
                    stack.push((log, true));
                    if let Some(parent) = parent {
                        stack.push((parent.as_ref(), false));
                    }
                }
                ReadLog::Union { left, right, .. } => {
                    stack.push((log, true));
                    stack.push((right.as_ref(), false));
                    stack.push((left.as_ref(), false));
                }
            }
        }
        let mut has_multi = vec![false; links.len()];
        for (id, link) in links.iter().enumerate() {
            let child_multi = match *link {
                ProjectionLogLink::Leaf { parent } => {
                    parent.is_some_and(|child| has_multi.get(child).copied().unwrap_or(false))
                }
                ProjectionLogLink::Union { left, right } => {
                    left.is_some_and(|child| has_multi.get(child).copied().unwrap_or(false))
                        || right.is_some_and(|child| has_multi.get(child).copied().unwrap_or(false))
                }
            };
            let own_multi = !child_multi
                && record_offsets
                    .get(id)
                    .zip(record_offsets.get(id + 1))
                    .and_then(|(&start, &end)| records.get(start..end))
                    .unwrap_or_default()
                    .iter()
                    .any(|entry| interner.is_ord_multi(entry.ord));
            if let Some(slot) = has_multi.get_mut(id) {
                *slot = child_multi || own_multi;
            }
        }
        Self {
            ids,
            links,
            records,
            record_offsets,
            has_multi,
        }
    }
}

struct ProjectionWalk {
    last_seen: Vec<usize>,
    emitted_node: Vec<bool>,
    fully_emitted: Vec<bool>,
    visit_stamp: Vec<usize>,
    stack: Vec<(usize, bool)>,
}

impl ProjectionWalk {
    fn new(structural_len: usize, node_len: usize, log_len: usize) -> Self {
        Self {
            last_seen: vec![usize::MAX; structural_len],
            emitted_node: vec![false; node_len],
            fully_emitted: vec![false; log_len],
            visit_stamp: vec![usize::MAX; log_len],
            stack: Vec::new(),
        }
    }

    fn should_emit(&mut self, exit: usize, ord: usize, node_ord: usize) -> bool {
        if self.last_seen.len() <= ord {
            self.last_seen.resize(ord + 1, usize::MAX);
        }
        let Some(last_exit) = self.last_seen.get_mut(ord) else {
            return false;
        };
        // The first structural match owns this exit's witness, even if an earlier exit used it.
        let previous = std::mem::replace(last_exit, exit);
        if previous == exit {
            return false;
        }
        if self.emitted_node.len() <= node_ord {
            self.emitted_node.resize(node_ord + 1, false);
        }
        if let Some(emitted) = self.emitted_node.get_mut(node_ord)
            && !*emitted
        {
            *emitted = true;
            return true;
        }
        false
    }

    fn retain(&mut self, exit: usize, entry: &IndexedRead, ordered: &mut Vec<Rc<RuntimeRead>>) {
        if self.should_emit(exit, entry.ord, entry.node_ord) {
            ordered.push(Rc::clone(&entry.read));
        }
    }

    fn walk_log(
        &mut self,
        exit: usize,
        root_id: usize,
        dag: &ProjectionDag,
        ordered: &mut Vec<Rc<RuntimeRead>>,
    ) {
        if self.fully_emitted.get(root_id).copied().unwrap_or(false) {
            return;
        }
        self.stack.clear();
        self.stack.push((root_id, false));
        while let Some((id, expanded)) = self.stack.pop() {
            if expanded {
                for entry in dag.node_records(id) {
                    self.retain(exit, entry, ordered);
                }
                if !dag.has_multi.get(id).copied().unwrap_or(true)
                    && let Some(done) = self.fully_emitted.get_mut(id)
                {
                    *done = true;
                }
                continue;
            }
            if self.fully_emitted.get(id).copied().unwrap_or(false) {
                continue;
            }
            if let Some(stamp) = self.visit_stamp.get_mut(id) {
                if *stamp == exit {
                    continue;
                }
                *stamp = exit;
            }
            let Some(&link) = dag.links.get(id) else {
                continue;
            };
            match link {
                ProjectionLogLink::Leaf { parent } => {
                    self.stack.push((id, true));
                    if let Some(parent_id) = parent {
                        self.stack.push((parent_id, false));
                    }
                }
                ProjectionLogLink::Union { left, right } => {
                    if !dag.has_multi.get(id).copied().unwrap_or(true) {
                        self.stack.push((id, true));
                    }
                    if let Some(right_id) = right {
                        self.stack.push((right_id, false));
                    }
                    if let Some(left_id) = left {
                        self.stack.push((left_id, false));
                    }
                }
            }
        }
    }
}

fn sort_materialized_entries(entries: &ReadEntries) -> MaterializedReads {
    #[cfg(test)]
    let key_count = entries.len();
    if entries.is_empty() {
        return MaterializedReads {
            witnesses: Box::new([]),
            #[cfg(test)]
            key_count: 0,
        };
    }

    // Rank distinct predicates once so sorting compares integer ranks instead of deep predicate trees.
    let mut distinct_conditions: Vec<&Predicate> = entries
        .keys()
        .map(|(_, _, condition)| condition)
        .collect::<AHashSet<_>>()
        .into_iter()
        .collect();
    distinct_conditions.sort();
    let condition_rank: AHashMap<&Predicate, usize> = distinct_conditions
        .into_iter()
        .enumerate()
        .map(|(rank, condition)| (condition, rank))
        .collect();
    let mut ranked: Vec<(ReadCoverage, &ValuesPath, usize, &ReadWitnesses)> = entries
        .iter()
        .map(|((coverage, path, condition), entry)| {
            (
                *coverage,
                path,
                condition_rank.get(condition).copied().unwrap_or(usize::MAX),
                entry,
            )
        })
        .collect();
    ranked.sort_unstable_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| left.1.cmp(right.1))
            .then_with(|| left.2.cmp(&right.2))
    });
    let mut witnesses = Vec::with_capacity(ranked.len());
    for (_, _, _, entry) in ranked {
        match entry {
            ReadWitnesses::Single(read) => witnesses.push(Rc::clone(read)),
            ReadWitnesses::Multiple(reads) => witnesses.extend(reads.iter().cloned()),
        }
    }
    MaterializedReads {
        witnesses: witnesses.into_boxed_slice(),
        #[cfg(test)]
        key_count,
    }
}

fn materialize_logs<'a>(
    roots: impl IntoIterator<Item = &'a ReadLog>,
    coverages: Option<&[ReadCoverage]>,
) -> MaterializedReads {
    sort_materialized_entries(&collect_read_witnesses(roots, coverages))
}

type ReadEntries = AHashMap<(ReadCoverage, ValuesPath, Predicate), ReadWitnesses>;

fn collect_read_witnesses<'a>(
    roots: impl IntoIterator<Item = &'a ReadLog>,
    coverages: Option<&[ReadCoverage]>,
) -> ReadEntries {
    let allowed_mask = coverages.map(coverage_mask);
    let order = collect_log_order(roots, allowed_mask);
    let mut entries = AHashMap::new();
    for log in order {
        visit_log_reads(log, allowed_mask, |read| {
            push_read_witness(&mut entries, read);
        });
    }
    entries
}

fn visit_log_reads(
    log: &ReadLog,
    allowed_mask: Option<u16>,
    mut visit: impl FnMut(Rc<RuntimeRead>),
) {
    match log {
        ReadLog::Empty
        | ReadLog::Union {
            coverages: _,
            left: _,
            right: _,
        } => {}
        ReadLog::One {
            coverages: _,
            parent: _,
            read,
        } => {
            if allowed_mask.is_none_or(|mask| mask & coverage_bit(read.coverage) != 0) {
                visit(Rc::clone(read));
            }
        }
        ReadLog::Batch {
            coverages: _,
            parent: _,
            coverage,
            paths,
            condition,
            validity,
        } => {
            if allowed_mask.is_none_or(|mask| mask & coverage_bit(*coverage) != 0) {
                for path in paths {
                    visit(Rc::new(RuntimeRead {
                        coverage: *coverage,
                        path: path.clone(),
                        condition: condition.clone(),
                        validity: validity.clone(),
                    }));
                }
            }
        }
    }
}

type RegionGroupKey<'a> = (&'a Predicate, u64, *const super::Arena);

pub(super) struct RegionProjection<'a> {
    groups: BTreeMap<RegionGroupKey<'a>, Vec<&'a super::HeapVersion>>,
    pub(super) distinct_guard_nodes: AHashSet<&'a Predicate>,
}

impl<'a> RegionProjection<'a> {
    pub(super) fn conditions(&self) -> impl Iterator<Item = &'a Predicate> + '_ {
        self.groups.keys().map(|(condition, _, _)| *condition)
    }

    pub(super) fn retain(&mut self, mut include: impl FnMut(&Predicate) -> bool) {
        self.groups
            .retain(|(condition, _, _), _| include(condition));
    }

    pub(super) fn visit(self, mut visit: impl FnMut(&'a Predicate, &BTreeSet<ValuesPath>)) {
        self.visit_rc(|condition, paths| visit(condition, &paths));
    }

    fn visit_rc(self, mut visit: impl FnMut(&'a Predicate, Rc<BTreeSet<ValuesPath>>)) {
        for ((condition, _generation, _arena), mut roots) in self.groups {
            roots.sort_unstable_by_key(|root| root.id.ordinal);
            roots.dedup_by_key(|root| root.id.ordinal);
            if let Some(first) = roots.first() {
                visit(
                    condition,
                    super::heap_regions::projected_paths(&first.input_paths, &roots),
                );
            }
        }
    }
}

impl FromIterator<RuntimeRead> for ReadSet {
    fn from_iter<T: IntoIterator<Item = RuntimeRead>>(iter: T) -> Self {
        let mut result = Self::default();
        for entry in iter {
            result.insert(entry);
        }
        result
    }
}

impl PartialEq for ReadSet {
    fn eq(&self, other: &Self) -> bool {
        self.iter().eq(other.iter())
    }
}

impl Eq for ReadSet {}

impl<'a> IntoIterator for &'a ReadSet {
    type Item = &'a RuntimeRead;
    type IntoIter = ReadIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

pub(super) struct ReadIter<'a>(std::slice::Iter<'a, Rc<RuntimeRead>>);

impl<'a> Iterator for ReadIter<'a> {
    type Item = &'a RuntimeRead;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(Rc::as_ref)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl ExactSizeIterator for ReadIter<'_> {}

#[cfg(test)]
#[path = "../tests/persistent_read_set.rs"]
mod tests;
