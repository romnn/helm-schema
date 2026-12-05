use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use helm_schema_json_schema_walk::{
    GENERATED_DEFINITIONS, ReferenceSiblings, parse_definition_reference, visit_subschemas,
};
use serde_json::Value;

use crate::schema_tree::SchemaDocument;

#[cfg(test)]
#[path = "../tests/condition_junctions.rs"]
mod tests;

#[tracing::instrument(skip_all)]
pub(super) fn compact(document: &SchemaDocument, definitions: &mut BTreeMap<String, Value>) {
    {
        let _span = tracing::info_span!("prune_condition_definitions").entered();
        crate::provider_definitions::prune_unreachable_provider_definitions(document, definitions);
    }
    let uses = junction_uses(document, definitions);
    flatten_condition_junctions(definitions, &uses);
}

/// Splices private, single-use junctions into the enclosing junction of the same kind.
#[tracing::instrument(skip_all)]
fn flatten_condition_junctions(
    definitions: &mut BTreeMap<String, Value>,
    uses: &HashMap<String, JunctionUses>,
) {
    let mut inline = BTreeSet::new();
    for (name, body) in definitions.iter() {
        if uses
            .get(name)
            .is_some_and(|usage| usage.descendant_addressed)
        {
            continue;
        }
        let Some((keyword, items)) = pure_junction(body) else {
            continue;
        };
        for item in items {
            if let Some(name) = condition_junction_reference(item)
                && uses
                    .get(name.as_ref())
                    .is_some_and(|usage| usage.whole == 1 && !usage.descendant_addressed)
                && definitions
                    .get(name.as_ref())
                    .and_then(pure_junction)
                    .is_some_and(|(child_keyword, _)| child_keyword == keyword)
            {
                inline.insert(name.into_owned());
            }
        }
    }
    if inline.is_empty() {
        return;
    }

    let mut nested = definitions
        .extract_if(.., |name, _| inline.contains(name))
        .collect::<HashMap<_, _>>();
    for (name, body) in definitions.iter_mut() {
        if uses
            .get(name)
            .is_some_and(|usage| usage.descendant_addressed)
        {
            continue;
        }
        let Some((keyword, _)) = pure_junction(body) else {
            continue;
        };
        let Some(items) = body.get_mut(keyword).and_then(Value::as_array_mut) else {
            continue;
        };
        let mut pending = std::mem::take(items);
        pending.reverse();
        while let Some(item) = pending.pop() {
            if let Some(name) = condition_junction_reference(&item)
                && let Some(mut child) = nested.remove(name.as_ref())
                && let Some(children) = child.get_mut(keyword).and_then(Value::as_array_mut)
            {
                pending.extend(std::mem::take(children).into_iter().rev());
            } else {
                items.push(item);
            }
        }
    }
    debug_assert!(nested.is_empty());
}

fn pure_junction(value: &Value) -> Option<(&'static str, &[Value])> {
    let object = value.as_object()?;
    if object.len() != 1 {
        return None;
    }
    for keyword in ["allOf", "anyOf"] {
        if let Some(items) = object.get(keyword).and_then(Value::as_array) {
            return Some((keyword, items));
        }
    }
    None
}

fn is_unencoded_fragment_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@/?".contains(&byte)
}

fn parse_generated_definition_ref(reference: &str) -> Option<(Cow<'_, str>, bool)> {
    if let Some(rest) = reference.strip_prefix("#/definitions/")
        && rest.bytes().all(is_unencoded_fragment_byte)
    {
        let (name, has_suffix) = match rest.split_once('/') {
            Some((first, _)) => (first, true),
            None => (rest, false),
        };
        if !name.contains('~') {
            return Some((Cow::Borrowed(name), has_suffix));
        }
    }
    let parsed = parse_definition_reference(reference)?;
    (parsed.keyword == GENERATED_DEFINITIONS)
        .then_some((Cow::Owned(parsed.name), !parsed.suffix.is_empty()))
}

fn condition_junction_reference(value: &Value) -> Option<Cow<'_, str>> {
    let object = value.as_object()?;
    if object.len() != 1 {
        return None;
    }
    let (name, has_suffix) = parse_generated_definition_ref(object.get("$ref")?.as_str()?)?;
    (!has_suffix).then_some(name)
}

#[derive(Default)]
struct JunctionUses {
    whole: usize,
    descendant_addressed: bool,
}

#[tracing::instrument(skip_all)]
fn junction_uses(
    document: &SchemaDocument,
    definitions: &BTreeMap<String, Value>,
) -> HashMap<String, JunctionUses> {
    let mut uses = definitions
        .iter()
        .filter(|(_, body)| pure_junction(body).is_some())
        .map(|(name, _)| (name.clone(), JunctionUses::default()))
        .collect::<HashMap<_, _>>();
    if !uses.is_empty() {
        document.visit_embedded_values(&mut |value| count_junction_uses(value, &mut uses));
        for body in definitions.values() {
            count_junction_uses(body, &mut uses);
        }
    }
    uses
}

fn count_junction_uses(value: &Value, uses: &mut HashMap<String, JunctionUses>) {
    if let Some(reference) = value.get("$ref").and_then(Value::as_str)
        && let Some((name, has_suffix)) = parse_generated_definition_ref(reference)
        && let Some(usage) = uses.get_mut(name.as_ref())
    {
        if has_suffix {
            // An addressed junction keeps its body as well as its definition name.
            usage.descendant_addressed = true;
        } else {
            usage.whole += 1;
        }
    }
    visit_subschemas(value, ReferenceSiblings::Visit, &mut |child| {
        count_junction_uses(child, uses);
    });
}
