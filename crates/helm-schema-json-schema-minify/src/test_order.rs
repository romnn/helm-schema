//! The cheaper test first.
//!
//! Helm's validator remembers nothing: it evaluates a shared definition again at every use. It
//! stops at the first member of an `anyOf` that holds and, below an `if` or a `not`, at the first
//! member of an `allOf` that fails. So every `allOf` and `anyOf` starts with its cheapest member,
//! and most walks end before they reach the shared parts.
//!
//! This is spelling only: the order of the members has no meaning.

use std::collections::BTreeMap;

use helm_schema_json_schema_walk::{
    DefinitionReferenceParts, GENERATED_DEFINITIONS, ReferenceSiblings,
    parse_definition_reference_parts, visit_subschemas, visit_subschemas_mut,
};
use serde_json::{Map, Value};

use crate::{protected_reference_targets_with_scope, value_address};

#[cfg(test)]
#[path = "tests/test_order.rs"]
mod tests;

/// Costs beyond this are all the same. A schema that reaches itself has no finite cost.
const COST_LIMIT: usize = 1_000_000;

/// Sorts the members of every `allOf` and `anyOf` by cost, and leaves equal ones as they are.
///
/// Nothing moves in a document with a reference into a definition, which may count members.
#[tracing::instrument(skip_all)]
pub(crate) fn put_cheap_tests_first_with_scope(schema: &mut Value, has_scoped: bool) {
    if has_scoped || !references_name_definitions(schema) {
        return;
    }
    Costs::of(schema).sort_members(schema);
}

/// Whether every reference names a whole definition or the document.
fn references_name_definitions(schema: &Value) -> bool {
    let document = value_address(schema);
    let container = schema
        .get(GENERATED_DEFINITIONS.as_str())
        .map(value_address);
    protected_reference_targets_with_scope(schema, false).is_some_and(|protected| {
        protected
            .iter()
            .all(|address| *address == document || Some(*address) == container)
    })
}

/// The name of the definition `reference` points to.
fn definition_name(reference: &Value) -> Option<String> {
    let DefinitionReferenceParts {
        keyword: _,
        name,
        suffix: _,
    } = parse_definition_reference_parts(reference.as_str()?)?;
    Some(name.into_owned())
}

/// The objects a walk through each definition may visit, shared ones counted at every use.
struct Costs(BTreeMap<String, usize>);

impl Costs {
    /// Prices each definition after the ones it refers to. Chains of definitions are long, so the
    /// walk keeps its own stack.
    fn of(schema: &Value) -> Self {
        let empty = Map::new();
        let definitions = schema
            .get(GENERATED_DEFINITIONS.as_str())
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let mut costs = Self(BTreeMap::new());
        let mut pending = definitions
            .keys()
            .map(|name| (name.clone(), false))
            .collect::<Vec<_>>();
        while let Some((name, referred_priced)) = pending.pop() {
            let Some(body) = definitions.get(&name) else {
                continue;
            };
            if referred_priced {
                let cost = costs.cost(body);
                costs.0.insert(name, cost);
            } else if !costs.0.contains_key(&name) {
                // Whoever reaches this definition again before it is priced is in a cycle.
                costs.0.insert(name.clone(), COST_LIMIT);
                pending.push((name, true));
                let mut schemas = vec![body];
                while let Some(schema) = schemas.pop() {
                    if let Some(name) = schema.get("$ref").and_then(definition_name) {
                        pending.push((name, false));
                    }
                    visit_subschemas(schema, ReferenceSiblings::Skip, &mut |child| {
                        schemas.push(child);
                    });
                }
            }
        }
        costs
    }

    /// The objects a walk through `schema` may visit.
    fn cost(&self, schema: &Value) -> usize {
        let mut cost = 1_usize;
        if let Some(reference) = schema.get("$ref") {
            let referred = definition_name(reference).and_then(|name| self.0.get(&name).copied());
            cost = cost.saturating_add(referred.unwrap_or(COST_LIMIT));
        } else {
            visit_subschemas(schema, ReferenceSiblings::Skip, &mut |child| {
                cost = cost.saturating_add(self.cost(child));
            });
        }
        cost.min(COST_LIMIT)
    }

    fn sort_members(&self, schema: &mut Value) {
        visit_subschemas_mut(schema, ReferenceSiblings::Skip, &mut |child| {
            self.sort_members(child);
        });
        for junction in ["allOf", "anyOf"] {
            if let Some(Value::Array(members)) = schema.get_mut(junction) {
                members.sort_by_cached_key(|member| self.cost(member));
            }
        }
    }
}
