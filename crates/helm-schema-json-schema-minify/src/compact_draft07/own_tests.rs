//! Tests of a claimed value belong beside the claim.
//!
//! A clause `if X and q(v) then p: S` says nothing about a document without a value `v` at `p`.
//! It is therefore `if X then p: (if q then S)`. Claims about one value then share the condition
//! `X`, and a failure is still reported where `S` fails.

use helm_schema_json_schema_walk::DefinitionsKeyword;
use serde_json::{Map, Value, json};

use super::pure_def_ref_borrowed;

/// The most schema nodes one test is followed through.
const MAX_TEST_NODES: usize = 32;

/// Applies the rule to every root clause.
pub(super) fn move_beside_claims(schema: &mut Value) -> bool {
    let Some(root) = schema.as_object_mut() else {
        return false;
    };
    let Some(Value::Array(mut clauses)) = root.remove("allOf") else {
        return false;
    };
    let definitions = root
        .get(DefinitionsKeyword::Definitions.as_str())
        .and_then(Value::as_object);
    let mut changed = false;
    for clause in &mut clauses {
        if let Some(moved) = move_clause(clause, definitions) {
            *clause = moved;
            changed = true;
        }
    }
    root.insert("allOf".to_owned(), Value::Array(clauses));
    changed
}

fn move_clause(clause: &Value, definitions: Option<&Map<String, Value>>) -> Option<Value> {
    let object = clause.as_object().filter(|object| object.len() == 2)?;
    let (condition, then) = (object.get("if")?, object.get("then")?);
    let mut path = Vec::new();
    let claim = claimed_value(then, &mut path);
    if path.is_empty() {
        return None;
    }
    let mut shared = Vec::new();
    let mut own = Vec::new();
    split_tests(condition, &path, definitions, &mut shared, &mut own);
    if own.is_empty() {
        return None;
    }
    own.retain(|test| *test != Value::Bool(true));
    let mut moved = claim.clone();
    if !own.is_empty() {
        moved = json!({"if": conjunction(own), "then": moved});
    }
    for key in path.iter().rev() {
        moved = json!({"properties": {*key: moved}});
    }
    Some(if shared.is_empty() {
        moved
    } else {
        json!({"if": conjunction(shared), "then": moved})
    })
}

fn conjunction(mut arms: Vec<Value>) -> Value {
    if arms.len() == 1
        && let Some(only) = arms.pop()
    {
        return only;
    }
    json!({"allOf": arms})
}

/// The one value `then` constrains, with its path. A wrapper that also requires or closes
/// something is itself a claim and ends the path.
fn claimed_value<'a>(then: &'a Value, path: &mut Vec<&'a str>) -> &'a Value {
    let Some(object) = then.as_object() else {
        return then;
    };
    let only_wraps = object.iter().all(|(key, value)| match key.as_str() {
        "properties" => true,
        "additionalProperties" => super::is_true_schema(value),
        _ => false,
    });
    if only_wraps
        && let Some(properties) = object.get("properties").and_then(Value::as_object)
        && properties.len() == 1
        && let Some((key, child)) = properties.iter().next()
    {
        path.push(key);
        return claimed_value(child, path);
    }
    then
}

fn split_tests(
    condition: &Value,
    path: &[&str],
    definitions: Option<&Map<String, Value>>,
    shared: &mut Vec<Value>,
    own: &mut Vec<Value>,
) {
    if let Some(Value::Array(arms)) = condition
        .as_object()
        .filter(|object| object.len() == 1)
        .and_then(|object| object.get("allOf"))
    {
        for arm in arms {
            split_tests(arm, path, definitions, shared, own);
        }
        return;
    }
    let mut remaining = MAX_TEST_NODES;
    match test_of(condition, path, definitions, &mut remaining) {
        Some(test) => own.push(test),
        None => shared.push(condition.clone()),
    }
}

/// `test` as an assertion about the value at `path`, given that the value is there and every host
/// above it is an object. `None` when it reads anything else.
fn test_of(
    test: &Value,
    path: &[&str],
    definitions: Option<&Map<String, Value>>,
    remaining: &mut usize,
) -> Option<Value> {
    let Some((key, rest)) = path.split_first() else {
        return Some(test.clone());
    };
    *remaining = remaining.checked_sub(1)?;
    if let Some(name) = pure_def_ref_borrowed(test) {
        return test_of(
            definitions?.get(name.as_ref())?,
            path,
            definitions,
            remaining,
        );
    }
    let object = test.as_object()?;
    if object.len() == 1 {
        if let Some(inner) = object.get("not") {
            return Some(match test_of(inner, path, definitions, remaining)? {
                Value::Bool(value) => Value::Bool(!value),
                inner => json!({"not": inner}),
            });
        }
        for junction in ["allOf", "anyOf"] {
            if let Some(Value::Array(arms)) = object.get(junction) {
                let arms = arms
                    .iter()
                    .map(|arm| test_of(arm, path, definitions, remaining))
                    .collect::<Option<Vec<_>>>()?;
                return Some(json!({junction: arms}));
            }
        }
    }
    let mut child = Some(Value::Bool(true));
    for (keyword, value) in object {
        match keyword.as_str() {
            "properties" => {
                let properties = value.as_object()?;
                if properties.len() != 1 {
                    return None;
                }
                child = test_of(properties.get(*key)?, rest, definitions, remaining);
            }
            "required" if value.as_array()?.iter().all(|name| name == key) => {}
            "type" if value == "object" => {}
            "additionalProperties" if super::is_true_schema(value) => {}
            _ => return None,
        }
    }
    child
}
