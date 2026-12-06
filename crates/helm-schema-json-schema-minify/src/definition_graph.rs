//! Canonical sharing of existing private definitions.

mod equivalence;
mod predicates;

use std::collections::BTreeMap;

use ahash::{AHashMap, RandomState};
use helm_schema_json_schema_walk::{
    DefinitionReferenceParts, DefinitionsKeyword, ReferenceSiblings, local_reference_fragment,
    map_is_always_sorted, parse_definition_reference_parts, visit_subschemas, visit_subschemas_mut,
};
use serde_json::Value;

use crate::{
    DefinitionOrigin, has_reference_scope, normalize_logical_schema_at_scoped,
    protected_reference_targets, value_address,
};

const DOCUMENT: usize = 0;

/// Compacts private draft-07 decisions and shares exact bodies after canonicalizing references.
pub(crate) fn compact(schema: &mut Value, anonymous: &BTreeMap<String, Vec<DefinitionOrigin>>) {
    compact_with_canonical_junctions_with_mode(schema, anonymous, false, false, true);
}

#[allow(
    dead_code,
    reason = "entry point retained for tests and non-plain callers"
)]
pub(crate) fn compact_with_canonical_junctions(
    schema: &mut Value,
    anonymous: &BTreeMap<String, Vec<DefinitionOrigin>>,
    canonical_junctions: bool,
) {
    compact_with_canonical_junctions_with_mode(schema, anonymous, canonical_junctions, false, true);
}

#[tracing::instrument(skip_all, fields(definitions = tracing::field::Empty, removed = tracing::field::Empty))]
pub(crate) fn compact_with_canonical_junctions_with_mode(
    schema: &mut Value,
    anonymous: &BTreeMap<String, Vec<DefinitionOrigin>>,
    canonical_junctions: bool,
    plain_refs_only: bool,
    has_scoped: bool,
) {
    if !anonymous.values().any(Vec::is_empty) {
        return;
    }
    let Some(mut graph) = DefinitionGraph::new(schema, anonymous, plain_refs_only, has_scoped)
    else {
        return;
    };
    // Draft-07 has no unevaluated-keyword dependence on condition annotations.
    let boolean_decisions = matches!(
        schema.get("$schema").and_then(Value::as_str),
        Some(
            "http://json-schema.org/draft-07/schema#" | "https://json-schema.org/draft-07/schema#"
        )
    );
    let can_share = canonical_junctions
        && if plain_refs_only {
            crate::compact_draft07::can_share_predicates_plain(schema)
        } else {
            crate::compact_draft07::can_share_predicates(schema)
        };
    let mut meanings =
        can_share.then(|| equivalence::Equivalence::with_capacity(graph.vertices.len()));
    let order = graph.finish_order();
    graph.protect_cycles(&order);
    tracing::Span::current().record("definitions", graph.vertices.len() - 1);

    let hasher = RandomState::new();
    let mut interned = AHashMap::<(DefinitionsKeyword, u64), Vec<usize>>::new();
    let mut representatives = (0..graph.vertices.len()).collect::<Vec<_>>();
    let mut removed = Vec::new();
    for id in order {
        let Some(definition) = graph.shareable(id) else {
            if let Some(meanings) = &mut meanings
                && let Some(definition) = graph.definition(id)
                && let (Some(reference), Some(body)) =
                    (&definition.reference, definition.body(schema))
            {
                meanings.define(&mut body.clone(), reference);
            }
            continue;
        };
        let Some(slot) = definition.body_mut(schema) else {
            continue;
        };
        let mut body = std::mem::take(slot);
        if boolean_decisions {
            compact_boolean_decision(&mut body);
        }
        if !removed.is_empty() {
            graph.rewrite_references(&mut body, &representatives, false, has_scoped);
        }
        if canonical_junctions {
            normalize_logical_schema_at_scoped(&mut body, None, true, has_scoped);
            if let Some(child) = singleton_junction(&mut body) {
                body = child;
            }
        }
        if let Some(meanings) = &mut meanings
            && let Some(reference) = &definition.reference
        {
            meanings.define(&mut body, reference);
        }
        let alias = pure_reference(&body)
            .and_then(|reference| graph.references.get(reference).copied())
            .filter(|target| graph.shareable(*target).is_some());
        let equivalent = alias.or_else(|| {
            let fingerprint = hasher.hash_one(&body);
            let bucket = interned
                .entry((definition.container, fingerprint))
                .or_default();
            let equivalent = bucket.iter().copied().find(|&candidate| {
                graph
                    .definition(candidate)
                    .and_then(|definition| definition.body(schema))
                    == Some(&body)
            });
            if equivalent.is_none() {
                bucket.push(id);
            }
            equivalent
        });
        if let Some(canonical) = equivalent.and_then(|id| representatives.get(id).copied())
            && let Some(representative) = representatives.get_mut(id)
        {
            *representative = canonical;
            removed.push(id);
        } else if let Some(slot) = definition.body_mut(schema) {
            *slot = body;
        }
    }
    tracing::Span::current().record("removed", removed.len());
    if let Some(meanings) = &mut meanings {
        reduce_root_meanings(schema, meanings);
    }
    if !removed.is_empty() {
        for id in removed {
            if let Some(definition) = graph.definition(id) {
                definition.remove(schema);
            }
        }
        graph.rewrite_references(schema, &representatives, true, has_scoped);
    }
}

fn reduce_root_meanings(schema: &mut Value, meanings: &mut equivalence::Equivalence) {
    let Some(root) = schema.as_object_mut() else {
        return;
    };
    let definitions = root.remove("definitions");
    visit_subschemas_mut(schema, ReferenceSiblings::Skip, &mut |child| {
        meanings.reduce(child, false);
    });
    if let Some(definitions) = definitions
        && let Some(root) = schema.as_object_mut()
    {
        root.insert("definitions".into(), definitions);
    }
}

fn singleton_junction(body: &mut Value) -> Option<Value> {
    let object = body.as_object_mut()?;
    if object.len() != 1 {
        return None;
    }
    let (keyword, arms) = object.iter_mut().next()?;
    if !matches!(keyword.as_str(), "allOf" | "anyOf") {
        return None;
    }
    let arms = arms.as_array_mut()?;
    if arms.len() == 1 {
        return arms.pop();
    }
    None
}

fn compact_boolean_decision(body: &mut Value) {
    let Some(object) = body.as_object().filter(|object| object.len() == 3) else {
        return;
    };
    let (Some(test), Some(yes), Some(no)) =
        (object.get("if"), object.get("then"), object.get("else"))
    else {
        return;
    };
    if ![test, yes, no]
        .into_iter()
        .all(|schema| schema.is_object() || schema.is_boolean())
    {
        return;
    }
    let compact = match (yes.as_bool(), no.as_bool()) {
        (Some(true), Some(false)) => test.clone(),
        (Some(false), Some(true)) => serde_json::json!({"not": test}),
        (Some(false), None) => serde_json::json!({"allOf": [{"not": test}, no]}),
        (None, Some(false)) => serde_json::json!({"allOf": [test, yes]}),
        // An `anyOf` would expose annotations from a successful but unselected arm.
        (Some(true) | None, None) | (None, Some(true)) | (Some(_), Some(_)) => return,
    };
    *body = compact;
}

struct Definition {
    container: DefinitionsKeyword,
    name: String,
    reference: Option<String>,
}

impl Definition {
    fn body<'schema>(&self, schema: &'schema Value) -> Option<&'schema Value> {
        schema.get(self.container.as_str())?.get(&self.name)
    }

    fn body_mut<'schema>(&self, schema: &'schema mut Value) -> Option<&'schema mut Value> {
        schema.get_mut(self.container.as_str())?.get_mut(&self.name)
    }

    fn remove(&self, schema: &mut Value) {
        if let Some(definitions) = schema
            .get_mut(self.container.as_str())
            .and_then(Value::as_object_mut)
        {
            definitions.remove(&self.name);
        }
    }
}

#[derive(Default)]
struct Vertex {
    definition: Option<Definition>,
    protected: bool,
    edges: Vec<usize>,
    incoming: Vec<usize>,
}

struct DefinitionGraph {
    vertices: Vec<Vertex>,
    references: AHashMap<String, usize>,
}

impl DefinitionGraph {
    fn new(
        schema: &Value,
        anonymous: &BTreeMap<String, Vec<DefinitionOrigin>>,
        plain_refs_only: bool,
        has_scoped: bool,
    ) -> Option<Self> {
        let protected = if plain_refs_only {
            None
        } else {
            Some(protected_reference_targets(schema)?)
        };
        let mut graph = Self {
            vertices: vec![Vertex::default()],
            references: AHashMap::new(),
        };
        let mut names = AHashMap::<DefinitionsKeyword, AHashMap<&str, usize>>::new();
        let mut locations = AHashMap::new();
        let sorted_maps = map_is_always_sorted();
        for container in DefinitionsKeyword::ALL {
            let Some(definitions) = schema.get(container.as_str()).and_then(Value::as_object)
            else {
                continue;
            };
            let mut ordered;
            let entries: Vec<(&String, &Value)> = if sorted_maps {
                definitions.iter().collect()
            } else {
                ordered = definitions.iter().collect::<Vec<_>>();
                ordered.sort_unstable_by_key(|(name, _)| *name);
                ordered
            };
            let namespace = names.entry(container).or_default();
            namespace.reserve(entries.len());
            locations.reserve(entries.len());
            graph.vertices.reserve(entries.len());
            for (name, body) in entries {
                let id = graph.vertices.len();
                let address = value_address(body);
                locations.insert(address, id);
                namespace.insert(name.as_str(), id);
                let ambiguous = DefinitionsKeyword::ALL.into_iter().any(|other| {
                    other != container
                        && schema
                            .get(other.as_str())
                            .and_then(|map| map.get(name))
                            .is_some()
                });
                graph.vertices.push(Vertex {
                    definition: Some(Definition {
                        container,
                        name: name.clone(),
                        reference: None,
                    }),
                    protected: ambiguous
                        || protected.as_ref().is_some_and(|set| set.contains(&address))
                        || !anonymous.get(name).is_some_and(Vec::is_empty)
                        || !(body.is_object() || body.is_boolean()),
                    ..Vertex::default()
                });
            }
        }
        graph.collect_references(schema, Source::document(), &names, &locations, has_scoped)?;
        if !graph.vertices.iter().any(|vertex| {
            !vertex.protected
                && vertex
                    .definition
                    .as_ref()
                    .is_some_and(|definition| definition.reference.is_some())
        }) {
            return None;
        }

        for vertex in &mut graph.vertices {
            vertex.edges.sort_unstable();
            vertex.edges.dedup();
        }
        Some(graph)
    }

    fn definition(&self, id: usize) -> Option<&Definition> {
        self.vertices.get(id)?.definition.as_ref()
    }

    fn shareable(&self, id: usize) -> Option<&Definition> {
        let vertex = self.vertices.get(id)?;
        if vertex.protected {
            return None;
        }
        vertex
            .definition
            .as_ref()
            .filter(|definition| definition.reference.is_some())
    }

    fn collect_references(
        &mut self,
        schema: &Value,
        source: Source,
        names: &AHashMap<DefinitionsKeyword, AHashMap<&str, usize>>,
        locations: &AHashMap<usize, usize>,
        has_scoped: bool,
    ) -> Option<()> {
        let Source {
            id,
            at_root,
            scoped,
        } = source;
        let is_pure_ref = if let Some(object) = schema.as_object() {
            object.len() == 1 && object.contains_key("$ref")
        } else {
            false
        };
        let scoped = if is_pure_ref {
            scoped
        } else {
            // The dialect and its $ref sibling rules determine which resource owns a fragment.
            if !at_root && has_scoped && (schema.get("$id").is_some() || schema.get("id").is_some())
            {
                return None;
            }
            let scoped = scoped || (!at_root && has_scoped && has_reference_scope(schema));
            if scoped {
                self.vertices.get_mut(id)?.protected = true;
            }
            if has_scoped
                && (schema.get("$dynamicRef").is_some() || schema.get("$recursiveRef").is_some())
            {
                return None;
            }
            scoped
        };
        if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
            let target = if let Some(target) = definition_target(reference, names) {
                let Target { id, suffix } = target;
                let vertex = self.vertices.get_mut(id)?;
                if suffix || scoped || !is_pure_ref {
                    vertex.protected = true;
                } else {
                    if !self.references.contains_key(reference) {
                        self.references.insert(reference.to_string(), id);
                    }
                    let definition = vertex.definition.as_mut()?;
                    if definition
                        .reference
                        .as_deref()
                        .is_none_or(|old| reference < old)
                    {
                        definition.reference = Some(reference.to_string());
                    }
                }
                id
            } else {
                let fragment = local_reference_fragment(reference)?;
                if fragment.is_empty() || fragment.starts_with('/') {
                    DOCUMENT
                } else {
                    return None;
                }
            };
            self.vertices.get_mut(id)?.edges.push(target);
            self.vertices.get_mut(target)?.incoming.push(id);
            if is_pure_ref {
                return Some(());
            }
        }
        let mut complete = Some(());
        visit_subschemas(schema, ReferenceSiblings::Visit, &mut |child| {
            let id = if at_root {
                locations.get(&value_address(child)).copied().unwrap_or(id)
            } else {
                id
            };
            let source = Source {
                id,
                at_root: false,
                scoped,
            };
            complete = complete.and_then(|()| {
                self.collect_references(child, source, names, locations, has_scoped)
            });
        });
        complete
    }

    fn finish_order(&self) -> Vec<usize> {
        let mut seen = vec![false; self.vertices.len()];
        let mut order = Vec::with_capacity(self.vertices.len());
        let mut pending = Vec::new();
        for (root, vertex) in self.vertices.iter().enumerate() {
            let Some(slot) = seen.get_mut(root) else {
                continue;
            };
            if *slot {
                continue;
            }
            *slot = true;
            pending.push((root, vertex.edges.iter()));
            while let Some((id, mut edges)) = pending.pop() {
                if let Some(&child) = edges.find(|&&child| {
                    seen.get_mut(child)
                        .is_some_and(|slot| !std::mem::replace(slot, true))
                }) && let Some(vertex) = self.vertices.get(child)
                {
                    pending.push((id, edges));
                    pending.push((child, vertex.edges.iter()));
                } else {
                    order.push(id);
                }
            }
        }
        order
    }

    fn protect_cycles(&mut self, order: &[usize]) {
        let mut seen = vec![false; self.vertices.len()];
        let mut component = Vec::new();
        let mut pending = Vec::new();
        for &root in order.iter().rev() {
            let Some(slot) = seen.get_mut(root) else {
                continue;
            };
            if *slot {
                continue;
            }
            *slot = true;
            pending.push(root);
            while let Some(id) = pending.pop() {
                component.push(id);
                if let Some(vertex) = self.vertices.get(id) {
                    for &parent in &vertex.incoming {
                        if let Some(slot) = seen.get_mut(parent)
                            && !*slot
                        {
                            *slot = true;
                            pending.push(parent);
                        }
                    }
                }
            }
            let recursive = component.len() > 1
                || self
                    .vertices
                    .get(root)
                    .is_some_and(|vertex| vertex.edges.contains(&root));
            if recursive {
                for &id in &component {
                    if let Some(vertex) = self.vertices.get_mut(id) {
                        vertex.protected = true;
                    }
                }
            }
            component.clear();
        }
    }

    fn rewrite_references(
        &self,
        schema: &mut Value,
        representatives: &[usize],
        at_root: bool,
        has_scoped: bool,
    ) {
        if !at_root && has_scoped && has_reference_scope(schema) {
            return;
        }
        if let Some(object) = schema.as_object_mut()
            && object.len() == 1
            && let Some(Value::String(reference)) = object.get_mut("$ref")
        {
            if let Some(&target) = self.references.get(reference.as_str())
                && let Some(&representative) = representatives.get(target)
                && let Some(definition) = self.shareable(representative)
                && let Some(canonical) = &definition.reference
                && canonical != reference
            {
                reference.clone_from(canonical);
            }
            return;
        }
        visit_subschemas_mut(schema, ReferenceSiblings::Visit, &mut |child| {
            self.rewrite_references(child, representatives, false, has_scoped);
        });
    }
}

#[derive(Clone, Copy)]
struct Source {
    id: usize,
    at_root: bool,
    scoped: bool,
}

impl Source {
    const fn document() -> Self {
        Self {
            id: DOCUMENT,
            at_root: true,
            scoped: false,
        }
    }
}

struct Target {
    id: usize,
    suffix: bool,
}

fn definition_target(
    reference: &str,
    names: &AHashMap<DefinitionsKeyword, AHashMap<&str, usize>>,
) -> Option<Target> {
    let DefinitionReferenceParts {
        keyword,
        name,
        suffix,
    } = parse_definition_reference_parts(reference)?;
    let id = *names.get(&keyword)?.get(name.as_ref())?;
    Some(Target {
        id,
        suffix: !suffix.is_empty(),
    })
}

fn pure_reference(schema: &Value) -> Option<&str> {
    let object = schema.as_object()?;
    (object.len() == 1).then_some(())?;
    object.get("$ref")?.as_str()
}

#[cfg(test)]
#[path = "tests/definition_graph.rs"]
mod tests;
