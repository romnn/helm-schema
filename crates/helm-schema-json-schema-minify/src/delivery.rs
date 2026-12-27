//! Place repeated Draft 7 assertions at one use, so even that use needs no reference.

use std::collections::{BTreeMap, VecDeque};

use ahash::AHashMap;
use helm_schema_json_schema_walk::{
    DefinitionsKeyword, compact_json_byte_len, parse_definition_reference_parts,
};
use serde_json::{Map, Value, json};

use crate::{
    DefinitionNames, HELM_MAX_CHART_FILE_BYTES, ShortenedSchema, base62, draft7, minimize_schema,
    naming,
};

/// Chooses a compact document for automatic output, including its final newline.
#[must_use]
pub fn compact_for_helm(schema: &Value) -> ShortenedSchema {
    compact(schema, HELM_MAX_CHART_FILE_BYTES - 1)
}

/// Chooses the compact copy for the Helm wrapper, which writes no newline.
#[must_use]
pub fn compact_for_wrapper(schema: &Value) -> ShortenedSchema {
    compact(schema, HELM_MAX_CHART_FILE_BYTES)
}

fn reversible(schema: &Value, limit: usize) -> ShortenedSchema {
    if compact_json_byte_len(schema) <= limit {
        return ShortenedSchema::unchanged(schema);
    }
    naming::shorten_to_limit(schema, limit)
}

fn compact(schema: &Value, limit: usize) -> ShortenedSchema {
    let complete = reversible(schema, limit);
    if compact_json_byte_len(&complete.schema) <= limit {
        return complete;
    }
    let mut reduced = schema.clone();
    let removed = draft7::strip_schema_descriptions(&mut reduced);
    if removed {
        let mut copy = reversible(&reduced, limit);
        if compact_json_byte_len(&copy.schema) > limit {
            // Different descriptions can have hidden identical rules from the first pass.
            let minimized =
                minimize_schema(reduced.clone(), &BTreeMap::new(), DefinitionNames::Source);
            copy = reversible(&minimized, limit);
        }
        if compact_json_byte_len(&copy.schema) <= limit {
            copy.omitted_descriptions = true;
            return copy;
        }
    }
    if naming::can_carry_plain_names(&reduced)
        && let Some(mut shared) = share(reduced)
        && compact_json_byte_len(&shared.schema) <= limit
    {
        shared.omitted_descriptions = removed;
        return shared;
    }
    complete
}

// Each slot is a boolean schema until the corresponding edge is filled.
// Literal objects, including those inside const and enum, stay in the key.
#[derive(Default)]
struct Graph {
    bodies: Map<String, Value>,
    targets: BTreeMap<String, usize>,
    nodes: AHashMap<(Value, Vec<usize>), usize>,
}

impl Graph {
    fn intern(&mut self, mut value: Value, depth: usize) -> Option<usize> {
        if depth > 512 {
            return None;
        }
        if let Some(reference) = value.get("$ref") {
            if !crate::is_pure_ref_object(&value) {
                return None;
            }
            let parsed = parse_definition_reference_parts(reference.as_str()?)?;
            if parsed.keyword != DefinitionsKeyword::Definitions || !parsed.suffix.is_empty() {
                return None;
            }
            let key = parsed.name.as_ref();
            if let Some(&id) = self.targets.get(key) {
                return Some(id);
            }
            let body = self.bodies.get_mut(key)?;
            if !body.is_null() {
                let body = body.take();
                let id = self.intern(body, depth + 1)?;
                self.targets.insert(key.to_owned(), id);
                return Some(id);
            }
            // A back edge keeps its pointer until every alias has a target.
        }
        let mut edges = Vec::new();
        draft7::children(&mut value, |child, _, _| {
            edges.push(self.intern(child.take(), depth + 1)?);
            *child = Value::Bool(false);
            Some(())
        })?;
        let next = self.nodes.len();
        Some(*self.nodes.entry((value, edges)).or_insert(next))
    }
}

struct Node {
    body: Value,
    edges: Vec<usize>,
    uses: usize,
    depth: usize,
    name: Option<String>,
    placed: bool,
}

fn share(mut root: Value) -> Option<ShortenedSchema> {
    let bodies = match root.as_object_mut()?.remove("definitions") {
        Some(Value::Object(bodies)) => bodies,
        None => Map::new(),
        _ => return None,
    };
    let mut graph = Graph {
        bodies,
        ..Graph::default()
    };
    let root = graph.intern(root, 0)?;
    let mut ordered: Vec<_> = graph.nodes.into_iter().collect();
    ordered.sort_unstable_by_key(|(_, id)| *id);
    let mut nodes: Vec<_> = ordered
        .into_iter()
        .map(|((body, edges), _)| Node {
            body,
            edges,
            uses: 0,
            depth: usize::MAX,
            name: None,
            placed: false,
        })
        .collect();
    nodes.get_mut(root)?.depth = 0;
    for i in (0..nodes.len()).rev() {
        let (children, parents) = nodes.split_at_mut(i);
        let parent = parents.first()?;
        for &edge in &parent.edges {
            let child = children.get_mut(edge)?;
            child.uses += 1;
            child.depth = child.depth.min(parent.depth + 1);
        }
    }
    let mut next = 0;
    for i in 0..nodes.len() {
        let Some(reference) = nodes.get(i)?.body.get("$ref") else {
            continue;
        };
        let parsed = parse_definition_reference_parts(reference.as_str()?)?;
        let id = *graph.targets.get(parsed.name.as_ref())?;
        let target = nodes.get_mut(id)?;
        if crate::is_pure_ref_object(&target.body) {
            return None;
        }
        let name = target.name.get_or_insert_with(|| {
            let name = format!("r-{next}");
            next += 1;
            name
        });
        let reference = json!({"$ref": format!("#{name}")});
        nodes.get_mut(i)?.body = reference;
    }
    name_repeated_nodes(&mut nodes)?;
    let mut readable_names = BTreeMap::new();
    for (label, id) in graph.targets {
        if let Some(name) = &nodes.get(id)?.name {
            readable_names.entry(name.clone()).or_insert(label);
        }
    }
    let mut pending = VecDeque::new();
    let mut schema = emit(&mut nodes, root, 0, &mut pending)?;
    let mut definitions = Map::new();
    while let Some((id, name)) = pending.pop_front() {
        nodes.get_mut(id)?.placed = false;
        let body = emit(&mut nodes, id, 0, &mut pending)?;
        definitions.insert(name, body);
    }
    if !definitions.is_empty() {
        schema
            .as_object_mut()?
            .insert("definitions".into(), Value::Object(definitions));
    }
    draft7::check_shared_references(&mut schema)?;
    Some(ShortenedSchema {
        schema,
        readable_names,
        shortened: true,
        shared: true,
        omitted_descriptions: false,
    })
}

fn name_repeated_nodes(nodes: &mut [Node]) -> Option<()> {
    // A three-letter reference costs 15 bytes and its identifier adds 13.
    let mut costs: Vec<usize> = Vec::new();
    let mut shared = Vec::new();
    for (i, node) in nodes.iter().enumerate() {
        let mut cost = compact_json_byte_len(&node.body) - 5 * node.edges.len();
        for &child in &node.edges {
            cost += *costs.get(child)?;
        }
        if node.name.is_some() {
            cost = 15;
        } else if !crate::is_pure_ref_object(&node.body)
            && node.uses.saturating_sub(1) * cost.saturating_sub(15) > 13
        {
            shared.push(i);
            cost = 15;
        }
        costs.push(cost);
    }
    shared.sort_by_key(|&id| std::cmp::Reverse(nodes.get(id).map(|n| n.uses)));
    let names = (1..)
        .map(base62)
        .filter(|s| s.starts_with(|c: char| c.is_ascii_alphabetic()));
    for (id, name) in shared.into_iter().zip(names) {
        nodes.get_mut(id)?.name = Some(name);
    }
    Some(())
}

fn emit(
    nodes: &mut [Node],
    id: usize,
    depth: usize,
    pending: &mut VecDeque<(usize, String)>,
) -> Option<Value> {
    let (children, later) = nodes.split_at_mut(id);
    let node = later.first_mut()?;
    if let Some(name) = &node.name
        && (node.placed || depth > node.depth)
    {
        return Some(json!({"$ref": format!("#{name}")}));
    }
    // A schema edge can cost two JSON levels. Restart long paths in definitions
    // before readers hit their 128-level recursion limit.
    if depth == 48 && node.body.is_object() && !crate::is_pure_ref_object(&node.body) {
        let name = node.name.get_or_insert_with(|| format!("d-{id}"));
        node.placed = true;
        pending.push_back((id, name.clone()));
        return Some(json!({"$ref": format!("#{name}")}));
    }
    node.placed = true;
    let mut body = node.body.clone();
    let mut edges = node.edges.iter();
    draft7::children(&mut body, |child, _, _| {
        *child = emit(children, *edges.next()?, depth + 1, pending)?;
        Some(())
    })?;
    if let Value::Object(object) = &mut body {
        combine(object);
        if let Some(name) = &node.name {
            object.insert("$id".into(), Value::String(format!("#{name}")));
        }
    }
    Some(body)
}

fn combine(object: &mut Map<String, Value>) {
    // The parent has no siblings. Move a group only if none of its
    // keywords can interact with an earlier group.
    if object.len() != 1 || !object.contains_key("allOf") {
        return;
    }
    let Some(Value::Array(mut arms)) = object.remove("allOf") else {
        return;
    };
    arms.retain_mut(|arm| {
        let Some(child) = arm.as_object_mut() else {
            return true;
        };
        let independent = child
            .keys()
            .all(|k| matches!(k.as_str(), "properties" | "not" | "anyOf"))
            || (child.len() == 2 && child.contains_key("if") && child.contains_key("then"));
        if independent && child.keys().all(|key| !object.contains_key(key)) {
            object.append(child);
            false
        } else {
            true
        }
    });
    if !arms.is_empty() {
        object.insert("allOf".into(), Value::Array(arms));
    }
}
