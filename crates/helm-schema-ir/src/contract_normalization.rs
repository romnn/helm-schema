use std::collections::{BTreeMap, BTreeSet, HashMap};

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
    merge_pathless_resource_variants(&mut uses);
    drop_self_truthy_subsumed_duplicates(&mut uses);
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
    let mut rows: Vec<(u32, ContractUse)> = condition_ranks
        .into_iter()
        .zip(std::mem::take(uses))
        .collect();
    rows.sort_by(|(left_rank, left), (right_rank, right)| {
        contract_use_base_cmp_ranked(left, *left_rank, right, *right_rank)
            .then_with(|| left_rank.cmp(right_rank))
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

    let mut semantic_rows: Vec<(u32, ContractUse)> = Vec::with_capacity(rows.len());
    for (rank, contract_use) in rows {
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
fn merge_pathless_resource_variants(uses: &mut Vec<ContractUse>) {
    let mut merged: Vec<ContractUse> = Vec::with_capacity(uses.len());
    #[derive(PartialEq, Eq, PartialOrd, Ord)]
    struct PathlessIdentity {
        source_expr: helm_schema_core::ValuesPath,
        kind: ValueKind,
        predicates: BTreeSet<Predicate>,
        validity: Option<helm_schema_core::Validity>,
        placement: helm_schema_core::PlainScalarPlacement,
        text_preimage: Option<helm_schema_core::TextPreimage>,
    }
    let mut pathless_index_by_identity: BTreeMap<PathlessIdentity, usize> = BTreeMap::new();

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
                continue;
            }
            pathless_index_by_identity.insert(key, merged.len());
        }
        merged.push(contract_use);
    }

    *uses = merged;
}

#[tracing::instrument(skip_all)]
pub(crate) fn drop_default_guard_subsumed_duplicates(uses: &mut Vec<ContractUse>) {
    let defaulted_render_sites: BTreeSet<_> = uses
        .iter()
        .filter(|contract_use| has_self_default_guard(contract_use))
        .map(render_site)
        .collect();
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
///
/// A witness must carry provenance, agree on provenance with the row it
/// subsumes, hold a superset of its predicates, and add either the source
/// path's own truthiness or truthy parents of it.
fn mark_bucket_subsumed_rows(
    uses: &[ContractUse],
    indices: &[usize],
    predicates_by_index: &[Vec<usize>],
    predicate_id_by_value: &HashMap<Predicate, usize>,
    keep: &mut [bool],
) {
    let empty_predicates = BTreeSet::new();
    // Posting lists stay immutable while rows are marked so a removed row
    // remains available as a witness for later rows.
    let postings = {
        let mut postings: HashMap<usize, Vec<usize>> = HashMap::new();
        for &index in indices {
            for &predicate_id in predicates_by_index
                .get(index)
                .map(Vec::as_slice)
                .unwrap_or_default()
            {
                postings.entry(predicate_id).or_default().push(index);
            }
        }
        postings
    };
    let Some(first_index) = indices.first().copied() else {
        return;
    };
    let Some(source_path) = uses
        .get(first_index)
        .map(|contract_use| &contract_use.source_expr)
    else {
        return;
    };
    let self_truthy = Predicate::from(Guard::Truthy {
        path: source_path.clone(),
    });
    let self_truthy_id = predicate_id_by_value.get(&self_truthy).copied();

    for &index in indices {
        let Some(contract_use) = uses.get(index) else {
            continue;
        };
        let predicates = contract_predicates(contract_use).unwrap_or(&empty_predicates);
        let predicate_ids = predicates_by_index
            .get(index)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let has_self_truthy =
            self_truthy_id.is_some_and(|id| predicate_ids.binary_search(&id).is_ok());
        if predicates.iter().any(
            |predicate| matches!(predicate.kind(), helm_schema_core::PredicateKind::Guard(Guard::Default { path }) if path == source_path),
        ) {
            continue;
        }

        let candidates = if predicate_ids.is_empty() {
            self_truthy_id
                .and_then(|id| postings.get(&id))
                .map(Vec::as_slice)
                .unwrap_or_default()
        } else {
            predicate_ids
                .iter()
                .filter_map(|id| postings.get(id))
                .min_by_key(|posting| posting.len())
                .map(Vec::as_slice)
                .unwrap_or_default()
        };
        let subsumed = candidates
            .iter()
            .filter_map(|&other_index| {
                uses.get(other_index)
                    .zip(predicates_by_index.get(other_index))
            })
            .filter(|(_, other_predicate_ids)| other_predicate_ids.len() > predicate_ids.len())
            .any(|(other, other_predicate_ids)| {
                !other.provenance.is_empty()
                    && ((contract_use.provenance.is_empty() && contract_use.resource.is_some())
                        || other.provenance == contract_use.provenance)
                    && sorted_predicate_ids_are_subset(predicate_ids, other_predicate_ids)
                    && ((!has_self_truthy
                        && self_truthy_id
                            .is_some_and(|id| other_predicate_ids.binary_search(&id).is_ok()))
                        || contract_predicates(other).is_some_and(|other_predicates| {
                            extra_predicates_are_truthy_parents(predicates, other_predicates)
                        }))
            });
        if subsumed && let Some(flag) = keep.get_mut(index) {
            *flag = false;
        }
    }
}

#[tracing::instrument(skip_all)]
pub(crate) fn drop_self_truthy_subsumed_duplicates(uses: &mut Vec<ContractUse>) {
    // Subsumption only compares rows sharing one render site.
    let mut buckets: BTreeMap<RenderSite<'_>, Vec<usize>> = BTreeMap::new();
    for (index, contract_use) in uses.iter().enumerate() {
        buckets
            .entry(render_site(contract_use))
            .or_default()
            .push(index);
    }

    let mut keep = vec![true; uses.len()];
    let empty_predicates = BTreeSet::new();
    let mut predicate_id_by_value: HashMap<Predicate, usize> = HashMap::new();
    let predicates_by_index = uses
        .iter()
        .map(|contract_use| {
            let mut predicate_ids = contract_predicates(contract_use)
                .unwrap_or(&empty_predicates)
                .iter()
                .map(|predicate| {
                    let next_id = predicate_id_by_value.len();
                    *predicate_id_by_value
                        .entry(predicate.clone())
                        .or_insert(next_id)
                })
                .collect::<Vec<_>>();
            predicate_ids.sort_unstable();
            predicate_ids
        })
        .collect::<Vec<_>>();
    for indices in buckets.values() {
        if indices.len() < 2 {
            continue;
        }
        mark_bucket_subsumed_rows(
            uses,
            indices,
            &predicates_by_index,
            &predicate_id_by_value,
            &mut keep,
        );
    }

    let mut index = 0;
    uses.retain(|_| {
        let kept = keep.get(index).copied().unwrap_or(true);
        index += 1;
        kept
    });
}

fn sorted_predicate_ids_are_subset(predicates: &[usize], other_predicates: &[usize]) -> bool {
    predicates
        .iter()
        .all(|predicate| other_predicates.binary_search(predicate).is_ok())
}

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

#[derive(PartialEq, Eq, PartialOrd, Ord)]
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
