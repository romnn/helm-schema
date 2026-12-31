//! Resource headers and List envelopes recovered from executed YAML ownership.

use helm_schema_core::{
    CapabilityGuard, Guard, GuardValue, KindBranch, Predicate, PredicateKind, PredicateMemo,
    ResourceRef, ValuesPath,
};
use helm_schema_syntax::YamlNodeKind;

use crate::analysis_db::IrAnalysisDb;
use crate::value::yaml::{MappingEntry, NodeIx, PLACEMENT_ALLOWANCE, PlacedDocument};
use crate::value::{DocumentExecution, Printed};

pub(crate) struct PlacedResource {
    pub(crate) node: NodeIx,
    pub(crate) condition: Predicate,
    pub(crate) resource: ResourceRef,
    pub(crate) path_prefix: Vec<String>,
    /// Whether only a chart default names it. Most documents hold the default, but a chart may ship
    /// one that the target release does not serve.
    pub(crate) is_default: bool,
}

struct NamedValue {
    condition: Predicate,
    text: String,
    capabilities: Vec<CapabilityGuard>,
    is_default: bool,
}

struct Headers {
    kinds: Vec<NamedValue>,
    versions: Vec<NamedValue>,
    items: Vec<(NodeIx, Predicate)>,
    capabilities: Vec<CapabilityGuard>,
}

#[cfg(test)]
#[tracing::instrument(skip_all, level = "debug")]
pub(crate) fn placed_resources(
    document: &PlacedDocument<'_>,
    execution: &DocumentExecution,
) -> Vec<PlacedResource> {
    let db = IrAnalysisDb::new(&helm_schema_ast::DefineIndex::new());
    placed_resources_in(document, execution, &db)
}

#[tracing::instrument(skip_all, level = "debug")]
pub(crate) fn placed_resources_in(
    document: &PlacedDocument<'_>,
    execution: &DocumentExecution,
    db: &IrAnalysisDb,
) -> Vec<PlacedResource> {
    let projection = ResourceProjection::new(document, execution, db);
    let mut resources = Vec::new();
    for index in projection.roots() {
        projection.mapping(index, &document.condition, &[], &[], &mut resources);
    }
    resources
}

struct ResourceProjection<'a, 'b, 'm> {
    document: &'a PlacedDocument<'b>,
    execution: &'a DocumentExecution,
    db: &'m IrAnalysisDb,
    memo: &'m PredicateMemo,
}

impl<'a, 'b, 'm> ResourceProjection<'a, 'b, 'm> {
    fn new(
        document: &'a PlacedDocument<'b>,
        execution: &'a DocumentExecution,
        db: &'m IrAnalysisDb,
    ) -> Self {
        Self {
            document,
            execution,
            db,
            memo: db.predicate_memo(),
        }
    }

    fn roots(&self) -> impl Iterator<Item = NodeIx> + '_ {
        self.document.nodes().filter(|index| {
            self.mapping_node(*index)
                && self
                    .document
                    .parent(*index)
                    .and_then(|parent| self.document.kind(parent))
                    == Some(YamlNodeKind::Document)
        })
    }

    fn headers(&self, index: NodeIx) -> Option<Headers> {
        let mapping =
            self.execution
                .with_relationship_query(PLACEMENT_ALLOWANCE, |mut query| {
                    self.document
                        .mapping(index, self.execution, self.memo, &mut query)
                })?;
        let mut kind = Vec::new();
        let mut api_version = Vec::new();
        let mut items = Vec::new();
        let mut unknown = false;
        for (pair, entry) in mapping.entries {
            let MappingEntry::Field(field) = entry else {
                unknown = true;
                continue;
            };
            let Some(name) = field.name else {
                unknown = true;
                continue;
            };
            let target = match name.as_ref() {
                "apiVersion" => &mut api_version,
                "kind" => &mut kind,
                "items" => &mut items,
                _ => continue,
            };
            if let Some(value) = self.document.pair_value(pair) {
                target.push((value, field.survives));
            }
        }
        let capabilities = self
            .document
            .header_capabilities(index, &kind, &api_version)?;
        let kinds = self.selected_names(&kind);
        let mut versions = self.selected_names(&api_version);
        if versions.is_empty() {
            if unknown {
                return None;
            }
            versions.push(NamedValue {
                condition: Predicate::True,
                text: String::new(),
                capabilities: Vec::new(),
                is_default: false,
            });
        }
        Some(Headers {
            kinds,
            versions,
            items,
            capabilities,
        })
    }

    fn mapping(
        &self,
        index: NodeIx,
        ambient: &Predicate,
        inherited_capabilities: &[CapabilityGuard],
        path_prefix: &[String],
        resources: &mut Vec<PlacedResource>,
    ) {
        let Some(Headers {
            kinds,
            versions,
            items,
            mut capabilities,
        }) = self.headers(index)
        else {
            return;
        };
        capabilities.extend_from_slice(inherited_capabilities);
        for NamedValue {
            condition: kind_condition,
            text: kind,
            capabilities: kind_capabilities,
            is_default: is_default_kind,
        } in kinds
        {
            if kind.is_empty() {
                continue;
            }
            for NamedValue {
                condition: version_condition,
                text: version,
                capabilities: version_capabilities,
                is_default: is_default_version,
            } in &versions
            {
                let condition = self.memo.normalize(Predicate::all(vec![
                    ambient.clone(),
                    kind_condition.clone(),
                    version_condition.clone(),
                ]));
                if condition == Predicate::False {
                    continue;
                }
                let Some(capabilities) =
                    join_capabilities(&capabilities, &kind_capabilities, version_capabilities)
                else {
                    continue;
                };
                if kind == "List" && version == "v1" {
                    for (items, survives) in &items {
                        let selected = self.document.placement_guard(*items);
                        self.list_items(
                            *items,
                            &self.memo.normalize(Predicate::all(vec![
                                condition.clone(),
                                survives.clone(),
                                selected,
                            ])),
                            &capabilities,
                            path_prefix,
                            resources,
                        );
                    }
                    continue;
                }
                let kind_selector = selector_path(&condition, &kind, self.memo);
                let kind_branches = kind_selector
                    .as_ref()
                    .map(|_| KindBranch {
                        predicate: condition.clone(),
                        kind: kind.clone(),
                    })
                    .into_iter()
                    .collect();
                resources.push(PlacedResource {
                    node: index,
                    condition,
                    resource: ResourceRef {
                        api_version: version.clone(),
                        kind: kind.clone(),
                        kind_candidates: Vec::new(),
                        api_version_candidates: Vec::new(),
                        api_version_branches: Vec::new(),
                        capability_guards: capabilities,
                        kind_branches,
                        kind_selector,
                    },
                    path_prefix: path_prefix.to_vec(),
                    is_default: is_default_kind || *is_default_version,
                });
            }
        }
    }

    fn list_items(
        &self,
        items: NodeIx,
        condition: &Predicate,
        capabilities: &[CapabilityGuard],
        path_prefix: &[String],
        resources: &mut Vec<PlacedResource>,
    ) {
        let mut prefix = path_prefix.to_vec();
        prefix.push("items[*]".to_owned());
        for item in self.document.children(items) {
            if self.mapping_node(*item) {
                self.mapping(*item, condition, capabilities, &prefix, resources);
                continue;
            }
            for child in self.document.children(*item) {
                if self.mapping_node(*child) {
                    self.mapping(*child, condition, capabilities, &prefix, resources);
                }
            }
        }
    }

    fn mapping_node(&self, index: NodeIx) -> bool {
        matches!(
            self.document.kind(index),
            Some(YamlNodeKind::Mapping | YamlNodeKind::FlowMapping)
        )
    }

    fn selected_names(&self, indices: &[(NodeIx, Predicate)]) -> Vec<NamedValue> {
        let mut names = Vec::new();
        for (index, survives) in indices {
            for mut name in self.names(*index).unwrap_or_default() {
                name.condition = self.memo.normalize(Predicate::all(vec![
                    name.condition,
                    survives.clone(),
                    self.document.placement_guard(*index),
                ]));
                if name.condition != Predicate::False {
                    names.push(name);
                }
            }
        }
        names
    }

    fn names(&self, index: NodeIx) -> Option<Vec<NamedValue>> {
        if !matches!(self.document.kind(index)?, YamlNodeKind::Scalar(_)) {
            return None;
        }
        scalar_names(self.document, self.execution, index, self.db)
    }
}

fn join_capabilities(
    inherited: &[CapabilityGuard],
    kind: &[CapabilityGuard],
    version: &[CapabilityGuard],
) -> Option<Vec<CapabilityGuard>> {
    let mut guards = [inherited, kind, version].concat();
    guards.sort_unstable();
    guards.dedup();
    for guard in &guards {
        if let CapabilityGuard::Has { api } = guard
            && guards
                .binary_search(&CapabilityGuard::NotHas { api: api.clone() })
                .is_ok()
        {
            return None;
        }
    }
    Some(guards)
}

fn selector_path(predicate: &Predicate, kind: &str, memo: &PredicateMemo) -> Option<ValuesPath> {
    let mut pending = vec![predicate];
    let mut candidates = std::collections::BTreeSet::new();
    while let Some(part) = pending.pop() {
        match part.kind() {
            PredicateKind::Guard(Guard::Eq {
                path,
                value: GuardValue::String(value),
            }) if value == kind => {
                candidates.insert(path.clone());
            }
            PredicateKind::And(parts) | PredicateKind::Or(parts) => pending.extend(parts),
            PredicateKind::Not(inner) => pending.push(inner),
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
    }
    candidates.into_iter().find(|path| {
        memo.exactly_implies(
            predicate,
            &Predicate::Guard(Guard::Eq {
                path: path.clone(),
                value: GuardValue::String(kind.to_owned()),
            }),
        )
    })
}

fn scalar_names(
    document: &PlacedDocument<'_>,
    execution: &DocumentExecution,
    node: NodeIx,
    db: &IrAnalysisDb,
) -> Option<Vec<NamedValue>> {
    let memo = db.predicate_memo();
    let selected = execution.printed_names(&document.printed(node)?, |parts| {
        let mut before = String::new();
        let mut after = String::new();
        let mut input = None;
        for part in parts {
            match part {
                Printed::Text(text) if input.is_none() => before.push_str(text),
                Printed::Text(text) => after.push_str(text),
                Printed::Value(value) if input.is_none() => input = Some(value),
                Printed::Value(_) => return Vec::new(),
            }
        }
        if let Some(value) = input {
            return relationship_names(value, execution, &before, &after, db);
        }
        decoded_name(&before)
            .map(|text| ((text, false), Predicate::True))
            .into_iter()
            .collect()
    })?;
    Some(
        selected
            .into_iter()
            .filter_map(|((text, is_default), condition, capabilities)| {
                let condition =
                    memo.normalize(Predicate::all(vec![document.condition.clone(), condition]));
                (condition != Predicate::False).then_some(NamedValue {
                    condition,
                    text,
                    capabilities,
                    is_default,
                })
            })
            .collect(),
    )
}

/// The names an input gives a header: the texts that the template compares it with, and the chart's
/// own default, which is marked. Any other text of the user names nothing.
fn relationship_names(
    value: &crate::value::FrozenValue,
    execution: &DocumentExecution,
    before: &str,
    after: &str,
    db: &IrAnalysisDb,
) -> Vec<((String, bool), Predicate)> {
    let memo = db.predicate_memo();
    let mut result = Vec::new();
    let mut remaining = 1024_usize;
    for relationship in execution.relationships(value, &[], remaining).known {
        let Ok(policy) = relationship.destination() else {
            continue;
        };
        if policy.kind != crate::ValueKind::Scalar
            || policy.stringified
            || policy.digest
            || policy.nil_omitting
            || policy.capture.is_some()
            || !policy.output_path.is_empty()
        {
            continue;
        }
        let mut candidates = std::collections::BTreeSet::new();
        let mut pending = execution
            .literal_conditions()
            .chain(execution.sites().map(crate::value::ExecutedSite::condition))
            .collect::<Vec<_>>();
        while let Some(predicate) = pending.pop() {
            let Some(rest) = remaining.checked_sub(1) else {
                break;
            };
            remaining = rest;
            match predicate.kind() {
                PredicateKind::Guard(Guard::Eq {
                    path,
                    value: GuardValue::String(text),
                }) if path == policy.source.as_ref() => {
                    candidates.insert(text.clone());
                }
                PredicateKind::And(parts) | PredicateKind::Or(parts) => {
                    pending.extend(parts.iter().cloned());
                }
                PredicateKind::Not(inner) => pending.push(inner.clone()),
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
        }
        let default = db
            .chart_default(policy.source.as_ref())
            .and_then(|default| default.as_str().map(str::to_owned))
            .filter(|default| !candidates.contains(default));
        let candidates = candidates.into_iter().map(|text| (text, false));
        for (candidate, is_default) in candidates.chain(default.map(|text| (text, true))) {
            let Some(text) = decoded_name(&format!("{before}{candidate}{after}")) else {
                continue;
            };
            result.push((
                (text, is_default),
                memo.normalize(Predicate::all(vec![
                    policy.condition.clone(),
                    Predicate::from(Guard::Eq {
                        path: policy.source.as_ref().clone(),
                        value: GuardValue::String(candidate),
                    }),
                ])),
            ));
        }
    }
    result
}

#[derive(Default)]
struct LiteralNames {
    values: std::collections::BTreeMap<String, Option<String>>,
    bytes: usize,
}

thread_local! {
    static LITERAL_NAMES: std::cell::RefCell<LiteralNames> = std::cell::RefCell::default();
}

fn decoded_name(text: &str) -> Option<String> {
    LITERAL_NAMES.with_borrow_mut(|cache| {
        if let Some(name) = cache.values.get(text) {
            return name.clone();
        }
        let name = if text.trim().is_empty() {
            Some(String::new())
        } else {
            serde_yaml::from_str::<serde_json::Value>(text)
                .ok()
                .and_then(|value| value.as_str().map(str::to_owned))
        };
        let cost = text
            .len()
            .saturating_add(name.as_ref().map_or(0, String::len));
        if cache.values.len() < 1024 && cache.bytes.saturating_add(cost) <= 1024 * 1024 {
            cache.bytes += cost;
            cache.values.insert(text.to_owned(), name.clone());
        }
        name
    })
}

#[cfg(test)]
#[path = "tests/resource_identity_compat.rs"]
pub(crate) mod test_support;
