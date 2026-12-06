use std::collections::BTreeSet;

use ahash::{AHashMap, AHashSet};

use crate::contract::ContractUse;
use crate::{Guard, ResourceRef, ValueKind, YamlPath};
use helm_schema_core::{GuardDnf, Predicate};

/// Finalizes primary and dependency claims through one normalization pipeline.
///
/// Raw DNF rows expand once into single-conjunction rows. Subsumption,
/// append, and pathless-resource merging preserve that expanded form. The
/// final pass compacts equal render sites back into DNF.
#[tracing::instrument(skip_all)]
pub(crate) fn normalize_contract_uses(
    mut uses: Vec<ContractUse>,
    mut dependency_uses: Vec<ContractUse>,
) -> Vec<ContractUse> {
    canonicalize_contract_use_inputs(&mut uses);
    canonicalize_contract_use_inputs(&mut dependency_uses);
    expand_condition_disjuncts(&mut uses);
    expand_condition_disjuncts(&mut dependency_uses);

    drop_default_guard_subsumed_duplicates(&mut uses);
    drop_self_truthy_subsumed_duplicates(&mut uses);
    if merge_pathless_resource_variants(&mut uses) {
        drop_self_truthy_subsumed_duplicates(&mut uses);
    }
    canonicalize_expanded_contract_uses(&mut uses);

    drop_self_truthy_subsumed_duplicates(&mut dependency_uses);
    canonicalize_expanded_contract_uses(&mut dependency_uses);
    uses.append(&mut dependency_uses);

    drop_default_guard_subsumed_duplicates(&mut uses);
    drop_self_truthy_subsumed_duplicates(&mut uses);
    canonicalize_expanded_contract_uses(&mut uses);
    compact_contract_uses(&mut uses);
    uses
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

#[tracing::instrument(skip_all)]
fn canonicalize_expanded_contract_uses(uses: &mut Vec<ContractUse>) {
    canonicalize_contract_use_inputs(uses);
    // Deep `GuardDnf` comparisons dominate this sort, and conditions
    // repeat heavily across rows. Ranking each DISTINCT condition once and
    // comparing ranks yields the identical order (rank order is condition
    // order) at integer-comparison cost.
    let condition_ranks: Vec<u32> = {
        let mut distinct: Vec<&helm_schema_core::GuardDnf> = uses
            .iter()
            .map(|contract_use| &contract_use.condition)
            .collect::<ahash::AHashSet<_>>()
            .into_iter()
            .collect();
        distinct.sort();
        let rank_by_condition: ahash::AHashMap<&helm_schema_core::GuardDnf, u32> = distinct
            .into_iter()
            .enumerate()
            .map(|(rank, condition)| (condition, u32::try_from(rank).unwrap_or(u32::MAX)))
            .collect();
        uses.iter()
            .map(|contract_use| {
                rank_by_condition
                    .get(&contract_use.condition)
                    .copied()
                    .unwrap_or(u32::MAX)
            })
            .collect()
    };
    let mut order: Vec<(u32, usize)> = condition_ranks
        .into_iter()
        .enumerate()
        .map(|(index, rank)| (rank, index))
        .collect();
    order.sort_by(|&(left_rank, left_idx), &(right_rank, right_idx)| {
        let (Some(left), Some(right)) = (uses.get(left_idx), uses.get(right_idx)) else {
            return left_idx.cmp(&right_idx);
        };
        contract_use_base_cmp_ranked(left, left_rank, right, right_rank)
            .then_with(|| left_rank.cmp(&right_rank))
            // Equal semantic rows can carry different row-scoped flags.
            // Preserve the legacy full-row winner without re-comparing deep condition/validity.
            .then_with(|| left.provenance.cmp(&right.provenance))
            .then_with(|| left.stringified.cmp(&right.stringified))
            .then_with(|| {
                left.template_supplied_member_keys
                    .cmp(&right.template_supplied_member_keys)
            })
            .then_with(|| left.nil_omitting.cmp(&right.nil_omitting))
            .then_with(|| left.omitted_members.cmp(&right.omitted_members))
    });

    let mut slots: Vec<Option<ContractUse>> = std::mem::take(uses).into_iter().map(Some).collect();
    let mut semantic_rows: Vec<(u32, ContractUse)> = Vec::with_capacity(order.len());
    for (rank, index) in order {
        let Some(contract_use) = slots.get_mut(index).and_then(Option::take) else {
            continue;
        };
        if let Some((existing_rank, existing)) = semantic_rows.last_mut()
            && *existing_rank == rank
            && contract_use_base_cmp_ranked(existing, *existing_rank, &contract_use, rank).is_eq()
        {
            merge_contract_use_provenance(existing, contract_use.provenance);
            continue;
        }
        semantic_rows.push((rank, contract_use));
    }

    *uses = semantic_rows
        .into_iter()
        .map(|(_, contract_use)| contract_use)
        .collect();
}

#[tracing::instrument(skip_all)]
fn compact_contract_uses(uses: &mut Vec<ContractUse>) {
    let mut merged_sites: Vec<ContractUse> = Vec::with_capacity(uses.len());
    let mut conditions = Vec::new();
    let mut folded = ahash::AHashMap::<Vec<GuardDnf>, GuardDnf>::new();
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
    for mut contract_use in std::mem::take(uses) {
        if let Some(existing) = merged_sites.last_mut() {
            if contract_use_base_cmp(existing, &contract_use).is_eq() {
                if conditions.is_empty() {
                    conditions.push(existing.condition.clone());
                }
                conditions.push(contract_use.condition);
                existing.provenance.append(&mut contract_use.provenance);
                continue;
            }
            finish(existing, &mut conditions);
        }
        merged_sites.push(contract_use);
    }
    if let Some(existing) = merged_sites.last_mut() {
        finish(existing, &mut conditions);
    }
    canonicalize_contract_use_inputs(&mut merged_sites);
    *uses = merged_sites;
}

fn canonicalize_contract_use_inputs(uses: &mut [ContractUse]) {
    for contract_use in uses {
        contract_use.canonicalize();
    }
}

#[tracing::instrument(skip_all)]
fn merge_pathless_resource_variants(uses: &mut Vec<ContractUse>) -> bool {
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
        if indices.len() < 2 {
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
    let mut expanded = Vec::new();
    for contract_use in std::mem::take(uses) {
        // The single-disjunct row (the common case after the first expansion)
        // moves through unchanged instead of being re-cloned per pass.
        if contract_use.condition.disjuncts().len() <= 1 {
            expanded.push(contract_use);
            continue;
        }
        for conjunction in contract_use.condition.disjuncts() {
            let mut branch = contract_use.clone();
            branch.condition =
                helm_schema_core::GuardDnf::from_conjunction(conjunction.iter().cloned());
            expanded.push(branch);
        }
    }
    *uses = expanded;
}

fn contract_use_base_cmp(left: &ContractUse, right: &ContractUse) -> std::cmp::Ordering {
    contract_use_base_cmp_with(left, right, || left.condition.cmp(&right.condition))
}

fn contract_use_base_cmp_ranked(
    left: &ContractUse,
    left_rank: u32,
    right: &ContractUse,
    right_rank: u32,
) -> std::cmp::Ordering {
    contract_use_base_cmp_with(left, right, || left_rank.cmp(&right_rank))
}

fn contract_use_base_cmp_with(
    left: &ContractUse,
    right: &ContractUse,
    compare_condition: impl FnOnce() -> std::cmp::Ordering,
) -> std::cmp::Ordering {
    left.source_expr
        .cmp(&right.source_expr)
        .then_with(|| left.path.0.cmp(&right.path.0))
        .then_with(|| (left.kind as u8).cmp(&(right.kind as u8)))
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
}

fn merge_contract_use_provenance(
    target: &mut ContractUse,
    incoming: Vec<crate::ContractProvenance>,
) {
    target.provenance.extend(incoming);
    target.provenance.sort();
    target.provenance.dedup();
}

#[cfg(test)]
#[path = "tests/contract_normalization.rs"]
mod tests;
