use std::rc::Rc;

use super::{
    BTreeMap, BTreeSet, ConditionalGuard, ContractUse, Guard, Predicate, ProviderSchemaUse,
    ValueKind, ValuesPath,
};

/// Paths tested under a HARD negation of the predicate: every
/// `Predicate::Not` subtree except plain presence (`¬Absent`), whose
/// positive reading keeps it out of the dormancy class.
pub(super) fn hard_negation_paths(predicate: &Predicate, out: &mut BTreeSet<String>) {
    match predicate.kind() {
        helm_schema_core::PredicateKind::Not(inner) => {
            if !matches!(
                inner.kind(),
                helm_schema_core::PredicateKind::Guard(Guard::Absent { .. })
            ) {
                out.extend(inner.value_paths().into_iter().map(|path| path.encode()));
            }
        }
        helm_schema_core::PredicateKind::And(items)
        | helm_schema_core::PredicateKind::Or(items) => {
            for item in items {
                hard_negation_paths(item, out);
            }
        }
        _ => {}
    }
}

pub(super) fn lowerable_conditional_guard_set(
    contract_use: &ContractUse,
    predicates: &[Predicate],
    queries: &mut RowGuardQueries,
) -> Option<Vec<ConditionalGuard>> {
    // A key-equality conjunct subsumes its companion iteration conjunct:
    // the has-key lowering already implies the range reaches that member
    // (prometheus's serverFiles dispatch around the remoteWrite rows).
    let source_path = contract_use.source_expr.clone();
    let source_expr = source_path.encode();
    let key_equals_ranges: BTreeSet<&helm_schema_core::ValuesPath> = predicates
        .iter()
        .filter_map(|predicate| match predicate.kind() {
            helm_schema_core::PredicateKind::Guard(Guard::RangeKeyEquals { path, .. }) => {
                Some(path)
            }
            _ => None,
        })
        .collect();
    let mut guards = Vec::new();
    for predicate in predicates {
        // The row's own iteration (`range .Values.x` around a render of
        // `.Values.x` itself) is how the row fires, not a foreign
        // condition; the overlay keys on the residual conjuncts. A range
        // over a DIFFERENT path stays unlowerable unless a key-equality
        // pins the exact member the iteration must contain.
        if matches!(
            predicate.kind(),
            helm_schema_core::PredicateKind::Guard(Guard::Range { path })
                if path == &source_path
                    || range_guard_is_iteration_ancestor(&source_expr, path)
                    || key_equals_ranges.contains(path)
        ) {
            continue;
        }
        extend_lowerable_predicate(predicate, &source_path, &mut guards, queries)?;
    }
    // Go-formatted container rows apply only to object/array values; scope their overlay lane
    // directly from `ValueKind` rather than synthesizing a `TypeIs` guard into `ContractUse.condition`.
    match contract_use.kind {
        ValueKind::GoFormattedMap => guards.push(ConditionalGuard::TypeIs {
            path: source_path.clone(),
            schema_type: "object".to_owned(),
        }),
        ValueKind::GoFormattedSequence => guards.push(ConditionalGuard::TypeIs {
            path: source_path.clone(),
            schema_type: "array".to_owned(),
        }),
        ValueKind::Scalar
        | ValueKind::PartialScalar
        | ValueKind::Fragment
        | ValueKind::Serialized
        | ValueKind::YamlSerialized
        | ValueKind::TemplatedYamlSerialized
        | ValueKind::WidenedDependency
        | ValueKind::WidenedRegion => {}
    }
    guards.extend(
        contract_use
            .validity
            .iter()
            .cloned()
            .map(ConditionalGuard::Validity),
    );
    ConditionalGuard::canonicalize_conjunction(&mut guards);
    Some(guards)
}

/// Collapse per-layer spellings of one merged read out of an arm gate.
/// A conjunction of `Truthy(layer.suffix)` guards sharing a suffix across
/// two or more merge layers is the historic all-paths approximation of
/// the merged member's truthiness: the merged value is truthy when ANY
/// layer supplies it, so the conjunctive form under-fires on live
/// renders. The group collapses to that disjunction, with a wildcard
/// (per-set) layer contributing the non-emptiness of the collection it
/// iterates — the strongest spelling the document root has for "some
/// member could supply this".
pub(super) fn collapse_layered_truthy_gates<'a>(
    guards: Vec<ConditionalGuard>,
    layers: impl IntoIterator<Item = &'a helm_schema_core::ValuesPath>,
) -> Vec<ConditionalGuard> {
    // Layers arrive member-projected (each ends with the row's shared
    // member suffix); the merge ROOTS are the layers with the longest
    // common dot-suffix stripped.
    let split: Vec<Vec<helm_schema_core::Segment>> = layers
        .into_iter()
        .map(|layer| layer.segments().cloned().collect())
        .collect();
    let Some(first) = split.first() else {
        return guards;
    };
    let mut common = 0;
    'suffix: while common < first.len() {
        let candidate = first
            .len()
            .checked_sub(1 + common)
            .and_then(|index| first.get(index));
        let Some(candidate) = candidate else {
            break;
        };
        for segments in &split {
            let segment = segments
                .len()
                .checked_sub(1 + common)
                .filter(|&index| index > 0)
                .and_then(|index| segments.get(index));
            if segment != Some(candidate) {
                break 'suffix;
            }
        }
        common += 1;
    }
    let roots: Vec<helm_schema_core::ValuesPath> = split
        .iter()
        .map(|segments| {
            let keep = segments.len().saturating_sub(common);
            helm_schema_core::ValuesPath::from_segments(
                segments.get(..keep).unwrap_or_default().iter().cloned(),
            )
        })
        .collect();
    let concrete_layers: Vec<&helm_schema_core::ValuesPath> = roots
        .iter()
        .filter(|layer| !values_path_contains_wildcard(layer))
        .collect();
    // A wildcard layer has no document-root spelling of its own, but a
    // per-set member can only supply the merged value when the set
    // collection HAS members, so the layer contributes that collection's
    // non-emptiness. It is implied by every state the real layer holds in,
    // which is what an arm gate needs.
    //
    // The collection is everything before the layer's first `*`. A layer
    // spelled entirely concretely contributes no wildcard collection.
    let wildcard_collections: Vec<helm_schema_core::ValuesPath> = roots
        .iter()
        .filter_map(|layer| {
            let segments = layer.segments().collect::<Vec<_>>();
            let wildcard = segments
                .iter()
                .position(|segment| segment.is_each_member())?;
            let prefix = segments.get(..wildcard)?;
            (!prefix.is_empty())
                .then(|| helm_schema_core::ValuesPath::from_segments(prefix.iter().copied()))
        })
        .collect();
    let mut suffix_members: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();
    for (index, guard) in guards.iter().enumerate() {
        let ConditionalGuard::Truthy { path } = guard else {
            continue;
        };
        for layer in &concrete_layers {
            if let Some(suffix) = layered_guard_suffix(path, layer) {
                suffix_members.entry(suffix).or_default().insert(index);
            }
        }
    }
    let mut dropped = BTreeSet::new();
    let mut replacements = Vec::new();
    for members in suffix_members.into_values() {
        if members.len() < 2 || members.iter().any(|index| dropped.contains(index)) {
            continue;
        }
        dropped.extend(members.iter().copied());
        let mut arms: Vec<ConditionalGuard> = members
            .iter()
            .filter_map(|&index| guards.get(index).cloned())
            .collect();
        arms.extend(
            wildcard_collections
                .iter()
                .map(|path| ConditionalGuard::Truthy { path: path.clone() }),
        );
        arms.sort();
        arms.dedup();
        replacements.push(ConditionalGuard::AnyOf(arms.into()));
    }
    if dropped.is_empty() {
        return guards;
    }
    let mut out: Vec<ConditionalGuard> = guards
        .into_iter()
        .enumerate()
        .filter(|(index, _)| !dropped.contains(index))
        .map(|(_, guard)| guard)
        .collect();
    out.extend(replacements);
    out.sort();
    out.dedup();
    out
}

fn layered_guard_suffix(
    path: &helm_schema_core::ValuesPath,
    layer: &helm_schema_core::ValuesPath,
) -> Option<String> {
    if !path.is_descendant_of(layer) {
        return None;
    }
    Some(
        helm_schema_core::ValuesPath::from_segments(path.segments().skip(layer.segments().len()))
            .encode(),
    )
}

/// The maximal lowerable SUBSET of the row conditions, at whole-conjunct
/// granularity. Only gate consumers that tolerate dropped conjuncts may
/// use it: each kept guard is an exact decode of one conjunct, so the
/// subset holds in every state the full conjunction holds — a gated arm
/// never goes silent on a live render — while a dropped conjunct leaves
/// the arm firing in some states the render never reaches (widen-only
/// for gates, unsound for fail-requirement conditions).
pub(super) fn lowerable_conditional_guard_subset(
    contract_use: &ContractUse,
    predicates: &[Predicate],
    queries: &mut RowGuardQueries,
) -> Vec<ConditionalGuard> {
    let source_path = contract_use.source_expr.clone();
    let source_expr = source_path.encode();
    let key_equals_ranges: BTreeSet<&helm_schema_core::ValuesPath> = predicates
        .iter()
        .filter_map(|predicate| match predicate.kind() {
            helm_schema_core::PredicateKind::Guard(Guard::RangeKeyEquals { path, .. }) => {
                Some(path)
            }
            _ => None,
        })
        .collect();
    let mut guards = Vec::new();
    for predicate in predicates {
        // The row's own iteration is how the row fires, not a foreign
        // condition — the same skip as the full-set decode.
        if matches!(
            predicate.kind(),
            helm_schema_core::PredicateKind::Guard(Guard::Range { path })
                if path == &source_path
                    || range_guard_is_iteration_ancestor(&source_expr, path)
                    || key_equals_ranges.contains(path)
        ) {
            continue;
        }
        let mut lowered = Vec::new();
        if extend_lowerable_predicate(predicate, &source_path, &mut lowered, queries).is_some() {
            guards.extend(lowered);
        }
    }
    guards.extend(
        contract_use
            .validity
            .iter()
            .cloned()
            .map(ConditionalGuard::Validity),
    );
    ConditionalGuard::canonicalize_conjunction(&mut guards);
    guards
}

pub(super) fn provider_schema_use(
    contract_use: &ContractUse,
    self_range_guarded: bool,
    source_null_tolerant: bool,
) -> Option<ProviderSchemaUse> {
    // Sprig quotes omit nil. Only an entire plain block value turns
    // that omission into an explicit YAML null for the provider.
    let mapping_key = contract_use
        .path
        .0
        .last()
        .is_some_and(|segment| segment == helm_schema_core::DYNAMIC_MAPPING_KEY_SEGMENT);
    let quoted_whole_scalar = contract_use.kind == ValueKind::Serialized
        && contract_use.nil_omitting
        && (mapping_key
            || contract_use.plain_scalar_placement
                == helm_schema_core::PlainScalarPlacement::BlockValue);
    if contract_use.source_expr.segments().next().is_none()
        || (matches!(
            contract_use.kind,
            ValueKind::PartialScalar | ValueKind::Serialized
        ) && !quoted_whole_scalar)
        || (contract_use.stringified
            && !matches!(
                contract_use.kind,
                ValueKind::Scalar | ValueKind::YamlSerialized | ValueKind::TemplatedYamlSerialized
            )
            && !quoted_whole_scalar)
        || contract_use.path.0.is_empty()
    {
        return None;
    }
    let resource = contract_use.resource.clone()?;

    Some(ProviderSchemaUse {
        value_path: contract_use.source_expr.clone(),
        path: contract_use.path.clone(),
        kind: contract_use.kind,
        stringified: contract_use.stringified,
        plain_scalar_placement: contract_use.plain_scalar_placement,
        strip_marker: contract_use.strip_marker,
        text_preimage: contract_use.text_preimage.clone(),
        resource,
        template_supplied_member_keys: contract_use.template_supplied_member_keys.clone(),
        split_segment: contract_use.split_segment.clone(),
        merge_layers: contract_use.merge_layers.clone(),
        range_key: contract_use.range_key,
        nil_omitting: quoted_whole_scalar && !mapping_key,
        omitted_members: contract_use
            .omitted_members
            .iter()
            .map(|(key, retain_guards)| {
                // A retain guard that cannot lower keeps the subtraction
                // but drops the re-add arm: the member's typing then
                // abstains, which only accepts more.
                let guards = retain_guards
                    .iter()
                    .map(|guard| guard_to_conditional_guard(guard, None))
                    .collect::<Option<Vec<_>>>()
                    .unwrap_or_default();
                (key.clone(), guards)
            })
            .collect(),
        is_self_range_collection: self_range_guarded
            && contract_use
                .path
                .0
                .last()
                .is_none_or(|segment| !segment.ends_with("[*]")),
        source_null_tolerant,
        outer_guards: Vec::new(),
    })
}

#[derive(PartialEq, Eq, Hash)]
struct GuardProjectionKey {
    predicate: Predicate,
    target: Option<ValuesPath>,
}

pub(super) fn predicate_to_guard(
    predicate: &Predicate,
    target_value_path: Option<&str>,
) -> Option<ConditionalGuard> {
    let target = target_value_path.map(ValuesPath::parse);
    project_predicate_guard(predicate, target.as_ref(), &mut ahash::AHashMap::new())
}

fn project_predicate_guard(
    predicate: &Predicate,
    target: Option<&ValuesPath>,
    projected: &mut ahash::AHashMap<GuardProjectionKey, Option<ProjectedGuard>>,
) -> Option<ConditionalGuard> {
    project_guard(predicate, target, projected).map(|guard| guard.guard)
}

fn project_guard(
    predicate: &Predicate,
    target_value_path: Option<&ValuesPath>,
    projected: &mut ahash::AHashMap<GuardProjectionKey, Option<ProjectedGuard>>,
) -> Option<ProjectedGuard> {
    use helm_schema_core::PredicateKind;

    let key = GuardProjectionKey {
        predicate: predicate.clone(),
        target: target_value_path.cloned(),
    };
    if let Some(guard) = projected.get(&key) {
        return guard.clone();
    }
    let guard = (|| match predicate.kind() {
        PredicateKind::True | PredicateKind::False | PredicateKind::Approximate { .. } => None,
        PredicateKind::Guard(guard) => {
            guard_to_conditional_guard(guard, target_value_path).map(ProjectedGuard::leaf)
        }
        // Self-guards under negation are load-bearing. Negated range keys instead test
        // every other member, which a document-level key test cannot express.
        PredicateKind::Not(inner) => {
            if matches!(
                inner.kind(),
                PredicateKind::Guard(Guard::RangeKeyEquals { .. })
            ) {
                return None;
            }
            let ProjectedGuard {
                guard,
                has_wildcard,
            } = project_guard(inner, None, projected)?;
            Some(ProjectedGuard {
                guard: ConditionalGuard::Not(guard.into()),
                has_wildcard,
            })
        }
        PredicateKind::And(predicates) => {
            let arms = predicates
                .iter()
                .map(|predicate| project_guard(predicate, target_value_path, projected))
                .collect::<Option<Vec<_>>>()?;
            let has_wildcard = arms.iter().any(|arm| arm.has_wildcard);
            let mut guards = arms.into_iter().map(|arm| arm.guard).collect::<Vec<_>>();
            guards.sort();
            guards.dedup();
            let guard = match guards.as_slice() {
                [] => return None,
                [guard] => guard.clone(),
                _ => ConditionalGuard::AllOf(guards.into()),
            };
            Some(ProjectedGuard {
                guard,
                has_wildcard,
            })
        }
        PredicateKind::Or(predicates) => {
            // Self-guards inside a disjunction retain their literal paths.
            let mut guards = predicates
                .iter()
                .map(|predicate| {
                    let arm = project_guard(predicate, None, projected)?;
                    (!arm.has_wildcard).then_some(arm.guard)
                })
                .collect::<Option<Vec<_>>>()?;
            guards.sort();
            guards.dedup();
            (target_value_path.is_some() || !guards.is_empty()).then(|| ProjectedGuard {
                guard: ConditionalGuard::AnyOf(guards.into()),
                has_wildcard: false,
            })
        }
    })();
    projected.insert(key, guard.clone());
    guard
}

pub(super) fn extend_lowerable_predicate(
    predicate: &Predicate,
    target: &ValuesPath,
    out: &mut Vec<ConditionalGuard>,
    queries: &mut RowGuardQueries,
) -> Option<()> {
    match predicate.kind() {
        helm_schema_core::PredicateKind::True
        | helm_schema_core::PredicateKind::False
        | helm_schema_core::PredicateKind::Guard(Guard::Range { .. })
        | helm_schema_core::PredicateKind::Approximate {
            sound_subset: None, ..
        } => return None,
        helm_schema_core::PredicateKind::Approximate {
            sound_subset: Some(subset),
            ..
        } => {
            out.push(queries.project(subset, None)?);
        }
        helm_schema_core::PredicateKind::Guard(Guard::With { path }) if path == target => {}
        helm_schema_core::PredicateKind::Guard(Guard::With { .. }) => {
            out.push(queries.project(predicate, None)?);
        }
        helm_schema_core::PredicateKind::And(predicates) => {
            for predicate in predicates {
                extend_lowerable_predicate(predicate, target, out, queries)?;
            }
        }
        helm_schema_core::PredicateKind::Guard(Guard::Default { path }) if path == target => {}
        // The row's own truthiness is nullability evidence (captured as
        // source null-tolerance), not a conditional shape over *other*
        // paths; like the self-default and self-negation arms it must not
        // poison the foreign overlay keys. Root-to-leaf guard stacks put it
        // on every `with .Values.x`-wrapped render since the fragment
        // interpreter landed.
        helm_schema_core::PredicateKind::Guard(Guard::Truthy { path }) if path == target => {}
        // Self-negation carries the branch's own-arm exclusion, not a
        // conditional shape over *other* paths; the overlay keys stay on the
        // foreign conditions.
        helm_schema_core::PredicateKind::Not(inner)
            if matches!(
                inner.kind(),
                helm_schema_core::PredicateKind::Guard(Guard::Truthy { path }) if path == target
            ) => {}
        // A type test on the row's own path (also negated or a disjunction
        // of such tests) partitions its domain (a type-switch arm). The
        // partition is load-bearing: the arm's sink typing holds only for
        // its tested types, and an executing complement arm's requirements
        // hold exactly for the untested ones — so it stays ON the overlay
        // key rather than leaking the arm's shape over the whole domain.
        // On a `.*` member row the partition keys the MEMBER overlay: the
        // wildcard guard path is encodable at the member slot, exactly like
        // its negated complement (signoz's per-member object-versus-scalar
        // EnvVar dispatch).
        _ if predicate_is_self_type_partition(predicate, target) => {
            let target = if values_path_contains_wildcard(target) {
                None
            } else {
                Some(target)
            };
            out.push(queries.project(predicate, target)?);
        }
        helm_schema_core::PredicateKind::Or(items) if values_path_contains_wildcard(target) => {
            // Positive alternatives need only a sufficient condition. Keep arms that can be
            // tested on this member independently of the other members and the document.
            let alternatives = items
                .iter()
                .filter_map(|item| queries.project(item, None))
                .filter(|guard| {
                    let paths = guard.value_paths();
                    !paths.is_empty()
                        && paths.iter().all(|path| {
                            values_path_contains_wildcard(path)
                                && (path == target || lowerable_guard_path(path, target).is_some())
                        })
                })
                .collect::<Vec<_>>();
            if alternatives.is_empty() {
                out.push(queries.project(predicate, Some(target))?);
            } else {
                out.push(ConditionalGuard::AnyOf(alternatives.into()));
            }
        }
        _ => {
            out.push(queries.project(predicate, Some(target))?);
        }
    }
    Some(())
}

#[derive(Clone)]
struct ProjectedGuard {
    guard: ConditionalGuard,
    has_wildcard: bool,
}

impl ProjectedGuard {
    fn leaf(guard: ConditionalGuard) -> Self {
        let has_wildcard = guard
            .value_paths()
            .iter()
            .any(|path| path_contains_wildcard(&path.encode()));
        Self {
            guard,
            has_wildcard,
        }
    }
}

impl RowGuardQueries {
    /// A terminal-clause conjunct may lower through an approximate predicate's
    /// recognized SOUND SUBSET: the clause then rejects a subset of the real
    /// failing states (firing less often is safe in this positive position).
    /// The subset must never lower through a negation — `predicate_to_guard`'s
    /// `Not` arm keeps returning `None` for approximate inners.
    pub(super) fn terminal(&mut self, predicate: &Predicate) -> Option<ConditionalGuard> {
        self.positive(predicate).map(|projected| projected.guard)
    }

    pub(super) fn is_document_predicate(&mut self, predicate: &Predicate) -> bool {
        if let Some(result) = self.document_predicates.get(predicate) {
            return *result;
        }
        let result = match predicate.kind() {
            helm_schema_core::PredicateKind::True | helm_schema_core::PredicateKind::False => true,
            helm_schema_core::PredicateKind::Approximate {
                marker: _,
                paths: _,
                role: _,
                sound_subset: _,
            } => false,
            helm_schema_core::PredicateKind::Guard(guard) => {
                !matches!(
                    guard,
                    Guard::Range { path: _ }
                        | Guard::RangeKeyPrefix { path: _, prefix: _ }
                        | Guard::RangeKeyEquals { path: _, key: _ }
                        | Guard::RangeKeyMatches {
                            path: _,
                            pattern: _
                        }
                ) && !predicate
                    .value_paths()
                    .iter()
                    .any(values_path_contains_wildcard)
            }
            helm_schema_core::PredicateKind::Not(inner) => self.is_document_predicate(inner),
            helm_schema_core::PredicateKind::And(items)
            | helm_schema_core::PredicateKind::Or(items) => {
                items.iter().all(|item| self.is_document_predicate(item))
            }
        };
        self.document_predicates.insert(predicate.clone(), result);
        result
    }

    fn positive(&mut self, predicate: &Predicate) -> Option<ProjectedGuard> {
        if let Some(guard) = self.positive.get(predicate) {
            return guard.clone();
        }
        let projected = self.lower(predicate);
        self.positive.insert(predicate.clone(), projected.clone());
        projected
    }

    fn lower(&mut self, predicate: &Predicate) -> Option<ProjectedGuard> {
        use helm_schema_core::PredicateKind;

        match predicate.kind() {
            // Truthy non-collections also abort at range, before entering the body.
            PredicateKind::Guard(Guard::Range { path }) => {
                Some(ProjectedGuard::leaf(ConditionalGuard::Truthy {
                    path: path.clone(),
                }))
            }
            PredicateKind::Approximate {
                sound_subset: Some(subset),
                ..
            } => project_guard(subset, None, &mut self.projections),
            // Every proved disjunct suffices on its own. A conjunction needs every arm.
            PredicateKind::Or(items) => {
                let arms = items
                    .iter()
                    .filter_map(|item| self.positive(item))
                    .filter(|arm| !arm.has_wildcard)
                    .collect();
                Self::junction(arms, false)
            }
            PredicateKind::And(items) => {
                let arms = items
                    .iter()
                    .map(|item| self.positive(item))
                    .collect::<Option<Vec<_>>>()?;
                Self::junction(arms, true)
            }
            _ => project_guard(predicate, None, &mut self.projections),
        }
    }

    fn junction(arms: Vec<ProjectedGuard>, conjunction: bool) -> Option<ProjectedGuard> {
        let has_wildcard = arms.iter().any(|arm| arm.has_wildcard);
        let mut guards = arms.into_iter().map(|arm| arm.guard).collect::<Vec<_>>();
        guards.sort();
        guards.dedup();
        let guard = match guards.as_slice() {
            [] => return None,
            [guard] => guard.clone(),
            _ if conjunction => ConditionalGuard::AllOf(guards.into()),
            _ => ConditionalGuard::AnyOf(guards.into()),
        };
        Some(ProjectedGuard {
            guard,
            has_wildcard,
        })
    }
}

pub(super) fn guard_to_conditional_guard(
    guard: &Guard,
    target: Option<&ValuesPath>,
) -> Option<ConditionalGuard> {
    // Recurse before validating paths so each leaf keeps its own attribution policy.
    if let Guard::AnyOf { alternatives } = guard {
        let mut arms = alternatives
            .iter()
            .map(|alternative| {
                let mut guards = alternative
                    .iter()
                    .map(|guard| guard_to_conditional_guard(guard, target))
                    .collect::<Option<Vec<_>>>()?;
                guards.sort();
                guards.dedup();
                match guards.as_slice() {
                    [] => None,
                    [guard] => Some(guard.clone()),
                    _ => Some(ConditionalGuard::AllOf(guards.into())),
                }
            })
            .collect::<Option<Vec<_>>>()?;
        arms.sort();
        arms.dedup();
        return Some(ConditionalGuard::AnyOf(arms.into()));
    }
    if matches!(guard, Guard::With { .. }) && target.is_some() {
        return None;
    }
    if let Some(target) = target {
        for path in guard.value_paths() {
            // Self type dispatch, including its complement, partitions the target's
            // domain; self member-count gates retain the render's minimum map size
            // (external-secrets' `gt (keys . | len) 1`); self pattern guards scope
            // the target to a proven lexical or text-edit subdomain.
            // Truthiness self-guards instead describe the row's own firing condition.
            if &path == target
                && matches!(
                    guard,
                    Guard::TypeIs { .. }
                        | Guard::NotTypeIs { .. }
                        | Guard::MinMembers { .. }
                        | Guard::MatchesPattern {
                            templated: false,
                            ..
                        }
                        | Guard::NotMatchesPattern { .. }
                )
            {
                if values_path_contains_wildcard(&path) {
                    return None;
                }
            } else {
                lowerable_guard_path(&path, target)?;
            }
        }
    }
    if let Guard::Range { path } = guard {
        // A map or sequence runs when nonempty. An integer runs for a positive count.
        let collection = ConditionalGuard::AnyOf(
            ["array", "object"]
                .into_iter()
                .map(|kind| ConditionalGuard::TypeIs {
                    path: path.clone(),
                    schema_type: kind.to_owned(),
                })
                .collect::<Vec<_>>()
                .into(),
        );
        return Some(ConditionalGuard::AnyOf(
            vec![
                ConditionalGuard::AllOf(
                    vec![collection, ConditionalGuard::Truthy { path: path.clone() }].into(),
                ),
                ConditionalGuard::IntGt {
                    path: path.clone(),
                    bound: 0,
                },
            ]
            .into(),
        ));
    }
    // Positive key equality selects exactly one member, so at document level it
    // means the collection has that key (prometheus's serverFiles dispatch).
    // Its negation runs for every other member and is rejected by predicate_to_guard.
    if let Guard::RangeKeyEquals { path, key } = guard {
        return (!key.is_empty()).then(|| ConditionalGuard::HasKey {
            path: path.clone(),
            key: key.clone(),
        });
    }
    // Falsiness and disjunction from De Morgan flattening retain their direct
    // encodings, including mode dispatch such as vault's `ne .mode "external"`.
    ConditionalGuard::try_from(guard).ok()
}

/// Pure predicate queries shared by the rows of one signal derivation.
#[derive(Default)]
pub(super) struct RowGuardQueries {
    positive: ahash::AHashMap<Predicate, Option<ProjectedGuard>>,
    document_predicates: ahash::AHashMap<Predicate, bool>,
    projections: ahash::AHashMap<GuardProjectionKey, Option<ProjectedGuard>>,
    evidence: ahash::AHashMap<Predicate, Option<Rc<RowGuardEvidence>>>,
    type_tests: ahash::AHashMap<Predicate, BTreeSet<ValuesPath>>,
    value_paths: ahash::AHashMap<Predicate, Rc<Vec<ValuesPath>>>,
    conditionally_optional_paths: ahash::AHashMap<Predicate, Rc<Vec<ValuesPath>>>,
}

pub(super) struct RowGuardEvidence {
    pub(super) guard: ConditionalGuard,
    pub(super) paths: BTreeSet<ValuesPath>,
}

impl RowGuardQueries {
    pub(super) fn project(
        &mut self,
        predicate: &Predicate,
        target: Option<&ValuesPath>,
    ) -> Option<ConditionalGuard> {
        project_predicate_guard(predicate, target, &mut self.projections)
    }

    pub(super) fn evidence(&mut self, predicate: &Predicate) -> Option<Rc<RowGuardEvidence>> {
        if let Some(cached) = self.evidence.get(predicate) {
            return cached.clone();
        }
        let projections = &mut self.projections;
        let entry = project_predicate_guard(predicate, None, projections).map(|guard| {
            Rc::new(RowGuardEvidence {
                paths: guard.value_paths(),
                guard,
            })
        });
        self.evidence.insert(predicate.clone(), entry.clone());
        entry
    }

    pub(super) fn tests_source_type(&mut self, predicate: &Predicate, source: &ValuesPath) -> bool {
        if let Some(paths) = self.type_tests.get(predicate) {
            return paths.contains(source);
        }
        let mut paths = BTreeSet::new();
        collect_type_test_paths(predicate, &mut paths, &mut ahash::AHashSet::new());
        let matched = paths.contains(source);
        self.type_tests.insert(predicate.clone(), paths);
        matched
    }

    pub(super) fn value_paths(&mut self, predicate: &Predicate) -> Rc<Vec<ValuesPath>> {
        if let Some(cached) = self.value_paths.get(predicate) {
            return Rc::clone(cached);
        }
        let paths: Rc<Vec<ValuesPath>> = Rc::new(predicate.value_paths().into_iter().collect());
        self.value_paths
            .insert(predicate.clone(), Rc::clone(&paths));
        paths
    }

    pub(super) fn conditionally_optional_paths(
        &mut self,
        predicate: &Predicate,
    ) -> Rc<Vec<ValuesPath>> {
        if let Some(cached) = self.conditionally_optional_paths.get(predicate) {
            return Rc::clone(cached);
        }
        let paths: Rc<Vec<ValuesPath>> = Rc::new(
            predicate
                .conditionally_optional_paths()
                .into_iter()
                .collect(),
        );
        self.conditionally_optional_paths
            .insert(predicate.clone(), Rc::clone(&paths));
        paths
    }
}

fn collect_type_test_paths<'a>(
    predicate: &'a Predicate,
    paths: &mut BTreeSet<ValuesPath>,
    visited: &mut ahash::AHashSet<&'a Predicate>,
) {
    use helm_schema_core::PredicateKind;
    match predicate.kind() {
        PredicateKind::Guard(Guard::TypeIs { path, .. } | Guard::NotTypeIs { path, .. }) => {
            paths.insert(path.clone());
        }
        PredicateKind::Not(inner) => collect_type_test_paths(inner, paths, visited),
        PredicateKind::And(items) | PredicateKind::Or(items) => {
            if visited.insert(predicate) {
                for item in items {
                    collect_type_test_paths(item, paths, visited);
                }
            }
        }
        PredicateKind::True
        | PredicateKind::False
        | PredicateKind::Approximate { .. }
        | PredicateKind::Guard(_) => {}
    }
}

/// Whether every leaf of `predicate` is a type test on `target_value_path`
/// itself: such a predicate partitions the row's own domain instead of
/// conditioning it on other paths.
pub(super) fn predicate_is_self_type_partition(predicate: &Predicate, target: &ValuesPath) -> bool {
    match predicate.kind() {
        helm_schema_core::PredicateKind::Guard(Guard::TypeIs { path, .. }) => path == target,
        helm_schema_core::PredicateKind::Not(inner) => {
            predicate_is_self_type_partition(inner, target)
        }
        helm_schema_core::PredicateKind::And(items)
        | helm_schema_core::PredicateKind::Or(items) => {
            !items.is_empty()
                && items
                    .iter()
                    .all(|item| predicate_is_self_type_partition(item, target))
        }
        helm_schema_core::PredicateKind::True
        | helm_schema_core::PredicateKind::False
        | helm_schema_core::PredicateKind::Approximate { .. }
        | helm_schema_core::PredicateKind::Guard(_) => false,
    }
}

pub(super) fn lowerable_guard_path(
    path: &helm_schema_core::ValuesPath,
    target: &ValuesPath,
) -> Option<helm_schema_core::ValuesPath> {
    if path == target {
        return None;
    }
    if !values_path_contains_wildcard(path) {
        return Some(path.clone());
    }

    let path_segments = path.segments().collect::<Vec<_>>();
    let target_segments = target.segments().collect::<Vec<_>>();
    let last_wildcard = path_segments
        .iter()
        .rposition(|segment| segment.is_each_member())?;
    let member_prefix = path_segments.get(..=last_wildcard)?;
    // A wildcard guard is exact when every wildcard it contains identifies
    // the same ranged member as the target. Conditional lowering then
    // anchors at that shared member, so the remaining guard and target
    // suffixes are ordinary relative paths.
    target_segments
        .get(..=last_wildcard)
        .is_some_and(|segments| segments == member_prefix)
        .then(|| path.clone())
}

pub(super) fn path_contains_wildcard(path: &str) -> bool {
    helm_schema_core::ValuesPath::parse(path)
        .segments()
        .any(helm_schema_core::Segment::is_each_member)
}

fn values_path_contains_wildcard(path: &helm_schema_core::ValuesPath) -> bool {
    path.segments()
        .any(helm_schema_core::Segment::is_each_member)
}

/// A truthiness gate over one field of `collection`'s ranged members, which
/// selects WHICH members reach the consumer. It can never become an outer
/// guard — the document level has no way to name "this member" — but the
/// member's own slot can carry it beside the requirement. `constrained` is
/// the path the requirement itself binds, whose own truthiness scopes the
/// requirement rather than selecting members.
pub(super) fn member_local_truthy_selector(
    collection: &str,
    predicate: &Predicate,
    constrained: Option<&str>,
) -> Option<Vec<String>> {
    let helm_schema_core::PredicateKind::Guard(Guard::Truthy { path } | Guard::With { path }) =
        predicate.kind()
    else {
        return None;
    };
    if constrained
        .is_some_and(|constrained| path == &helm_schema_core::ValuesPath::parse(constrained))
    {
        return None;
    }
    // The suffix is the member-relative field when `path` addresses one
    // field of `collection`'s ranged members
    // (`users.*.existingSecret` under `users`). A deeper wildcard abstains:
    // it names members of that field, not the field itself.
    let collection = helm_schema_core::ValuesPath::parse(collection);
    let path_segments = path.segments().collect::<Vec<_>>();
    let collection_segments = collection.segments().collect::<Vec<_>>();
    let suffix = path_segments.strip_prefix(collection_segments.as_slice())?;
    let (member, suffix) = suffix.split_first()?;
    if !member.is_each_member()
        || suffix.is_empty()
        || suffix.iter().any(|segment| segment.is_each_member())
    {
        return None;
    }
    suffix
        .iter()
        .map(|segment| segment.literal().map(str::to_string))
        .collect()
}

pub(super) fn ranged_member_parent(path: &str) -> Option<&str> {
    path.strip_suffix(".*")
        .or_else(|| path.split_once(".*.").map(|(parent, _)| parent))
}

pub(super) fn range_guard_is_iteration_ancestor(
    source_path: &str,
    guard_path: &helm_schema_core::ValuesPath,
) -> bool {
    let source = helm_schema_core::ValuesPath::parse(source_path);
    let source_segments = source.segments().collect::<Vec<_>>();
    let guard_segments = guard_path.segments().collect::<Vec<_>>();
    source_segments.len() > guard_segments.len()
        && source_segments
            .iter()
            .copied()
            .zip(guard_segments.iter().copied())
            .all(|(source, guard)| source == guard)
        && source_segments
            .get(guard_segments.len())
            .is_some_and(|segment| segment.is_each_member())
}

pub(super) fn predicate_is_structural_ancestor_guard(
    predicate: &Predicate,
    source_path: &str,
) -> bool {
    let helm_schema_core::PredicateKind::Guard(Guard::Truthy { path } | Guard::With { path }) =
        predicate.kind()
    else {
        return false;
    };
    let source = helm_schema_core::ValuesPath::parse(source_path);
    let source_segments = source.segments().collect::<Vec<_>>();
    let guard_segments = path.segments().collect::<Vec<_>>();
    source_segments.len() > guard_segments.len()
        && source_segments
            .iter()
            .copied()
            .zip(guard_segments.iter().copied())
            .all(|(source, guard)| source == guard)
}

/// All strict ancestors of the referenced paths, the subset whose
/// descendant continues through a `*` item segment (a ranged collection's
/// element rows, as opposed to a literal member read), and the subset
/// whose `*` descendant continues INTO element structure (`p.*.field`) —
/// a bare `p.*` value row proves no LIST shape, since `range` iterates
/// maps too.
pub(super) fn collect_paths_with_descendants(
    paths: &BTreeSet<ValuesPath>,
) -> (
    BTreeSet<ValuesPath>,
    BTreeSet<ValuesPath>,
    BTreeSet<ValuesPath>,
) {
    let mut ancestors = BTreeSet::new();
    let mut item_ancestors = BTreeSet::new();
    let mut structured_item_ancestors = BTreeSet::new();
    for path in paths {
        let segments = path.segments().collect::<Vec<_>>();
        for prefix_len in 1..segments.len() {
            let Some(prefix) = segments.get(..prefix_len) else {
                continue;
            };
            let Some(segment) = segments.get(prefix_len) else {
                continue;
            };
            let ancestor = ValuesPath::from_segments(prefix.iter().copied());
            if segment.is_each_member() {
                item_ancestors.insert(ancestor.clone());
                if prefix_len + 1 < segments.len() {
                    structured_item_ancestors.insert(ancestor.clone());
                }
            }
            ancestors.insert(ancestor);
        }
    }
    (ancestors, item_ancestors, structured_item_ancestors)
}
