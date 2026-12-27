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
//! No flavour gets the first rule right for an int-or-string or a quantity: null matches both
//! alternatives of the `oneOf` or neither, so every place refuses it. The server decodes null
//! there as zero (`Quantity.UnmarshalJSON`, `IntOrString.UnmarshalJSON`) or, behind a pointer, as
//! a field nobody set. Zero is what a required port and the size of a volume or a claim
//! cannot be.

use std::collections::BTreeSet;

use serde_json::{Value, json};

const DEFINITIONS_PREFIX: &str = "#/definitions/";

/// Ends the name of the copy of a definition that a required property refers to.
///
/// A definition admits null, because most places that refer to it do; the copy does not.
const REQUIRED_DEFINITION_SUFFIX: &str = "@required";

/// The types that need a size in an object of their own.
const SIZED_DEFINITIONS: [&str; 2] = [
    "io.k8s.api.core.v1.PersistentVolumeClaimSpec",
    "io.k8s.api.core.v1.PersistentVolumeSpec",
];

/// Ends the name of the copy of such a definition that asks for the size.
const SIZED_DEFINITION_SUFFIX: &str = "@sized";

const METADATA: &str = "io.k8s.apimachinery.pkg.apis.meta.v1.ObjectMeta";
const SERVICE_SUFFIX: &str = "@service";

/// Reads a resource schema or a release’s `_definitions.json`.
pub(crate) fn read_as_api_server(mut document: Value, target: Option<(u32, u32)>) -> Value {
    // From 1.34, RelaxedServiceNameValidation can allow a leading digit.
    // The target version alone proves only what both settings require.
    let service_pattern = match target {
        Some((1, 28..=33)) => Some("^([a-z]([-a-z0-9]*[a-z0-9])?)?$"),
        Some((1, 34..=35)) => Some("^([a-z0-9]([-a-z0-9]*[a-z0-9])?)?$"),
        _ => None,
    };
    require_sizes(&mut document);
    let mut required = BTreeSet::new();
    read_subschemas(&mut document, &mut required, service_pattern);
    if let Some(Value::Object(definitions)) = document.get_mut("definitions") {
        if let Some(pattern) = service_pattern
            && let Some(mut metadata) = definitions.get(METADATA).cloned()
        {
            constrain_service_name(&mut metadata, pattern);
            definitions.insert(format!("{METADATA}{SERVICE_SUFFIX}"), metadata);
        }
        for definition in definitions.values_mut() {
            read_subschemas(definition, &mut required, service_pattern);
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
        for definition in definitions.values_mut() {
            admit_null(definition);
        }
        definitions.extend(copies);
    }
    document
}

/// A generated name can start from an empty name and a separate generated prefix.
fn constrain_service_name(metadata: &mut Value, pattern: &str) {
    if let Some(Value::Object(name)) = metadata.pointer_mut("/properties/name") {
        name.entry("pattern").or_insert(json!(pattern));
        name.entry("maxLength").or_insert(json!(63));
    }
}

/// A Service can occur inline or in a definition. Only its own metadata
/// uses the constrained copy of the definition shared by many kinds.
fn service_name(resource: &mut Value, pattern: &str) {
    let Some(identity) = resource.get("x-kubernetes-group-version-kind") else {
        return;
    };
    if identity != &json!([{"group": "", "version": "v1", "kind": "Service"}]) {
        return;
    }
    let Some(metadata) = resource.pointer_mut("/properties/metadata") else {
        return;
    };
    if let Some(Value::String(reference)) = metadata.get_mut("$ref")
        && reference
            .rsplit_once(DEFINITIONS_PREFIX)
            .is_some_and(|(_, name)| name == METADATA)
    {
        reference.push_str(SERVICE_SUFFIX);
    } else {
        constrain_service_name(metadata, pattern);
    }
}

/// Asks a volume and a claim for a size, as `ValidatePersistentVolumeSpec` and
/// `ValidatePersistentVolumeClaimSpec` do. The server checks these two objects alone: the claim
/// template of a `StatefulSet` has the same type and may lack a size.
///
/// A document either spells the type out or refers to a definition, whose copy asks for the size.
fn require_sizes(document: &mut Value) {
    if let Some(spec) = document.pointer_mut("/properties/spec") {
        if let Some(Value::String(reference)) = spec.get_mut("$ref")
            && SIZED_DEFINITIONS
                .iter()
                .any(|name| reference.ends_with(name))
        {
            reference.push_str(SIZED_DEFINITION_SUFFIX);
        } else if spec.pointer("/properties/accessModes").is_some() {
            require_size(spec);
        }
    }
    for name in SIZED_DEFINITIONS {
        let Some(mut spec) = document.pointer(&format!("/definitions/{name}")).cloned() else {
            continue;
        };
        if let Some(resources) = spec.pointer_mut("/properties/resources")
            && let Some(name) = resources.get("$ref").and_then(Value::as_str)
            && let Some(definition) = document.pointer(name.trim_start_matches('#'))
        {
            *resources = definition.clone();
        }
        require_size(&mut spec);
        if let Some(Value::Object(definitions)) = document.get_mut("definitions") {
            definitions.insert(format!("{name}{SIZED_DEFINITION_SUFFIX}"), spec);
        }
    }
}

fn require_size(spec: &mut Value) {
    for sizes in ["/capacity", "/resources/properties/requests"] {
        if let Some(sizes) = spec.pointer_mut(&format!("/properties{sizes}"))
            && let Some(quantity) = sizes.get("additionalProperties").cloned()
        {
            sizes["properties"] = json!({ "storage": quantity });
            sizes["required"] = json!(["storage"]);
        }
    }
}

/// Applies the rules below `schema`, whose own place decides whether it admits null itself.
/// Collects into `required` the local definitions that required properties refer to.
///
/// These are all the keywords with subschemas that upstream writes.
fn read_subschemas(
    schema: &mut Value,
    required: &mut BTreeSet<String>,
    service_pattern: Option<&str>,
) {
    if let Some(pattern) = service_pattern {
        service_name(schema, pattern);
    }
    let Value::Object(schema) = schema else {
        return;
    };
    let required_properties = schema.get("required").cloned().unwrap_or_default();
    if let Some(Value::Object(properties)) = schema.get_mut("properties") {
        for (name, property) in properties {
            read_subschemas(property, required, service_pattern);
            // Upstream gives an `enum` to `apiVersion` and `kind` alone, which name the type.
            if property.get("enum").is_some() {
                continue;
            }
            if required_properties
                .as_array()
                .is_some_and(|names| names.iter().any(|required| required == name))
            {
                require_definition(property, required);
            } else {
                admit_null(property);
            }
        }
        schema
            .entry("additionalProperties")
            .or_insert(Value::Bool(false));
    }
    for keyword in ["items", "additionalProperties"] {
        if let Some(member) = schema.get_mut(keyword) {
            read_subschemas(member, required, service_pattern);
            admit_null(member);
        }
    }
    if let Some(Value::Array(alternatives)) = schema.get_mut("oneOf") {
        for alternative in alternatives {
            refuse_null(alternative);
        }
    }
}

/// Lets null stand wherever `schema` stands, a schema that upstream publishes: alternatives are
/// the one keyword beside `type` that decides about null there.
pub(crate) fn admit_null(schema: &mut Value) {
    if schema.get("oneOf").is_some() {
        admit_null_beside(schema);
    } else if let Some(declared) = schema.get_mut("type")
        && declared.is_string()
    {
        *declared = json!([declared.take(), "null"]);
    }
}

/// Lets null stand beside `schema`, whatever it says. This moves `schema` down, so no reference
/// may point into it.
pub(crate) fn admit_null_beside(schema: &mut Value) {
    *schema = json!({ "anyOf": [schema.take(), { "type": "null" }] });
}

fn refuse_null(schema: &mut Value) {
    if let Some(declared) = schema.get_mut("type")
        && let Some([one, null]) = declared.as_array().map(Vec::as_slice)
        && null == "null"
    {
        *declared = one.clone();
    }
}

/// Points a required property that refers to a definition of its own document at the copy that
/// refuses null.
fn require_definition(property: &mut Value, required: &mut BTreeSet<String>) {
    if let Some(Value::String(reference)) = property.get_mut("$ref")
        && let Some(name) = reference.strip_prefix(DEFINITIONS_PREFIX)
    {
        required.insert(name.to_string());
        reference.push_str(REQUIRED_DEFINITION_SUFFIX);
    }
}

#[cfg(test)]
#[path = "tests/server_reading.rs"]
mod tests;
