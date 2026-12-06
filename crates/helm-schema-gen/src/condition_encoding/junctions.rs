use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use ahash::{AHashMap, AHashSet};
use helm_schema_json_schema_walk::{
    GENERATED_DEFINITIONS, SchemaTraversalContext, parse_definition_reference_parts,
    schema_child_context_for_keyword,
};
use serde_json::Value;

use crate::schema_tree::SchemaDocument;

#[cfg(test)]
#[path = "../tests/condition_junctions.rs"]
mod tests;

#[tracing::instrument(skip_all)]
pub(super) fn compact(document: &SchemaDocument, definitions: &mut BTreeMap<String, Value>) {
    let uses = {
        let _span = tracing::info_span!("prune_condition_definitions").entered();
        prune_and_count_junction_uses(document, definitions)
    };
    flatten_condition_junctions(definitions, &uses);
}

/// Splices private, single-use junctions into the enclosing junction of the same kind.
#[tracing::instrument(skip_all)]
fn flatten_condition_junctions(
    definitions: &mut BTreeMap<String, Value>,
    uses: &AHashMap<String, JunctionUses>,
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
                && uses.get(name.as_ref()).is_some_and(|usage| {
                    usage.whole == 1 && !usage.descendant_addressed && usage.keyword == keyword
                })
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
        .collect::<AHashMap<_, _>>();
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
    let (key, val) = object.iter().next()?;
    let keyword = match key.as_str() {
        "allOf" => "allOf",
        "anyOf" => "anyOf",
        _ => return None,
    };
    Some((keyword, val.as_array()?.as_slice()))
}

fn parse_generated_definition_ref(reference: &str) -> Option<(Cow<'_, str>, bool)> {
    let parsed = parse_definition_reference_parts(reference)?;
    (parsed.keyword == GENERATED_DEFINITIONS).then_some((parsed.name, !parsed.suffix.is_empty()))
}

fn condition_junction_reference(value: &Value) -> Option<Cow<'_, str>> {
    let object = value.as_object()?;
    if object.len() != 1 {
        return None;
    }
    let (key, val) = object.iter().next()?;
    if key != "$ref" {
        return None;
    }
    let (name, has_suffix) = parse_generated_definition_ref(val.as_str()?)?;
    (!has_suffix).then_some(name)
}

struct JunctionUses {
    keyword: &'static str,
    whole: usize,
    descendant_addressed: bool,
}

/// Fused single-pass reachability pruning and schema-position junction-use counting.
///
/// Reaches definitions via any `$ref` in `document` or reachable definitions (matching
/// `prune_unreachable_provider_definitions`), while counting `JunctionUses` strictly at
/// schema positions inside `document` and reachable definitions (matching `junction_uses`
/// run after pruning).
#[tracing::instrument(skip_all)]
fn prune_and_count_junction_uses(
    document: &SchemaDocument,
    definitions: &mut BTreeMap<String, Value>,
) -> AHashMap<String, JunctionUses> {
    if definitions.is_empty() {
        return AHashMap::new();
    }
    let (keep_names, owned_uses) = {
        let def_index: AHashMap<&str, &Value> = definitions
            .iter()
            .map(|(name, body)| (name.as_str(), body))
            .collect();
        let mut uses: AHashMap<&str, JunctionUses> = definitions
            .iter()
            .filter_map(|(name, body)| {
                let (keyword, _) = pure_junction(body)?;
                Some((
                    name.as_str(),
                    JunctionUses {
                        keyword,
                        whole: 0,
                        descendant_addressed: false,
                    },
                ))
            })
            .collect();
        let mut reachable = AHashSet::<&str>::with_capacity(definitions.len());
        let mut pending = Vec::<&str>::new();
        document.visit_embedded_values(&mut |value| {
            visit_value_fused(
                value,
                true,
                &def_index,
                &mut reachable,
                &mut pending,
                &mut uses,
            );
        });
        while let Some(name) = pending.pop() {
            let Some(&body) = def_index.get(name) else {
                continue;
            };
            visit_value_fused(
                body,
                true,
                &def_index,
                &mut reachable,
                &mut pending,
                &mut uses,
            );
        }
        let owned_uses = uses
            .into_iter()
            .filter(|(name, _)| reachable.contains(name))
            .map(|(name, usage)| (name.to_owned(), usage))
            .collect::<AHashMap<_, _>>();
        let keep_names = (reachable.len() != definitions.len()).then(|| {
            reachable
                .into_iter()
                .map(str::to_owned)
                .collect::<AHashSet<_>>()
        });
        (keep_names, owned_uses)
    };
    if let Some(keep) = keep_names {
        definitions.retain(|name, _| keep.contains(name));
    }
    owned_uses
}

fn record_ref<'a>(
    reference: &str,
    in_schema: bool,
    def_index: &AHashMap<&'a str, &'a Value>,
    reachable: &mut AHashSet<&'a str>,
    pending: &mut Vec<&'a str>,
    uses: &mut AHashMap<&'a str, JunctionUses>,
) {
    if let Some((name, has_suffix)) = parse_generated_definition_ref(reference)
        && let Some((&stored, _)) = def_index.get_key_value(name.as_ref())
    {
        if reachable.insert(stored) {
            pending.push(stored);
        }
        if in_schema && let Some(usage) = uses.get_mut(stored) {
            if has_suffix {
                // An addressed junction keeps its body as well as its definition name.
                usage.descendant_addressed = true;
            } else {
                usage.whole += 1;
            }
        }
    }
}

fn visit_value_fused<'a>(
    value: &Value,
    in_schema: bool,
    def_index: &AHashMap<&'a str, &'a Value>,
    reachable: &mut AHashSet<&'a str>,
    pending: &mut Vec<&'a str>,
    uses: &mut AHashMap<&'a str, JunctionUses>,
) {
    match value {
        Value::Object(object) => {
            if object.len() == 1
                && let Some((key, child)) = object.iter().next()
                && key == "$ref"
            {
                if let Value::String(reference) = child {
                    record_ref(reference, in_schema, def_index, reachable, pending, uses);
                }
                return;
            }
            for (key, child) in object {
                if key == "$ref"
                    && let Value::String(reference) = child
                {
                    record_ref(reference, in_schema, def_index, reachable, pending, uses);
                    continue;
                }
                if !matches!(child, Value::Object(_) | Value::Array(_)) {
                    continue;
                }
                if !in_schema {
                    visit_value_fused(child, false, def_index, reachable, pending, uses);
                    continue;
                }
                match schema_child_context_for_keyword(key) {
                    SchemaTraversalContext::Schema => match child {
                        Value::Array(items) => {
                            for item in items {
                                match item {
                                    Value::Object(_) => visit_value_fused(
                                        item, true, def_index, reachable, pending, uses,
                                    ),
                                    Value::Array(_) => visit_value_fused(
                                        item, false, def_index, reachable, pending, uses,
                                    ),
                                    _ => {}
                                }
                            }
                        }
                        Value::Object(_) => {
                            visit_value_fused(child, true, def_index, reachable, pending, uses);
                        }
                        _ => {}
                    },
                    SchemaTraversalContext::SchemaArray => match child {
                        Value::Array(items) => {
                            for item in items {
                                match item {
                                    Value::Object(_) => visit_value_fused(
                                        item, true, def_index, reachable, pending, uses,
                                    ),
                                    Value::Array(_) => visit_value_fused(
                                        item, false, def_index, reachable, pending, uses,
                                    ),
                                    _ => {}
                                }
                            }
                        }
                        Value::Object(_) => {
                            visit_value_fused(child, false, def_index, reachable, pending, uses);
                        }
                        _ => {}
                    },
                    SchemaTraversalContext::SchemaMapValues => match child {
                        Value::Object(entries) => {
                            for entry in entries.values() {
                                match entry {
                                    Value::Object(_) => visit_value_fused(
                                        entry, true, def_index, reachable, pending, uses,
                                    ),
                                    Value::Array(_) => visit_value_fused(
                                        entry, false, def_index, reachable, pending, uses,
                                    ),
                                    _ => {}
                                }
                            }
                        }
                        Value::Array(_) => {
                            visit_value_fused(child, false, def_index, reachable, pending, uses);
                        }
                        _ => {}
                    },
                    SchemaTraversalContext::Data | SchemaTraversalContext::Ref => {
                        visit_value_fused(child, false, def_index, reachable, pending, uses);
                    }
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                if matches!(item, Value::Object(_) | Value::Array(_)) {
                    visit_value_fused(item, false, def_index, reachable, pending, uses);
                }
            }
        }
        _ => {}
    }
}
