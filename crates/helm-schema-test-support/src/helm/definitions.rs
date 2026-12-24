//! Strict resource schemas derived from a release's `OpenAPI` definitions.
//!
//! The standalone-strict bundle omits served kinds whose definitions recurse, the API extension
//! server's `CustomResourceDefinition` above all, and a fallback release kept only as its catalog
//! omits every kind. The release's `_definitions.json` declares them; the product's resolver names
//! the declaring definition. Deriving the bundle's strict, nullable shape from it validates such a
//! resource as a real installation's strict field validation would, instead of skipping it.

use std::collections::BTreeMap;

use helm_schema_json_schema_walk::{ReferenceSiblings, visit_subschemas};
use helm_schema_k8s::REQUIRED_DEFINITION_SUFFIX;
use serde_json::{Map, Value, json};

const DEFINITIONS_PREFIX: &str = "#/definitions/";
const RELEASE_CATALOG: &str = "_definitions.json";

/// The release catalog's definition `name`, the root of a resource, as a strict standalone schema.
pub(crate) fn resource_schema(catalog: &Value, name: &str) -> Result<Value, String> {
    let definitions = catalog_definitions(catalog)?;
    let mut root = definitions
        .get(name)
        .cloned()
        .ok_or_else(|| format!("unresolved definition {name}"))?;
    if let Some(root) = root.as_object_mut() {
        root.insert("type".to_string(), json!("object"));
        if let Some(Value::Object(properties)) = root.get_mut("properties") {
            for property in properties.values_mut() {
                admit_null_in_root_property(property);
            }
        }
    }
    derive(definitions, &root)
}

pub(crate) fn catalog_definitions(catalog: &Value) -> Result<&Map<String, Value>, String> {
    catalog
        .get("definitions")
        .and_then(Value::as_object)
        .ok_or_else(|| "release definitions lack a definitions object".to_string())
}

/// The bundle's document of a kind admits null in each of the kind's own fields, required or not.
fn admit_null_in_root_property(property: &mut Value) {
    if let Some(Value::String(reference)) = property.get_mut("$ref") {
        if let Some(definition) = reference.strip_suffix(REQUIRED_DEFINITION_SUFFIX) {
            *reference = definition.to_string();
        }
    } else if let Some(declared) = property.get_mut("type")
        && declared.is_string()
    {
        *declared = json!([declared.take(), "null"]);
    }
}

/// `root` with every reference to `definitions` expanded in the standalone-strict shape.
///
/// The product's reader has already spelled out which places admit null and which fields are
/// unknown. A single-kind definition also fixes its `apiVersion` and `kind`. A definition that
/// refers back to itself stays a local reference.
pub(crate) fn derive(definitions: &Map<String, Value>, root: &Value) -> Result<Value, String> {
    let mut derivation = Derivation {
        definitions,
        recursive: BTreeMap::new(),
        pending: Vec::new(),
    };
    let mut schema = derivation.schema(root, &mut Vec::new())?;
    while let Some(name) = derivation.pending.pop() {
        let definition = derivation.definition(&name)?;
        let derived = derivation.schema(definition, &mut vec![name.clone()])?;
        derivation.recursive.insert(name, Some(derived));
    }
    if !derivation.recursive.is_empty() {
        let mut local = Map::new();
        for (name, derived) in derivation.recursive {
            local.insert(
                name,
                derived.ok_or("unfinished recursive definition derivation")?,
            );
        }
        schema
            .as_object_mut()
            .ok_or("a recursive root is not an object schema")?
            .insert("definitions".to_string(), Value::Object(local));
    }
    Ok(schema)
}

struct Derivation<'a> {
    definitions: &'a Map<String, Value>,
    /// Local definitions by name; `None` until derived.
    recursive: BTreeMap<String, Option<Value>>,
    pending: Vec<String>,
}

impl<'a> Derivation<'a> {
    fn definition(&self, name: &str) -> Result<&'a Value, String> {
        self.definitions
            .get(name)
            .ok_or_else(|| format!("unresolved definition {name}"))
    }

    fn schema(&mut self, node: &Value, stack: &mut Vec<String>) -> Result<Value, String> {
        let Value::Object(node) = node else {
            return Ok(node.clone());
        };
        if let Some(reference) = node.get("$ref") {
            let name = reference
                .as_str()
                .and_then(definition_name)
                .ok_or_else(|| format!("unsupported reference {reference}"))?
                .to_string();
            if stack.contains(&name) {
                let local = json!({"$ref": format!("{DEFINITIONS_PREFIX}{name}")});
                if !self.recursive.contains_key(&name) {
                    self.recursive.insert(name.clone(), None);
                    self.pending.push(name);
                }
                return Ok(local);
            }
            let definition = self.definition(&name)?;
            stack.push(name);
            let derived = self.schema(definition, stack);
            stack.pop();
            return derived;
        }
        let identities = fixed_identities(node)?;
        let mut derived = Map::new();
        for (keyword, value) in node {
            let value = match (keyword.as_str(), value) {
                ("properties", Value::Object(properties)) => {
                    let mut derived_properties = Map::new();
                    for (property, schema) in properties {
                        let mut schema = self.schema(schema, stack)?;
                        if let Some((api_versions, kinds)) = &identities
                            && let Some(schema) = schema.as_object_mut()
                        {
                            match property.as_str() {
                                "apiVersion" => {
                                    schema.insert("enum".to_string(), api_versions.clone());
                                }
                                "kind" => {
                                    schema.insert("enum".to_string(), kinds.clone());
                                }
                                _ => {}
                            }
                        }
                        derived_properties.insert(property.clone(), schema);
                    }
                    Value::Object(derived_properties)
                }
                ("items" | "additionalProperties" | "not", Value::Object(_)) => {
                    self.schema(value, stack)?
                }
                ("oneOf" | "anyOf" | "allOf", Value::Array(alternatives)) => {
                    let mut derived_alternatives = Vec::new();
                    for alternative in alternatives {
                        derived_alternatives.push(self.schema(alternative, stack)?);
                    }
                    Value::Array(derived_alternatives)
                }
                _ => value.clone(),
            };
            derived.insert(keyword.clone(), value);
        }
        Ok(Value::Object(derived))
    }
}

/// The definition a reference names, in its own document or in the release's `_definitions.json`.
fn definition_name(reference: &str) -> Option<&str> {
    let (document, name) = reference.split_once(DEFINITIONS_PREFIX)?;
    (document.is_empty() || document.ends_with(RELEASE_CATALOG)).then_some(name)
}

/// Whether `schema` refers to its release's definitions instead of holding them itself.
pub(crate) fn refers_to_release(schema: &Value) -> bool {
    let mut refers = schema
        .get("$ref")
        .and_then(Value::as_str)
        .and_then(|reference| reference.split_once(DEFINITIONS_PREFIX))
        .is_some_and(|(document, _)| document.ends_with(RELEASE_CATALOG));
    visit_subschemas(schema, ReferenceSiblings::Visit, &mut |subschema| {
        refers = refers || refers_to_release(subschema);
    });
    refers
}

/// The `apiVersion` and `kind` alternatives a definition's group-version-kinds fix.
fn fixed_identities(node: &Map<String, Value>) -> Result<Option<(Value, Value)>, String> {
    let Some(identities) = node.get("x-kubernetes-group-version-kind") else {
        return Ok(None);
    };
    let identities = identities
        .as_array()
        .ok_or("malformed group-version-kind")?;
    let mut api_versions = Vec::new();
    let mut kinds = Vec::new();
    for identity in identities {
        let field = |name: &str| {
            identity
                .get(name)
                .and_then(Value::as_str)
                .ok_or_else(|| format!("group-version-kind lacks {name}"))
        };
        let (group, version, kind) = (field("group")?, field("version")?, field("kind")?);
        api_versions.push(Value::String(if group.is_empty() {
            version.to_string()
        } else {
            format!("{group}/{version}")
        }));
        kinds.push(Value::String(kind.to_string()));
    }
    Ok(Some((Value::Array(api_versions), Value::Array(kinds))))
}
