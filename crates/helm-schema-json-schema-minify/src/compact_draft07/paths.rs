//! Exact reductions of property tests in a single Draft-07 resource.

use std::collections::BTreeSet;

use ahash::{AHashMap, AHashSet};
use helm_schema_json_schema_walk::{ReferenceSiblings, visit_subschemas, visit_subschemas_mut};
use serde_json::{Map, Value};

use super::{
    MAX_JSON_DEPTH, is_true_schema, pure_def_ref_borrowed, simplify_not_shallow,
    value_height_exceeds,
};
use crate::{assertion_keywords, has_reference_scope};

#[cfg(test)]
pub(super) fn compact(schema: &mut Value, pinned: &BTreeSet<String>) {
    if !has_scoped_child(schema) {
        compact_unscoped(schema, pinned);
    }
}

pub(super) fn compact_unscoped(schema: &mut Value, pinned: &BTreeSet<String>) {
    let Some(root) = schema.as_object_mut() else {
        return;
    };
    if root.contains_key("$ref") {
        return;
    }
    simplify_overlays(root);
    let Some(Value::Object(mut definitions)) = root.remove("definitions") else {
        return;
    };
    let annotated = annotated_definitions(&definitions);
    for (name, body) in &mut definitions {
        if !pinned.contains(name) {
            compact_paths(body, &annotated, 2);
        }
    }
    visit_subschemas_mut(schema, ReferenceSiblings::Skip, &mut |child| {
        compact_paths(child, &annotated, 2);
    });
    if let Some(root) = schema.as_object_mut() {
        root.insert("definitions".into(), Value::Object(definitions));
    }
}

pub(super) fn has_scoped_child(schema: &Value) -> bool {
    let mut scoped = false;
    visit_subschemas(schema, ReferenceSiblings::Visit, &mut |child| {
        if !scoped {
            scoped = has_reference_scope(child) || has_scoped_child(child);
        }
    });
    scoped
}

fn simplify_overlays(object: &mut Map<String, Value>) {
    if object.len() < 2 {
        return;
    }
    let mut has_base = false;
    let mut has_overlay = false;
    for key in object.keys() {
        match key.as_str() {
            "properties" | "description" | "type" | "enum" | "const" | "pattern" => {
                has_base = true;
            }
            "allOf" | "anyOf" | "oneOf" | "if" | "then" | "else" | "not" => {
                has_overlay = true;
            }
            _ => {}
        }
        if has_base && has_overlay {
            break;
        }
    }
    if !has_base || !has_overlay {
        return;
    }
    for keyword in ["allOf", "anyOf", "oneOf", "if", "then", "else", "not"] {
        if let Some(mut overlay) = object.remove(keyword) {
            if let Some(arms) = overlay.as_array_mut() {
                for arm in arms {
                    simplify_with_base(arm, object);
                }
            } else {
                simplify_with_base(&mut overlay, object);
            }
            object.insert(keyword.into(), overlay);
        }
    }
}

/// Within an applicator, surviving instances must satisfy every unconditional
/// assertion at this position. The base also supplies its property descriptions.
fn simplify_with_base(schema: &mut Value, base: &Map<String, Value>) {
    let Some(object) = schema.as_object_mut() else {
        return;
    };
    if object.len() == 1 && object.contains_key("$ref") && object == base {
        object.clear();
        return;
    }
    if object.contains_key("$ref") || base.contains_key("$ref") {
        return;
    }
    for keyword in ["type", "description", "enum", "const", "pattern"] {
        if let Some(always) = base.get(keyword)
            && object.get(keyword) == Some(always)
        {
            object.remove(keyword);
        }
    }
    if let Some(known) = base.get("properties").and_then(Value::as_object)
        && let Some(properties) = object.get_mut("properties").and_then(Value::as_object_mut)
    {
        for (key, child) in properties {
            if let Some(unconditional) = known.get(key).and_then(Value::as_object) {
                simplify_with_base(child, unconditional);
            }
        }
    }
    for keyword in ["allOf", "anyOf", "oneOf"] {
        if let Some(Value::Array(arms)) = object.get_mut(keyword) {
            for arm in arms {
                simplify_with_base(arm, base);
            }
        }
    }
    for keyword in ["if", "then", "else", "not"] {
        if let Some(arm) = object.get_mut(keyword) {
            simplify_with_base(arm, base);
        }
    }
    if object.len() == 1
        && object
            .get("properties")
            .and_then(Value::as_object)
            .is_some_and(|properties| properties.values().all(is_true_schema))
    {
        object.clear();
    }
}

/// An annotation collected through a reference must not move underneath a negation.
pub(super) fn annotated_definitions(definitions: &Map<String, Value>) -> AHashSet<String> {
    fn inspect<'a>(
        node: &'a Value,
        def_names: &AHashSet<&'a str>,
        targets: &mut AHashSet<&'a str>,
    ) -> bool {
        let Some(object) = node.as_object() else {
            return false;
        };
        if object.len() == 1
            && let Some((key, _)) = object.iter().next()
            && key == "$ref"
        {
            if let Some(name) = pure_def_ref_borrowed(node) {
                if let Some(&canonical) = def_names.get(name.as_ref()) {
                    targets.insert(canonical);
                }
                return false;
            }
            return true;
        }
        if object.contains_key("$ref") {
            return true;
        }
        let mut annotated = !assertion_keywords(object);
        visit_subschemas(node, ReferenceSiblings::Skip, &mut |child| {
            annotated |= inspect(child, def_names, targets);
        });
        annotated
    }
    let def_names: AHashSet<&str> = definitions.keys().map(String::as_str).collect();
    let mut annotated = AHashSet::new();
    let mut users = AHashMap::<&str, Vec<&str>>::with_capacity(definitions.len());
    let mut pending = Vec::new();
    let mut targets = AHashSet::new();
    for (key, body) in definitions {
        targets.clear();
        if inspect(body, &def_names, &mut targets) {
            pending.push(key.as_str());
        }
        for target in targets.drain() {
            users.entry(target).or_default().push(key.as_str());
        }
    }
    while let Some(key) = pending.pop() {
        if annotated.insert(key.to_owned())
            && let Some(referencing) = users.get(key)
        {
            pending.extend(referencing.iter().copied());
        }
    }
    annotated
}

fn compact_paths(node: &mut Value, annotated: &AHashSet<String>, depth: usize) -> bool {
    let Some(object) = node.as_object_mut() else {
        return true;
    };
    if object.len() == 1
        && let Some((key, _)) = object.iter().next()
        && key == "$ref"
    {
        return pure_def_ref_borrowed(node)
            .is_some_and(|name| annotated.is_empty() || !annotated.contains(name.as_ref()));
    }
    if object.contains_key("$ref") {
        return false;
    }
    simplify_overlays(object);
    let mut pure = assertion_keywords(object);
    visit_subschemas_mut(node, ReferenceSiblings::Skip, &mut |child| {
        pure &= compact_paths(child, annotated, depth + 2);
    });
    if pure {
        rewrite_path(node, depth);
        simplify_not_shallow(node);
    }
    pure
}

/// A required property test fails on nonobjects and absent keys. In both cases
/// the optional property test succeeds, regardless of its child.
fn rewrite_path(node: &mut Value, depth: usize) {
    let Some(object) = node.as_object() else {
        return;
    };
    if object.len() != 3 || object.get("type").and_then(Value::as_str) != Some("object") {
        return;
    }
    let Some(properties) = object.get("properties").and_then(Value::as_object) else {
        return;
    };
    let Some(required) = object.get("required").and_then(Value::as_array) else {
        return;
    };
    let Some((key, _)) = properties.iter().next() else {
        return;
    };
    if properties.len() != 1
        || required.len() != 1
        || required.first().and_then(Value::as_str) != Some(key)
        || depth + 2 > MAX_JSON_DEPTH
        || value_height_exceeds(node, MAX_JSON_DEPTH - depth - 2)
    {
        return;
    }
    let Some(properties) = node.get_mut("properties") else {
        return;
    };
    let Some(child) = properties
        .as_object_mut()
        .and_then(|props| props.values_mut().next())
    else {
        return;
    };
    *child = serde_json::json!({"not": child.take()});
    simplify_not_shallow(child);
    *node = serde_json::json!({"not": {"properties": properties.take()}});
}
