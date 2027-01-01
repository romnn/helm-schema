use ahash::AHashMap;
use std::collections::{BTreeMap, BTreeSet};

use crate::scalar_value::TruthCondition;
use crate::{Guard, ProviderSchemaUse, ValueKind, contract::ContractUse};
use helm_schema_core::{
    ApproximationRole, ConditionalGuard, ConditionalOverlayEvidence, ConditionalOverlayFlavor,
    ConditionalPathOverlay, ContractPathSchemaEvidence, ContractRequirednessEvidence,
    ContractRequirementImplication, ContractRequirementTarget, ContractSchemaSignals,
    ContractValuePathFacts, FailValueRequirement, GuardDnf, GuardValue, MetadataFieldKind,
    Predicate, ValuesPath,
};

mod conditional_overlays;
mod contract_rows;
mod executed_requirements;
mod final_signals;
mod input_channels;
mod requirements;

use conditional_overlays::{
    collect_paths_with_descendants, lowerable_conditional_guard_set, member_local_truthy_selector,
    path_contains_wildcard, predicate_is_structural_ancestor_guard, predicate_to_guard,
    provider_schema_use, range_guard_is_iteration_ancestor, ranged_member_parent,
};
use contract_rows::{
    ContractPathAccumulator, MemberAccessConditions, PathSchemaFactsAccumulator,
    record_contract_use, remove_redundant_approximate_conditions,
};
use final_signals::{SourceUseFactSplit, finish_schema_signals, path_accumulator};
pub(crate) use input_channels::derive_schema_signals_from_contract_parts;

/// The document-level encoding of the `reach` condition of an analysis-validity atom
/// (`reach ⇒ ok`), returning `(guard, exact)` where `predicate ⇒ guard` (ADR 0072 §2).
///
/// A dependency's `global` map is coalesced from root and ancestor `global` maps by Helm, so
/// conditions reading below a dependency `global` are soundly over-approximated over every
/// ancestor global source (`exact = false`).
///
/// A test of one ranged member has no document-level encoding: a schema reads it as a test of
/// every member, which is stronger.
pub(crate) fn validity_reach_condition(predicate: &Predicate) -> Option<(ConditionalGuard, bool)> {
    if predicate.value_paths().iter().any(|path| {
        path.segments()
            .any(helm_schema_core::Segment::is_each_member)
    }) {
        return None;
    }
    let (predicate, range_exact) = replace_range_with_truthy(predicate);
    let guard = predicate_to_guard(&predicate, None)?;
    let (projected, global_exact) =
        project_dependency_global_guard(&guard, true, &mut AHashMap::new())?;
    Some((projected, range_exact && global_exact))
}

fn replace_range_with_truthy(predicate: &Predicate) -> (Predicate, bool) {
    use helm_schema_core::PredicateKind;
    match predicate.kind() {
        PredicateKind::Guard(crate::Guard::Range { path }) => (
            Predicate::from(crate::Guard::Truthy { path: path.clone() }),
            false,
        ),
        PredicateKind::And(items) => {
            let mut exact = true;
            let mut changed = false;
            let next = items
                .iter()
                .map(|item| {
                    let (replaced, item_exact) = replace_range_with_truthy(item);
                    exact &= item_exact;
                    changed |= !item_exact;
                    replaced
                })
                .collect::<Vec<_>>();
            if changed {
                (Predicate::all(next), exact)
            } else {
                (predicate.clone(), true)
            }
        }
        PredicateKind::Or(items) => {
            let mut exact = true;
            let mut changed = false;
            let next = items
                .iter()
                .map(|item| {
                    let (replaced, item_exact) = replace_range_with_truthy(item);
                    exact &= item_exact;
                    changed |= !item_exact;
                    replaced
                })
                .collect::<Vec<_>>();
            if changed {
                (Predicate::Or(next), exact)
            } else {
                (predicate.clone(), true)
            }
        }
        PredicateKind::True
        | PredicateKind::False
        | PredicateKind::Guard(_)
        | PredicateKind::Not(_)
        | PredicateKind::Approximate { .. } => (predicate.clone(), true),
    }
}

/// The document-level encoding of the `ok` condition of an analysis-validity atom
/// (`reach ⇒ ok`), returning `(guard, exact)` where `guard ⇒ predicate` (ADR 0072 §2).
///
/// Conditions over ranged members (`EachMember`) are soundly under-approximated over the
/// enclosing collection when the action-free pattern is hereditary; conditions reading below a
/// dependency `global` are soundly under-approximated across every ancestor global source so `ok`
/// only holds when Helm's global coalesce preserves the property.
pub(crate) fn validity_ok_condition(predicate: &Predicate) -> Option<(ConditionalGuard, bool)> {
    if let helm_schema_core::PredicateKind::Guard(crate::Guard::Validity(head)) = predicate.kind() {
        return Some((ConditionalGuard::Validity(head.clone()), true));
    }
    let (rewritten, wildcard_exact) = under_approx_wildcard_ok(predicate)?;
    let guard = predicate_to_guard(&rewritten, None)?;
    let (projected, global_exact) =
        project_dependency_global_guard(&guard, false, &mut AHashMap::new())?;
    Some((projected, wildcard_exact && global_exact))
}

fn literal_prefix_before_each_member(path: &ValuesPath) -> Option<ValuesPath> {
    let each_idx = path
        .segments()
        .position(helm_schema_core::Segment::is_each_member)?;
    if each_idx == 0 {
        return None;
    }
    Some(ValuesPath::from_segments(
        path.segments().take(each_idx).cloned(),
    ))
}

fn single_trailing_each_member_prefix(path: &ValuesPath) -> Option<ValuesPath> {
    let each_idx = path
        .segments()
        .position(helm_schema_core::Segment::is_each_member)?;
    if each_idx == 0 || path.segments().count() != each_idx + 1 {
        return None;
    }
    Some(ValuesPath::from_segments(
        path.segments().take(each_idx).cloned(),
    ))
}

fn under_approx_wildcard_ok(predicate: &Predicate) -> Option<(Predicate, bool)> {
    use helm_schema_core::{PredicateKind, ValuePattern};

    if !crate::value::validity::predicate_about_one_round(predicate) {
        return Some((predicate.clone(), true));
    }
    match predicate.kind() {
        PredicateKind::True | PredicateKind::False => Some((predicate.clone(), true)),
        PredicateKind::Guard(Guard::TypeIs { path, schema_type })
            if schema_type == "string"
                && let Some(prefix) = single_trailing_each_member_prefix(path) =>
        {
            let string_pattern = ValuePattern::String {
                pattern: String::new(),
            };
            Some((
                Predicate::from(Guard::MatchesValue {
                    path: prefix,
                    pattern: ValuePattern::AnyOf(vec![
                        ValuePattern::Array {
                            prefix: Vec::new(),
                            items: Some(Box::new(string_pattern.clone())),
                        },
                        ValuePattern::Object {
                            keys: Box::new(ValuePattern::Any),
                            values: Box::new(string_pattern),
                        },
                    ])
                    .into(),
                }),
                false,
            ))
        }
        PredicateKind::Approximate {
            marker: _,
            paths: _,
            role: _,
            sound_subset: _,
        }
        | PredicateKind::Guard(_) => None,
        PredicateKind::And(items) => {
            let mut projected = Vec::with_capacity(items.len());
            let mut all_exact = true;
            for item in items {
                let (next, exact) = under_approx_wildcard_ok(item)?;
                all_exact &= exact;
                projected.push(next);
            }
            Some((Predicate::all(projected), all_exact))
        }
        PredicateKind::Or(items) => under_approx_wildcard_ok_or(items),
        PredicateKind::Not(inner) => {
            // Negations move to the leaves first: a condition on a member may be written with
            // them in front of the whole formula or in front of its parts.
            let negated =
                |items: &[Predicate]| items.iter().map(Predicate::negated).collect::<Vec<_>>();
            match inner.kind() {
                PredicateKind::And(items) => return under_approx_wildcard_ok_or(&negated(items)),
                PredicateKind::Or(items) => {
                    return under_approx_wildcard_ok(&Predicate::all(negated(items)));
                }
                PredicateKind::Not(inner) => return under_approx_wildcard_ok(inner),
                PredicateKind::True
                | PredicateKind::False
                | PredicateKind::Guard(_)
                | PredicateKind::Approximate {
                    marker: _,
                    paths: _,
                    role: _,
                    sound_subset: _,
                } => {}
            }
            if let PredicateKind::Guard(Guard::MatchesPattern {
                path,
                pattern,
                templated: false,
            }) = inner.kind()
                && let Some(prefix) = literal_prefix_before_each_member(path)
            {
                let value_pattern = match pattern.as_str() {
                    r"\{\{" => Some(ValuePattern::TemplateActionFree),
                    "<no value>" => Some(ValuePattern::Contained),
                    r"\\|!" | r"\{\{|\\u007[bB]" => Some(ValuePattern::YamlFlowStable),
                    _ => None,
                };
                if let Some(value_pattern) = value_pattern {
                    return Some((
                        Predicate::Or(vec![
                            Predicate::from(Guard::Absent {
                                path: prefix.clone(),
                            }),
                            Predicate::from(Guard::MatchesValue {
                                path: prefix,
                                pattern: value_pattern.into(),
                            }),
                        ]),
                        false,
                    ));
                }
            }
            None
        }
    }
}

fn under_approx_wildcard_ok_or(items: &[Predicate]) -> Option<(Predicate, bool)> {
    use helm_schema_core::PredicateKind;

    let mut projected = Vec::new();
    let mut paired_indices = BTreeSet::new();
    let mut all_exact = true;
    for (absent_idx, item) in items.iter().enumerate() {
        let PredicateKind::Guard(Guard::Absent { path }) = item.kind() else {
            continue;
        };
        let Some(prefix) = literal_prefix_before_each_member(path) else {
            continue;
        };
        let Some((pattern_idx, pattern)) = items.iter().enumerate().find_map(|(idx, other)| {
            if let PredicateKind::Guard(Guard::MatchesValue {
                path: other_path,
                pattern,
            }) = other.kind()
                && other_path == path
                && is_hereditary_free_pattern(pattern)
            {
                Some((idx, pattern))
            } else {
                None
            }
        }) else {
            continue;
        };
        paired_indices.insert(absent_idx);
        paired_indices.insert(pattern_idx);
        all_exact = false;
        projected.push(Predicate::from(Guard::Absent {
            path: prefix.clone(),
        }));
        projected.push(Predicate::from(Guard::MatchesValue {
            path: prefix,
            pattern: std::sync::Arc::clone(pattern),
        }));
    }
    for (idx, item) in items.iter().enumerate() {
        if paired_indices.contains(&idx) {
            continue;
        }
        if let Some((next, exact)) = under_approx_wildcard_ok(item) {
            all_exact &= exact;
            projected.push(next);
        } else {
            all_exact = false;
        }
    }
    match projected.len() {
        0 => None,
        1 => projected.into_iter().next().map(|only| (only, all_exact)),
        _ => Some((Predicate::Or(projected), all_exact)),
    }
}

fn has_dependency_global_path(path: &ValuesPath) -> bool {
    path.segments()
        .skip(1)
        .any(|segment| segment.literal() == Some("global"))
}

fn dependency_global_path_sources(path: &ValuesPath) -> Option<Vec<ValuesPath>> {
    let segments = path.segments().cloned().collect::<Vec<_>>();
    let global_idx = segments
        .iter()
        .position(|segment| segment.literal() == Some("global"))?;
    if global_idx == 0 {
        return None;
    }
    if segments
        .get(..global_idx)?
        .iter()
        .any(|segment| segment.literal().is_none())
    {
        return None;
    }
    if segments
        .get(global_idx + 1..)?
        .iter()
        .any(|segment| segment.literal() == Some("global"))
    {
        return None;
    }
    let tail = segments.get(global_idx..)?;
    Some(
        (0..=global_idx)
            .map(|prefix_len| {
                ValuesPath::from_segments(
                    segments
                        .get(..prefix_len)
                        .unwrap_or_default()
                        .iter()
                        .cloned()
                        .chain(tail.iter().cloned()),
                )
            })
            .collect(),
    )
}

/// Whether a value satisfying `pattern` satisfies it at every member and item too.
fn is_hereditary_free_pattern(pattern: &helm_schema_core::ValuePattern) -> bool {
    matches!(
        pattern,
        helm_schema_core::ValuePattern::TemplateActionFree
            | helm_schema_core::ValuePattern::Contained
            | helm_schema_core::ValuePattern::JsonStringsOnOneLine
            | helm_schema_core::ValuePattern::YamlFlowStable
    )
}

/// Whether a coalesced value satisfies `pattern` once each of its sources does: every string and
/// key comes from one source, at the nesting it has there.
fn is_coalesce_preserved_free_pattern(pattern: &helm_schema_core::ValuePattern) -> bool {
    is_hereditary_free_pattern(pattern) || pattern.is_action_free_except_literals()
}

/// What one condition's lists became, by their address, whether all items have to hold, and whether
/// each item is negated.
type ProjectedLists = AHashMap<(usize, bool, bool), Option<(ConditionalGuard, bool)>>;

/// Carries a condition on a dependency's `global` over to the ancestors that Helm merges it from:
/// a condition that holds wherever `guard` does (`over_approx`), or one that holds only there.
///
/// Negations move to the leaves first. A leaf that has no such form is left out where the others
/// suffice, and which ones do depends on the negations around it, not on where they are written.
fn project_dependency_global_guard(
    guard: &ConditionalGuard,
    over_approx: bool,
    projected: &mut ProjectedLists,
) -> Option<(ConditionalGuard, bool)> {
    if !guard.value_paths().iter().any(has_dependency_global_path) {
        return Some((guard.clone(), true));
    }
    let (all, items, negated) = match guard {
        ConditionalGuard::AllOf(items) => (true, items, false),
        ConditionalGuard::AnyOf(items) => (false, items, false),
        ConditionalGuard::Not(inner) => match inner.as_ref() {
            ConditionalGuard::AllOf(items) => (false, items, true),
            ConditionalGuard::AnyOf(items) => (true, items, true),
            ConditionalGuard::Not(inner) => {
                return project_dependency_global_guard(inner, over_approx, projected);
            }
            leaf => {
                let (projected, exact) = project_dependency_global_leaf(leaf, !over_approx)?;
                return Some((ConditionalGuard::Not(std::sync::Arc::new(projected)), exact));
            }
        },
        _ => return project_dependency_global_leaf(guard, over_approx),
    };
    // The root keeps every list alive throughout this projection. Negating an item
    // wraps or unwraps it, retaining its original list and its address.
    let key = (std::sync::Arc::as_ptr(items).addr(), all, negated);
    if let Some(done) = projected.get(&key) {
        return done.clone();
    }
    let reversed;
    let items = if negated {
        reversed = items
            .iter()
            .map(|item| match item {
                ConditionalGuard::Not(inner) => inner.as_ref().clone(),
                item => ConditionalGuard::Not(std::sync::Arc::new(item.clone())),
            })
            .collect::<Vec<_>>();
        &reversed
    } else {
        items.as_ref()
    };
    let done = if all {
        project_dependency_global_all_of(items, over_approx, projected)
    } else {
        project_dependency_global_any_of(items, over_approx, projected)
    };
    projected.insert(key, done.clone());
    done
}

fn project_dependency_global_all_of(
    items: &[ConditionalGuard],
    over_approx: bool,
    memo: &mut ProjectedLists,
) -> Option<(ConditionalGuard, bool)> {
    let mut projected = Vec::with_capacity(items.len());
    let mut all_exact = true;
    for item in items {
        if let Some((next, exact)) = project_dependency_global_guard(item, over_approx, memo) {
            all_exact &= exact;
            projected.push(next);
        } else if over_approx {
            all_exact = false;
        } else {
            return None;
        }
    }
    (!projected.is_empty()).then(|| {
        (
            ConditionalGuard::AllOf(std::sync::Arc::new(projected)),
            all_exact,
        )
    })
}

fn project_dependency_global_any_of(
    items: &[ConditionalGuard],
    over_approx: bool,
    memo: &mut ProjectedLists,
) -> Option<(ConditionalGuard, bool)> {
    if over_approx {
        let mut projected = Vec::with_capacity(items.len());
        let mut all_exact = true;
        for item in items {
            let (next, exact) = project_dependency_global_guard(item, true, memo)?;
            all_exact &= exact;
            projected.push(next);
        }
        return Some((
            ConditionalGuard::AnyOf(std::sync::Arc::new(projected)),
            all_exact,
        ));
    }
    // Under-approximation of `AnyOf`: `(Absent(p) ∨ Free(p))` on a dependency global holds
    // whenever EVERY ancestor global source is absent or satisfies `Free` (preserved by
    // Helm's `CoalesceTables` including `null`-deletion).
    let mut projected = Vec::new();
    let mut paired_indices = BTreeSet::new();
    let mut all_exact = true;
    for (absent_idx, item) in items.iter().enumerate() {
        let ConditionalGuard::Absent { path } = item else {
            continue;
        };
        if !has_dependency_global_path(path) {
            continue;
        }
        let Some((pattern_idx, pattern)) = items.iter().enumerate().find_map(|(idx, other)| {
            if let ConditionalGuard::MatchesValue {
                path: other_path,
                pattern,
            } = other
                && other_path == path
                && is_coalesce_preserved_free_pattern(pattern)
            {
                Some((idx, pattern))
            } else {
                None
            }
        }) else {
            continue;
        };
        let Some(sources) = dependency_global_path_sources(path) else {
            continue;
        };
        paired_indices.insert(absent_idx);
        paired_indices.insert(pattern_idx);
        all_exact = false;
        let source_checks = sources
            .into_iter()
            .map(|source| {
                ConditionalGuard::AnyOf(std::sync::Arc::new(vec![
                    ConditionalGuard::Absent {
                        path: source.clone(),
                    },
                    ConditionalGuard::MatchesValue {
                        path: source,
                        pattern: std::sync::Arc::clone(pattern),
                    },
                ]))
            })
            .collect::<Vec<_>>();
        projected.push(ConditionalGuard::AllOf(std::sync::Arc::new(source_checks)));
    }
    for (idx, item) in items.iter().enumerate() {
        if paired_indices.contains(&idx) {
            continue;
        }
        if let Some((next, exact)) = project_dependency_global_guard(item, false, memo) {
            all_exact &= exact;
            projected.push(next);
        } else {
            all_exact = false;
        }
    }
    match projected.len() {
        0 => None,
        1 => projected.into_iter().next().map(|only| (only, all_exact)),
        _ => Some((
            ConditionalGuard::AnyOf(std::sync::Arc::new(projected)),
            all_exact,
        )),
    }
}

fn project_over_approx_sources(
    path: &ValuesPath,
    over_approx: bool,
    build: impl Fn(ValuesPath) -> ConditionalGuard,
) -> Option<(ConditionalGuard, bool)> {
    if !over_approx {
        return None;
    }
    let sources = dependency_global_path_sources(path)?;
    Some((
        ConditionalGuard::AnyOf(std::sync::Arc::new(
            sources.into_iter().map(build).collect(),
        )),
        false,
    ))
}

fn dependency_global_has_child(path: &ValuesPath) -> bool {
    let mut segments = path.segments();
    let len = segments.len();
    segments
        .position(|segment| segment.literal() == Some("global"))
        .is_some_and(|global_idx| global_idx > 0 && len > global_idx + 1)
}

fn project_dependency_global_leaf(
    guard: &ConditionalGuard,
    over_approx: bool,
) -> Option<(ConditionalGuard, bool)> {
    match guard {
        ConditionalGuard::Truthy { path } => {
            project_over_approx_sources(path, over_approx, |path| ConditionalGuard::Truthy { path })
        }
        ConditionalGuard::With { path } => {
            project_over_approx_sources(path, over_approx, |path| ConditionalGuard::With { path })
        }
        ConditionalGuard::Eq { path, value } => {
            if *value == GuardValue::Null {
                return None;
            }
            project_over_approx_sources(path, over_approx, |path| ConditionalGuard::Eq {
                path,
                value: value.clone(),
            })
        }
        ConditionalGuard::Absent { path } => {
            if over_approx {
                return None;
            }
            let sources = dependency_global_path_sources(path)?;
            Some((
                ConditionalGuard::AllOf(std::sync::Arc::new(
                    sources
                        .into_iter()
                        .map(|path| ConditionalGuard::Absent { path })
                        .collect(),
                )),
                false,
            ))
        }
        ConditionalGuard::MatchesPattern { path, pattern } => {
            project_over_approx_sources(path, over_approx, |path| {
                ConditionalGuard::MatchesPattern {
                    path,
                    pattern: pattern.clone(),
                }
            })
        }
        ConditionalGuard::TypeIs { path, schema_type }
            if schema_type != "null"
                && (schema_type != "object" || dependency_global_has_child(path)) =>
        {
            project_over_approx_sources(path, over_approx, |path| ConditionalGuard::TypeIs {
                path,
                schema_type: schema_type.clone(),
            })
        }
        ConditionalGuard::IntGt { path, bound } => {
            project_over_approx_sources(path, over_approx, |path| ConditionalGuard::IntGt {
                path,
                bound: *bound,
            })
        }
        ConditionalGuard::IntLt { path, bound } => {
            project_over_approx_sources(path, over_approx, |path| ConditionalGuard::IntLt {
                path,
                bound: *bound,
            })
        }
        ConditionalGuard::AllOf(_)
        | ConditionalGuard::AnyOf(_)
        | ConditionalGuard::Not(_)
        | ConditionalGuard::NotEq { path: _, value: _ }
        | ConditionalGuard::TypeIs {
            path: _,
            schema_type: _,
        }
        | ConditionalGuard::MatchesValue {
            path: _,
            pattern: _,
        }
        | ConditionalGuard::CollectionPattern {
            path: _,
            domain: _,
            quantifier: _,
            pattern: _,
        }
        | ConditionalGuard::HasKey { path: _, key: _ }
        | ConditionalGuard::ContainsMemberEquals {
            path: _,
            member: _,
            value: _,
        }
        | ConditionalGuard::ContainsTruthyMember { path: _, member: _ }
        | ConditionalGuard::ContainsEquals { path: _, value: _ }
        | ConditionalGuard::AtMostOneMember { path: _ }
        | ConditionalGuard::MinMembers { path: _, bound: _ }
        | ConditionalGuard::Decision(_)
        | ConditionalGuard::Requirement(_)
        | ConditionalGuard::Validity(_) => None,
    }
}
use requirements::{record_fail_conjunction, record_member_access_implications};

#[cfg(test)]
#[path = "../tests/guard_projection.rs"]
mod tests;
