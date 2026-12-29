use std::collections::BTreeSet;

use crate::contract::FinalizedContract;
use crate::contract_normalization::normalize_contract_uses;
use crate::observed_facts::{
    ActivatedValuesDefaultSource, ActivatedValuesRootOverlay, ObservedFacts,
};
use crate::{ContractUse, Guard, ValueKind, YamlPath};

/// Opaque guarded contract graph for one template interpretation.
///
/// Accumulation, path rebasing, and normalization live behind this
/// contract-layer artifact instead of a raw vector owned by callers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContractIr {
    uses: Vec<ContractUse>,
    dependency_uses: Vec<ContractUse>,
    observed_facts: ObservedFacts,
    dependency_values_roots: BTreeSet<DependencyValuesRoot>,
}

/// A dependency chart instance's values root, with the chart-tree facts that
/// decide when Helm v4.2.3 type-asserts it (`type mismatch on <key>`).
///
/// Helm asserts every dependency root twice: once over every loaded chart
/// before disabled charts are pruned, where a nested root is keyed by its
/// chart NAME and the parent's declared default deletes a user null first;
/// and once while rendering, only for active charts, after each parent's
/// defaults have absorbed its dependencies' tables. A pruned root therefore
/// keeps a user null (and, when unasserted before pruning, a scalar) in the
/// final document.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct DependencyValuesRoot {
    /// The instance's values path.
    pub path: helm_schema_core::ValuesPath,
    /// Guard alternatives under which Helm enables this instance and every
    /// ancestor; empty when it always is.
    pub active: Vec<Vec<Guard>>,
    /// The root is asserted before pruning: it is a direct dependency of the
    /// analyzed chart, or every nested edge on its path is keyed by the
    /// chart's own name.
    pub asserted_before_pruning: bool,
    /// The parent chart's own `values.yaml` declares the key.
    pub declared_by_parent: bool,
}

impl ContractIr {
    /// Build a contract graph from already-structured contract claims.
    ///
    /// This is the contract-layer constructor for tests and expert callers
    /// that already have semantic claims. Schema signals are still derived
    /// through [`ContractIr::finalize`], so semantic finalization stays on
    /// the contract graph rather than a serialized document.
    #[must_use]
    pub fn from_contract_uses(uses: Vec<ContractUse>) -> Self {
        Self {
            uses,
            ..Self::default()
        }
    }

    pub(crate) fn push(&mut self, contract_use: ContractUse) {
        self.uses.push(contract_use);
    }

    pub(crate) fn extend_uses(&mut self, mut rows: Vec<ContractUse>) {
        if rows.is_empty() {
            return;
        }
        if self.uses.is_empty() && self.uses.capacity() < rows.len() {
            self.uses = rows;
        } else {
            self.uses.append(&mut rows);
        }
    }

    pub(crate) fn reserve_uses(&mut self, additional: usize) {
        self.uses.reserve(additional);
    }

    pub(crate) fn reserve_dependency_uses(&mut self, additional: usize) {
        self.dependency_uses.reserve(additional);
    }

    pub(crate) fn push_dependency_use(&mut self, contract_use: ContractUse) {
        self.dependency_uses.push(contract_use);
    }

    /// Add a pathless scalar claim for a value path.
    ///
    /// Pathless claims make a value path visible to downstream schema
    /// generation without asserting any rendered Kubernetes field shape.
    pub fn push_pathless_scalar(&mut self, path: helm_schema_core::ValuesPath) {
        self.push(ContractUse::new(
            path,
            YamlPath(Vec::new()),
            ValueKind::Scalar,
            Vec::new(),
            None,
        ));
    }

    /// Records a dependency chart instance's values root.
    pub fn push_dependency_values_root(&mut self, root: DependencyValuesRoot) {
        self.dependency_values_roots.insert(root);
    }

    /// Pre-allocate vector storage before appending a slice of contract graphs.
    pub fn reserve_for_append(&mut self, others: &[Self]) {
        let uses: usize = others.iter().map(|other| other.uses.len()).sum();
        let dependency_uses: usize = others.iter().map(|other| other.dependency_uses.len()).sum();
        let consumptions: usize = others
            .iter()
            .map(|other| other.observed_facts.consumptions.len())
            .sum();
        self.uses.reserve(uses);
        self.dependency_uses.reserve(dependency_uses);
        self.observed_facts.consumptions.reserve(consumptions);
    }

    /// Move all claims from another contract graph into this graph.
    #[tracing::instrument(skip_all, level = "debug")]
    pub fn append(&mut self, mut other: Self) {
        if self.uses.is_empty() && self.uses.capacity() < other.uses.len() {
            self.uses = other.uses;
        } else {
            self.uses.append(&mut other.uses);
        }
        if self.dependency_uses.is_empty()
            && self.dependency_uses.capacity() < other.dependency_uses.len()
        {
            self.dependency_uses = other.dependency_uses;
        } else {
            self.dependency_uses.append(&mut other.dependency_uses);
        }
        if self.dependency_values_roots.is_empty() {
            self.dependency_values_roots = other.dependency_values_roots;
        } else {
            self.dependency_values_roots
                .append(&mut other.dependency_values_roots);
        }
        self.observed_facts.absorb_owned(other.observed_facts);
    }

    /// Record that rendering FAILS whenever `condition` holds — an
    /// unconditionally reached `include` whose helper only an inactive
    /// optional dependency defines aborts with "no template". The predicate
    /// lowers through the standard terminal-clause machinery.
    pub fn add_terminal_fail_condition(&mut self, condition: helm_schema_core::Predicate) {
        let capture = crate::observed_facts::FailCapture {
            conjunction: vec![condition].into(),
            ranged: crate::range_modes::RangeModes::default(),
            kind: crate::observed_facts::CaptureKind::Fail,
        };
        self.observed_facts.captures.insert(capture);
    }

    /// Append guards to every claim in the graph without rewriting any paths.
    ///
    /// This is used for chart-structural activation predicates that apply to
    /// an already-scoped batch of claims, such as dependency `condition:` /
    /// `tags:` liveness from `Chart.yaml`.
    pub fn append_guards_to_all_uses(&mut self, guards: &[Guard]) {
        for consumption in &mut self.observed_facts.consumptions {
            consumption.append_activation(guards);
        }
        self.observed_facts.resources = std::mem::take(&mut self.observed_facts.resources)
            .into_iter()
            .map(|mut observation| {
                observation.condition = helm_schema_core::Predicate::all(
                    std::iter::once(observation.condition)
                        .chain(
                            guards
                                .iter()
                                .cloned()
                                .map(helm_schema_core::Predicate::from),
                        )
                        .collect(),
                );
                observation
            })
            .collect();
        for contract_use in self.uses.iter_mut().chain(&mut self.dependency_uses) {
            contract_use.condition = contract_use
                .condition
                .conjoined_with_guards(guards.iter().cloned());
        }
        // Fail captures are claims too: a `fail` inside a dependency gated
        // off by `condition:` / `tags:` cannot abort rendering, so its
        // conjunction must carry the activation predicate like every row.
        self.observed_facts.captures = std::mem::take(&mut self.observed_facts.captures)
            .into_iter()
            .map(|mut capture| {
                capture.conjunction.prepend(
                    guards
                        .iter()
                        .cloned()
                        .map(helm_schema_core::Predicate::from),
                );
                capture
            })
            .collect();
        if !guards.is_empty() {
            let values_default_sources =
                std::mem::take(&mut self.observed_facts.values_default_sources)
                    .into_iter()
                    .filter(|source| {
                        self.uses.iter().chain(&self.dependency_uses).any(|use_| {
                            !use_.path.0.is_empty()
                                && use_.source_expr != source.target_path
                                && use_.source_expr != source.source_path
                                && !use_.source_expr.is_descendant_of(&source.source_path)
                        })
                    })
                    .collect::<Vec<_>>();
            let append_guards = |mut existing: Vec<Guard>| {
                existing.extend(guards.iter().cloned());
                existing.sort();
                existing.dedup();
                existing
            };
            self.observed_facts.activated_values_default_sources =
                std::mem::take(&mut self.observed_facts.activated_values_default_sources)
                    .into_iter()
                    .map(|fact| ActivatedValuesDefaultSource {
                        guards: append_guards(fact.guards),
                        validity: fact.validity,
                        source: fact.source,
                    })
                    .chain(values_default_sources.into_iter().map(|source| {
                        ActivatedValuesDefaultSource {
                            guards: append_guards(Vec::new()),
                            validity: None,
                            source,
                        }
                    }))
                    .collect();
            self.observed_facts.activated_values_root_overlays =
                std::mem::take(&mut self.observed_facts.activated_values_root_overlays)
                    .into_iter()
                    .map(|fact| ActivatedValuesRootOverlay {
                        guards: append_guards(fact.guards),
                        target_path: fact.target_path,
                        source_path: fact.source_path,
                    })
                    .chain(
                        std::mem::take(&mut self.observed_facts.values_root_overlays)
                            .into_iter()
                            .map(|fact| ActivatedValuesRootOverlay {
                                guards: append_guards(Vec::new()),
                                target_path: fact.target_path,
                                source_path: fact.source_path,
                            }),
                    )
                    .collect();
        }
    }

    /// Mark rendered claims as textual output rather than structured YAML
    /// placements. Runtime operand contracts and terminal effects remain
    /// unchanged.
    pub fn mark_rendered_output_textual(&mut self) {
        for contract_use in self.uses.iter_mut().chain(&mut self.dependency_uses) {
            contract_use.plain_scalar_placement = helm_schema_core::PlainScalarPlacement::Unknown;
            contract_use.kind = match contract_use.kind {
                ValueKind::Scalar
                | ValueKind::PartialScalar
                | ValueKind::Fragment
                | ValueKind::Serialized
                | ValueKind::YamlSerialized
                | ValueKind::GoFormattedMap
                | ValueKind::GoFormattedSequence => ValueKind::Serialized,
                ValueKind::WidenedDependency => ValueKind::WidenedDependency,
                ValueKind::WidenedRegion => ValueKind::WidenedRegion,
            };
        }
    }

    /// Rewrite all referenced values paths while preserving rendered YAML paths.
    ///
    /// This is used at chart boundaries where a dependency's `.Values.foo`
    /// contract becomes `.Values.subchart.foo`, while rendered manifest paths
    /// such as `metadata.name` stay unchanged.
    pub fn map_value_paths<F>(&mut self, mut map: F)
    where
        F: FnMut(helm_schema_core::ValuesPath) -> helm_schema_core::ValuesPath,
    {
        self.map_paths(&mut map, false);
    }

    /// Rewrites paths with a deterministic mapping, visiting shared predicate nodes once.
    #[tracing::instrument(skip_all, level = "debug")]
    pub fn map_value_paths_shared<F>(&mut self, mut map: F)
    where
        F: FnMut(helm_schema_core::ValuesPath) -> helm_schema_core::ValuesPath,
    {
        self.map_paths(&mut map, true);
    }

    fn map_paths<F>(&mut self, map: &mut F, shared: bool)
    where
        F: FnMut(helm_schema_core::ValuesPath) -> helm_schema_core::ValuesPath,
    {
        let Self {
            uses,
            dependency_uses,
            observed_facts,
            dependency_values_roots,
        } = self;
        let mut mapped_validities = helm_schema_core::ValidityMapping::default();
        let mut mapped_predicates = helm_schema_core::PredicateMapping::default();
        for contract_use in uses.iter_mut().chain(dependency_uses) {
            if shared {
                contract_use.map_value_paths_with_caches(
                    &mut *map,
                    &mut mapped_validities,
                    &mut mapped_predicates,
                );
            } else {
                contract_use.map_value_paths(&mut *map);
            }
        }
        *dependency_values_roots = std::mem::take(dependency_values_roots)
            .into_iter()
            .map(|root| DependencyValuesRoot {
                path: map(root.path),
                active: root
                    .active
                    .into_iter()
                    .map(|guards| {
                        guards
                            .into_iter()
                            .map(|guard| guard.map_value_paths(&mut *map))
                            .collect()
                    })
                    .collect(),
                ..root
            })
            .collect();
        observed_facts.map_value_paths_in(&mut *map, shared, &mut mapped_validities);
    }

    /// Projects dependency `global.*` contracts through Helm's parent-first
    /// coalesce while preserving the dependency-local fallback.
    pub fn project_dependency_global_contracts(&mut self, prefix: &[String]) {
        if prefix.is_empty() {
            return;
        }
        let global_sources = dependency_global_sources(prefix);
        if let Some(namespace) = global_sources.last() {
            let namespace = helm_schema_core::ValuesPath::parse(namespace);
            self.observed_facts.consumptions.retain_mut(|consumption| {
                let Some(reads) = consumption.absences_within(&namespace) else {
                    return false;
                };
                let settled = reads
                    .iter()
                    .filter_map(|read| settled_global(read, &global_sources))
                    .collect::<BTreeSet<_>>();
                consumption.append_activation(&settled.into_iter().collect::<Vec<_>>());
                true
            });
        }
        project_global_uses(&mut self.uses, &global_sources);
        project_global_uses(&mut self.dependency_uses, &global_sources);
        project_global_fail_captures(&mut self.observed_facts.captures, &global_sources);
        project_global_range_modes(&mut self.observed_facts.range_modes, &global_sources);
        self.observed_facts.resources = std::mem::take(&mut self.observed_facts.resources)
            .into_iter()
            .map(
                |crate::observed_facts::ObservedResource {
                     condition,
                     validity,
                     resource,
                 }| {
                    let mut memo = ahash::AHashMap::new();
                    let condition = project_global_failure_predicate(
                        &condition,
                        &global_sources,
                        &mut 4096,
                        true,
                        &mut memo,
                    )
                    .unwrap_or_else(|| {
                        helm_schema_core::Predicate::approximate(
                            "dependency resource activation",
                            condition
                                .value_paths()
                                .into_iter()
                                .map(|path| path.encode())
                                .collect(),
                        )
                    });
                    crate::observed_facts::ObservedResource {
                        condition,
                        validity,
                        resource,
                    }
                },
            )
            .collect();
    }

    /// Add declared input-type hints for values paths without projecting them
    /// as inspection rows.
    pub fn add_type_hint(&mut self, path: impl Into<String>, schema_type: impl Into<String>) {
        let path = path.into();
        let schema_type = schema_type.into();
        if path.trim().is_empty() || schema_type.trim().is_empty() {
            return;
        }
        self.observed_facts
            .insert_type_hint(helm_schema_core::ValuesPath::parse(&path), &schema_type);
    }

    pub(crate) fn absorb_observed_facts(&mut self, facts: &ObservedFacts) {
        self.observed_facts.absorb(facts);
    }

    /// Finalize the contract once and derive downstream artifacts from that
    /// one normalized contract representation.
    #[must_use]
    #[tracing::instrument(skip_all)]
    pub fn finalize(self) -> FinalizedContract {
        crate::losses::prune_regions();
        let Self {
            uses,
            mut dependency_uses,
            observed_facts,
            dependency_values_roots,
        } = self;
        for root in &dependency_values_roots {
            dependency_uses.push(ContractUse::new(
                root.path.clone(),
                YamlPath(Vec::new()),
                ValueKind::Fragment,
                Vec::new(),
                None,
            ));
        }
        let uses = normalize_contract_uses(uses, dependency_uses);
        let predicate_memo = helm_schema_core::PredicateMemo::new();
        FinalizedContract::new(
            uses,
            &observed_facts,
            &dependency_values_roots,
            &predicate_memo,
        )
    }
}

fn dependency_global_sources(prefix: &[String]) -> Vec<String> {
    (0..=prefix.len())
        .map(|prefix_len| {
            helm_schema_core::join_value_path(
                prefix
                    .get(..prefix_len)
                    .unwrap_or_default()
                    .iter()
                    .cloned()
                    .chain(std::iter::once("global".to_string())),
            )
        })
        .collect()
}

fn project_global_uses(uses: &mut Vec<ContractUse>, global_sources: &[String]) {
    let Some(dependency_global) = global_sources.last() else {
        return;
    };
    let from = &helm_schema_core::ValuesPath::parse(dependency_global);
    if !uses
        .iter()
        .any(|dependency_use| dependency_use.source_expr.is_descendant_of(from))
    {
        return;
    }
    let dependency_global_segments = helm_schema_core::split_value_path(dependency_global);
    let targets = global_sources
        .iter()
        .map(|source| helm_schema_core::ValuesPath::parse(source))
        .collect::<Vec<_>>();
    let mut predicate_caches = targets
        .iter()
        .map(|_| helm_schema_core::PredicateMapping::default())
        .collect::<Vec<_>>();
    let mut projected = Vec::with_capacity(uses.len());
    for dependency_use in std::mem::take(uses) {
        if !dependency_use.source_expr.is_descendant_of(from) {
            projected.push(dependency_use);
            continue;
        }
        let source_segments = dependency_use
            .source_expr
            .segments()
            .map(helm_schema_core::Segment::encode_component)
            .collect::<Vec<_>>();
        let Some(relative) = source_segments.strip_prefix(dependency_global_segments.as_slice())
        else {
            projected.push(dependency_use);
            continue;
        };
        let Some((selection_relative, key)) = global_selection_path(relative) else {
            projected.push(dependency_use);
            continue;
        };

        for (source_index, ((global_source, to), predicate_cache)) in global_sources
            .iter()
            .zip(&targets)
            .zip(&mut predicate_caches)
            .enumerate()
        {
            let selection_source = helm_schema_core::join_encoded_value_path(
                helm_schema_core::split_value_path(global_source)
                    .into_iter()
                    .chain(selection_relative.iter().cloned()),
            );
            let mut selected_use = dependency_use.clone();
            let validity = selected_use.validity.take();
            let mut empty_validity_map = helm_schema_core::ValidityMapping::default();
            selected_use.map_value_paths_with_caches(
                &mut |path| replace_value_path_prefix(path, from, to),
                &mut empty_validity_map,
                predicate_cache,
            );
            selected_use.validity = validity;
            selected_use.condition =
                selected_use
                    .condition
                    .conjoined_with_guards(global_source_selection_guards(
                        global_sources,
                        selection_relative,
                        source_index,
                        &selection_source,
                        key,
                    ));
            projected.push(selected_use);
        }
    }
    *uses = projected;
}

fn global_selection_path(relative: &[String]) -> Option<(&[String], &str)> {
    let selection_len = relative
        .iter()
        .position(|segment| segment == "*")
        .unwrap_or(relative.len());
    let selection = relative.get(..selection_len)?;
    Some((selection, selection.last()?.as_str()))
}

fn global_source_selection_guards(
    global_sources: &[String],
    relative: &[String],
    source_index: usize,
    source: &str,
    key: &str,
) -> Vec<Guard> {
    let mut guards = Vec::new();
    for higher_priority in global_sources.iter().take(source_index) {
        let higher_source = helm_schema_core::join_encoded_value_path(
            helm_schema_core::split_value_path(higher_priority)
                .into_iter()
                .chain(relative.iter().cloned()),
        );
        let mut container_segments = helm_schema_core::split_value_path(&higher_source);
        container_segments.pop();
        guards.push(Guard::AnyOf {
            alternatives: vec![
                vec![Guard::NotHasKey {
                    path: helm_schema_core::ValuesPath::parse(
                        &helm_schema_core::join_encoded_value_path(container_segments),
                    ),
                    key: key.to_string(),
                }],
                vec![Guard::Eq {
                    path: helm_schema_core::ValuesPath::parse(&higher_source),
                    value: helm_schema_core::GuardValue::Null,
                }],
            ],
        });
    }
    if source_index + 1 < global_sources.len() {
        let mut container_segments = helm_schema_core::split_value_path(source);
        container_segments.pop();
        guards.push(Guard::HasKey {
            path: helm_schema_core::ValuesPath::parse(&helm_schema_core::join_encoded_value_path(
                container_segments,
            )),
            key: key.to_string(),
        });
        guards.push(Guard::NotEq {
            path: helm_schema_core::ValuesPath::parse(source),
            value: helm_schema_core::GuardValue::Null,
        });
    }
    guards
}

fn replace_value_path_prefix(
    path: helm_schema_core::ValuesPath,
    from: &helm_schema_core::ValuesPath,
    to: &helm_schema_core::ValuesPath,
) -> helm_schema_core::ValuesPath {
    if path != *from && !path.is_descendant_of(from) {
        return path;
    }
    helm_schema_core::ValuesPath::from_segments(
        to.segments()
            .chain(path.segments().skip(from.segments().len())),
    )
}

fn project_global_fail_captures(
    captures: &mut BTreeSet<crate::observed_facts::FailCapture>,
    global_sources: &[String],
) {
    let Some(dependency_global) = global_sources.last() else {
        return;
    };
    let dependency_global_path = helm_schema_core::ValuesPath::parse(dependency_global);
    let targets = global_sources
        .iter()
        .map(|source| helm_schema_core::ValuesPath::parse(source))
        .collect::<Vec<_>>();
    let mut predicate_caches = targets
        .iter()
        .map(|_| helm_schema_core::PredicateMapping::default())
        .collect::<Vec<_>>();
    let mut projected = BTreeSet::new();
    for dependency_capture in std::mem::take(captures) {
        let Some(source_path) = dependency_capture.kind.sole_value_path() else {
            projected.extend(settled_global_table_failure(
                &dependency_capture,
                global_sources,
            ));
            projected.extend(project_pathless_global_failure(
                dependency_capture,
                global_sources,
            ));
            continue;
        };
        if source_path != &dependency_global_path
            && !source_path.is_descendant_of(&dependency_global_path)
        {
            projected.insert(dependency_capture);
            continue;
        }
        let relative = source_path
            .segments()
            .skip(dependency_global_path.segments().len())
            .map(helm_schema_core::Segment::encode_component)
            .collect::<Vec<_>>();
        if relative.is_empty() {
            projected.insert(dependency_capture);
            continue;
        }
        let Some((selection_relative, key)) = global_selection_path(&relative) else {
            projected.insert(dependency_capture);
            continue;
        };

        for (source_index, ((global_source, target), predicate_cache)) in global_sources
            .iter()
            .zip(&targets)
            .zip(&mut predicate_caches)
            .enumerate()
        {
            let selection_source = helm_schema_core::join_encoded_value_path(
                helm_schema_core::split_value_path(global_source)
                    .into_iter()
                    .chain(selection_relative.iter().cloned()),
            );
            let mut selected_capture = dependency_capture.clone();
            selected_capture.conjunction = selected_capture
                .conjunction
                .into_iter()
                .map(|predicate| {
                    predicate.map_value_paths_shared_in(
                        &mut |path| {
                            replace_value_path_prefix(path, &dependency_global_path, target)
                        },
                        predicate_cache,
                    )
                })
                .collect();
            selected_capture.kind.map_value_paths(&mut |path| {
                replace_value_path_prefix(path, &dependency_global_path, target)
            });
            selected_capture.conjunction.extend(
                global_source_selection_guards(
                    global_sources,
                    selection_relative,
                    source_index,
                    &selection_source,
                    key,
                )
                .into_iter()
                .map(helm_schema_core::Predicate::from),
            );
            projected.insert(selected_capture);
        }
    }
    *captures = projected;
}

fn project_pathless_global_failure(
    capture: crate::observed_facts::FailCapture,
    global_sources: &[String],
) -> Option<crate::observed_facts::FailCapture> {
    let crate::observed_facts::FailCapture {
        conjunction,
        ranged,
        kind,
    } = capture;
    let mut budget = 4096;
    let domain = global_failure_non_map_domain(&conjunction, global_sources, &mut budget)?;
    let mut memo = ahash::AHashMap::new();
    let mut conjunction = conjunction
        .iter()
        .map(|predicate| {
            project_global_failure_predicate(
                predicate,
                global_sources,
                &mut budget,
                false,
                &mut memo,
            )
        })
        .collect::<Option<helm_schema_core::Conjunction>>()?;
    conjunction.extend(domain);
    Some(crate::observed_facts::FailCapture {
        conjunction,
        ranged,
        kind,
    })
}

/// Holds where the document already names the value Helm renders for the dependency's `read`.
///
/// Helm validates the document after it has copied every ancestor's globals into the dependency's
/// own table (`coalesceGlobals`, `pkg/chart/common/util/coalesce.go`), so that table is the source.
/// Only a document before that step, such as the one `helm lint` checks, can miss a member that an
/// ancestor supplies.
fn settled_global(read: &helm_schema_core::ValuesPath, global_sources: &[String]) -> Option<Guard> {
    use helm_schema_core::ValuesPath;

    let (own, ancestors) = global_sources.split_last()?;
    let chart = ValuesPath::parse(own).parent()?;
    let member = read
        .segments()
        .skip(chart.segments().len())
        .take_while(|segment| !segment.is_each_member())
        .cloned()
        .collect::<Vec<_>>();
    let (key, table) = member.split_last()?;
    let key = key.literal()?;
    let host =
        |chart: &ValuesPath| ValuesPath::from_segments(chart.segments().chain(table).cloned());
    let settled = Guard::HasKey {
        path: host(&chart),
        key: key.to_owned(),
    };
    // Helm gives every dependency a `global` table, whatever its ancestors hold.
    if table.is_empty() {
        return Some(settled);
    }
    let unsupplied = ancestors.iter().filter_map(|ancestor| {
        let host = host(&ValuesPath::parse(ancestor).parent()?);
        let mut supplied = host.clone();
        supplied.push(key);
        Some(Guard::AnyOf {
            alternatives: vec![
                vec![Guard::NotHasKey {
                    path: host,
                    key: key.to_owned(),
                }],
                vec![Guard::Eq {
                    path: supplied,
                    value: helm_schema_core::GuardValue::Null,
                }],
            ],
        })
    });
    Some(Guard::AnyOf {
        alternatives: vec![vec![settled], unsupplied.collect()],
    })
}

/// The failure as the dependency's own `global` table states it, where that table holds a table
/// under one of the members it reads: there Helm merges tables or keeps the dependency's, which no
/// choice of one source describes.
fn settled_global_table_failure(
    capture: &crate::observed_facts::FailCapture,
    global_sources: &[String],
) -> Option<crate::observed_facts::FailCapture> {
    use helm_schema_core::{Predicate, ValuesPath};

    let own = ValuesPath::parse(global_sources.last()?);
    let reads = global_failure_paths(&capture.conjunction, &mut 4096)?
        .into_iter()
        .filter(|path| path == &own || path.is_descendant_of(&own))
        .collect::<Vec<_>>();
    let tables = reads
        .iter()
        .filter_map(|read| {
            let first = read.segments().nth(own.segments().len())?;
            first.literal()?;
            Some(Predicate::from(Guard::TypeIs {
                path: ValuesPath::from_segments(own.segments().chain([first]).cloned()),
                schema_type: "object".to_owned(),
            }))
        })
        .collect::<BTreeSet<_>>();
    if tables.is_empty() {
        return None;
    }
    let mut capture = capture.clone();
    capture.conjunction.extend(
        reads
            .iter()
            .filter_map(|read| settled_global(read, global_sources))
            .map(Predicate::from)
            .collect::<BTreeSet<_>>(),
    );
    capture
        .conjunction
        .extend([Predicate::Or(tables.into_iter().collect()).normalize_boolean()]);
    Some(capture)
}

/// The values paths `guard` tests; a test for a key is one of the member it names.
pub(crate) fn tested_paths(guard: &Guard) -> Vec<helm_schema_core::ValuesPath> {
    match guard {
        Guard::HasKey { path, key } | Guard::NotHasKey { path, key } => {
            let mut member = path.clone();
            member.push(key);
            vec![member]
        }
        _ => guard.value_paths(),
    }
}

/// Every values path the conjunction tests.
fn global_failure_paths(
    conjunction: &helm_schema_core::Conjunction,
    budget: &mut usize,
) -> Option<BTreeSet<helm_schema_core::ValuesPath>> {
    use helm_schema_core::{Predicate, PredicateKind};

    let mut paths = BTreeSet::new();
    let mut visited = ahash::AHashSet::<&Predicate>::new();
    let mut predicates = conjunction.iter().collect::<Vec<_>>();
    while let Some(predicate) = predicates.pop() {
        if !visited.insert(predicate) {
            continue;
        }
        *budget = budget.checked_sub(1)?;
        match predicate.kind() {
            PredicateKind::True | PredicateKind::False => {}
            PredicateKind::Not(inner) => predicates.push(inner),
            PredicateKind::And(parts) | PredicateKind::Or(parts) => predicates.extend(parts),
            PredicateKind::Approximate {
                marker: _,
                paths: mentioned,
                role: _,
                sound_subset,
            } => {
                paths.extend(mentioned.iter().cloned());
                predicates.extend(sound_subset);
            }
            PredicateKind::Guard(guard) => {
                let mut guards = vec![guard];
                while let Some(guard) = guards.pop() {
                    *budget = budget.checked_sub(1)?;
                    match guard {
                        Guard::AnyOf { alternatives } => {
                            guards.extend(alternatives.iter().flatten());
                        }
                        _ => paths.extend(tested_paths(guard)),
                    }
                }
            }
        }
    }
    Some(paths)
}

// Helm recursively merges global tables and can retain a scalar beneath a parent table.
// Scalar source selection is exact only while every candidate member stays outside that case.
fn global_failure_non_map_domain(
    conjunction: &helm_schema_core::Conjunction,
    global_sources: &[String],
    budget: &mut usize,
) -> Option<BTreeSet<helm_schema_core::Predicate>> {
    use helm_schema_core::{Predicate, Segment, ValuesPath};

    let dependency_path = ValuesPath::parse(global_sources.last()?);
    let paths = global_failure_paths(conjunction, budget)?;
    let mut domain = BTreeSet::new();
    for path in paths {
        if !path.is_descendant_of(&dependency_path) {
            continue;
        }
        let relative = path
            .segments()
            .skip(dependency_path.segments().len())
            .map(Segment::encode_component)
            .collect::<Vec<_>>();
        let Some((selection_relative, _)) = global_selection_path(&relative) else {
            continue;
        };
        for global_source in global_sources {
            // An intermediate table also changes recursive coalescing before the tested leaf.
            for member_len in 1..=selection_relative.len() {
                *budget = budget.checked_sub(1)?;
                let member = helm_schema_core::join_encoded_value_path(
                    helm_schema_core::split_value_path(global_source)
                        .into_iter()
                        .chain(selection_relative.iter().take(member_len).cloned()),
                );
                domain.insert(Predicate::Not(Box::new(Predicate::from(Guard::TypeIs {
                    path: ValuesPath::parse(&member),
                    schema_type: "object".to_owned(),
                }))));
            }
        }
    }
    Some(domain)
}

fn project_global_failure_or<'a>(
    predicate: &'a helm_schema_core::Predicate,
    parts: &'a [helm_schema_core::Predicate],
    global_sources: &[String],
    budget: &mut usize,
    require_exact: bool,
    memo: &mut ahash::AHashMap<
        (&'a helm_schema_core::Predicate, bool),
        Option<helm_schema_core::Predicate>,
    >,
) -> Option<helm_schema_core::Predicate> {
    let mut projected = Vec::with_capacity(parts.len());
    let mut all_unchanged = true;
    for part in parts {
        match project_global_failure_predicate(part, global_sources, budget, require_exact, memo) {
            Some(mapped) => {
                if !mapped.ptr_eq(part) {
                    all_unchanged = false;
                }
                projected.push(mapped);
            }
            None if require_exact => return None,
            None => {
                all_unchanged = false;
            }
        }
    }
    Some(if all_unchanged {
        predicate.clone()
    } else {
        helm_schema_core::Predicate::Or(projected)
    })
}

// A collapsed abort can test several global members with independent parent selections.
// Pull back each atom before Boolean composition so negation preserves that partition.
// Memoizes over structurally equal `Predicate` DAG nodes so collapsed BDD aborts project in
// structural DAG size regardless of pointer sharing across cache evictions.
fn project_global_failure_predicate<'a>(
    predicate: &'a helm_schema_core::Predicate,
    global_sources: &[String],
    budget: &mut usize,
    require_exact: bool,
    memo: &mut ahash::AHashMap<
        (&'a helm_schema_core::Predicate, bool),
        Option<helm_schema_core::Predicate>,
    >,
) -> Option<helm_schema_core::Predicate> {
    use helm_schema_core::{Predicate, PredicateKind};

    let key = (predicate, require_exact);
    if let Some(cached) = memo.get(&key) {
        return cached.clone();
    }
    *budget = budget.checked_sub(1)?;
    let result = match predicate.kind() {
        PredicateKind::True | PredicateKind::False => Some(predicate.clone()),
        PredicateKind::Guard(guard) => project_global_failure_guard(
            guard,
            Some(predicate),
            global_sources,
            budget,
            require_exact,
        ),
        PredicateKind::Not(inner) => {
            project_global_failure_predicate(inner, global_sources, budget, true, memo).map(
                |projected| {
                    if projected.ptr_eq(inner) {
                        predicate.clone()
                    } else {
                        Predicate::Not(Box::new(projected))
                    }
                },
            )
        }
        PredicateKind::And(parts) => parts
            .iter()
            .map(|part| {
                project_global_failure_predicate(part, global_sources, budget, require_exact, memo)
            })
            .collect::<Option<Vec<_>>>()
            .map(|mapped| {
                if mapped
                    .iter()
                    .zip(parts)
                    .all(|(left, right)| left.ptr_eq(right))
                {
                    predicate.clone()
                } else {
                    Predicate::And(mapped)
                }
            }),
        PredicateKind::Or(parts) => project_global_failure_or(
            predicate,
            parts,
            global_sources,
            budget,
            require_exact,
            memo,
        ),
        PredicateKind::Approximate {
            marker,
            paths,
            role,
            sound_subset,
        } if !require_exact => {
            let subset = match sound_subset {
                Some(subset) => {
                    project_global_failure_predicate(subset, global_sources, budget, false, memo)
                        .map(Some)
                }
                None => Some(None),
            };
            subset.map(|subset| {
                let unchanged = match (sound_subset, &subset) {
                    (None, None) => true,
                    (Some(orig), Some(mapped)) => orig.ptr_eq(mapped),
                    _ => false,
                };
                if unchanged {
                    predicate.clone()
                } else {
                    Predicate::Approximate(
                        marker.to_owned(),
                        paths.clone(),
                        role,
                        subset.map(Box::new),
                    )
                }
            })
        }
        PredicateKind::Approximate {
            marker: _,
            paths: _,
            role: _,
            sound_subset: _,
        } => None,
    };
    if *budget > 0 {
        memo.insert(key, result.clone());
    }
    result
}

// An unknown positive failure alternative can be omitted; negation needs every alternative.
fn global_failure_disjunction(
    alternatives: impl Iterator<Item = Option<helm_schema_core::Predicate>>,
    require_exact: bool,
) -> Option<helm_schema_core::Predicate> {
    let mut projected = Vec::new();
    for alternative in alternatives {
        match alternative {
            Some(predicate) => projected.push(predicate),
            None if require_exact => return None,
            None => {}
        }
    }
    Some(helm_schema_core::Predicate::Or(projected))
}

fn project_global_member_guard_sources(
    guard: &Guard,
    dependency_path: &helm_schema_core::ValuesPath,
    relative: &[String],
    global_sources: &[String],
    budget: &mut usize,
) -> Option<helm_schema_core::Predicate> {
    use helm_schema_core::{Predicate, ValuesPath};

    let (selection_relative, key) = global_selection_path(relative)?;
    let mut alternatives = Vec::new();
    for (source_index, global_source) in global_sources.iter().enumerate() {
        *budget = budget.checked_sub(1)?;
        let selection_source = helm_schema_core::join_encoded_value_path(
            helm_schema_core::split_value_path(global_source)
                .into_iter()
                .chain(selection_relative.iter().cloned()),
        );
        let mut conjunction = global_source_selection_guards(
            global_sources,
            selection_relative,
            source_index,
            &selection_source,
            key,
        )
        .into_iter()
        .map(Predicate::from)
        .collect::<Vec<_>>();
        let target = ValuesPath::parse(global_source);
        conjunction.push(Predicate::from(guard.clone().map_value_paths(
            &mut |path| replace_value_path_prefix(path, dependency_path, &target),
        )));
        alternatives.push(Predicate::And(conjunction));
    }
    Some(Predicate::Or(alternatives))
}

fn project_global_failure_guard(
    guard: &Guard,
    original: Option<&helm_schema_core::Predicate>,
    global_sources: &[String],
    budget: &mut usize,
    require_exact: bool,
) -> Option<helm_schema_core::Predicate> {
    use helm_schema_core::{Predicate, Segment, ValuesPath};

    match guard {
        Guard::AnyOf { alternatives } => {
            return global_failure_disjunction(
                alternatives.iter().map(|alternative| {
                    Some(Predicate::And(
                        alternative
                            .iter()
                            .map(|guard| {
                                project_global_failure_guard(
                                    guard,
                                    None,
                                    global_sources,
                                    budget,
                                    require_exact,
                                )
                            })
                            .collect::<Option<_>>()?,
                    ))
                }),
                require_exact,
            );
        }
        Guard::Or { paths } => {
            return global_failure_disjunction(
                paths.iter().map(|path| {
                    project_global_failure_guard(
                        &Guard::Truthy { path: path.clone() },
                        None,
                        global_sources,
                        budget,
                        require_exact,
                    )
                }),
                require_exact,
            );
        }
        _ => {}
    }
    let dependency_global = global_sources.last()?;
    let dependency_path = ValuesPath::parse(dependency_global);
    let paths = match guard {
        Guard::HasKey { path, key } | Guard::NotHasKey { path, key } => {
            vec![ValuesPath::from_segments(
                path.segments()
                    .cloned()
                    .chain([Segment::from(key.as_str())]),
            )]
        }
        _ => guard.value_paths(),
    };
    let paths = paths.into_iter().collect::<BTreeSet<_>>();
    let mut paths = paths.iter();
    let Some(path) = paths.next() else {
        return Some(
            original
                .cloned()
                .unwrap_or_else(|| Predicate::from(guard.clone())),
        );
    };
    if paths.next().is_some() {
        return None;
    }
    if path == &dependency_path {
        return project_dependency_global_root_guard(guard, &dependency_path);
    }
    if !path.is_descendant_of(&dependency_path) {
        return Some(
            original
                .cloned()
                .unwrap_or_else(|| Predicate::from(guard.clone())),
        );
    }
    let relative = path
        .segments()
        .skip(dependency_path.segments().len())
        .map(Segment::encode_component)
        .collect::<Vec<_>>();
    project_global_member_guard_sources(guard, &dependency_path, &relative, global_sources, budget)
}

fn project_dependency_global_root_guard(
    guard: &Guard,
    dependency_path: &helm_schema_core::ValuesPath,
) -> Option<helm_schema_core::Predicate> {
    use helm_schema_core::Predicate;

    let is_global_map = || {
        Predicate::Or(vec![
            Predicate::from(Guard::Absent {
                path: dependency_path.clone(),
            }),
            Predicate::from(Guard::TypeIs {
                path: dependency_path.clone(),
                schema_type: "object".to_owned(),
            }),
        ])
    };
    match guard {
        Guard::TypeIs {
            path: _,
            schema_type,
        } if schema_type == "object" => Some(is_global_map()),
        Guard::NotTypeIs {
            path: _,
            schema_type,
        } if schema_type == "object" => Some(Predicate::Not(Box::new(is_global_map()))),
        _ => None,
    }
}

fn project_global_range_modes(
    range_modes: &mut crate::range_modes::RangeModes,
    global_sources: &[String],
) {
    let Some(dependency_global) = global_sources.last() else {
        return;
    };
    let dependency_path = helm_schema_core::ValuesPath::parse(dependency_global);
    let dependency_segments = dependency_path
        .segments()
        .map(helm_schema_core::Segment::encode_component)
        .collect::<Vec<_>>();
    let projected_paths = range_modes
        .iter()
        .filter_map(|(path, mode)| {
            let segments = path
                .segments()
                .map(helm_schema_core::Segment::encode_component)
                .collect::<Vec<_>>();
            let relative = segments.strip_prefix(dependency_segments.as_slice())?;
            Some((path.clone(), relative.to_vec(), mode))
        })
        .collect::<Vec<_>>();

    for (path, relative, mode) in projected_paths {
        range_modes.remove(&path);
        if relative.is_empty() {
            for global_source in global_sources {
                range_modes.merge_mode(&helm_schema_core::ValuesPath::parse(global_source), mode);
            }
            continue;
        }
        if global_selection_path(&relative).is_none() {
            continue;
        }
        for global_source in global_sources {
            let projected = helm_schema_core::join_encoded_value_path(
                helm_schema_core::split_value_path(global_source)
                    .into_iter()
                    .chain(relative.iter().cloned()),
            );
            range_modes.merge_mode(&helm_schema_core::ValuesPath::parse(&projected), mode);
        }
    }
}

#[cfg(test)]
#[path = "../tests/contract/graph.rs"]
mod tests;
