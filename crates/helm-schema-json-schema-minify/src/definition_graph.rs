//! Canonical sharing of existing private definitions.

mod claims;
mod equivalence;
mod predicates;

use std::collections::BTreeMap;

use ahash::{AHashMap, RandomState};
use helm_schema_json_schema_walk::{
    DefinitionReferenceParts, DefinitionsKeyword, ReferenceSiblings, local_reference_fragment,
    map_is_always_sorted, parse_definition_reference_parts, visit_subschemas, visit_subschemas_mut,
};
use serde_json::Value;

use self::claims::Position;
use crate::{
    DefinitionOrigin, ExactValueBucket, has_reference_scope, normalize_logical_schema_at_scoped,
    protected_reference_targets_with_scope, value_address,
};

const DOCUMENT: usize = 0;

/// Compacts private draft-07 decisions and shares exact bodies after canonicalizing references.
#[cfg(test)]
pub(crate) fn compact(schema: &mut Value, anonymous: &BTreeMap<String, Vec<DefinitionOrigin>>) {
    compact_with_canonical_junctions_with_mode(schema, anonymous, false, false, true);
}

pub(crate) fn compact_with_scope(
    schema: &mut Value,
    anonymous: &BTreeMap<String, Vec<DefinitionOrigin>>,
    has_scoped: bool,
) {
    compact_with_canonical_junctions_with_mode(schema, anonymous, false, false, has_scoped);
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
        can_share.then(|| equivalence::Equivalence::of_schema(schema, graph.vertices.len()));
    let order = graph.finish_order();
    graph.protect_cycles(&order);
    tracing::Span::current().record("definitions", graph.vertices.len() - 1);

    let hasher = RandomState::new();
    let mut interned = AHashMap::<(DefinitionsKeyword, u64), ExactValueBucket<usize>>::new();
    let mut representatives = (0..graph.vertices.len()).collect::<Vec<_>>();
    let mut removed = Vec::new();
    let mut extracted = ExtractedBodies::take(schema, &graph);
    let bodies = &mut extracted.bodies;
    for id in order {
        let Some(definition) = graph.shareable(id) else {
            if let Some(meanings) = &mut meanings
                && let Some(definition) = graph.definition(id)
                && let (Some(reference), Some(body)) = (
                    &definition.reference,
                    bodies.get(id).and_then(Option::as_ref),
                )
            {
                meanings.define(&mut body.clone(), reference);
            }
            continue;
        };
        let Some(mut body) = bodies.get_mut(id).and_then(Option::take) else {
            continue;
        };
        if boolean_decisions {
            compact_boolean_decision(&mut body);
        }
        if !removed.is_empty() && graph.needs_body_rewrite(id, &representatives) {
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
            intern_equivalent_body(
                id,
                definition.container,
                &body,
                bodies,
                &hasher,
                &mut interned,
            )
        });
        if let Some(canonical) = equivalent.and_then(|id| representatives.get(id).copied())
            && let Some(representative) = representatives.get_mut(id)
        {
            *representative = canonical;
            removed.push(id);
        } else if let Some(slot) = bodies.get_mut(id) {
            *slot = Some(body);
        }
    }
    tracing::Span::current().record("removed", removed.len());
    extracted.finish(
        schema,
        &graph,
        meanings.as_mut(),
        &representatives,
        !removed.is_empty(),
        has_scoped,
    );
}

struct ExtractedBodies {
    bodies: Vec<Option<Value>>,
    had_defs: bool,
    had_dollar_defs: bool,
}

impl ExtractedBodies {
    fn take(schema: &mut Value, graph: &DefinitionGraph) -> Self {
        let (bodies, had_defs, had_dollar_defs) = extract_definition_bodies(schema, graph);
        Self {
            bodies,
            had_defs,
            had_dollar_defs,
        }
    }

    fn finish(
        mut self,
        schema: &mut Value,
        graph: &DefinitionGraph,
        meanings: Option<&mut equivalence::Equivalence>,
        representatives: &[usize],
        any_removed: bool,
        has_scoped: bool,
    ) {
        if self.had_dollar_defs {
            restore_container_bodies(schema, graph, &mut self.bodies, DefinitionsKeyword::Defs);
        }
        if let Some(meanings) = meanings {
            visit_subschemas_mut(schema, ReferenceSiblings::Skip, &mut |child| {
                meanings.reduce(child, Position::Claim, false);
            });
        }
        if self.had_defs {
            restore_container_bodies(
                schema,
                graph,
                &mut self.bodies,
                DefinitionsKeyword::Definitions,
            );
        }
        if any_removed {
            graph.rewrite_references(schema, representatives, true, has_scoped);
        }
    }
}

fn intern_equivalent_body(
    id: usize,
    container: DefinitionsKeyword,
    body: &Value,
    bodies: &[Option<Value>],
    hasher: &RandomState,
    interned: &mut AHashMap<(DefinitionsKeyword, u64), ExactValueBucket<usize>>,
) -> Option<usize> {
    let fingerprint = hasher.hash_one(body);
    match interned.entry((container, fingerprint)) {
        std::collections::hash_map::Entry::Occupied(mut entry) => {
            let found =
                entry.get().as_slice().iter().copied().find(|&candidate| {
                    bodies.get(candidate).and_then(Option::as_ref) == Some(body)
                });
            if found.is_none() {
                entry.get_mut().push(id);
            }
            found
        }
        std::collections::hash_map::Entry::Vacant(entry) => {
            entry.insert(ExactValueBucket::One(id));
            None
        }
    }
}

fn extract_definition_bodies(
    schema: &mut Value,
    graph: &DefinitionGraph,
) -> (Vec<Option<Value>>, bool, bool) {
    let mut bodies: Vec<Option<Value>> = vec![None; graph.vertices.len()];
    let Some(root) = schema.as_object_mut() else {
        return (bodies, false, false);
    };
    let take_map = |root: &mut serde_json::Map<String, Value>, key: &str| {
        root.remove(key).and_then(|value| match value {
            Value::Object(map) => Some(map),
            other => {
                root.insert(key.to_owned(), other);
                None
            }
        })
    };
    let mut defs_map = take_map(root, "definitions");
    let mut dollar_defs_map = take_map(root, "$defs");
    let had_defs = defs_map.is_some();
    let had_dollar_defs = dollar_defs_map.is_some();
    let sorted = map_is_always_sorted();
    let mut defs_iter = defs_map.take().map(IntoIterator::into_iter);
    let mut dollar_iter = dollar_defs_map.take().map(IntoIterator::into_iter);
    if sorted {
        for (id, vertex) in graph.vertices.iter().enumerate() {
            let Some(definition) = &vertex.definition else {
                continue;
            };
            let iter = match definition.container {
                DefinitionsKeyword::Definitions => defs_iter.as_mut(),
                DefinitionsKeyword::Defs => dollar_iter.as_mut(),
            };
            if let Some((_, body)) = iter.and_then(Iterator::next)
                && let Some(slot) = bodies.get_mut(id)
            {
                *slot = Some(body);
            }
        }
    } else {
        let mut defs_by_name: AHashMap<String, Value> = defs_iter.into_iter().flatten().collect();
        let mut dollar_by_name: AHashMap<String, Value> =
            dollar_iter.into_iter().flatten().collect();
        for (id, vertex) in graph.vertices.iter().enumerate() {
            let Some(definition) = &vertex.definition else {
                continue;
            };
            let map = match definition.container {
                DefinitionsKeyword::Definitions => &mut defs_by_name,
                DefinitionsKeyword::Defs => &mut dollar_by_name,
            };
            if let Some(body) = map.remove(&definition.name)
                && let Some(slot) = bodies.get_mut(id)
            {
                *slot = Some(body);
            }
        }
    }
    (bodies, had_defs, had_dollar_defs)
}

fn restore_container_bodies(
    schema: &mut Value,
    graph: &DefinitionGraph,
    bodies: &mut [Option<Value>],
    container: DefinitionsKeyword,
) {
    let mut map = serde_json::Map::new();
    for (id, vertex) in graph.vertices.iter().enumerate() {
        let Some(definition) = &vertex.definition else {
            continue;
        };
        if definition.container == container
            && let Some(body) = bodies.get_mut(id).and_then(Option::take)
        {
            map.insert(definition.name.clone(), body);
        }
    }
    if let Some(root) = schema.as_object_mut() {
        root.insert(container.as_str().to_owned(), Value::Object(map));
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
    has_alias_spelling: bool,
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
            Some(protected_reference_targets_with_scope(schema, has_scoped)?)
        };
        let mut graph = Self {
            vertices: vec![Vertex::default()],
            references: AHashMap::new(),
            has_alias_spelling: false,
        };
        let mut names = AHashMap::<DefinitionsKeyword, AHashMap<&str, usize>>::new();
        let mut locations = AHashMap::new();
        let sorted_maps = map_is_always_sorted();
        for container in DefinitionsKeyword::ALL {
            let Some(definitions) = schema.get(container.as_str()).and_then(Value::as_object)
            else {
                continue;
            };
            let other_container = match container {
                DefinitionsKeyword::Definitions => DefinitionsKeyword::Defs,
                DefinitionsKeyword::Defs => DefinitionsKeyword::Definitions,
            };
            let other_definitions = schema
                .get(other_container.as_str())
                .and_then(Value::as_object);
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
                let ambiguous = other_definitions.is_some_and(|map| map.contains_key(name));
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

    fn needs_body_rewrite(&self, id: usize, representatives: &[usize]) -> bool {
        self.has_alias_spelling
            || self.vertices.get(id).is_some_and(|vertex| {
                vertex
                    .edges
                    .iter()
                    .any(|&child| representatives.get(child) != Some(&child))
            })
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
        let (is_pure_ref, pure_ref_str) = if let Some(object) = schema.as_object()
            && object.len() == 1
            && let Some((key, val)) = object.iter().next()
            && key == "$ref"
        {
            (true, val.as_str())
        } else {
            (false, None)
        };
        if is_pure_ref
            && !scoped
            && let Some(reference) = pure_ref_str
            && let Some(&target) = self.references.get(reference)
        {
            self.vertices.get_mut(id)?.edges.push(target);
            self.vertices.get_mut(target)?.incoming.push(id);
            return Some(());
        }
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
            if (at_root || has_scoped)
                && (schema.get("$dynamicRef").is_some() || schema.get("$recursiveRef").is_some())
            {
                return None;
            }
            scoped
        };
        let reference = if is_pure_ref {
            pure_ref_str
        } else {
            schema.get("$ref").and_then(Value::as_str)
        };
        if let Some(reference) = reference {
            self.record_reference(reference, id, scoped, is_pure_ref, names)?;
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

    fn record_reference(
        &mut self,
        reference: &str,
        id: usize,
        scoped: bool,
        is_pure_ref: bool,
        names: &AHashMap<DefinitionsKeyword, AHashMap<&str, usize>>,
    ) -> Option<()> {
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
                match definition.reference.as_deref() {
                    Some(old) if old != reference => {
                        self.has_alias_spelling = true;
                        if reference < old {
                            definition.reference = Some(reference.to_string());
                        }
                    }
                    None => {
                        definition.reference = Some(reference.to_string());
                    }
                    Some(_) => {}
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
        Some(())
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
        if let Value::Object(object) = schema
            && object.len() == 1
            && let Some((key, Value::String(reference))) = object.iter_mut().next()
            && key == "$ref"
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
    if object.len() != 1 {
        return None;
    }
    let (key, value) = object.iter().next()?;
    (key == "$ref").then(|| value.as_str())?
}

#[cfg(test)]
#[path = "tests/definition_graph.rs"]
mod tests;
