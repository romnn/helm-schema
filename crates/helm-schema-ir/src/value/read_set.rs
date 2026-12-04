use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use ahash::{AHashMap, AHashSet};
use helm_schema_core::{Predicate, Validity, ValuesPath};

use super::{ReadCoverage, RuntimeRead};

fn coverage_bit(coverage: ReadCoverage) -> u16 {
    match coverage {
        ReadCoverage::ExactPath => 1 << 0,
        ReadCoverage::UnknownRegion => 1 << 1,
        ReadCoverage::DefaultFallback => 1 << 2,
        ReadCoverage::RootMergeFallback => 1 << 3,
        ReadCoverage::OpaqueValuesRoot => 1 << 4,
        ReadCoverage::SerializedInfluence => 1 << 5,
        ReadCoverage::MemberHost { allows_nil: false } => 1 << 6,
        ReadCoverage::MemberHost { allows_nil: true } => 1 << 7,
        ReadCoverage::MapArgument { allows_nil: false } => 1 << 8,
        ReadCoverage::MapArgument { allows_nil: true } => 1 << 9,
    }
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
        let mut groups = BTreeMap::<_, Vec<_>>::new();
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
                    if !include(condition) {
                        continue;
                    }
                    match groups.entry((condition, heap.input_paths.id(), heap.arena.as_ptr())) {
                        std::collections::btree_map::Entry::Vacant(group) => {
                            group.insert(vec![heap.as_ref()]);
                        }
                        std::collections::btree_map::Entry::Occupied(mut group) => {
                            let (representative, _, _) = group.key();
                            if representative.node_id() != condition.node_id() {
                                distinct_guard_nodes.insert(condition);
                            }
                            group.get_mut().push(heap.as_ref());
                        }
                    }
                }
                CoverageRequest::Union { yes, no } => {
                    pending.extend([no.as_ref(), yes.as_ref()]);
                }
            }
        }
        RegionProjection {
            groups,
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
        let coverages = [
            ReadCoverage::ExactPath,
            ReadCoverage::UnknownRegion,
            ReadCoverage::DefaultFallback,
            ReadCoverage::SerializedInfluence,
        ];
        let allowed = Some(coverage_mask(&coverages));
        let mut indexed = AHashMap::<_, Box<[_]>>::new();
        let mut ordinals = AHashMap::new();
        let mut last_seen = Vec::new();
        let mut seen_nodes = AHashSet::new();
        let mut witnesses = Vec::new();
        let mut ordered = Vec::new();
        for (exit, set) in sets.into_iter().enumerate() {
            let mut retain = |ordinal, read: &Rc<RuntimeRead>| {
                if last_seen.len() <= ordinal {
                    last_seen.resize(ordinal + 1, usize::MAX);
                }
                let Some(last_exit) = last_seen.get_mut(ordinal) else {
                    return;
                };
                // The first structural match owns this exit's witness, even if an earlier exit used it.
                let previous = std::mem::replace(last_exit, exit);
                if previous != exit
                    && seen_nodes.insert((
                        read.coverage,
                        read.path.clone(),
                        read.condition.node_id(),
                        read.validity.as_ref().map(Validity::key),
                    ))
                {
                    ordered.push(Rc::clone(read));
                }
            };
            for log in collect_log_order(set.log.as_deref(), allowed) {
                let records = indexed.entry(std::ptr::from_ref(log)).or_insert_with(|| {
                    let mut records = Vec::new();
                    visit_log_reads(log, allowed, |read| {
                        let next = ordinals.len();
                        let ordinal = *ordinals.entry(Rc::clone(&read)).or_insert(next);
                        records.push((ordinal, read));
                    });
                    records.into_boxed_slice()
                });
                for (ordinal, read) in records.iter() {
                    retain(*ordinal, read);
                }
            }
            Self::regions([set], &include_region).visit(|condition, paths| {
                for path in paths {
                    let read = Rc::new(RuntimeRead {
                        coverage: ReadCoverage::UnknownRegion,
                        path: path.clone(),
                        condition: condition.clone(),
                        validity: None,
                    });
                    let next = ordinals.len();
                    let ordinal = *ordinals.entry(Rc::clone(&read)).or_insert(next);
                    retain(ordinal, &read);
                }
            });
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
        for ((condition, _generation, _arena), mut roots) in self.groups {
            roots.sort_unstable_by_key(|root| root.id.ordinal);
            roots.dedup_by_key(|root| root.id.ordinal);
            if let Some(first) = roots.first() {
                visit(
                    condition,
                    &super::heap_regions::projected_paths(&first.input_paths, &roots),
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
