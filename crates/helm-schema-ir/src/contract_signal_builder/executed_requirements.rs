//! Export identical input preimages from captured runtime guards.

use super::{
    AHashMap, BTreeMap, ConditionalGuard, ContractPathAccumulator, ContractRequirementImplication,
    ContractRequirementTarget, ValuesPath, path_accumulator,
};
use crate::value::{ConsumptionDomain, ConsumptionKey, FrozenConsumption};
use helm_schema_core::{GuardConjunction, GuardPrefix, RequirementDecision};

/// Work one consumption's grouping inventory, or the absence index of one terminal clause, may take.
const MAX_ITEM_WORK: usize = 1 << 16;
/// Key comparisons charged per inventory unit of one item: an ordered lookup among up to 2^30
/// entries. A constant, so whether an item fits never depends on how many other items exist.
const ITEM_COMPARISONS: usize = 32;
/// Steps one group's coverage read may take (the corpus peak is under 80k).
const MAX_GROUP_COVERAGE_WORK: usize = 1 << 18;

#[tracing::instrument(skip_all, fields(consumptions = consumptions.len(), terminals_before = terminal_clauses.len(), terminals_after = tracing::field::Empty, terminal_literals = tracing::field::Empty, terminal_owned_slots = tracing::field::Empty, implication_literals = tracing::field::Empty, implication_owned_slots = tracing::field::Empty))]
pub(super) fn record_executed_requirements(
    paths: &mut AHashMap<ValuesPath, ContractPathAccumulator>,
    terminal_clauses: &mut Vec<GuardConjunction>,
    consumptions: &[FrozenConsumption],
) {
    if consumptions.is_empty() {
        return;
    }
    // Every allowance below belongs to one consumption or one clause: exhausting it widens that
    // item alone, never the chart's other requirements (ADR 0072 §10).
    let absence_by_path = absence_coverage(terminal_clauses);
    let dependency_roots = collect_dependency_roots(paths);
    let Grouped {
        groups,
        overflow,
        opaque,
    } = group_consumptions(consumptions);
    for path in opaque {
        record_opaque_use_without_guard(paths, path);
    }
    for (key, occurrences) in groups.into_iter().chain(overflow) {
        if matches!(key.domain, ConsumptionDomain::KnownAny) {
            continue;
        }
        // Each group reads its coverage on a fixed allowance of its own, so no group's demand
        // depends on what the groups before it spent. A read that exhausts it proves no
        // coverage: the demand is still folded, only possibly redundant (ADR 0072 §10).
        let mut allowance = MAX_GROUP_COVERAGE_WORK;
        let covers = existing_coverage(
            paths,
            terminal_clauses,
            &absence_by_path,
            &key,
            &mut allowance,
        )
        .unwrap_or_else(|| {
            let _bound = tracing::debug_span!(
                target: "helm_schema_ir::counters",
                "requirement_coverage_bound"
            )
            .entered();
            ExistingCoverage::default()
        });
        let presence = matches!(
            &key.domain,
            ConsumptionDomain::Known {
                requires_presence: true,
                ..
            }
        ) && !key
            .path
            .segments()
            .any(helm_schema_core::Segment::is_each_member)
            && !dependency_roots.contains(&key.path);
        let presence = presence.then_some(&key.path);
        let clauses = if matches!(key.domain, ConsumptionDomain::KnownFailure) {
            fold_known_failure_clauses(
                &occurrences,
                &covers,
                helm_schema_core::RequirementBdd::WORK_BUDGET,
            )
        } else {
            fold_clauses(
                &occurrences,
                &covers,
                presence,
                helm_schema_core::RequirementBdd::WORK_BUDGET,
            )
        };
        for clause in clauses {
            emit_requirement(
                paths,
                terminal_clauses,
                key.clone(),
                clause.folded,
                &dependency_roots,
                &clause.prefix,
            );
        }
        if matches!(key.domain, ConsumptionDomain::Known { .. })
            && let Some(collection) = key.path.item_parent()
        {
            emit_range_key_prefix_requirements(
                paths,
                terminal_clauses,
                &key,
                &collection,
                &occurrences,
                &dependency_roots,
            );
        }
    }
    record_requirement_metrics(paths, terminal_clauses);
}

fn record_requirement_metrics(
    paths: &AHashMap<ValuesPath, ContractPathAccumulator>,
    terminal_clauses: &[GuardConjunction],
) {
    tracing::Span::current().record("terminals_after", terminal_clauses.len());
    let span = tracing::Span::current();
    if !span.is_disabled() {
        span.record(
            "terminal_literals",
            terminal_clauses
                .iter()
                .map(GuardConjunction::len)
                .sum::<usize>(),
        );
        span.record(
            "terminal_owned_slots",
            terminal_clauses
                .iter()
                .map(GuardConjunction::owned_capacity)
                .sum::<usize>(),
        );
        let rows = paths
            .values()
            .flat_map(|path| &path.requirement_implications);
        let (literals, capacity) = rows.fold((0_usize, 0_usize), |(literals, capacity), row| {
            (
                literals + row.outer_guards.len(),
                capacity + row.outer_guards.owned_capacity(),
            )
        });
        span.record("implication_literals", literals);
        span.record("implication_owned_slots", capacity);
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct FoldedClause {
    pub(super) prefix: GuardPrefix,
    pub(super) folded: FoldedRequirement,
}

struct OrderedOccurrence<T> {
    key: crate::value::RequirementOrderKey,
    occurrence: T,
}

/// Splits a union by Shannon cofactors of values atoms, never by occurrences.
/// Universal projection commutes with these exact partitions, so complementary unresolved
/// literals stay together and a split cannot erase their shared values conjunct.
#[tracing::instrument(skip_all, fields(occurrences = occurrences.len(), clauses = tracing::field::Empty))]
pub(super) fn fold_clauses(
    occurrences: &[&FrozenConsumption],
    covers: &ExistingCoverage,
    presence: Option<&ValuesPath>,
    work: usize,
) -> Vec<FoldedClause> {
    // Choice sets from different interpreters are disjoint, so universal projection
    // distributes over their union. Scope addresses only partition; output order uses content.
    let mut scopes = BTreeMap::<_, Vec<&FrozenConsumption>>::new();
    for occurrence in occurrences {
        scopes
            .entry((occurrence.requirement_scope_key(), occurrence.validity()))
            .or_default()
            .push(occurrence);
    }
    let mut clauses = Vec::new();
    for ((_, validity), scope) in scopes {
        let folded = condition_fold::fold_scope(&scope, covers, presence, work);
        append_scope_clauses(&mut clauses, folded, validity);
    }
    // Base ownership belongs to the original union, not an exact-looking projected part.
    let complete = clauses
        .iter()
        .all(|clause| clause.folded.projection_complete);
    for clause in &mut clauses {
        clause.folded.projection_complete &= complete;
    }
    clauses.sort();
    clauses.dedup();
    tracing::Span::current().record("clauses", clauses.len());
    clauses
}

/// Folds `KnownFailure` occurrences while keeping choice-free failures separated by their shared
/// value-path prefix.
///
/// Universal projection over unresolved choice variables `C` distributes over any choice-free
/// disjunct `A` (`∀C. (A ∨ B) ≡ A ∨ ∀C. B`), and `not(A ∨ B) ≡ not(A) ∧ not(B)`. Separating
/// choice-free failures by their common path prefix preserves exact localization (e.g. `/proxy`,
/// `/ingressController`, `/gatewayAPI` in a shared validation template) while still unioning all
/// choice-bearing failures in the scope together for universal projection.
#[tracing::instrument(skip_all, fields(occurrences = occurrences.len(), clauses = tracing::field::Empty))]
fn fold_known_failure_clauses(
    occurrences: &[&FrozenConsumption],
    covers: &ExistingCoverage,
    work: usize,
) -> Vec<FoldedClause> {
    let mut scopes = BTreeMap::<_, Vec<&FrozenConsumption>>::new();
    for occurrence in occurrences {
        scopes
            .entry((occurrence.requirement_scope_key(), occurrence.validity()))
            .or_default()
            .push(occurrence);
    }
    let mut clauses = Vec::new();
    for ((_, validity), scope) in scopes {
        let member_scoped = scope
            .first()
            .is_some_and(|occurrence| occurrence.path.item_parent().is_some());
        if scope.len() <= 1 || member_scoped {
            let folded = condition_fold::fold_scope(&scope, covers, None, work);
            append_scope_clauses(&mut clauses, folded, validity);
            continue;
        }
        let mut buckets =
            BTreeMap::<Option<Vec<helm_schema_core::Segment>>, Vec<&FrozenConsumption>>::new();
        for occurrence in scope {
            let key = choice_free_failure_prefix(occurrence);
            buckets.entry(key).or_default().push(occurrence);
        }
        for bucket in buckets.into_values() {
            let folded = condition_fold::fold_scope(&bucket, covers, None, work);
            append_scope_clauses(&mut clauses, folded, validity);
        }
    }
    let complete = clauses
        .iter()
        .all(|clause| clause.folded.projection_complete);
    for clause in &mut clauses {
        clause.folded.projection_complete &= complete;
    }
    clauses.sort();
    clauses.dedup();
    tracing::Span::current().record("clauses", clauses.len());
    clauses
}

fn append_scope_clauses(
    clauses: &mut Vec<FoldedClause>,
    mut folded: Vec<FoldedClause>,
    validity: Option<&helm_schema_core::Validity>,
) {
    // An earlier read can prove the demand even when a later read's validity fails.
    if let Some(validity) = validity {
        for clause in &mut folded {
            clause.prefix = GuardPrefix::new(
                std::iter::once(ConditionalGuard::Validity(validity.clone()))
                    .chain(clause.prefix.as_slice().iter().cloned())
                    .collect(),
            );
        }
    }
    clauses.extend(folded);
}

fn choice_free_failure_prefix(
    occurrence: &FrozenConsumption,
) -> Option<Vec<helm_schema_core::Segment>> {
    use helm_schema_core::{Guard, RequirementAtom, Segment};

    let mut atoms = std::collections::BTreeSet::new();
    let mut remaining = MAX_ITEM_WORK;
    let mut walk = crate::value::GuardWalk::default();
    let mut identities = crate::value::RequirementIdentities::default();
    occurrence.atoms(&mut atoms, &mut remaining, &mut walk, &mut identities)?;
    let mut common: Option<Vec<Segment>> = None;
    for atom in atoms {
        let RequirementAtom::Value(guard) = atom else {
            return None;
        };
        match &guard {
            Guard::HasKey { path, key } | Guard::NotHasKey { path, key } => {
                let mut child = path.as_slice().to_vec();
                child.push(Segment::Literal(key.clone()));
                intersect_segment_prefix(&mut common, &child);
            }
            _ => {
                for path in guard.value_paths() {
                    intersect_segment_prefix(&mut common, path.as_slice());
                }
            }
        }
    }
    Some(common.unwrap_or_default())
}

fn intersect_segment_prefix(
    common: &mut Option<Vec<helm_schema_core::Segment>>,
    segments: &[helm_schema_core::Segment],
) {
    match common {
        Some(prefix) => {
            let len = prefix
                .iter()
                .zip(segments)
                .take_while(|(left, right)| left == right)
                .count();
            prefix.truncate(len);
        }
        None => *common = Some(segments.to_vec()),
    }
}

mod condition_fold;

fn canonical_occurrences(
    occurrences: &[&FrozenConsumption],
    identities: &mut crate::value::RequirementIdentities,
    interner: &mut crate::value::RequirementGuardInterner,
    prefix: &GuardPrefix,
    clauses: &mut Vec<FoldedClause>,
) -> Vec<OrderedOccurrence<FrozenConsumption>> {
    let mut keyed = Vec::new();
    for &occurrence in occurrences {
        if let Some(key) = occurrence.order_key(identities, interner) {
            keyed.push(OrderedOccurrence { key, occurrence });
        } else {
            let _bound =
                tracing::debug_span!(target: "helm_schema_ir::counters", "requirement_order_bound")
                    .entered();
            if let Some(folded) = unknown_requirement() {
                clauses.push(FoldedClause {
                    prefix: prefix.clone(),
                    folded,
                });
            }
        }
    }
    keyed.sort_by(|left, right| interner.compare_keys(&left.key, &right.key));
    keyed.dedup_by(|left, right| interner.compare_keys(&left.key, &right.key).is_eq());
    keyed.into_iter().filter_map(|OrderedOccurrence { key, occurrence }| {
        let canonical = occurrence.canonicalized(&key, interner);
        if canonical.is_none() {
            let _bound = tracing::debug_span!(target: "helm_schema_ir::counters", "requirement_order_bound").entered();
            if let Some(folded) = unknown_requirement() {
                clauses.push(FoldedClause { prefix: prefix.clone(), folded });
            }
        }
        canonical.map(|occurrence| OrderedOccurrence { key, occurrence })
    }).collect()
}

fn unknown_requirement() -> Option<FoldedRequirement> {
    let mut remaining = MAX_ITEM_WORK;
    let bdd = helm_schema_core::RequirementBdd::new(&[], &mut remaining)?;
    Some(FoldedRequirement {
        guard: bdd.finish(helm_schema_core::RequirementBdd::never())?,
        covered: false,
        absence_covered: true,
        projection_complete: false,
        proved_impossible: false,
    })
}

fn split_literal(atom: &helm_schema_core::Guard, taken: bool) -> Option<ConditionalGuard> {
    let predicate = helm_schema_core::Predicate::from(atom.clone());
    let predicate = if taken {
        predicate
    } else {
        predicate.negated()
    };
    let mut atoms = std::collections::BTreeSet::new();
    let mut remaining = MAX_ITEM_WORK;
    crate::value::collect_requirement_atoms(&predicate, &mut atoms, &mut remaining)?;
    let atoms = atoms.into_iter().collect::<Vec<_>>();
    let mut bdd = helm_schema_core::RequirementBdd::new(&atoms, &mut remaining)?;
    let root = bdd.predicate(&predicate)?;
    let guard = bdd.finish(root)?;
    match &guard {
        ConditionalGuard::Decision(graph) if graph.projection_is_exact() && graph.root() > 1 => {
            Some(guard)
        }
        _ => None,
    }
}

fn emit_requirement(
    paths: &mut AHashMap<ValuesPath, ContractPathAccumulator>,
    terminal_clauses: &mut Vec<GuardConjunction>,
    key: ConsumptionKey,
    folded: FoldedRequirement,
    dependency_roots: &std::collections::BTreeSet<ValuesPath>,
    prefix: &GuardPrefix,
) {
    emit_requirement_with_target(
        paths,
        terminal_clauses,
        key,
        folded,
        dependency_roots,
        prefix,
        None,
    );
}

fn emit_requirement_with_target(
    paths: &mut AHashMap<ValuesPath, ContractPathAccumulator>,
    terminal_clauses: &mut Vec<GuardConjunction>,
    key: ConsumptionKey,
    mut folded: FoldedRequirement,
    dependency_roots: &std::collections::BTreeSet<ValuesPath>,
    prefix: &GuardPrefix,
    target_override: Option<ContractRequirementTarget>,
) {
    folded.absence_covered = folded.absence_covered
        || folded.guard.is_self_truthy_for(&key.path)
        || folded.guard.is_self_presence_for(&key.path)
        || dependency_roots.contains(&key.path);
    let before = match &folded.guard {
        ConditionalGuard::Decision(graph) if graph.root() == 0 => {
            if !folded.proved_impossible && matches!(key.domain, ConsumptionDomain::Opaque { .. }) {
                record_opaque_use_without_guard(paths, &key.path);
            }
            return;
        }
        ConditionalGuard::Decision(graph) if graph.root() == 1 => Vec::new(),
        _ => vec![folded.guard.clone()],
    };
    let guards = GuardConjunction::prefixed(before, prefix.clone(), Vec::new());
    match key.domain {
        ConsumptionDomain::Known {
            preimage,
            requires_presence,
        } => {
            let mut target = requirement_target(&key.path);
            if let Some(kind) = target_override {
                target.kind = kind;
            }
            emit_known_requirement(
                paths,
                terminal_clauses,
                (key.path, target),
                preimage,
                requires_presence,
                guards,
                &folded,
            );
        }
        ConsumptionDomain::KnownFailure if !folded.covered => {
            if let Some(collection) = key.path.item_parent() {
                emit_member_known_failure(paths, &collection, &key.path, &guards);
            } else {
                terminal_clauses.push(guards);
            }
        }
        ConsumptionDomain::Opaque { .. } => {
            path_accumulator(paths, &key.path)
                .opaque_consumption_guards
                .get_or_insert_with(Vec::new)
                .push(guards);
        }
        ConsumptionDomain::KnownFailure | ConsumptionDomain::KnownAny => {}
    }
}

struct MemberFailureParts {
    outer_base: Vec<ConditionalGuard>,
    member_prefix_literals: Vec<ConditionalGuard>,
    main_graph: Option<helm_schema_core::RequirementGuard>,
}

fn collect_member_failure_parts(
    member: &ValuesPath,
    guards: &GuardConjunction,
) -> Option<MemberFailureParts> {
    let mut outer_base = Vec::new();
    let mut member_prefix_literals = Vec::new();
    let mut main_graph: Option<helm_schema_core::RequirementGuard> = None;

    for guard in guards {
        if !needs_member_lowering(guard) {
            outer_base.push(guard.clone());
            continue;
        }
        match guard {
            ConditionalGuard::Decision(graph) => {
                if !graph
                    .decisions()
                    .iter()
                    .all(|node| !tests_member(&node.test) || member_paths_under(&node.test, member))
                {
                    return None;
                }
                let restricted = graph.restrict(|atom| {
                    matches!(atom, ConditionalGuard::Absent { path } if path == member)
                        .then_some(false)
                });
                if restricted.root() == 0 {
                    return None;
                }
                if restricted.root() == 1 {
                    continue;
                }
                if let Some(literal) = single_member_literal(&restricted, member) {
                    member_prefix_literals.push(literal);
                } else if main_graph.replace(restricted).is_some() {
                    return None;
                }
            }
            other => {
                if matches!(other, ConditionalGuard::Absent { path } if path == member)
                    || !member_paths_under(other, member)
                {
                    return None;
                }
                member_prefix_literals.push(strip_member_prefix_guard(other, member));
            }
        }
    }

    Some(MemberFailureParts {
        outer_base,
        member_prefix_literals,
        main_graph,
    })
}

fn emit_member_known_failure(
    paths: &mut AHashMap<ValuesPath, ContractPathAccumulator>,
    collection: &ValuesPath,
    member: &ValuesPath,
    guards: &GuardConjunction,
) {
    let Some(MemberFailureParts {
        outer_base,
        member_prefix_literals,
        main_graph,
    }) = collect_member_failure_parts(member, guards)
    else {
        return;
    };

    let mut branches = Vec::new();
    if let Some(graph) = main_graph {
        let mut outer_branch = Vec::new();
        let mut remaining_branches = 64_usize;
        if !split_outer_and_member(
            &graph,
            &mut outer_branch,
            &mut branches,
            &mut remaining_branches,
        ) {
            return;
        }
    } else {
        branches.push((Vec::new(), None));
    }

    let always_reject = vec![super::FailValueRequirement::MatchesValue(
        std::sync::Arc::new(helm_schema_core::ValuePattern::AnyOf(Vec::new())),
    )];
    let implications = &mut path_accumulator(paths, collection).requirement_implications;
    for (branch_outer, branch_member) in branches {
        let mut outer = outer_base.clone();
        outer.extend(branch_outer);
        let mut member_parts = member_prefix_literals.clone();
        if let Some(member_graph) = branch_member
            && member_graph.root() > 1
        {
            let mapped =
                member_graph.map_value_paths(&mut |path| strip_member_prefix(&path, member));
            member_parts.push(ConditionalGuard::Decision(std::sync::Arc::new(mapped)));
        }
        member_parts.sort();
        member_parts.dedup();
        let target = match member_parts.len() {
            0 => ContractRequirementTarget::Members {
                allow_integer: true,
            },
            1 => ContractRequirementTarget::MembersAtWhere {
                guard: member_parts.remove(0),
                target_path: Vec::new(),
                allow_integer: true,
            },
            _ => ContractRequirementTarget::MembersAtWhere {
                guard: ConditionalGuard::AllOf(member_parts.into()),
                target_path: Vec::new(),
                allow_integer: true,
            },
        };
        implications.push(ContractRequirementImplication::from_conjunction(
            outer.into(),
            target,
            always_reject.clone(),
        ));
    }
}

fn single_member_literal(
    graph: &helm_schema_core::RequirementGuard,
    member: &ValuesPath,
) -> Option<ConditionalGuard> {
    let [node] = graph.decisions() else {
        return None;
    };
    if graph.root() != 2 || !tests_member(&node.test) {
        return None;
    }
    let stripped = strip_member_prefix_guard(&node.test, member);
    match (node.when_true, node.when_false) {
        (1, 0) => Some(stripped),
        (0, 1) => Some(ConditionalGuard::Not(std::sync::Arc::new(stripped))),
        _ => None,
    }
}

fn split_outer_and_member(
    graph: &helm_schema_core::RequirementGuard,
    outer: &mut Vec<ConditionalGuard>,
    out: &mut Vec<(
        Vec<ConditionalGuard>,
        Option<helm_schema_core::RequirementGuard>,
    )>,
    remaining_branches: &mut usize,
) -> bool {
    if graph.root() == 0 {
        return true;
    }
    let Some(outer_test) = graph
        .decisions()
        .iter()
        .rev()
        .find(|node| !tests_member(&node.test))
        .map(|node| node.test.clone())
    else {
        out.push((outer.clone(), (graph.root() > 1).then(|| graph.clone())));
        return true;
    };
    let Some(next_remaining) = remaining_branches.checked_sub(1) else {
        return false;
    };
    *remaining_branches = next_remaining;
    let on_true = graph.restrict(|atom| (atom == &outer_test).then_some(true));
    let on_false = graph.restrict(|atom| (atom == &outer_test).then_some(false));
    if on_true == on_false {
        return split_outer_and_member(&on_true, outer, out, remaining_branches);
    }
    if on_true.root() != 0 {
        outer.push(outer_test.clone());
        let ok = split_outer_and_member(&on_true, outer, out, remaining_branches);
        outer.pop();
        if !ok {
            return false;
        }
    }
    if on_false.root() != 0 {
        outer.push(ConditionalGuard::Not(std::sync::Arc::new(outer_test)));
        let ok = split_outer_and_member(&on_false, outer, out, remaining_branches);
        outer.pop();
        if !ok {
            return false;
        }
    }
    true
}

fn member_paths_under(guard: &ConditionalGuard, member: &ValuesPath) -> bool {
    guard.value_paths().iter().all(|path| {
        (path == member || path.is_descendant_of(member))
            && path
                .segments()
                .skip(member.segments().len())
                .all(|segment| !segment.is_each_member())
    })
}

fn strip_member_prefix(path: &ValuesPath, member: &ValuesPath) -> ValuesPath {
    ValuesPath::from_segments(path.segments().skip(member.segments().len()).cloned())
}

fn strip_member_prefix_guard(guard: &ConditionalGuard, member: &ValuesPath) -> ConditionalGuard {
    guard
        .clone()
        .map_value_paths(&mut |path| strip_member_prefix(&path, member))
}

fn emit_range_key_prefix_requirements(
    paths: &mut AHashMap<ValuesPath, ContractPathAccumulator>,
    terminal_clauses: &mut Vec<GuardConjunction>,
    key: &ConsumptionKey,
    collection: &ValuesPath,
    occurrences: &[&FrozenConsumption],
    dependency_roots: &std::collections::BTreeSet<ValuesPath>,
) {
    use helm_schema_core::{Guard, RequirementAtom};

    let mut prefixes = BTreeMap::<Guard, String>::new();
    let mut walk = crate::value::GuardWalk::default();
    let mut identities = crate::value::RequirementIdentities::default();
    for occurrence in occurrences {
        let mut atoms = std::collections::BTreeSet::new();
        let mut remaining = MAX_ITEM_WORK;
        if occurrence
            .atoms(&mut atoms, &mut remaining, &mut walk, &mut identities)
            .is_none()
        {
            continue;
        }
        for atom in atoms {
            let RequirementAtom::Value(guard) = atom else {
                continue;
            };
            match &guard {
                Guard::RangeKeyPrefix { path, prefix }
                    if path == collection && !prefix.is_empty() =>
                {
                    prefixes
                        .entry(guard.clone())
                        .or_insert_with(|| prefix.clone());
                }
                Guard::RangeKeyMatches { path, pattern } if path == collection => {
                    if let Some(prefix) = literal_prefix_of_regex(pattern) {
                        prefixes.entry(guard.clone()).or_insert(prefix);
                    }
                }
                _ => {}
            }
        }
    }
    for (guard_atom, prefix) in prefixes {
        let cofactored = occurrences
            .iter()
            .filter_map(|occurrence| occurrence.cofactor(&guard_atom, true))
            .collect::<Vec<_>>();
        if cofactored.is_empty() {
            continue;
        }
        let refs = cofactored.iter().collect::<Vec<_>>();
        let clauses = fold_clauses(
            &refs,
            &ExistingCoverage::default(),
            None,
            helm_schema_core::RequirementBdd::WORK_BUDGET,
        );
        for clause in clauses {
            emit_requirement_with_target(
                paths,
                terminal_clauses,
                key.clone(),
                clause.folded,
                dependency_roots,
                &clause.prefix,
                Some(ContractRequirementTarget::MembersMatchingPrefix {
                    prefix: prefix.clone(),
                }),
            );
        }
    }
}

/// Parses an anchored literal-prefix RE2 pattern `^<escaped-literal>` into its unescaped prefix.
/// Returns `None` for any unescaped regex metacharacter, character class escape, or empty prefix.
fn literal_prefix_of_regex(pattern: &str) -> Option<String> {
    let rest = pattern.strip_prefix('^')?;
    let mut prefix = String::with_capacity(rest.len());
    let mut chars = rest.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => {
                let escaped = chars.next()?;
                if matches!(
                    escaped,
                    '\\' | '.'
                        | '+'
                        | '*'
                        | '?'
                        | '('
                        | ')'
                        | '|'
                        | '['
                        | ']'
                        | '{'
                        | '}'
                        | '^'
                        | '$'
                        | '-'
                ) {
                    prefix.push(escaped);
                } else {
                    return None;
                }
            }
            '.' | '+' | '*' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$' => {
                return None;
            }
            other => prefix.push(other),
        }
    }
    (!prefix.is_empty()).then_some(prefix)
}

fn emit_known_requirement(
    paths: &mut AHashMap<ValuesPath, ContractPathAccumulator>,
    terminal_clauses: &mut Vec<GuardConjunction>,
    (
        path,
        RequirementTarget {
            path: target_path,
            kind: target,
        },
    ): (ValuesPath, RequirementTarget),
    mut preimage: super::FailValueRequirement,
    requires_presence: bool,
    guards: GuardConjunction,
    folded: &FoldedRequirement,
) {
    if let super::FailValueRequirement::MemberHost {
        handled_kinds: _,
        complete_domain,
    } = &mut preimage
    {
        *complete_domain = folded.projection_complete;
    }
    let member = !matches!(target, ContractRequirementTarget::Value);
    let optional_field = !requires_presence && optional_member_field(&target, &preimage);
    let fold_self_null = matches!(target, ContractRequirementTarget::Members { .. })
        && matches!(preimage, super::FailValueRequirement::MemberHost { .. });
    let guards = if member && guards.iter().any(needs_member_lowering) {
        let Some(MemberConditions {
            outer,
            selector,
            handles_null,
        }) = member_conditions(
            &guards,
            &target_path,
            optional_field.then_some(&path),
            fold_self_null,
        )
        else {
            return;
        };
        if handles_null {
            add_handled_null(&mut preimage);
        }
        if let Some(selector) = selector {
            if !folded.covered {
                emit_selected_member_requirement(
                    &mut path_accumulator(paths, &target_path).requirement_implications,
                    target,
                    outer,
                    selector,
                    preimage,
                    requires_presence,
                );
            }
            return;
        }
        outer
    } else {
        guards
    };
    if matches!(target, ContractRequirementTarget::MembersAt { .. })
        && !requires_presence
        && !optional_field
    {
        return;
    }
    if !folded.covered {
        path_accumulator(paths, &target_path)
            .requirement_implications
            .push(ContractRequirementImplication::from_conjunction(
                guards.clone(),
                target,
                vec![preimage],
            ));
    }
    if requires_presence && !member && !folded.absence_covered {
        let mut clause = guards;
        clause.push(ConditionalGuard::Absent { path });
        terminal_clauses.push(clause);
    }
}

fn optional_member_field(
    target: &ContractRequirementTarget,
    preimage: &super::FailValueRequirement,
) -> bool {
    matches!(preimage, super::FailValueRequirement::Iterable { .. })
        || matches!(
            target,
            ContractRequirementTarget::MembersAt { target_path, allow_integer: _ }
                if target_path.len() == 1
        ) && matches!(
            preimage,
            super::FailValueRequirement::MemberHost { handled_kinds, complete_domain: _ }
                if handled_kinds.iter().any(|kind| kind == "null")
        )
}

fn tests_member(guard: &ConditionalGuard) -> bool {
    guard.value_paths().iter().any(|path| {
        path.segments()
            .any(helm_schema_core::Segment::is_each_member)
    })
}

fn needs_member_lowering(guard: &ConditionalGuard) -> bool {
    match guard {
        ConditionalGuard::Decision(graph) => graph
            .decisions()
            .iter()
            .any(|node| !node.test.is_exact_requirement_atom()),
        _ => tests_member(guard),
    }
}

fn emit_selected_member_requirement(
    requirements: &mut Vec<ContractRequirementImplication>,
    target: ContractRequirementTarget,
    outer: GuardConjunction,
    selector: ConditionalGuard,
    preimage: super::FailValueRequirement,
    requires_presence: bool,
) {
    let (target_path, allow_integer) = match target {
        ContractRequirementTarget::Members { allow_integer } => (Vec::new(), allow_integer),
        ContractRequirementTarget::MembersAt {
            target_path,
            allow_integer,
        } => (target_path, allow_integer),
        _ => return,
    };
    if requires_presence && !target_path.is_empty() {
        requirements.push(ContractRequirementImplication::from_conjunction(
            outer.clone(),
            ContractRequirementTarget::MembersAtWhere {
                guard: selector.clone(),
                target_path: Vec::new(),
                allow_integer,
            },
            vec![super::FailValueRequirement::FieldPresentNotNull {
                path: target_path.clone(),
            }],
        ));
    }
    requirements.push(ContractRequirementImplication::from_conjunction(
        outer,
        ContractRequirementTarget::MembersAtWhere {
            guard: selector,
            target_path,
            allow_integer,
        },
        vec![preimage],
    ));
}

struct MemberConditions {
    outer: GuardConjunction,
    selector: Option<ConditionalGuard>,
    handles_null: bool,
}

fn add_handled_null(preimage: &mut super::FailValueRequirement) {
    if let super::FailValueRequirement::MemberHost {
        handled_kinds,
        complete_domain: _,
    } = preimage
        && !handled_kinds.iter().any(|kind| kind == "null")
    {
        handled_kinds.push("null".to_owned());
        handled_kinds.sort();
    }
}

fn is_not_null_for(guard: &ConditionalGuard, target: &ValuesPath) -> bool {
    match guard {
        ConditionalGuard::NotEq {
            path,
            value: helm_schema_core::GuardValue::Null,
        } => path == target,
        ConditionalGuard::Not(inner) => match inner.as_ref() {
            ConditionalGuard::Eq {
                path,
                value: helm_schema_core::GuardValue::Null,
            } => path == target,
            ConditionalGuard::TypeIs { path, schema_type } => {
                path == target && schema_type == "null"
            }
            _ => false,
        },
        _ => false,
    }
}

fn member_conditions(
    guards: &GuardConjunction,
    collection: &ValuesPath,
    optional_field: Option<&ValuesPath>,
    fold_self_null: bool,
) -> Option<MemberConditions> {
    let mut member = collection.clone();
    member.push_each_member();
    let mut selected = Vec::new();
    let mut outer = Vec::new();
    let mut handles_null = false;
    for guard in guards {
        if !needs_member_lowering(guard) {
            outer.push(guard.clone());
            continue;
        }
        let mut literals = Vec::new();
        if let ConditionalGuard::Decision(graph) = guard {
            let mut node = graph.root();
            while node > 1 {
                let RequirementDecision {
                    test,
                    when_true,
                    when_false,
                } = graph.decisions().get(node - 2)?;
                if *when_false == 0 {
                    literals.push(test.clone());
                    node = *when_true;
                } else if *when_true == 0 {
                    literals.push(ConditionalGuard::Not(std::sync::Arc::new(test.clone())));
                    node = *when_false;
                } else {
                    return None;
                }
            }
            if node != 1 {
                return None;
            }
        } else {
            literals.push(guard.clone());
        }
        for literal in literals {
            if !tests_member(&literal) {
                outer.push(literal);
                continue;
            }
            if let ConditionalGuard::Not(test) = &literal
                && let ConditionalGuard::Absent { path } = test.as_ref()
                && (path == &member || optional_field == Some(path))
            {
                continue;
            }
            if fold_self_null && is_not_null_for(&literal, &member) {
                handles_null = true;
                continue;
            }
            if !literal.value_paths().iter().all(|path| {
                (path == &member || path.is_descendant_of(&member))
                    && path
                        .segments()
                        .skip(member.segments().len())
                        .all(|s| !s.is_each_member())
            }) {
                return None;
            }
            selected.push(literal.map_value_paths(&mut |path| {
                ValuesPath::from_segments(path.segments().skip(member.segments().len()).cloned())
            }));
        }
    }
    selected.sort();
    selected.dedup();
    let selector = match selected.len() {
        0 => None,
        1 => selected.pop(),
        _ => Some(ConditionalGuard::AllOf(selected.into())),
    };
    Some(MemberConditions {
        outer: outer.into(),
        selector,
        handles_null,
    })
}

/// An opaque use whose guard did not fit its allowance. The declared default is replaced as for
/// any opaque use, and the type it would assert under the use's guard is asserted under that
/// guard's narrowest under-approximation, `never`: losing the guard only widens (ADR 0072 §10).
fn record_opaque_use_without_guard(
    paths: &mut AHashMap<ValuesPath, ContractPathAccumulator>,
    path: &ValuesPath,
) {
    let mut remaining = helm_schema_core::RequirementBdd::WORK_BUDGET;
    let never = helm_schema_core::RequirementBdd::new(&[], &mut remaining)
        .and_then(|bdd| bdd.finish(helm_schema_core::RequirementBdd::never()));
    // An empty decision graph fits any allowance; without one the use cannot be recorded
    // without a guard at all, which would tighten.
    let Some(never) = never else {
        return;
    };
    path_accumulator(paths, path)
        .opaque_consumption_guards
        .get_or_insert_with(Vec::new)
        .push(vec![never].into());
}

/// The consumptions grouped by fold key, and the paths of opaque uses left out of every group.
struct Grouped<'a> {
    groups: BTreeMap<ConsumptionKey, Vec<&'a FrozenConsumption>>,
    /// Groups of consumptions whose ordered key inventory exceeded its allowance, in order of
    /// first occurrence.
    overflow: Vec<(ConsumptionKey, Vec<&'a FrozenConsumption>)>,
    opaque: Vec<&'a ValuesPath>,
}

/// Groups the consumptions by fold key. A consumption whose ordered grouping inventory exceeds
/// its own allowance keeps its demand (ADR 0072 §10): it joins the occurrences with an equal
/// key through a digest and one full comparison, which cost only its own key whatever else the
/// chart records, so complementary choices among them still fold together. An opaque one is
/// kept as a use without a guard.
fn group_consumptions(consumptions: &[FrozenConsumption]) -> Grouped<'_> {
    use std::hash::{Hash as _, Hasher as _};

    let mut groups = BTreeMap::<ConsumptionKey, Vec<&FrozenConsumption>>::new();
    let mut overflow = Vec::<(ConsumptionKey, Vec<&FrozenConsumption>)>::new();
    let mut digests = std::collections::HashMap::<u64, Vec<usize>>::new();
    let mut opaque = Vec::new();
    for consumption in consumptions {
        let mut allowance = MAX_ITEM_WORK;
        let key = consumption
            .charge_grouping(&mut allowance, ITEM_COMPARISONS)
            .map(|()| consumption.fold_key());
        let Some(key) = key else {
            let _bound = tracing::debug_span!(
                target: "helm_schema_ir::counters",
                "requirement_grouping_bound"
            )
            .entered();
            if matches!(consumption.domain, ConsumptionDomain::Opaque { .. }) {
                opaque.push(&consumption.path);
                continue;
            }
            let key = consumption.fold_key();
            let mut hasher = std::hash::DefaultHasher::new();
            key.hash(&mut hasher);
            let candidates = digests.entry(hasher.finish()).or_default();
            let existing = candidates.iter().copied().find(|&index| {
                overflow
                    .get(index)
                    .is_some_and(|(existing, _)| existing == &key)
            });
            if let Some((_, members)) = existing.and_then(|index| overflow.get_mut(index)) {
                members.push(consumption);
            } else {
                candidates.push(overflow.len());
                overflow.push((key, vec![consumption]));
            }
            continue;
        };
        groups.entry(key).or_default().push(consumption);
    }
    Grouped {
        groups,
        overflow,
        opaque,
    }
}

/// The dependency values roots; a linear scan of the recorded paths.
fn collect_dependency_roots(
    paths: &AHashMap<ValuesPath, ContractPathAccumulator>,
) -> std::collections::BTreeSet<ValuesPath> {
    paths
        .iter()
        .filter(|(_, accumulator)| {
            accumulator
                .facts
                .facts
                .accepted_dependency_values_root_fragment
        })
        .map(|(path, _)| path.clone())
        .collect()
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct FoldedRequirement {
    pub(super) guard: ConditionalGuard,
    covered: bool,
    absence_covered: bool,
    pub(super) projection_complete: bool,
    /// The local union was false before unresolved choices were projected.
    pub(super) proved_impossible: bool,
}

#[derive(Default)]
pub(super) struct ExistingCoverage {
    body: Vec<helm_schema_core::Predicate>,
    absence: Vec<helm_schema_core::Predicate>,
}

/// Indexes the terminal clauses that cover an absence. A clause whose inventory exceeds its own
/// allowance is left out: it then covers nothing, so the requirement it would cover is emitted.
fn absence_coverage(
    terminal: &[GuardConjunction],
) -> ahash::AHashMap<ValuesPath, Vec<helm_schema_core::Predicate>> {
    let mut indexed = ahash::AHashMap::<ValuesPath, Vec<helm_schema_core::Predicate>>::new();
    for guards in terminal {
        let mut allowance = MAX_ITEM_WORK;
        if guards.len() > 64
            || guards
                .len()
                .checked_mul(ITEM_COMPARISONS)
                .and_then(|cost| allowance.checked_sub(cost))
                .is_none_or(|left| {
                    allowance = left;
                    !guards
                        .iter()
                        .all(|guard| guard.charge_requirement_inventory(&mut allowance).is_some())
                })
        {
            let _bound =
                tracing::debug_span!(target: "helm_schema_ir::counters", "requirement_absence_bound")
                    .entered();
            continue;
        }
        for guard in guards {
            if let ConditionalGuard::Absent { path } = guard {
                indexed
                    .entry(path.clone())
                    .or_default()
                    .push(helm_schema_core::Predicate::all(
                        guards.iter().map(ConditionalGuard::predicate).collect(),
                    ));
            }
        }
    }
    indexed
}

fn existing_coverage(
    paths: &AHashMap<ValuesPath, ContractPathAccumulator>,
    terminal: &[GuardConjunction],
    absence_by_path: &ahash::AHashMap<ValuesPath, Vec<helm_schema_core::Predicate>>,
    key: &ConsumptionKey,
    remaining: &mut usize,
) -> Option<ExistingCoverage> {
    let mut body = Vec::new();
    match &key.domain {
        ConsumptionDomain::Known {
            preimage,
            requires_presence: _,
        } => {
            if let Some(accumulator) = paths.get(&key.path) {
                *remaining = remaining.checked_sub(accumulator.requirement_implications.len())?;
                for implication in &accumulator.requirement_implications {
                    *remaining = remaining.checked_sub(implication.requirements.len())?;
                    if !matches!(implication.target, ContractRequirementTarget::Value) {
                        continue;
                    }
                    let exact = implication
                        .requirements
                        .iter()
                        .any(|old| same_preimage(old, preimage));
                    let non_nil = implication
                        .requirements
                        .iter()
                        .any(|old| nullable_preimage(old, preimage));
                    if exact || non_nil {
                        body.extend(coverage_predicate(
                            &implication.outer_guards,
                            (!exact).then_some(&key.path),
                            remaining,
                        ));
                    }
                }
            }
            if let Some(parent) = key.path.item_parent()
                && let Some(accumulator) = paths.get(&parent)
            {
                *remaining = remaining.checked_sub(accumulator.requirement_implications.len())?;
                for implication in &accumulator.requirement_implications {
                    *remaining = remaining.checked_sub(implication.requirements.len())?;
                    if !matches!(
                        implication.target,
                        ContractRequirementTarget::Members { .. }
                    ) {
                        continue;
                    }
                    let exact = implication
                        .requirements
                        .iter()
                        .any(|old| same_preimage(old, preimage));
                    let non_nil = implication
                        .requirements
                        .iter()
                        .any(|old| nullable_preimage(old, preimage));
                    if exact || non_nil {
                        body.extend(coverage_predicate(
                            &implication.outer_guards,
                            (!exact).then_some(&key.path),
                            remaining,
                        ));
                    }
                }
            }
        }
        ConsumptionDomain::KnownFailure => {
            if key.path.item_parent().is_none() {
                *remaining = remaining.checked_sub(terminal.len())?;
                for guards in terminal {
                    body.extend(coverage_predicate(guards, None, remaining));
                }
            }
        }
        ConsumptionDomain::KnownAny | ConsumptionDomain::Opaque { .. } => {}
    }
    let absence = absence_by_path
        .get(&key.path)
        .map(Vec::as_slice)
        .unwrap_or_default();
    *remaining = remaining.checked_sub(absence.len())?;
    Some(ExistingCoverage {
        body,
        absence: absence.to_vec(),
    })
}

/// The predicate of one earlier clause that may cover a group. A clause that does not fit the
/// group's allowance covers nothing, so the group's requirement is emitted, possibly redundant.
fn coverage_predicate(
    guards: &GuardConjunction,
    non_nil: Option<&ValuesPath>,
    remaining: &mut usize,
) -> Option<helm_schema_core::Predicate> {
    let skipped = || {
        let _bound =
            tracing::debug_span!(target: "helm_schema_ir::counters", "requirement_clause_bound")
                .entered();
    };
    let Some(allowance) = remaining.checked_sub(guards.len() + 1) else {
        *remaining = 0;
        skipped();
        return None;
    };
    *remaining = allowance;
    if guards.len() > 64
        || !guards
            .iter()
            .all(|guard| guard.charge_requirement_inventory(remaining).is_some())
    {
        skipped();
        return None;
    }
    let mut predicates = guards
        .iter()
        .map(ConditionalGuard::predicate)
        .collect::<Vec<_>>();
    let non_nil = non_nil.filter(|path| !guards.iter().any(|guard| guard.is_self_truthy_for(path)
        || matches!(guard, ConditionalGuard::NotEq { path: tested, value: helm_schema_core::GuardValue::Null } if tested == *path)
        || matches!(guard, ConditionalGuard::TypeIs { path: tested, schema_type } if tested == *path && schema_type != "null")));
    if let Some(path) = non_nil {
        predicates.push(
            helm_schema_core::Predicate::from(super::Guard::Eq {
                path: path.clone(),
                value: helm_schema_core::GuardValue::Null,
            })
            .negated(),
        );
    }
    Some(helm_schema_core::Predicate::all(predicates))
}

fn same_preimage(old: &super::FailValueRequirement, new: &super::FailValueRequirement) -> bool {
    use super::FailValueRequirement;
    old == new
        || match (old, new) {
            (
                FailValueRequirement::MemberHost {
                    handled_kinds: old,
                    complete_domain: _,
                },
                FailValueRequirement::MemberHost {
                    handled_kinds: new,
                    complete_domain: _,
                },
            ) => old.iter().all(|kind| new.contains(kind)),
            (
                FailValueRequirement::SchemaTypeEvenNull(kind),
                FailValueRequirement::MemberHost { .. },
            ) => kind == "object",
            (
                FailValueRequirement::SchemaType(kind),
                FailValueRequirement::MemberHost {
                    handled_kinds,
                    complete_domain: _,
                },
            ) => kind == "object" && handled_kinds.iter().any(|kind| kind == "null"),
            _ => false,
        }
}

fn nullable_preimage(old: &super::FailValueRequirement, new: &super::FailValueRequirement) -> bool {
    use super::FailValueRequirement;
    match (old, new) {
        (FailValueRequirement::SchemaType(old), FailValueRequirement::SchemaTypeEvenNull(new)) => {
            old == new && old != "null"
        }
        (FailValueRequirement::SchemaType(kind), FailValueRequirement::MemberHost { .. }) => {
            kind == "object"
        }
        (
            FailValueRequirement::MemberHost {
                handled_kinds: old,
                complete_domain: _,
            },
            FailValueRequirement::MemberHost {
                handled_kinds: new,
                complete_domain: _,
            },
        ) => {
            old.iter().any(|kind| kind == "null")
                && old.iter().all(|kind| kind == "null" || new.contains(kind))
        }
        _ => false,
    }
}

/// Folds one group, and when its coverage by earlier clauses does not fit the allowance, folds it
/// again without that coverage: the requirement is then only possibly redundant, never lost
/// (ADR 0072 §10).
fn fold_or_uncovered(
    occurrences: &[&FrozenConsumption],
    covers: &ExistingCoverage,
    presence: Option<&ValuesPath>,
    identities: &mut crate::value::RequirementIdentities,
    work: usize,
) -> Option<FoldedRequirement> {
    let folded = fold(occurrences, covers, presence, identities, work).or_else(|| {
        if covers.body.is_empty() && covers.absence.is_empty() {
            return None;
        }
        let _bound = tracing::debug_span!(
            target: "helm_schema_ir::counters",
            "requirement_coverage_bound"
        )
        .entered();
        fold(
            occurrences,
            &ExistingCoverage::default(),
            presence,
            identities,
            work,
        )
    });
    if folded.is_none() {
        let _bound = tracing::debug_span!(
            target: "helm_schema_ir::counters",
            "requirement_bound",
            occurrences = occurrences.len()
        )
        .entered();
    }
    folded
}

/// Folds one group on an allowance of its own: whether a group completes never depends on how
/// much the groups before it spent (ADR 0072 §10). Coverage only marks the demand redundant, so
/// a cone that exhausts with it proves no coverage and the demand is folded alone.
fn fold(
    occurrences: &[&FrozenConsumption],
    covers: &ExistingCoverage,
    presence: Option<&ValuesPath>,
    identities: &mut crate::value::RequirementIdentities,
    work: usize,
) -> Option<FoldedRequirement> {
    let mut local = work;
    fold_with_budget(occurrences, covers, presence, &mut local, identities)
}

fn fold_with_budget(
    occurrences: &[&FrozenConsumption],
    covers: &ExistingCoverage,
    presence: Option<&ValuesPath>,
    remaining: &mut usize,
    identities: &mut crate::value::RequirementIdentities,
) -> Option<FoldedRequirement> {
    // A literal true occurrence fixes the raw union before projection.
    // Coverage still needs its usual proof on the same allowance.
    let occurrences = if occurrences.len() > 1
        && let Some(unconditional) = occurrences.iter().find(|item| item.is_raw_unconditional())
    {
        let _proof = tracing::debug_span!(
            target: "helm_schema_ir::counters",
            "requirement_unconditional_union",
            occurrences = occurrences.len(),
        )
        .entered();
        std::slice::from_ref(unconditional)
    } else {
        occurrences
    };
    // One inventory walk per fold: the occurrences share guard nodes, and each node is charged
    // once.
    let mut atoms = std::collections::BTreeSet::new();
    let mut walk = crate::value::GuardWalk::default();
    occurrences.iter().try_for_each(|consumption| {
        consumption.atoms(&mut atoms, remaining, &mut walk, identities)
    })?;
    covers
        .body
        .iter()
        .chain(&covers.absence)
        .try_for_each(|predicate| {
            crate::value::collect_requirement_atoms(predicate, &mut atoms, remaining)
        })?;
    let absence_atom = presence.map(|path| {
        helm_schema_core::RequirementAtom::Value(super::Guard::Absent { path: path.clone() })
    });
    if let Some(atom) = &absence_atom {
        atom.charge_inventory(remaining, 2 + atoms.len().max(1).ilog2() as usize)?;
        atoms.insert(atom.clone());
    }
    let atoms = atoms.into_iter().collect::<Vec<_>>();
    let member = occurrences.first().and_then(|occurrence| {
        let index = occurrence
            .path
            .segments()
            .position(helm_schema_core::Segment::is_each_member)?;
        Some(ValuesPath::from_segments(
            occurrence.path.segments().take(index + 1).cloned(),
        ))
    });
    let mut bdd = helm_schema_core::RequirementBdd::new(&atoms, remaining)?;
    if let Some(member) = &member {
        bdd = bdd.in_member_scope(member);
    }
    let mut root = helm_schema_core::RequirementBdd::never();
    let mut shared = crate::value::GuardImports::default();
    for consumption in occurrences {
        let occurrence = consumption.import(&mut bdd, &mut shared, identities)?;
        root = bdd.or(root, occurrence)?;
    }
    let root = bdd.restrict_disjoint(root);
    let proved_impossible = helm_schema_core::RequirementBdd::is_never(root);
    let mut old = helm_schema_core::RequirementBdd::never();
    let projected = bdd.project(root)?;
    for predicate in &covers.body {
        let predicate = bdd.predicate(predicate)?;
        old = bdd.or(old, predicate)?;
    }
    let not_old = bdd.not(old)?;
    let uncovered = bdd.and(projected, not_old)?;
    let uncovered = bdd.restrict_disjoint(uncovered);
    let covered = helm_schema_core::RequirementBdd::is_never(uncovered);
    let absence_covered = if let Some(atom) = &absence_atom {
        let absent = bdd.atom(atom)?;
        let missing = bdd.and(projected, absent)?;
        let mut old = helm_schema_core::RequirementBdd::never();
        for predicate in &covers.absence {
            let predicate = bdd.predicate(predicate)?;
            old = bdd.or(old, predicate)?;
        }
        let not_old = bdd.not(old)?;
        let uncovered = bdd.and(missing, not_old)?;
        let uncovered = bdd.restrict_disjoint(uncovered);
        helm_schema_core::RequirementBdd::is_never(uncovered)
    } else {
        true
    };
    let guard = bdd.finish(root)?;
    let projection_complete =
        matches!(&guard, ConditionalGuard::Decision(graph) if graph.projection_is_exact());
    Some(FoldedRequirement {
        guard,
        covered,
        absence_covered,
        projection_complete,
        proved_impossible,
    })
}

struct RequirementTarget {
    path: ValuesPath,
    kind: ContractRequirementTarget,
}

fn requirement_target(path: &ValuesPath) -> RequirementTarget {
    let mut parent = ValuesPath::default();
    let mut suffix = Vec::new();
    let mut member = false;
    for segment in path.segments() {
        if member {
            suffix.push(segment.encode_component());
        } else if segment.is_each_member() {
            member = true;
        } else {
            parent = ValuesPath::from_segments(parent.segments().cloned().chain([segment.clone()]));
        }
    }
    if !member {
        return RequirementTarget {
            path: path.clone(),
            kind: ContractRequirementTarget::Value,
        };
    }
    let target = if suffix.is_empty() {
        ContractRequirementTarget::Members {
            allow_integer: true,
        }
    } else {
        ContractRequirementTarget::MembersAt {
            target_path: suffix,
            allow_integer: true,
        }
    };
    RequirementTarget {
        path: parent,
        kind: target,
    }
}

#[cfg(test)]
#[path = "../tests/requirement_export_memory.rs"]
mod tests;
