//! Reads a published Kubernetes schema the way the API server reads an object.
//!
//! Upstream publishes every release in several flavours. They declare the same fields and differ
//! in how far they spell out two rules of the server:
//!
//! - null is the empty value of a place's type and leaves a field unset, so every place but a
//!   required property admits it;
//! - strict field validation, which Helm asks for, refuses a field its type does not declare.
//!
//! Only `-standalone-strict` spells out both. Reading every document by them makes a version
//! name a Kubernetes release, whichever flavour's directory holds the document.
//!
//! In one point the documents stay stricter than the server, as every flavour is: a place for an
//! int-or-string or a quantity refuses null, although the server accepts it.

use std::collections::BTreeSet;

use serde_json::{Value, json};

const DEFINITIONS_PREFIX: &str = "#/definitions/";

/// Ends the name of the copy of a definition that a required property refers to.
///
/// A definition admits null, because most places that refer to it do; the copy does not.
pub const REQUIRED_DEFINITION_SUFFIX: &str = "@required";

/// `document`, a resource schema or a release's `_definitions.json`, with both rules spelled
/// out. A document that spells them out already is unchanged.
pub(crate) fn read_as_api_server(mut document: Value) -> Value {
    let mut required = BTreeSet::new();
    read_subschemas(&mut document, &mut required);
    if let Some(Value::Object(definitions)) = document.get_mut("definitions") {
        for definition in definitions.values_mut() {
            read_subschemas(definition, &mut required);
        }
        let mut copies = Vec::new();
        for name in required {
            if let Some(definition) = definitions.get(&name) {
                copies.push((
                    format!("{name}{REQUIRED_DEFINITION_SUFFIX}"),
                    definition.clone(),
                ));
            }
        }
        for (name, definition) in definitions.iter_mut() {
            if !name.ends_with(REQUIRED_DEFINITION_SUFFIX) {
                admit_null(definition);
            }
        }
        definitions.extend(copies);
    }
    document
}

/// Applies the rules below `schema`, whose own place decides whether it admits null itself.
/// Collects into `required` the local definitions that required properties refer to.
///
/// These are all the keywords with subschemas that upstream writes.
fn read_subschemas(schema: &mut Value, required: &mut BTreeSet<String>) {
    let Value::Object(schema) = schema else {
        return;
    };
    let required_properties = schema.get("required").cloned().unwrap_or_default();
    if let Some(Value::Object(properties)) = schema.get_mut("properties") {
        for (name, property) in properties {
            read_subschemas(property, required);
            if required_properties
                .as_array()
                .is_some_and(|names| names.iter().any(|required| required == name))
            {
                require_definition(property, required);
            } else {
                admit_null(property);
            }
        }
        if schema.get("x-kubernetes-preserve-unknown-fields") != Some(&Value::Bool(true)) {
            schema
                .entry("additionalProperties")
                .or_insert(Value::Bool(false));
        }
    }
    for keyword in ["items", "additionalProperties"] {
        if let Some(member) = schema.get_mut(keyword) {
            read_subschemas(member, required);
            admit_null(member);
        }
    }
    // Null matches each alternative of an int-or-string or a quantity, so `oneOf` refuses it.
    if let Some(Value::Array(alternatives)) = schema.get_mut("oneOf") {
        for alternative in alternatives {
            admit_null(alternative);
        }
    }
}

fn admit_null(schema: &mut Value) {
    if let Some(declared) = schema.get_mut("type")
        && declared.is_string()
        && *declared != "null"
    {
        *declared = json!([declared.take(), "null"]);
    }
}

/// Points a required property that refers to a definition of its own document at the copy that
/// refuses null.
fn require_definition(property: &mut Value, required: &mut BTreeSet<String>) {
    if let Some(Value::String(reference)) = property.get_mut("$ref")
        && let Some(name) = reference.strip_prefix(DEFINITIONS_PREFIX)
        && !name.ends_with(REQUIRED_DEFINITION_SUFFIX)
    {
        required.insert(name.to_string());
        reference.push_str(REQUIRED_DEFINITION_SUFFIX);
    }
}

#[cfg(test)]
#[path = "tests/server_reading.rs"]
mod tests;
