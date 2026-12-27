//! Only Draft 7 schema positions can carry a name Helm will find.

use ahash::AHashMap;
use helm_schema_json_schema_walk::{
    ReferenceSiblings, escape_json_pointer_segment, local_reference_fragment, pointer_reference,
    visit_subschemas_mut,
};
use serde_json::Value;

pub(super) fn children(
    schema: &mut Value,
    mut visit: impl FnMut(&mut Value, &str, Option<&str>) -> Option<()>,
) -> Option<()> {
    let Value::Object(object) = schema else {
        return Some(());
    };
    for (keyword, child) in object {
        let key = keyword.as_str();
        match (key, child) {
            (
                "properties" | "patternProperties" | "definitions" | "dependencies",
                Value::Object(map),
            ) => {
                for (name, entry) in map {
                    if matches!(entry, Value::Bool(_) | Value::Object(_)) {
                        visit(entry, key, Some(name))?;
                    }
                }
            }
            ("items" | "allOf" | "anyOf" | "oneOf", Value::Array(values)) => {
                for (index, entry) in values.iter_mut().enumerate() {
                    visit(entry, key, Some(&index.to_string()))?;
                }
            }
            (
                "items"
                | "additionalItems"
                | "contains"
                | "additionalProperties"
                | "propertyNames"
                | "not"
                | "if"
                | "then"
                | "else",
                entry,
            ) => visit(entry, key, None)?,
            _ => {}
        }
    }
    Some(())
}

fn draft7(schema: &Value) -> bool {
    matches!(
        schema.get("$schema").and_then(Value::as_str),
        Some(
            "http://json-schema.org/draft-07/schema#" | "https://json-schema.org/draft-07/schema#"
        )
    )
}

/// Removes descriptions at schema positions, leaving literal objects untouched.
/// Returns whether any descriptions were removed.
pub fn strip_schema_descriptions(schema: &mut Value) -> bool {
    fn strip(schema: &mut Value, seven: bool) -> bool {
        let mut removed = schema
            .as_object_mut()
            .and_then(|object| object.remove("description"))
            .is_some();
        if seven {
            children(schema, |child, _, _| {
                removed |= strip(child, true);
                Some(())
            });
        } else {
            visit_subschemas_mut(schema, ReferenceSiblings::Skip, &mut |child| {
                removed |= strip(child, false);
            });
        }
        removed
    }
    let seven = draft7(schema);
    strip(schema, seven)
}

/// Resolves plain fragments to the JSON Pointers of their actual targets.
/// Existing pointers and the objects they point at stay in place.
pub fn restore_helm_pointers(schema: &mut Value) {
    if !draft7(schema) {
        return;
    }
    let mut pointers = AHashMap::new();
    if index(schema, &mut String::new(), &mut pointers).is_some() && !pointers.is_empty() {
        resolve(schema, &pointers);
    }
}

pub(super) fn check_shared_references(schema: &mut Value) -> Option<()> {
    fn check(schema: &mut Value, targets: &AHashMap<String, String>) -> Option<()> {
        if let Some(reference) = schema.get("$ref") {
            targets.get(reference.as_str()?.strip_prefix('#')?)?;
        }
        children(schema, |child, _, _| check(child, targets))
    }
    let mut targets = AHashMap::new();
    index(schema, &mut String::new(), &mut targets)?;
    check(schema, &targets)
}

fn index(
    schema: &mut Value,
    path: &mut String,
    pointers: &mut AHashMap<String, String>,
) -> Option<()> {
    if schema.get("$ref").is_none()
        && let Some(id) = schema.get("$id").and_then(Value::as_str)
        && let Some(name) = local_reference_fragment(id)
        && !name.is_empty()
        && !name.starts_with('/')
        && pointers.insert(name, pointer_reference(path)).is_some()
    {
        return None;
    }
    children(schema, |child, keyword, token| {
        if !crate::is_nested_resource(child) {
            let start = path.len();
            path.push('/');
            path.push_str(keyword);
            if let Some(token) = token {
                path.push('/');
                path.push_str(&escape_json_pointer_segment(token));
            }
            index(child, path, pointers)?;
            path.truncate(start);
        }
        Some(())
    })
}

fn resolve(schema: &mut Value, pointers: &AHashMap<String, String>) {
    if let Some(Value::String(reference)) = schema.get_mut("$ref") {
        if let Some(name) = local_reference_fragment(reference)
            && let Some(target) = pointers.get(&name)
        {
            reference.clone_from(target);
        }
    } else if let Value::Object(object) = schema
        && let Some(id) = object.get("$id").and_then(Value::as_str)
        && let Some(name) = local_reference_fragment(id)
        && pointers.contains_key(&name)
    {
        object.remove("$id");
    }
    children(schema, |child, _, _| {
        if !crate::is_nested_resource(child) {
            resolve(child, pointers);
        }
        Some(())
    });
}
