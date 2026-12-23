use std::collections::{BTreeMap, BTreeSet};

use ahash::{AHashMap, AHashSet};

use crate::contract::ContractUse;
use crate::{Guard, ResourceRef, ValueKind, YamlPath};
use helm_schema_core::{GuardDnf, Predicate};

/// Finalizes primary and dependency claims through one normalization pipeline.
///
/// Every pass partitions independently by `(source_expr, path)` (the first two
/// keys of [`contract_use_base_cmp`]), so rows are normalized and compacted one
/// group at a time without materializing every chart site's expanded disjuncts
/// simultaneously.
#[tracing::instrument(skip_all)]
pub(crate) fn normalize_contract_uses(
    uses: Vec<ContractUse>,
    dependency_uses: Vec<ContractUse>,
) -> Vec<ContractUse> {
    let mut groups: BTreeMap<
        (helm_schema_core::ValuesPath, YamlPath),
        (Vec<ContractUse>, Vec<ContractUse>),
    > = BTreeMap::new();
    for contract_use in uses {
        groups
            .entry((contract_use.source_expr.clone(), contract_use.path.clone()))
            .or_default()
            .0
            .push(contract_use);
    }
    for contract_use in dependency_uses {
        groups
            .entry((contract_use.source_expr.clone(), contract_use.path.clone()))
            .or_default()
            .1
            .push(contract_use);
    }
    let mut out = Vec::new();
    let mut folded = AHashMap::<Vec<GuardDnf>, GuardDnf>::new();
    for (_, (mut group_uses, mut group_dependency_uses)) in groups {
        normalize_site_group(&mut group_uses, &mut group_dependency_uses, &mut folded);
        out.append(&mut group_uses);
    }
    out
}

fn normalize_site_group(
    uses: &mut Vec<ContractUse>,
    dependency_uses: &mut Vec<ContractUse>,
    folded: &mut AHashMap<Vec<GuardDnf>, GuardDnf>,
) {
    canonicalize_contract_use_inputs(uses);
    dedup_exact_contract_uses(uses);
    expand_condition_disjuncts(uses);
    dedup_exact_contract_uses(uses);

    drop_default_guard_subsumed_duplicates(uses);
    drop_self_truthy_subsumed_duplicates(uses);
    if merge_pathless_resource_variants(uses) {
        drop_self_truthy_subsumed_duplicates(uses);
    }
    canonicalize_expanded_contract_uses(uses);

    canonicalize_contract_use_inputs(dependency_uses);
    dedup_exact_contract_uses(dependency_uses);
    expand_condition_disjuncts(dependency_uses);
    dedup_exact_contract_uses(dependency_uses);
    drop_self_truthy_subsumed_duplicates(dependency_uses);
    canonicalize_expanded_contract_uses(dependency_uses);
    uses.append(dependency_uses);

    drop_default_guard_subsumed_duplicates(uses);
    drop_self_truthy_subsumed_duplicates(uses);
    canonicalize_expanded_contract_uses(uses);
    compact_contract_uses_with(uses, folded);
}

/// Removes byte-for-byte identical rows while preserving first-appearance order.
#[tracing::instrument(skip_all)]
fn dedup_exact_contract_uses(uses: &mut Vec<ContractUse>) {
    if uses.len() < 2 {
        return;
    }
    let mut seen = AHashSet::with_capacity(uses.len().min(65_536));
    let keep: Vec<bool> = uses
        .iter()
        .map(|contract_use| seen.insert(contract_use))
        .collect();
    drop(seen);
    let mut iter = keep.into_iter();
    uses.retain(|_| iter.next().unwrap_or(true));
}

/// Canonicalize contract claims without dropping semantically distinct rows.
///
/// Tests and expert callers use this when they provide already-structured
/// claims and need deterministic ordering without losing raw evidence such as
/// one nullable and one non-nullable render site.
#[tracing::instrument(skip_all)]
pub(crate) fn canonicalize_contract_uses(uses: &mut Vec<ContractUse>) {
    canonicalize_contract_use_inputs(uses);
    expand_condition_disjuncts(uses);
    canonicalize_expanded_contract_uses(uses);
    compact_contract_uses(uses);
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct RowRanks {
    source: u32,
    path: u32,
    condition: u32,
}

fn rank_distinct<'a, T: Eq + std::hash::Hash + Ord + ?Sized + 'a>(
    items: impl Iterator<Item = &'a T> + Clone,
) -> Vec<u32> {
    let mut distinct: Vec<&'a T> = items
        .clone()
        .collect::<ahash::AHashSet<_>>()
        .into_iter()
        .collect();
    distinct.sort_unstable();
    let rank_by_item: ahash::AHashMap<&'a T, u32> = distinct
        .into_iter()
        .enumerate()
        .map(|(rank, item)| (item, u32::try_from(rank).unwrap_or(u32::MAX)))
        .collect();
    items
        .map(|item| rank_by_item.get(item).copied().unwrap_or(u32::MAX))
        .collect()
}

#[tracing::instrument(skip_all)]
fn canonicalize_expanded_contract_uses(uses: &mut Vec<ContractUse>) {
    canonicalize_contract_use_inputs(uses);
    if uses.len() <= 1 {
        return;
    }
    // `source_expr`, `path`, and `condition` repeat heavily across rows.
    // Ranking each distinct value once turns string/path/DNF comparisons into
    // integer comparisons while preserving the exact total order.
    let source_ranks = rank_distinct(uses.iter().map(|contract_use| &contract_use.source_expr));
    let path_ranks = rank_distinct(
        uses.iter()
            .map(|contract_use| contract_use.path.0.as_slice()),
    );
    let condition_ranks = rank_distinct(uses.iter().map(|contract_use| &contract_use.condition));
    let mut order: Vec<(RowRanks, usize)> = source_ranks
        .into_iter()
        .zip(path_ranks)
        .zip(condition_ranks)
        .enumerate()
        .map(|(index, ((source, path), condition))| {
            (
                RowRanks {
                    source,
                    path,
                    condition,
                },
                index,
            )
        })
        .collect();
    order.sort_by(|&(left_ranks, left_idx), &(right_ranks, right_idx)| {
        let (Some(left), Some(right)) = (uses.get(left_idx), uses.get(right_idx)) else {
            return left_idx.cmp(&right_idx);
        };
        contract_use_base_cmp_ranked(left, left_ranks, right, right_ranks)
            .then_with(|| left_ranks.condition.cmp(&right_ranks.condition))
            // Equal semantic rows can carry different row-scoped flags.
            // Preserve the legacy full-row winner without re-comparing deep condition/validity.
            .then_with(|| left.provenance.cmp(&right.provenance))
            .then_with(|| left.stringified.cmp(&right.stringified))
            .then_with(|| left.nil_omitting.cmp(&right.nil_omitting))
    });

    let kept = dedup_ordered_contract_uses(uses, &order);
    reorder_kept_contract_uses(uses, &kept);
}

fn dedup_ordered_contract_uses(
    uses: &mut [ContractUse],
    order: &[(RowRanks, usize)],
) -> Vec<usize> {
    let mut kept = Vec::with_capacity(order.len());
    let mut last: Option<(RowRanks, usize)> = None;
    for &(ranks, idx) in order {
        if let Some((prev_ranks, prev_idx)) = last
            && prev_ranks == ranks
            && prev_idx != idx
        {
            let (low, high) = if prev_idx < idx {
                (prev_idx, idx)
            } else {
                (idx, prev_idx)
            };
            let (left, right) = uses.split_at_mut(high);
            let (existing, current) = if prev_idx < idx {
                (left.get_mut(low), right.first_mut())
            } else {
                (right.first_mut(), left.get_mut(low))
            };
            if let (Some(existing), Some(current)) = (existing, current)
                && contract_use_base_cmp_after_path(existing, current, || std::cmp::Ordering::Equal)
                    .is_eq()
            {
                let incoming = std::mem::take(&mut current.provenance);
                merge_contract_use_provenance(existing, incoming);
                continue;
            }
        }
        kept.push(idx);
        last = Some((ranks, idx));
    }
    kept
}

fn reorder_kept_contract_uses(uses: &mut Vec<ContractUse>, kept: &[usize]) {
    if kept.len() == uses.len() && kept.iter().enumerate().all(|(pos, &src)| pos == src) {
        return;
    }
    if kept.windows(2).all(|pair| matches!(pair, [a, b] if a < b)) {
        for (write, &read) in kept.iter().enumerate() {
            if write != read {
                uses.swap(write, read);
            }
        }
        uses.truncate(kept.len());
        return;
    }
    let mut slots: Vec<Option<ContractUse>> = std::mem::take(uses).into_iter().map(Some).collect();
    let mut result = Vec::with_capacity(kept.len());
    for &src in kept {
        if let Some(row) = slots.get_mut(src).and_then(Option::take) {
            result.push(row);
        }
    }
    *uses = result;
}

#[tracing::instrument(skip_all)]
fn compact_contract_uses(uses: &mut Vec<ContractUse>) {
    let mut folded = AHashMap::<Vec<GuardDnf>, GuardDnf>::new();
    compact_contract_uses_with(uses, &mut folded);
}

fn compact_contract_uses_with(
    uses: &mut Vec<ContractUse>,
    folded: &mut AHashMap<Vec<GuardDnf>, GuardDnf>,
) {
    if uses.len() <= 1 {
        canonicalize_contract_use_inputs(uses);
        return;
    }
    let mut write = 0_usize;
    let mut conditions = Vec::new();
    let mut provenance_dirty = false;
    let mut finish = |row: &mut ContractUse, conditions: &mut Vec<GuardDnf>| {
        if conditions.is_empty() {
            return;
        }
        if let Some(condition) = folded.get(conditions) {
            row.condition = condition.clone();
            conditions.clear();
            return;
        }
        let condition = GuardDnf::union_all(conditions.iter());
        row.condition = condition.clone();
        if folded.len() < 4096 {
            folded.insert(std::mem::take(conditions), condition);
        } else {
            conditions.clear();
        }
    };
    for read in 0..uses.len() {
        if write > 0 {
            let (prefix, suffix) = uses.split_at_mut(read);
            if let (Some(existing), Some(current)) = (prefix.get_mut(write - 1), suffix.first_mut())
            {
                if contract_use_base_cmp(existing, current).is_eq() {
                    if conditions.is_empty() {
                        conditions.push(existing.condition.clone());
                    }
                    conditions.push(std::mem::replace(&mut current.condition, GuardDnf::never()));
                    if !current.provenance.is_empty() && existing.provenance != current.provenance {
                        existing.provenance.append(&mut current.provenance);
                        provenance_dirty = true;
                    }
                    continue;
                }
                finish(existing, &mut conditions);
                if provenance_dirty {
                    existing.canonicalize();
                    provenance_dirty = false;
                }
            }
        }
        if write != read {
            uses.swap(write, read);
        }
        write += 1;
    }
    if write > 0
        && let Some(existing) = uses.get_mut(write - 1)
    {
        finish(existing, &mut conditions);
        if provenance_dirty {
            existing.canonicalize();
        }
    }
    uses.truncate(write);
}

fn canonicalize_contract_use_inputs(uses: &mut [ContractUse]) {
    for contract_use in uses {
        contract_use.canonicalize();
    }
}

#[tracing::instrument(skip_all)]
fn merge_pathless_resource_variants(uses: &mut Vec<ContractUse>) -> bool {
    if uses
        .iter()
        .filter(|contract_use| contract_use.path.0.is_empty())
        .take(2)
        .count()
        < 2
    {
        return false;
    }
    let mut merged: Vec<ContractUse> = Vec::with_capacity(uses.len());
    #[derive(PartialEq, Eq, Hash)]
    struct PathlessIdentity {
        source_expr: helm_schema_core::ValuesPath,
        kind: ValueKind,
        predicates: BTreeSet<Predicate>,
        validity: Option<helm_schema_core::Validity>,
        placement: helm_schema_core::PlainScalarPlacement,
        text_preimage: Option<helm_schema_core::TextPreimage>,
    }
    let mut pathless_index_by_identity: AHashMap<PathlessIdentity, usize> = AHashMap::new();
    let mut changed = false;

    for mut contract_use in std::mem::take(uses) {
        if contract_use.path.0.is_empty() {
            let key = PathlessIdentity {
                source_expr: contract_use.source_expr.clone(),
                kind: contract_use.kind,
                predicates: contract_predicates(&contract_use)
                    .cloned()
                    .unwrap_or_default(),
                validity: contract_use.validity.clone(),
                placement: contract_use.plain_scalar_placement,
                text_preimage: contract_use.text_preimage.clone(),
            };
            if let Some(existing) = pathless_index_by_identity
                .get(&key)
                .and_then(|index| merged.get_mut(*index))
                && (existing.resource.is_none()
                    || contract_use.resource.is_none()
                    || existing.resource == contract_use.resource)
            {
                if existing.resource.is_none() {
                    existing.resource = contract_use.resource.take();
                }
                merge_contract_use_provenance(existing, contract_use.provenance);
                changed = true;
                continue;
            }
            pathless_index_by_identity.insert(key, merged.len());
        }
        merged.push(contract_use);
    }

    *uses = merged;
    changed
}

#[tracing::instrument(skip_all)]
pub(crate) fn drop_default_guard_subsumed_duplicates(uses: &mut Vec<ContractUse>) {
    let defaulted_render_sites: AHashSet<_> = uses
        .iter()
        .filter(|contract_use| has_self_default_guard(contract_use))
        .map(render_site)
        .collect();
    if defaulted_render_sites.is_empty() {
        return;
    }
    let keep = uses
        .iter()
        .map(|contract_use| {
            has_self_default_guard(contract_use)
                || !defaulted_render_sites.contains(&render_site(contract_use))
        })
        .collect::<Vec<_>>();
    drop(defaulted_render_sites);
    let mut keep = keep.into_iter();
    uses.retain(|_| keep.next().unwrap_or(true));
}

/// Clears the keep flag of every row in one render-site bucket that a
/// strictly stronger row of the same bucket subsumes.
struct SubsumptionRow {
    use_index: usize,
    prov_id: Option<usize>,
    can_wildcard_prov: bool,
    has_self_default: bool,
    has_self_truthy: bool,
    ids: Vec<usize>,
    non_truthy_ids: Vec<usize>,
}

#[derive(Default)]
struct ProvenanceIndex {
    self_truthy_rows: Vec<usize>,
    self_truthy_postings: AHashMap<usize, Vec<usize>>,
    by_non_truthy: AHashMap<Vec<usize>, Vec<usize>>,
}

impl ProvenanceIndex {
    fn insert_candidate(&mut self, local_index: usize, row: &SubsumptionRow) {
        if row.has_self_truthy {
            self.self_truthy_rows.push(local_index);
            for &id in &row.ids {
                self.self_truthy_postings
                    .entry(id)
                    .or_default()
                    .push(local_index);
            }
        }
        self.by_non_truthy
            .entry(row.non_truthy_ids.clone())
            .or_default()
            .push(local_index);
    }

    fn has_self_truthy_superset(&self, row: &SubsumptionRow, rows: &[SubsumptionRow]) -> bool {
        if row.has_self_truthy || self.self_truthy_rows.is_empty() {
            return false;
        }
        if row.ids.is_empty() {
            return true;
        }
        let mut smallest: Option<&[usize]> = None;
        for &id in &row.ids {
            let Some(posting) = self.self_truthy_postings.get(&id) else {
                return false;
            };
            if smallest.is_none_or(|best| posting.len() < best.len()) {
                smallest = Some(posting.as_slice());
            }
        }
        let Some(candidates) = smallest else {
            return false;
        };
        candidates.iter().any(|&other_local| {
            rows.get(other_local).is_some_and(|other| {
                other.ids.len() > row.ids.len()
                    && sorted_predicate_ids_are_subset(&row.ids, &other.ids)
            })
        })
    }

    fn has_longer_non_truthy(&self, row: &SubsumptionRow, rows: &[SubsumptionRow]) -> bool {
        self.by_non_truthy
            .get(&row.non_truthy_ids)
            .is_some_and(|candidates| {
                candidates.iter().any(|&other_local| {
                    rows.get(other_local)
                        .is_some_and(|other| other.ids.len() > row.ids.len())
                })
            })
    }

    fn has_truthy_parent_superset(
        &self,
        row: &SubsumptionRow,
        allowed_ancestors: &[usize],
        rows: &[SubsumptionRow],
    ) -> bool {
        if allowed_ancestors.is_empty() {
            return false;
        }
        let Some(candidates) = self.by_non_truthy.get(&row.non_truthy_ids) else {
            return false;
        };
        candidates.iter().any(|&other_local| {
            rows.get(other_local).is_some_and(|other| {
                other.ids.len() > row.ids.len()
                    && sorted_extra_ids_all_allowed(&row.ids, &other.ids, allowed_ancestors)
            })
        })
    }
}

struct SubsumptionBucket<'a> {
    rows: Vec<SubsumptionRow>,
    truthy_paths: Vec<Option<&'a helm_schema_core::ValuesPath>>,
    truthy_path_to_id: AHashMap<&'a helm_schema_core::ValuesPath, usize>,
    prov_count: usize,
    needs_wildcard_prov: bool,
}

fn build_subsumption_bucket<'a>(
    uses: &'a [ContractUse],
    indices: &[usize],
    source_path: &helm_schema_core::ValuesPath,
) -> SubsumptionBucket<'a> {
    let mut predicate_id_by_ref: AHashMap<&'a Predicate, usize> = AHashMap::new();
    let mut truthy_paths: Vec<Option<&'a helm_schema_core::ValuesPath>> = Vec::new();
    let mut truthy_path_to_id: AHashMap<&'a helm_schema_core::ValuesPath, usize> = AHashMap::new();
    let mut prov_ids: AHashMap<&'a [crate::ContractProvenance], usize> = AHashMap::new();
    let mut needs_wildcard_prov = false;
    let mut rows = Vec::with_capacity(indices.len());

    for &index in indices {
        let Some(contract_use) = uses.get(index) else {
            continue;
        };
        let prov_id = if contract_use.provenance.is_empty() {
            None
        } else {
            let next = prov_ids.len();
            Some(
                *prov_ids
                    .entry(contract_use.provenance.as_slice())
                    .or_insert(next),
            )
        };
        let can_wildcard_prov =
            contract_use.provenance.is_empty() && contract_use.resource.is_some();
        needs_wildcard_prov |= can_wildcard_prov;
        let predicates = contract_predicates(contract_use);
        let mut ids = Vec::with_capacity(predicates.map_or(0, BTreeSet::len));
        let mut non_truthy_ids = Vec::new();
        let mut has_self_default = false;
        for predicate in predicates.into_iter().flatten() {
            let id = if let Some(&existing) = predicate_id_by_ref.get(predicate) {
                existing
            } else {
                let next = truthy_paths.len();
                predicate_id_by_ref.insert(predicate, next);
                let truthy_path = match predicate.kind() {
                    helm_schema_core::PredicateKind::Guard(Guard::Truthy { path }) => {
                        truthy_path_to_id.insert(path, next);
                        Some(path)
                    }
                    _ => None,
                };
                truthy_paths.push(truthy_path);
                next
            };
            if matches!(
                predicate.kind(),
                helm_schema_core::PredicateKind::Guard(Guard::Default { path })
                    if path == source_path
            ) {
                has_self_default = true;
            }
            ids.push(id);
            if truthy_paths.get(id).copied().flatten().is_none() {
                non_truthy_ids.push(id);
            }
        }
        ids.sort_unstable();
        non_truthy_ids.sort_unstable();
        rows.push(SubsumptionRow {
            use_index: index,
            prov_id,
            can_wildcard_prov,
            has_self_default,
            has_self_truthy: false,
            ids,
            non_truthy_ids,
        });
    }

    if let Some(target_id) = truthy_path_to_id.get(source_path).copied() {
        for row in &mut rows {
            row.has_self_truthy = row.ids.binary_search(&target_id).is_ok();
        }
    }

    SubsumptionBucket {
        rows,
        truthy_paths,
        truthy_path_to_id,
        prov_count: prov_ids.len(),
        needs_wildcard_prov,
    }
}

/// A witness must carry provenance, agree on provenance with the row it
/// subsumes, hold a superset of its predicates, and add either the source
/// path's own truthiness or truthy parents of it.
fn mark_bucket_subsumed_rows(uses: &[ContractUse], indices: &[usize], keep: &mut [bool]) {
    let Some(first_index) = indices.first().copied() else {
        return;
    };
    let Some(source_path) = uses
        .get(first_index)
        .map(|contract_use| &contract_use.source_expr)
    else {
        return;
    };
    if !indices.iter().any(|&index| {
        uses.get(index)
            .is_some_and(|row| !row.provenance.is_empty())
    }) {
        return;
    }

    let SubsumptionBucket {
        rows,
        truthy_paths,
        truthy_path_to_id,
        prov_count,
        needs_wildcard_prov,
    } = build_subsumption_bucket(uses, indices, source_path);

    let mut per_prov: Vec<ProvenanceIndex> = (0..prov_count)
        .map(|_| ProvenanceIndex::default())
        .collect();
    let mut all_prov = ProvenanceIndex::default();
    for (local_index, row) in rows.iter().enumerate() {
        let Some(prov_id) = row.prov_id else {
            continue;
        };
        if let Some(index) = per_prov.get_mut(prov_id) {
            index.insert_candidate(local_index, row);
        }
        if needs_wildcard_prov {
            all_prov.insert_candidate(local_index, row);
        }
    }

    let truthy_ancestors: Vec<Vec<usize>> = if truthy_path_to_id.is_empty() {
        Vec::new()
    } else {
        truthy_paths
            .iter()
            .map(|path| {
                let Some(child_path) = path else {
                    return Vec::new();
                };
                let mut ancestors = Vec::new();
                let mut cursor = child_path.parent();
                while let Some(parent) = cursor {
                    if let Some(&parent_id) = truthy_path_to_id.get(&parent) {
                        ancestors.push(parent_id);
                    }
                    cursor = parent.parent();
                }
                ancestors
            })
            .collect()
    };

    let mut allowed_ancestors: Vec<usize> = Vec::new();
    let mut ancestor_seen: AHashSet<usize> = AHashSet::new();
    for row in &rows {
        if row.has_self_default {
            continue;
        }
        let target_index = if let Some(prov_id) = row.prov_id {
            per_prov.get(prov_id)
        } else if row.can_wildcard_prov {
            Some(&all_prov)
        } else {
            None
        };
        let Some(target_index) = target_index else {
            continue;
        };
        let mut subsumed = target_index.has_self_truthy_superset(row, &rows);
        if !subsumed
            && !truthy_ancestors.is_empty()
            && target_index.has_longer_non_truthy(row, &rows)
        {
            allowed_ancestors.clear();
            ancestor_seen.clear();
            for &id in &row.ids {
                let Some(ancestors) = truthy_ancestors.get(id) else {
                    continue;
                };
                for &parent_id in ancestors {
                    if ancestor_seen.insert(parent_id) {
                        allowed_ancestors.push(parent_id);
                    }
                }
            }
            allowed_ancestors.sort_unstable();
            subsumed = target_index.has_truthy_parent_superset(row, &allowed_ancestors, &rows);
        }
        if subsumed && let Some(flag) = keep.get_mut(row.use_index) {
            *flag = false;
        }
    }
}

#[tracing::instrument(skip_all)]
pub(crate) fn drop_self_truthy_subsumed_duplicates(uses: &mut Vec<ContractUse>) {
    // Subsumption only compares rows sharing one render site.
    let mut buckets: AHashMap<RenderSite<'_>, Vec<usize>> = AHashMap::new();
    for (index, contract_use) in uses.iter().enumerate() {
        buckets
            .entry(render_site(contract_use))
            .or_default()
            .push(index);
    }

    let mut keep = vec![true; uses.len()];
    for indices in buckets.values() {
        if indices.len() < 2
            || !indices.iter().any(|&index| {
                uses.get(index)
                    .is_some_and(|row| !row.provenance.is_empty())
            })
        {
            continue;
        }
        mark_bucket_subsumed_rows(uses, indices, &mut keep);
    }

    let mut index = 0;
    uses.retain(|_| {
        let kept = keep.get(index).copied().unwrap_or(true);
        index += 1;
        kept
    });
}

fn sorted_predicate_ids_are_subset(predicates: &[usize], other_predicates: &[usize]) -> bool {
    let mut other_iter = other_predicates.iter().copied();
    for &needed in predicates {
        loop {
            match other_iter.next() {
                Some(candidate) if candidate == needed => break,
                Some(candidate) if candidate < needed => {}
                Some(_) | None => return false,
            }
        }
    }
    true
}

fn sorted_extra_ids_all_allowed(
    predicates: &[usize],
    other_predicates: &[usize],
    allowed_ancestors: &[usize],
) -> bool {
    let mut pred_index = 0_usize;
    let mut allowed_index = 0_usize;
    for &candidate in other_predicates {
        if let Some(&needed) = predicates.get(pred_index) {
            if candidate == needed {
                pred_index += 1;
                continue;
            }
            if candidate > needed {
                return false;
            }
        }
        while allowed_ancestors
            .get(allowed_index)
            .is_some_and(|&allowed| allowed < candidate)
        {
            allowed_index += 1;
        }
        if allowed_ancestors.get(allowed_index) != Some(&candidate) {
            return false;
        }
    }
    pred_index == predicates.len()
}

#[cfg(test)]
fn extra_predicates_are_truthy_parents(
    predicates: &BTreeSet<Predicate>,
    other_predicates: &BTreeSet<Predicate>,
) -> bool {
    other_predicates
        .iter()
        .filter(|predicate| !predicates.contains(predicate))
        .all(|predicate| {
            let helm_schema_core::PredicateKind::Guard(Guard::Truthy { path: parent }) =
                predicate.kind()
            else {
                return false;
            };
            predicates.iter().any(|existing| {
                matches!(
                    existing.kind(),
                    helm_schema_core::PredicateKind::Guard(Guard::Truthy { path: child })
                        if child.is_descendant_of(parent)
                )
            })
        })
}

#[derive(PartialEq, Eq, Hash)]
struct RenderSite<'a> {
    source_expr: &'a helm_schema_core::ValuesPath,
    path: &'a YamlPath,
    kind: ValueKind,
    resource: Option<&'a ResourceRef>,
    placement: helm_schema_core::PlainScalarPlacement,
    text_preimage: Option<&'a helm_schema_core::TextPreimage>,
    split_segment: Option<&'a helm_schema_core::SplitSegmentUse>,
    read_condition: Option<&'a helm_schema_core::GuardDnf>,
    validity: Option<&'a helm_schema_core::Validity>,
}

fn render_site(contract_use: &ContractUse) -> RenderSite<'_> {
    RenderSite {
        source_expr: &contract_use.source_expr,
        path: &contract_use.path,
        kind: contract_use.kind,
        resource: contract_use.resource.as_ref(),
        placement: contract_use.plain_scalar_placement,
        text_preimage: contract_use.text_preimage.as_ref(),
        split_segment: contract_use.split_segment.as_ref(),
        read_condition: (contract_use.kind == ValueKind::WidenedDependency)
            .then_some(&contract_use.condition),
        validity: contract_use.validity.as_ref(),
    }
}

fn has_self_default_guard(contract_use: &ContractUse) -> bool {
    let source_path = &contract_use.source_expr;
    contract_predicates(contract_use)
        .is_some_and(|predicates| predicates.iter().any(|predicate| matches!(predicate.kind(), helm_schema_core::PredicateKind::Guard(Guard::Default { path }) if path == source_path)))
}

fn contract_predicates(contract_use: &ContractUse) -> Option<&BTreeSet<Predicate>> {
    contract_use.condition.disjuncts().iter().next()
}

#[tracing::instrument(skip_all)]
fn expand_condition_disjuncts(uses: &mut Vec<ContractUse>) {
    let mut total = 0_usize;
    let mut needs_expand = false;
    for contract_use in uses.iter() {
        let len = contract_use.condition.disjuncts().len();
        if len > 1 {
            needs_expand = true;
            total += len;
        } else {
            total += 1;
        }
    }
    if !needs_expand {
        return;
    }
    let mut expanded = Vec::with_capacity(total);
    // Intern each single-conjunction DNF once so expanded rows share one Arc per distinct disjunct.
    let mut single_by_conjunction: AHashMap<BTreeSet<Predicate>, GuardDnf> = AHashMap::new();
    let mut disjuncts_by_dnf: AHashMap<GuardDnf, Vec<GuardDnf>> = AHashMap::new();
    for mut contract_use in std::mem::take(uses) {
        let len = contract_use.condition.disjuncts().len();
        if len == 0 {
            expanded.push(contract_use);
            continue;
        }
        if len == 1 {
            if let Some(conjunction) = contract_use.condition.disjuncts().iter().next() {
                if let Some(shared) = single_by_conjunction.get(conjunction) {
                    contract_use.condition = shared.clone();
                } else {
                    single_by_conjunction
                        .insert(conjunction.clone(), contract_use.condition.clone());
                }
            }
            expanded.push(contract_use);
            continue;
        }
        let conditions = disjuncts_by_dnf
            .entry(contract_use.condition.clone())
            .or_insert_with(|| {
                contract_use
                    .condition
                    .disjuncts()
                    .iter()
                    .map(|conjunction| {
                        single_by_conjunction
                            .entry(conjunction.clone())
                            .or_insert_with(|| {
                                GuardDnf::from_conjunction(conjunction.iter().cloned())
                            })
                            .clone()
                    })
                    .collect()
            });
        for condition in conditions {
            let mut branch = contract_use.clone();
            branch.condition = condition.clone();
            expanded.push(branch);
        }
    }
    *uses = expanded;
}

fn contract_use_base_cmp(left: &ContractUse, right: &ContractUse) -> std::cmp::Ordering {
    left.source_expr
        .cmp(&right.source_expr)
        .then_with(|| left.path.0.cmp(&right.path.0))
        .then_with(|| {
            contract_use_base_cmp_after_path(left, right, || left.condition.cmp(&right.condition))
        })
}

fn contract_use_base_cmp_ranked(
    left: &ContractUse,
    left_ranks: RowRanks,
    right: &ContractUse,
    right_ranks: RowRanks,
) -> std::cmp::Ordering {
    left_ranks
        .source
        .cmp(&right_ranks.source)
        .then_with(|| left_ranks.path.cmp(&right_ranks.path))
        .then_with(|| {
            contract_use_base_cmp_after_path(left, right, || {
                left_ranks.condition.cmp(&right_ranks.condition)
            })
        })
}

fn contract_use_base_cmp_after_path(
    left: &ContractUse,
    right: &ContractUse,
    compare_condition: impl FnOnce() -> std::cmp::Ordering,
) -> std::cmp::Ordering {
    (left.kind as u8)
        .cmp(&(right.kind as u8))
        .then_with(|| left.resource.cmp(&right.resource))
        .then_with(|| left.validity.cmp(&right.validity))
        .then_with(|| left.text_preimage.cmp(&right.text_preimage))
        .then_with(|| left.split_segment.cmp(&right.split_segment))
        .then_with(|| {
            left.plain_scalar_placement
                .cmp(&right.plain_scalar_placement)
        })
        .then_with(|| {
            if left.kind == crate::ValueKind::WidenedDependency {
                compare_condition()
            } else {
                std::cmp::Ordering::Equal
            }
        })
        // These row-scoped semantics must not fold into a plain row at the
        // same site: the fold keeps one row's marker for ALL unioned
        // disjuncts and incorrectly attributes the other's semantics.
        // Range keys are especially distinct from values: their provider
        // slots constrain the collection's key domain, never its payload.
        .then_with(|| left.merge_layers.cmp(&right.merge_layers))
        .then_with(|| left.digest.cmp(&right.digest))
        .then_with(|| left.merge_operand.cmp(&right.merge_operand))
        .then_with(|| left.range_key.cmp(&right.range_key))
        .then_with(|| left.strip_marker.cmp(&right.strip_marker))
        // The members a sink sees apart from the value's own: a union would claim one row's under
        // the other's conditions.
        .then_with(|| left.omitted_members.cmp(&right.omitted_members))
        .then_with(|| {
            left.template_supplied_member_keys
                .cmp(&right.template_supplied_member_keys)
        })
}

fn merge_contract_use_provenance(
    target: &mut ContractUse,
    incoming: Vec<crate::ContractProvenance>,
) {
    if incoming.is_empty() || target.provenance == incoming {
        return;
    }
    if target.provenance.is_empty() {
        target.provenance = incoming;
        target.provenance.sort();
        target.provenance.dedup();
        return;
    }
    target.provenance.extend(incoming);
    target.provenance.sort();
    target.provenance.dedup();
}

#[cfg(test)]
#[path = "tests/contract_normalization.rs"]
mod tests;
