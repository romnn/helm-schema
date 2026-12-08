use std::collections::BTreeMap;

use helm_schema_json_schema_walk::{
    DefinitionReferenceParts, DefinitionsKeyword, ReferenceSiblings, local_reference_fragment,
    parse_definition_reference_parts, visit_subschemas, visit_subschemas_mut,
};
use serde_json::Value;

use crate::{
    FastIntKeyMap, FastIntKeySet, FastStrMap, has_reference_scope,
    protected_reference_targets_with_scope, value_address,
};

/// Output-layout budget in JSON containers for a single inlined body at its use site.
/// A body that would exceed this budget keeps its reference and validation meaning.
/// See ADR 0072, decision 10, for the scope of local bounds.
const INLINE_DEPTH_BUDGET: usize = 64;

// The document root and the definitions map enclose each root definition body.
const DEFINITION_ENCLOSING_DEPTH: usize = 2;

/// Moves a definition body to its sole, sibling-free reference in the same resource.
#[cfg(test)]
pub(crate) fn inline_single_use_definitions(schema: &mut Value) {
    inline_single_use_definitions_with_scope(schema, true);
}

/// Moves a definition body to its sole, sibling-free reference in the same resource,
/// reusing a caller-verified non-root reference-scope flag.
#[tracing::instrument(skip_all, fields(depth_limited = tracing::field::Empty))]
pub(crate) fn inline_single_use_definitions_with_scope(schema: &mut Value, has_scoped: bool) {
    let Some(graph) = ReferenceGraph::new(schema, has_scoped) else {
        return;
    };
    let order = graph.finish_order();
    let recursive = graph.recursive_definitions(&order);
    let moves = graph.plan_moves(schema, &order, &recursive);
    let mut bodies = (0..graph.edges.len()).map(|_| None).collect::<Vec<_>>();
    for (keyword, names) in &graph.definitions {
        let Some(definitions) = schema
            .get_mut(keyword.as_str())
            .and_then(Value::as_object_mut)
        else {
            continue;
        };
        for (name, id) in names {
            if moves.contains(id)
                && let Some(body) = bodies.get_mut(*id)
            {
                *body = definitions.remove(name);
            }
        }
    }

    // Moving the single use preserves the use count of every referenced body.
    // Process dependencies first so the move collapses chains in one pass.
    for id in order {
        if let Some(mut body) = bodies.get_mut(id).and_then(Option::take) {
            inline_references(&mut body, &graph, &mut bodies);
            if let Some(slot) = bodies.get_mut(id) {
                *slot = Some(body);
            }
        }
    }
    inline_references(schema, &graph, &mut bodies);

    if let Some(object) = schema.as_object_mut() {
        for keyword in graph.definitions.keys() {
            if object
                .get(keyword.as_str())
                .and_then(Value::as_object)
                .is_some_and(serde_json::Map::is_empty)
            {
                object.remove(keyword.as_str());
            }
        }
    }
}

struct DefinitionPlan<'a> {
    body: &'a Value,
    height: Option<usize>,
    inline: bool,
}

fn planned_height<'schema>(
    mut value: &'schema Value,
    enclosing_depth: usize,
    reference_sites: &FastIntKeyMap<usize, usize>,
    plans: &mut [Option<DefinitionPlan<'schema>>],
) -> usize {
    while let Value::Object(members) = value
        && members.len() == 1
        && let Some(&id) = reference_sites.get(&value_address(value))
        && let Some(Some(plan)) = plans.get_mut(id)
        && let Some(height) = plan.height
        && enclosing_depth + height <= INLINE_DEPTH_BUDGET
    {
        plan.inline = true;
        if enclosing_depth >= DEFINITION_ENCLOSING_DEPTH {
            return height;
        }
        // Revisit a moved body's skipped children only when their use sites get shallower.
        value = plan.body;
    }
    let child_depth = enclosing_depth + 1;
    match value {
        Value::Object(members) => {
            let mut max_child = 0_usize;
            for child in members.values() {
                if child.is_object() || child.is_array() {
                    max_child =
                        max_child.max(planned_height(child, child_depth, reference_sites, plans));
                }
            }
            1 + max_child
        }
        Value::Array(items) => {
            let mut max_child = 0_usize;
            for child in items {
                if child.is_object() || child.is_array() {
                    max_child =
                        max_child.max(planned_height(child, child_depth, reference_sites, plans));
                }
            }
            1 + max_child
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => 0,
    }
}

fn inline_references(schema: &mut Value, graph: &ReferenceGraph, bodies: &mut [Option<Value>]) {
    if let Some(reference) = pure_reference(schema)
        && let Some(id) = graph.definition_id(reference)
        && let Some(body) = bodies.get_mut(id).and_then(Option::take)
    {
        *schema = body;
        return;
    }
    visit_subschemas_mut(schema, ReferenceSiblings::Visit, &mut |child| {
        inline_references(child, graph, bodies);
    });
}

fn pure_reference(schema: &Value) -> Option<&str> {
    let object = schema.as_object()?;
    if object.len() == 1 {
        object.get("$ref")?.as_str()
    } else {
        None
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Uses {
    #[default]
    None,
    Once,
    Pinned,
}

struct ReferenceGraph {
    definitions: BTreeMap<DefinitionsKeyword, FastStrMap<String, usize>>,
    reference_sites: FastIntKeyMap<usize, usize>,
    edges: Vec<Vec<usize>>,
    incoming: Vec<Vec<usize>>,
    uses: Vec<Uses>,
}

impl ReferenceGraph {
    const DOCUMENT: usize = 0;

    fn new(schema: &Value, has_scoped: bool) -> Option<Self> {
        let mut definitions = BTreeMap::<_, FastStrMap<_, _>>::new();
        let mut locations = FastIntKeyMap::default();
        for keyword in DefinitionsKeyword::ALL {
            let Some(bodies) = schema.get(keyword.as_str()).and_then(Value::as_object) else {
                continue;
            };
            let container = definitions.entry(keyword).or_default();
            container.reserve(bodies.len());
            locations.reserve(bodies.len());
            for (name, body) in bodies {
                let id = locations.len() + 1;
                locations.insert(value_address(body), id);
                container.insert(name.clone(), id);
            }
        }
        if definitions.is_empty()
            || protected_reference_targets_with_scope(schema, has_scoped).is_none()
        {
            return None;
        }

        let count = locations.len() + 1;
        let mut graph = Self {
            definitions,
            reference_sites: FastIntKeyMap::default(),
            edges: vec![Vec::new(); count],
            incoming: vec![Vec::new(); count],
            uses: vec![Uses::None; count],
        };
        graph.record_references(schema, Self::DOCUMENT, &locations, true, has_scoped)?;
        Some(graph)
    }

    fn plan_moves(
        &self,
        schema: &Value,
        order: &[usize],
        recursive: &FastIntKeySet<usize>,
    ) -> FastIntKeySet<usize> {
        let mut plans = (0..self.edges.len()).map(|_| None).collect::<Vec<_>>();
        for (keyword, names) in &self.definitions {
            for (name, &id) in names {
                if let Some(body) = schema.get(keyword.as_str()).and_then(|map| map.get(name))
                    && let Some(slot) = plans.get_mut(id)
                {
                    *slot = Some(DefinitionPlan {
                        body,
                        height: None,
                        inline: false,
                    });
                }
            }
        }

        // Plan dependencies first so a parent's height includes its child moves.
        for &id in order {
            if let Some(Some(DefinitionPlan { body, .. })) = plans.get(id) {
                let height = planned_height(
                    body,
                    DEFINITION_ENCLOSING_DEPTH,
                    &self.reference_sites,
                    &mut plans,
                );
                if self.uses.get(id) == Some(&Uses::Once)
                    && !recursive.contains(&id)
                    && let Some(Some(plan)) = plans.get_mut(id)
                {
                    plan.height = Some(height);
                }
            }
        }

        if let Some(root) = schema.as_object() {
            for (key, value) in root {
                if !self
                    .definitions
                    .keys()
                    .any(|keyword| keyword.as_str() == key)
                {
                    planned_height(value, 1, &self.reference_sites, &mut plans);
                }
            }
        }
        let mut moves = FastIntKeySet::default();
        let mut depth_limited = 0;
        for (id, plan) in plans.into_iter().enumerate() {
            if let Some(plan) = plan {
                if plan.inline {
                    moves.insert(id);
                } else if plan.height.is_some() {
                    depth_limited += 1;
                }
            }
        }
        tracing::Span::current().record("depth_limited", depth_limited);
        moves
    }

    fn definition_id(&self, reference: &str) -> Option<usize> {
        let DefinitionReferenceParts {
            keyword,
            name,
            suffix,
        } = parse_definition_reference_parts(reference)?;
        if !suffix.is_empty() {
            return None;
        }
        self.definitions.get(&keyword)?.get(name.as_ref()).copied()
    }

    fn record_references(
        &mut self,
        schema: &Value,
        source: usize,
        locations: &FastIntKeyMap<usize, usize>,
        root: bool,
        has_scoped: bool,
    ) -> Option<()> {
        let Some(object) = schema.as_object() else {
            return Some(());
        };
        if !root
            && object.len() == 1
            && let Some((key, value)) = object.iter().next()
            && key == "$ref"
        {
            if let Some(reference) = value.as_str() {
                self.record_one_reference(schema, reference, source, true)?;
            }
            return Some(());
        }
        if (!root && has_scoped && has_reference_scope(schema))
            || ((root || has_scoped)
                && (object.contains_key("$dynamicRef") || object.contains_key("$recursiveRef")))
        {
            return None;
        }
        if let Some(reference) = object.get("$ref").and_then(Value::as_str) {
            self.record_one_reference(schema, reference, source, object.len() == 1)?;
        }
        let mut complete = Some(());
        visit_subschemas(schema, ReferenceSiblings::Visit, &mut |child| {
            let source = if root {
                locations
                    .get(&value_address(child))
                    .copied()
                    .unwrap_or(source)
            } else {
                source
            };
            complete = complete
                .and_then(|()| self.record_references(child, source, locations, false, has_scoped));
        });
        complete
    }

    fn record_one_reference(
        &mut self,
        schema: &Value,
        reference: &str,
        source: usize,
        is_pure_ref: bool,
    ) -> Option<()> {
        let target = if let Some(DefinitionReferenceParts {
            keyword,
            name,
            suffix,
        }) = parse_definition_reference_parts(reference)
        {
            let id = *self.definitions.get(&keyword)?.get(name.as_ref())?;
            let uses = self.uses.get_mut(id)?;
            *uses = if *uses == Uses::None && suffix.is_empty() && is_pure_ref {
                self.reference_sites.insert(value_address(schema), id);
                Uses::Once
            } else {
                Uses::Pinned
            };
            id
        } else {
            let fragment = local_reference_fragment(reference)?;
            if !fragment.is_empty() && !fragment.starts_with('/') {
                return None;
            }
            // A pointer outside definitions can return to any definition
            // reached through the document's own schema positions.
            Self::DOCUMENT
        };
        self.edges.get_mut(source)?.push(target);
        self.incoming.get_mut(target)?.push(source);
        Some(())
    }

    /// Depth-first postorder on the reference graph.
    fn finish_order(&self) -> Vec<usize> {
        let mut seen = vec![false; self.edges.len()];
        let mut order = Vec::with_capacity(self.edges.len());
        let mut stack = Vec::new();
        for (root, children) in self.edges.iter().enumerate() {
            let Some(slot) = seen.get_mut(root) else {
                continue;
            };
            if *slot {
                continue;
            }
            *slot = true;
            stack.push((root, children.iter()));
            while let Some((node, mut children)) = stack.pop() {
                if let Some(&child) = children.find(|&&child| {
                    seen.get_mut(child)
                        .is_some_and(|slot| !std::mem::replace(slot, true))
                }) && let Some(edges) = self.edges.get(child)
                {
                    stack.push((node, children));
                    stack.push((child, edges.iter()));
                } else {
                    order.push(node);
                }
            }
        }
        order
    }

    /// Collect strongly connected components via the reverse graph in reverse postorder.
    fn recursive_definitions(&self, order: &[usize]) -> FastIntKeySet<usize> {
        let mut seen = vec![false; self.edges.len()];
        let mut recursive = FastIntKeySet::default();
        let mut stack = Vec::new();
        let mut component = Vec::new();
        for &root in order.iter().rev() {
            let Some(slot) = seen.get_mut(root) else {
                continue;
            };
            if *slot {
                continue;
            }
            *slot = true;
            stack.push(root);
            while let Some(node) = stack.pop() {
                component.push(node);
                for &parent in self.incoming.get(node).into_iter().flatten() {
                    if let Some(slot) = seen.get_mut(parent)
                        && !*slot
                    {
                        *slot = true;
                        stack.push(parent);
                    }
                }
            }
            if component.len() > 1
                || self
                    .edges
                    .get(root)
                    .is_some_and(|edges| edges.contains(&root))
            {
                recursive.extend(component.iter().copied());
            }
            component.clear();
        }
        recursive
    }
}
