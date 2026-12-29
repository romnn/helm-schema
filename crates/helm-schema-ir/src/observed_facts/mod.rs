use std::collections::{BTreeMap, BTreeSet};

use helm_schema_core::ValuesPath;

mod captures;

pub(crate) use captures::{CaptureKind, FailCapture};

pub(crate) type TypeHints = BTreeMap<ValuesPath, BTreeSet<String>>;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ObservedResource {
    pub(crate) condition: helm_schema_core::Predicate,
    pub(crate) validity: Option<helm_schema_core::Validity>,
    pub(crate) resource: helm_schema_core::ResourceRef,
}

impl ObservedResource {
    fn map_value_paths(
        &mut self,
        map: &mut impl FnMut(ValuesPath) -> ValuesPath,
        shared: bool,
        mapped: &mut helm_schema_core::PathMapping,
    ) {
        let Self {
            condition,
            validity,
            resource,
        } = self;
        if let Some(head) = validity {
            *head = if shared {
                head.map_value_paths_in(map, mapped)
            } else {
                head.map_value_paths(map)
            };
        }
        *condition = if shared {
            condition.map_value_paths_shared_in(map, mapped)
        } else {
            condition.clone().map_value_paths(map)
        };
        let helm_schema_core::ResourceRef {
            api_version: _,
            kind: _,
            kind_candidates: _,
            api_version_candidates: _,
            api_version_branches: _,
            capability_guards: _,
            kind_branches,
            kind_selector,
        } = resource;
        for helm_schema_core::KindBranch { predicate, kind: _ } in kind_branches {
            *predicate = if shared {
                predicate.map_value_paths_shared_in(map, mapped)
            } else {
                predicate.clone().map_value_paths(map)
            };
        }
        if let Some(path) = kind_selector {
            *path = map(path.clone());
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ActivatedValuesDefaultSource {
    pub(crate) guards: Vec<crate::Guard>,
    pub(crate) validity: Option<helm_schema_core::Validity>,
    pub(crate) source: crate::ValuesDefaultSource,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ActivatedValuesRootOverlay {
    pub(crate) guards: Vec<crate::Guard>,
    pub(crate) target_path: ValuesPath,
    pub(crate) source_path: ValuesPath,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ValuesRootOverlay {
    pub(crate) target_path: ValuesPath,
    pub(crate) source_path: ValuesPath,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ObservedFacts {
    pub(crate) resources: BTreeSet<ObservedResource>,
    pub(crate) type_hints: TypeHints,
    pub(crate) shape_erased_paths: BTreeSet<ValuesPath>,
    pub(crate) range_modes: crate::range_modes::RangeModes,
    pub(crate) opaque_values_root_paths: BTreeSet<ValuesPath>,
    pub(crate) values_default_sources: BTreeSet<crate::ValuesDefaultSource>,
    pub(crate) activated_values_default_sources: BTreeSet<ActivatedValuesDefaultSource>,
    pub(crate) values_root_overlays: BTreeSet<ValuesRootOverlay>,
    pub(crate) activated_values_root_overlays: BTreeSet<ActivatedValuesRootOverlay>,
    pub(crate) values_root_helper_includes: BTreeSet<String>,
    pub(crate) captures: BTreeSet<FailCapture>,
    pub(crate) consumptions: Vec<crate::value::FrozenConsumption>,
}

impl ObservedFacts {
    pub(crate) fn insert_type_hint(&mut self, path: ValuesPath, schema_type: &str) {
        if path.segments().next().is_none() {
            return;
        }
        self.type_hints
            .entry(path)
            .or_default()
            .insert(schema_type.to_string());
    }

    pub(crate) fn extend_type_hints(&mut self, path: &ValuesPath, hints: &BTreeSet<String>) {
        self.type_hints
            .entry(path.clone())
            .or_default()
            .extend(hints.iter().cloned());
    }

    pub(crate) fn map_value_paths_in<F>(
        &mut self,
        map: &mut F,
        shared: bool,
        mapping: &mut helm_schema_core::PathMapping,
    ) where
        F: FnMut(ValuesPath) -> ValuesPath,
    {
        let Self {
            type_hints,
            resources,
            shape_erased_paths,
            range_modes,
            opaque_values_root_paths,
            values_default_sources,
            activated_values_default_sources,
            values_root_overlays,
            activated_values_root_overlays,
            values_root_helper_includes: _,
            captures,
            consumptions,
        } = self;
        crate::value::map_consumption_paths(consumptions, map, shared, mapping);
        *resources = std::mem::take(resources)
            .into_iter()
            .map(|mut resource| {
                resource.map_value_paths(map, shared, mapping);
                resource
            })
            .collect();
        let mut mapped = TypeHints::new();
        for (path, hints) in std::mem::take(type_hints) {
            mapped.entry(map(path)).or_default().extend(hints);
        }
        *type_hints = mapped;
        *shape_erased_paths = std::mem::take(shape_erased_paths)
            .into_iter()
            .map(&mut *map)
            .collect();
        range_modes.map_value_paths(map);
        *opaque_values_root_paths = std::mem::take(opaque_values_root_paths)
            .into_iter()
            .map(&mut *map)
            .collect();
        *values_default_sources = std::mem::take(values_default_sources)
            .into_iter()
            .map(|source| crate::ValuesDefaultSource {
                target_path: map(source.target_path),
                source_path: map(source.source_path),
            })
            .collect();
        *activated_values_default_sources = std::mem::take(activated_values_default_sources)
            .into_iter()
            .map(|fact| ActivatedValuesDefaultSource {
                guards: fact
                    .guards
                    .into_iter()
                    .map(|guard| guard.map_value_paths(map))
                    .collect(),
                validity: fact.validity.map(|head| {
                    if shared {
                        head.map_value_paths_in(map, mapping)
                    } else {
                        head.map_value_paths(map)
                    }
                }),
                source: crate::ValuesDefaultSource {
                    target_path: map(fact.source.target_path),
                    source_path: map(fact.source.source_path),
                },
            })
            .collect();
        *values_root_overlays = std::mem::take(values_root_overlays)
            .into_iter()
            .map(|fact| ValuesRootOverlay {
                target_path: map(fact.target_path),
                source_path: map(fact.source_path),
            })
            .collect();
        *activated_values_root_overlays = std::mem::take(activated_values_root_overlays)
            .into_iter()
            .map(|fact| ActivatedValuesRootOverlay {
                guards: fact
                    .guards
                    .into_iter()
                    .map(|guard| guard.map_value_paths(map))
                    .collect(),
                target_path: map(fact.target_path),
                source_path: map(fact.source_path),
            })
            .collect();
        *captures = map_fail_captures(std::mem::take(captures), map, shared, mapping);
    }
}

fn map_fail_captures<F>(
    captures: BTreeSet<FailCapture>,
    map: &mut F,
    shared: bool,
    mapping: &mut helm_schema_core::PathMapping,
) -> BTreeSet<FailCapture>
where
    F: FnMut(ValuesPath) -> ValuesPath,
{
    captures
        .into_iter()
        .map(|mut capture| {
            capture.conjunction = capture
                .conjunction
                .into_iter()
                .map(|predicate| {
                    if shared {
                        predicate.map_value_paths_shared_in(map, mapping)
                    } else {
                        predicate.map_value_paths(map)
                    }
                })
                .collect();
            capture.ranged.map_value_paths(map);
            capture.kind.map_value_paths(map);
            capture
        })
        .collect()
}

impl ObservedFacts {
    #[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn absorb(&mut self, other: &Self) {
        let Self {
            type_hints,
            resources,
            shape_erased_paths,
            range_modes,
            opaque_values_root_paths,
            values_default_sources,
            activated_values_default_sources,
            values_root_overlays,
            activated_values_root_overlays,
            values_root_helper_includes,
            captures,
            consumptions,
        } = other;
        self.consumptions.extend(consumptions.iter().cloned());
        self.resources.extend(resources.iter().cloned());
        for (path, hints) in type_hints {
            self.extend_type_hints(path, hints);
        }
        self.shape_erased_paths
            .extend(shape_erased_paths.iter().cloned());
        self.range_modes.merge(range_modes);
        self.opaque_values_root_paths
            .extend(opaque_values_root_paths.iter().cloned());
        self.values_default_sources
            .extend(values_default_sources.iter().cloned());
        self.activated_values_default_sources
            .extend(activated_values_default_sources.iter().cloned());
        self.values_root_overlays
            .extend(values_root_overlays.iter().cloned());
        self.activated_values_root_overlays
            .extend(activated_values_root_overlays.iter().cloned());
        self.values_root_helper_includes
            .extend(values_root_helper_includes.iter().cloned());
        self.captures.extend(captures.iter().cloned());
    }

    #[tracing::instrument(skip_all, level = "debug")]
    pub(crate) fn absorb_owned(&mut self, other: Self) {
        let Self {
            type_hints,
            mut resources,
            mut shape_erased_paths,
            range_modes,
            mut opaque_values_root_paths,
            mut values_default_sources,
            mut activated_values_default_sources,
            mut values_root_overlays,
            mut activated_values_root_overlays,
            mut values_root_helper_includes,
            mut captures,
            mut consumptions,
        } = other;
        if self.consumptions.is_empty() && self.consumptions.capacity() < consumptions.len() {
            self.consumptions = consumptions;
        } else {
            self.consumptions.append(&mut consumptions);
        }
        append_btree_set(&mut self.resources, &mut resources);
        if self.type_hints.is_empty() {
            self.type_hints = type_hints;
        } else {
            for (path, mut hints) in type_hints {
                match self.type_hints.entry(path) {
                    std::collections::btree_map::Entry::Vacant(slot) => {
                        slot.insert(hints);
                    }
                    std::collections::btree_map::Entry::Occupied(mut slot) => {
                        slot.get_mut().append(&mut hints);
                    }
                }
            }
        }
        append_btree_set(&mut self.shape_erased_paths, &mut shape_erased_paths);
        self.range_modes.merge_owned(range_modes);
        append_btree_set(
            &mut self.opaque_values_root_paths,
            &mut opaque_values_root_paths,
        );
        append_btree_set(
            &mut self.values_default_sources,
            &mut values_default_sources,
        );
        append_btree_set(
            &mut self.activated_values_default_sources,
            &mut activated_values_default_sources,
        );
        append_btree_set(&mut self.values_root_overlays, &mut values_root_overlays);
        append_btree_set(
            &mut self.activated_values_root_overlays,
            &mut activated_values_root_overlays,
        );
        append_btree_set(
            &mut self.values_root_helper_includes,
            &mut values_root_helper_includes,
        );
        append_btree_set(&mut self.captures, &mut captures);
    }
}

fn append_btree_set<T: Ord>(target: &mut BTreeSet<T>, source: &mut BTreeSet<T>) {
    if source.is_empty() {
        return;
    }
    if target.is_empty() {
        std::mem::swap(target, source);
    } else {
        target.append(source);
    }
}
