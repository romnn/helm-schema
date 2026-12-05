//! Replace equivalent assertions by an earlier definition or a cheaper operand.
use ahash::AHashMap;
use helm_schema_json_schema_walk::{ReferenceSiblings, visit_subschemas_mut};
use serde_json::{Map, Value, json};

use super::predicates::{Predicate, Predicates};
use crate::{assertion_keywords, compact_draft07::shortened_cost};

#[derive(Default)]
pub(super) struct Equivalence {
    diagrams: Predicates,
    atoms: AHashMap<Value, Predicate>,
    references: AHashMap<String, Predicate>,
    names: AHashMap<Predicate, String>,
    leaves: AHashMap<Predicate, (Value, usize)>,
}

impl Equivalence {
    pub(super) fn define(&mut self, body: &mut Value, reference: &str) {
        if let Some(predicate) = self.reduce(body, true) {
            self.references.insert(reference.to_owned(), predicate);
            self.names
                .entry(predicate)
                .or_insert_with(|| reference.to_owned());
        }
    }

    pub(super) fn reduce(&mut self, schema: &mut Value, defining: bool) -> Option<Predicate> {
        if let Some(value) = schema.as_bool() {
            return Some(if value {
                Predicate::TRUE
            } else {
                Predicate::FALSE
            });
        }
        let object = schema.as_object()?;
        if object.is_empty() {
            return Some(Predicate::TRUE);
        }
        if let Some(reference) = object.get("$ref") {
            return self.references.get(reference.as_str()?).copied();
        }
        let value = if object.len() == 1 && object.contains_key("not") {
            !self.reduce(schema.get_mut("not")?, false)?
        } else if object.len() == 1 && object.contains_key("allOf") {
            self.junction(schema, "allOf", true)?
        } else if object.len() == 1 && object.contains_key("anyOf") {
            self.junction(schema, "anyOf", false)?
        } else if object.contains_key("if")
            && object
                .keys()
                .all(|k| matches!(k.as_str(), "if" | "then" | "else"))
        {
            self.conditional(schema)?
        } else if object.keys().all(|k| {
            matches!(
                k.as_str(),
                "properties"
                    | "not"
                    | "type"
                    | "required"
                    | "const"
                    | "enum"
                    | "pattern"
                    | "multipleOf"
                    | "maximum"
                    | "minimum"
                    | "exclusiveMaximum"
                    | "exclusiveMinimum"
                    | "minLength"
                    | "maxLength"
                    | "minProperties"
                    | "maxProperties"
                    | "minItems"
                    | "maxItems"
                    | "uniqueItems"
            )
        }) {
            self.conjunction(schema)?
        } else {
            // An unrecognized applicator can be an opaque predicate if all of
            // its descendants are assertions. Annotation carriers stay in place.
            let mut pure = assertion_keywords(object);
            visit_subschemas_mut(schema, ReferenceSiblings::Skip, &mut |child| {
                pure &= self.reduce(child, false).is_some();
            });
            if !pure {
                return None;
            }
            self.atom(schema)
        };
        self.replace(schema, value, defining);
        Some(value)
    }

    fn atom(&mut self, atom: &Value) -> Predicate {
        if let Some(&known) = self.atoms.get(atom) {
            return known;
        }
        let value = self.diagrams.assertions(atom);
        self.atoms.insert(atom.clone(), value);
        value
    }

    fn conjunction(&mut self, schema: &mut Value) -> Option<Predicate> {
        let has_children = schema
            .as_object()
            .is_some_and(|object| object.contains_key("not") || object.contains_key("properties"));
        if !has_children {
            return Some(self.atom(schema));
        }
        let object = schema.as_object_mut()?;
        let scalar = object
            .iter()
            .filter(|(k, _)| !matches!(k.as_str(), "not" | "properties"))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect::<Map<_, _>>();
        let mut result = Some(if scalar.is_empty() {
            Predicate::TRUE
        } else {
            self.atom(&Value::Object(scalar))
        });
        if let Some(child) = object.get_mut("not") {
            let other = self.reduce(child, false);
            result = result
                .zip(other)
                .map(|(a, b)| self.diagrams.select(a, !b, Predicate::FALSE));
        }
        if let Some(properties) = object.get_mut("properties") {
            for (key, child) in properties.as_object_mut()? {
                let other = self
                    .reduce(child, false)
                    .map(|b| self.diagrams.property(key, b));
                result = result
                    .zip(other)
                    .map(|(a, b)| self.diagrams.select(a, b, Predicate::FALSE));
            }
        }
        result
    }

    fn junction(&mut self, schema: &mut Value, keyword: &str, all: bool) -> Option<Predicate> {
        let arms = schema.get_mut(keyword)?.as_array_mut()?;
        let mut result = if all {
            Predicate::TRUE
        } else {
            Predicate::FALSE
        };
        let mut retained = Vec::with_capacity(arms.len());
        let mut meanings = Vec::with_capacity(arms.len());
        let mut pure = true;
        for mut arm in std::mem::take(arms) {
            let other = self.reduce(&mut arm, false);
            if let Some(value) = other {
                let next = if all {
                    self.diagrams.select(result, value, Predicate::FALSE)
                } else {
                    self.diagrams.select(result, Predicate::TRUE, value)
                };
                if next == result {
                    continue;
                }
                result = next;
            } else {
                pure = false;
            }
            meanings.push(other);
            retained.push(arm);
        }
        *arms = retained;
        if !pure {
            return None;
        }
        if let Some(index) = meanings.iter().position(|v| *v == Some(result))
            && let Some(operand) = arms.get_mut(index)
        {
            *schema = operand.take();
        }
        Some(result)
    }

    fn conditional(&mut self, schema: &mut Value) -> Option<Predicate> {
        let guard = self.reduce(schema.get_mut("if")?, false);
        let yes = schema
            .get_mut("then")
            .map_or(Some(Predicate::TRUE), |child| self.reduce(child, false));
        let no = schema
            .get_mut("else")
            .map_or(Some(Predicate::TRUE), |child| self.reduce(child, false));
        let result = self.diagrams.select(guard?, yes?, no?);
        for (key, value) in [("if", guard), ("then", yes), ("else", no)] {
            if Some(result) == value
                && let Some(operand) = schema.get_mut(key)
            {
                *schema = operand.take();
                break;
            }
        }
        Some(result)
    }

    fn replace(&mut self, schema: &mut Value, value: Predicate, defining: bool) {
        if value == Predicate::TRUE || value == Predicate::FALSE {
            *schema = Value::Bool(value == Predicate::TRUE);
            return;
        }
        let cost = shortened_cost(schema);
        if cost < 19
            && self
                .leaves
                .get(&value)
                .is_none_or(|(_, old_cost)| *old_cost > cost)
        {
            self.leaves.insert(value, (schema.clone(), cost));
        }
        if let Some((leaf, leaf_cost)) = self.leaves.get(&value)
            && *leaf_cost < cost
        {
            schema.clone_from(leaf);
        } else if let Some(name) = self.names.get(&value)
            && (defining || cost > 18)
        {
            *schema = json!({"$ref": name});
        } else if let Some(name) = self.names.get(&!value)
            && cost > 27
        {
            *schema = json!({"not": {"$ref": name}});
        }
    }
}
