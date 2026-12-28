//! Reads structural CRD schemas before a lookup separates a field from its parent.

use serde_json::{Value, json};

use super::server_reading::admit_null_beside;

pub(crate) fn read_crd_schema(schema: &mut Value) {
    read_node(schema, PruneEntry::ResourceRoot, true);
}

/// How the API server's pruning walk reaches a schema node.
#[derive(Clone, Copy)]
enum PruneEntry {
    /// The resource root, which the server prunes as an embedded resource.
    ResourceRoot,
    /// A declared property or map value, pruned by its own schema.
    Field,
    /// An item of a preserving array, which inherits the preservation.
    PreservedItem,
}

/// Read each member while its parent can still say whether it may disappear.
/// A choice or a validation rule can inspect descendants too. Leave those
/// constraints intact when the field alone cannot establish the result.
fn read_node(schema: &mut Value, entry: PruneEntry, independent: bool) {
    let Some(object) = schema.as_object_mut() else {
        return;
    };
    let marks = |keyword: &str| object.get(keyword).and_then(Value::as_bool) == Some(true);
    let embedded =
        matches!(entry, PruneEntry::ResourceRoot) || marks("x-kubernetes-embedded-resource");
    let preserves =
        matches!(entry, PruneEntry::PreservedItem) || marks("x-kubernetes-preserve-unknown-fields");
    let independent = independent
        && !["allOf", "anyOf", "oneOf", "not", "enum"]
            .iter()
            .any(|key| object.contains_key(*key));
    let rules = object.get("x-kubernetes-validations").cloned();
    let unobserved = independent && rules.is_none();

    if let Some(item) = object.get_mut("items") {
        let entry = if preserves {
            PruneEntry::PreservedItem
        } else {
            PruneEntry::Field
        };
        read_node(item, entry, unobserved);
        // Array positions survive pruning. Only a default can replace a null item.
        if unobserved {
            read_null(item, false);
        }
    }
    // A preserving node may omit its type and still prune the fields it declares.
    let typed = object.get("type").and_then(Value::as_str) == Some("object");
    if !typed && (object.contains_key("type") || !object.contains_key("properties")) {
        return;
    }
    let free = independent
        && !object.contains_key("minProperties")
        && !object.contains_key("maxProperties");
    let mut required = object.remove("required");
    let mut names = required.as_mut().and_then(Value::as_array_mut);
    let mut declared = false;
    if let Some(fields) = object.get_mut("properties").and_then(Value::as_object_mut) {
        declared = !fields.is_empty();
        for (key, field) in fields {
            if embedded && matches!(key.as_str(), "apiVersion" | "kind" | "metadata") {
                continue;
            }
            let unseen = independent && rules.as_ref().is_none_or(|rules| cel_ignores(rules, key));
            read_node(field, PruneEntry::Field, unseen);
            if free && unseen {
                let needed = names
                    .as_ref()
                    .is_some_and(|values| values.iter().any(|name| name == key));
                if read_null(field, !needed)
                    && needed
                    && let Some(names) = &mut names
                {
                    names.retain(|name| name != key);
                }
            }
        }
    }
    if let Some(value) = object.get_mut("additionalProperties") {
        read_node(value, PruneEntry::Field, unobserved);
        if free && unobserved {
            read_null(value, names.is_none_or(|names| names.is_empty()));
        }
    } else if typed && declared && !preserves && !embedded {
        object.insert("additionalProperties".into(), Value::Bool(false));
    }
    if let Some(required) = required
        && !required.as_array().is_some_and(Vec::is_empty)
    {
        object.insert("required".into(), required);
    }
}

/// A direct CEL selection reads only that subtree. A bare receiver, an
/// escaped identifier, a method or an index gives no such proof.
fn cel_ignores(rules: &Value, key: &str) -> bool {
    rules.as_array().is_some_and(|rules| {
        rules.iter().all(|rule| {
            let Some(text) = rule.get("rule").and_then(Value::as_str) else {
                return false;
            };
            text.match_indices("self").all(|(at, token)| {
                let Some(rest) = text
                    .get(at + token.len()..)
                    .and_then(|tail| tail.strip_prefix('.'))
                else {
                    return false;
                };
                let end = rest
                    .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .unwrap_or(rest.len());
                let (field, tail) = rest.split_at(end);
                !field.is_empty()
                    && field != key
                    && !field.contains("__")
                    && !tail.trim_start().starts_with(['(', '/'])
            })
        })
    })
}

/// A non-null default supplies a missing named field. It can replace an
/// existing null in a map or list, but cannot create a key or a position.
fn read_null(schema: &mut Value, optional: bool) -> bool {
    let int_or_string = schema.get("x-kubernetes-int-or-string") == Some(&Value::Bool(true));
    if !int_or_string && !schema.get("type").is_some_and(Value::is_string) {
        return false;
    }
    let defaulted = schema.get("default").is_some_and(|value| {
        !value.is_null()
            && jsonschema::validator_for(schema).is_ok_and(|validator| validator.is_valid(value))
    });
    let nullable = schema.get("nullable") == Some(&Value::Bool(true));
    // kube-openapi skips nil enum entries. Even an explicit null cannot match.
    let accepts = if nullable {
        schema.get("enum").is_none()
    } else {
        optional && schema.get("default").is_none_or(Value::is_null) || defaulted
    };
    if accepts {
        let container = matches!(
            schema.get("type").and_then(Value::as_str),
            Some("array" | "object")
        );
        if int_or_string || (!container && schema.get("enum").is_some()) {
            admit_null_beside(schema);
        } else if let Some(ty) = schema.get_mut("type") {
            *ty = json!([ty.take(), "null"]);
            if let Some(Value::Array(choices)) = schema.get_mut("enum")
                && !choices.contains(&Value::Null)
            {
                choices.push(Value::Null);
            }
        }
    }
    defaulted
}
