use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use ahash::{AHashMap, AHashSet};
use helm_schema_json_schema_walk::{
    GENERATED_DEFINITIONS, ReferenceSiblings, SchemaTraversalContext, canonical_json_string,
    parse_definition_reference_parts, schema_child_context_for_keyword, visit_subschemas,
    visit_subschemas_mut,
};
use serde_json::{Map, Value};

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

/// Private condition definition count above which `generate_values_schema` shares repeated leaf
/// condition fragments and flattens single-use boolean decision chains so unminimized output stays
/// compact (matching `helm_schema_json_schema_minify::compact_draft07::COMPACT_DEFINITION_THRESHOLD`).
const LARGE_CONDITION_POOL_THRESHOLD: usize = 1_000;

/// Minimum canonical compact byte length of a repeated leaf condition worth interning.
const MIN_SHARED_LEAF_BYTES: usize = 60;

/// Shares repeated leaf condition objects, simplifies boolean `if`/`then`/`else` decision nodes,
/// and flattens single-use `helm-condition-*` junctions on large schemas.
///
/// Preserves exact Draft-07 validation semantics and keeps `definition_origins` synchronized with
/// every added or removed private definition.
#[tracing::instrument(skip_all)]
pub(crate) fn compact_large_condition_definitions(
    schema: &mut Value,
    definition_origins: &mut BTreeMap<
        String,
        Vec<helm_schema_json_schema_minify::DefinitionOrigin>,
    >,
) {
    if has_nested_id_scope(schema) {
        return;
    }
    let condition_count = schema
        .get(GENERATED_DEFINITIONS.as_str())
        .and_then(Value::as_object)
        .map_or(0, |defs| {
            defs.keys()
                .filter(|name| is_private_condition_name(name))
                .count()
        });
    if condition_count < LARGE_CONDITION_POOL_THRESHOLD {
        return;
    }

    let suffix_addressed = collect_suffix_addressed_definitions(schema);
    simplify_boolean_decision_definitions(schema, &suffix_addressed);
    share_repeated_leaf_conditions(schema, definition_origins, &suffix_addressed);
    dedup_and_flatten_condition_definitions(schema, definition_origins, &suffix_addressed);
}

fn is_private_condition_name(name: &str) -> bool {
    name.starts_with("helm-condition-")
}

fn is_condition_or_validity_name(name: &str) -> bool {
    name.starts_with("helm-condition-") || name.starts_with("helm-validity-")
}

fn has_nested_id_scope(node: &Value) -> bool {
    let mut found = false;
    scan_nested_id_scope(node, &mut found);
    found
}

fn scan_nested_id_scope(value: &Value, found: &mut bool) {
    if *found {
        return;
    }
    if let Some(object) = value.as_object()
        && (object.contains_key("$id") || object.contains_key("id"))
    {
        *found = true;
        return;
    }
    visit_subschemas(value, ReferenceSiblings::Visit, &mut |child| {
        scan_nested_id_scope(child, found);
    });
}

fn collect_suffix_addressed_definitions(schema: &Value) -> AHashSet<String> {
    let mut addressed = AHashSet::new();
    scan_suffix_addressed_definitions(schema, &mut addressed);
    addressed
}

fn scan_suffix_addressed_definitions(value: &Value, addressed: &mut AHashSet<String>) {
    match value {
        Value::Object(object) => {
            if let Some(reference) = object.get("$ref").and_then(Value::as_str)
                && let Some((name, true)) = parse_generated_definition_ref(reference)
            {
                addressed.insert(name.into_owned());
            }
            for child in object.values() {
                if matches!(child, Value::Object(_) | Value::Array(_)) {
                    scan_suffix_addressed_definitions(child, addressed);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                if matches!(item, Value::Object(_) | Value::Array(_)) {
                    scan_suffix_addressed_definitions(item, addressed);
                }
            }
        }
        _ => {}
    }
}

fn simplify_boolean_decision_definitions(schema: &mut Value, suffix_addressed: &AHashSet<String>) {
    let Some(definitions) = schema
        .get_mut(GENERATED_DEFINITIONS.as_str())
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    for (name, body) in definitions.iter_mut() {
        if !is_private_condition_name(name) || suffix_addressed.contains(name.as_str()) {
            continue;
        }
        simplify_boolean_decision_node(body);
    }
}

fn simplify_boolean_decision_node(body: &mut Value) {
    let Some(object) = body.as_object_mut() else {
        return;
    };
    if object.len() != 3
        || !object.contains_key("if")
        || !object.contains_key("then")
        || !object.contains_key("else")
    {
        return;
    }
    let then_bool = object.get("then").and_then(Value::as_bool);
    let else_bool = object.get("else").and_then(Value::as_bool);
    if then_bool.is_none() && else_bool.is_none() {
        return;
    }
    let Some(cond) = object.remove("if") else {
        return;
    };
    let Some(yes) = object.remove("then") else {
        return;
    };
    let Some(no) = object.remove("else") else {
        return;
    };
    *body = match (then_bool, else_bool) {
        (Some(true), Some(true)) => Value::Bool(true),
        (Some(false), Some(false)) => Value::Bool(false),
        (Some(true), Some(false)) => cond,
        (Some(false), Some(true)) => Value::Object(Map::from_iter([("not".to_owned(), cond)])),
        (None, Some(false)) => Value::Object(Map::from_iter([(
            "allOf".to_owned(),
            Value::Array(vec![cond, yes]),
        )])),
        (Some(true), None) => Value::Object(Map::from_iter([(
            "anyOf".to_owned(),
            Value::Array(vec![cond, no]),
        )])),
        (Some(false), None) => {
            let negated = Value::Object(Map::from_iter([("not".to_owned(), cond)]));
            Value::Object(Map::from_iter([(
                "allOf".to_owned(),
                Value::Array(vec![negated, no]),
            )]))
        }
        (None, Some(true)) => {
            let negated = Value::Object(Map::from_iter([("not".to_owned(), cond)]));
            Value::Object(Map::from_iter([(
                "anyOf".to_owned(),
                Value::Array(vec![negated, yes]),
            )]))
        }
        (None, None) => return,
    };
}

fn is_shareable_leaf_condition(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    if object.len() == 3
        && object.get("type").and_then(Value::as_str) == Some("object")
        && object.contains_key("properties")
        && object.contains_key("required")
    {
        return true;
    }
    if object.len() == 1
        && let Some(items) = object.get("allOf").and_then(Value::as_array)
        && items.len() == 2
        && let Some(first) = items.first().and_then(Value::as_object)
        && first.len() == 1
        && first.get("type").and_then(Value::as_str) == Some("object")
    {
        return true;
    }
    false
}

fn count_leaf_conditions(
    value: &Value,
    in_condition: bool,
    is_def_root: bool,
    counts: &mut AHashMap<String, (usize, Value)>,
) {
    match value {
        Value::Object(object) => {
            if in_condition && !is_def_root && is_shareable_leaf_condition(value) {
                let key = canonical_json_string(value);
                if key.len() >= MIN_SHARED_LEAF_BYTES {
                    counts
                        .entry(key)
                        .and_modify(|(count, _)| *count += 1)
                        .or_insert_with(|| (1, value.clone()));
                }
                return;
            }
            for (keyword, child) in object {
                if !matches!(child, Value::Object(_) | Value::Array(_)) {
                    continue;
                }
                let context = schema_child_context_for_keyword(keyword);
                if matches!(
                    context,
                    SchemaTraversalContext::Data | SchemaTraversalContext::Ref
                ) {
                    continue;
                }
                let child_in_condition = match keyword.as_str() {
                    "if" | "not" => true,
                    "allOf" | "anyOf" => in_condition,
                    _ => false,
                };
                if matches!(context, SchemaTraversalContext::SchemaMapValues) {
                    if let Value::Object(entries) = child {
                        for entry in entries.values() {
                            count_leaf_conditions(entry, child_in_condition, false, counts);
                        }
                    }
                } else {
                    count_leaf_conditions(child, child_in_condition, false, counts);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                count_leaf_conditions(item, in_condition, false, counts);
            }
        }
        _ => {}
    }
}

fn replace_leaf_conditions(
    value: &mut Value,
    in_condition: bool,
    is_def_root: bool,
    interned: &AHashMap<String, String>,
) {
    if in_condition && !is_def_root && is_shareable_leaf_condition(value) {
        let key = canonical_json_string(value);
        if let Some(name) = interned.get(&key) {
            *value = Value::Object(Map::from_iter([(
                "$ref".to_owned(),
                Value::String(GENERATED_DEFINITIONS.reference(name)),
            )]));
        }
        return;
    }
    match value {
        Value::Object(object) => {
            for (keyword, child) in object.iter_mut() {
                if !matches!(child, Value::Object(_) | Value::Array(_)) {
                    continue;
                }
                let context = schema_child_context_for_keyword(keyword);
                if matches!(
                    context,
                    SchemaTraversalContext::Data | SchemaTraversalContext::Ref
                ) {
                    continue;
                }
                let child_in_condition = match keyword.as_str() {
                    "if" | "not" => true,
                    "allOf" | "anyOf" => in_condition,
                    _ => false,
                };
                if matches!(context, SchemaTraversalContext::SchemaMapValues) {
                    if let Value::Object(entries) = child {
                        for entry in entries.values_mut() {
                            replace_leaf_conditions(entry, child_in_condition, false, interned);
                        }
                    }
                } else {
                    replace_leaf_conditions(child, child_in_condition, false, interned);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                replace_leaf_conditions(item, in_condition, false, interned);
            }
        }
        _ => {}
    }
}

fn share_repeated_leaf_conditions(
    schema: &mut Value,
    definition_origins: &mut BTreeMap<
        String,
        Vec<helm_schema_json_schema_minify::DefinitionOrigin>,
    >,
    suffix_addressed: &AHashSet<String>,
) {
    let mut counts: AHashMap<String, (usize, Value)> = AHashMap::new();
    if let Some(definitions) = schema
        .get(GENERATED_DEFINITIONS.as_str())
        .and_then(Value::as_object)
    {
        for (name, body) in definitions {
            if is_condition_or_validity_name(name) && !suffix_addressed.contains(name.as_str()) {
                count_leaf_conditions(body, true, true, &mut counts);
            }
        }
    }
    if let Some(all_of) = schema.get("allOf") {
        count_leaf_conditions(all_of, false, false, &mut counts);
    }
    if let Some(properties) = schema.get("properties")
        && let Some(entries) = properties.as_object()
    {
        for entry in entries.values() {
            count_leaf_conditions(entry, false, false, &mut counts);
        }
    }

    let repeated: BTreeMap<String, Value> = counts
        .into_iter()
        .filter_map(|(key, (count, body))| (count >= 2).then_some((key, body)))
        .collect();
    if repeated.is_empty() {
        return;
    }

    let mut interned: AHashMap<String, String> = AHashMap::with_capacity(repeated.len());
    let mut new_names: AHashSet<String> = AHashSet::with_capacity(repeated.len());
    {
        let Some(definitions) = schema
            .get_mut(GENERATED_DEFINITIONS.as_str())
            .and_then(Value::as_object_mut)
        else {
            return;
        };
        let mut ordinal = definitions.len();
        for (key, body) in repeated {
            let name = loop {
                let candidate = format!("helm-condition-{ordinal}");
                ordinal += 1;
                if !definitions.contains_key(&candidate) {
                    break candidate;
                }
            };
            definitions.insert(name.clone(), body);
            definition_origins.entry(name.clone()).or_default();
            new_names.insert(name.clone());
            interned.insert(key, name);
        }
    }

    if let Some(definitions) = schema
        .get_mut(GENERATED_DEFINITIONS.as_str())
        .and_then(Value::as_object_mut)
    {
        for (name, body) in definitions.iter_mut() {
            if is_condition_or_validity_name(name)
                && !suffix_addressed.contains(name.as_str())
                && !new_names.contains(name.as_str())
            {
                replace_leaf_conditions(body, true, true, &interned);
            }
        }
    }
    if let Some(all_of) = schema.get_mut("allOf") {
        replace_leaf_conditions(all_of, false, false, &interned);
    }
    if let Some(properties) = schema.get_mut("properties")
        && let Some(entries) = properties.as_object_mut()
    {
        for entry in entries.values_mut() {
            replace_leaf_conditions(entry, false, false, &interned);
        }
    }
}

fn dedup_and_flatten_condition_definitions(
    schema: &mut Value,
    definition_origins: &mut BTreeMap<
        String,
        Vec<helm_schema_json_schema_minify::DefinitionOrigin>,
    >,
    suffix_addressed: &AHashSet<String>,
) {
    for _ in 0..8 {
        let deduped =
            dedup_private_condition_definitions(schema, definition_origins, suffix_addressed);
        let spliced =
            splice_single_use_condition_definitions(schema, definition_origins, suffix_addressed);
        if !deduped && !spliced {
            break;
        }
    }
}

fn dedup_private_condition_definitions(
    schema: &mut Value,
    definition_origins: &mut BTreeMap<
        String,
        Vec<helm_schema_json_schema_minify::DefinitionOrigin>,
    >,
    suffix_addressed: &AHashSet<String>,
) -> bool {
    let mut by_body: AHashMap<String, String> = AHashMap::new();
    let mut remap: AHashMap<String, String> = AHashMap::new();
    {
        let Some(definitions) = schema
            .get_mut(GENERATED_DEFINITIONS.as_str())
            .and_then(Value::as_object_mut)
        else {
            return false;
        };
        let mut names: Vec<String> = definitions
            .keys()
            .filter(|name| {
                is_private_condition_name(name) && !suffix_addressed.contains(name.as_str())
            })
            .cloned()
            .collect();
        names.sort();
        for name in names {
            let Some(body) = definitions.get(&name) else {
                continue;
            };
            let canonical = canonical_json_string(body);
            if let Some(existing) = by_body.get(&canonical) {
                remap.insert(
                    GENERATED_DEFINITIONS.reference(&name),
                    GENERATED_DEFINITIONS.reference(existing),
                );
                definitions.remove(&name);
                if let Some(removed_origins) = definition_origins.remove(&name) {
                    let target = definition_origins.entry(existing.clone()).or_default();
                    for origin in removed_origins {
                        if !target.contains(&origin) {
                            target.push(origin);
                        }
                    }
                }
            } else {
                by_body.insert(canonical, name);
            }
        }
    }
    if remap.is_empty() {
        return false;
    }
    rewrite_exact_refs(schema, &remap);
    true
}

fn rewrite_exact_refs(value: &mut Value, remap: &AHashMap<String, String>) {
    if let Some(object) = value.as_object_mut()
        && let Some(Value::String(reference)) = object.get_mut("$ref")
        && let Some(replacement) = remap.get(reference.as_str())
    {
        *reference = replacement.clone();
    }
    visit_subschemas_mut(value, ReferenceSiblings::Visit, &mut |child| {
        rewrite_exact_refs(child, remap);
    });
}

fn count_whole_definition_refs(schema: &Value) -> AHashMap<String, usize> {
    let mut counts: AHashMap<String, usize> = AHashMap::new();
    scan_whole_definition_refs(schema, &mut counts);
    counts
}

fn scan_whole_definition_refs(value: &Value, counts: &mut AHashMap<String, usize>) {
    if let Some(reference) = value.get("$ref").and_then(Value::as_str)
        && let Some((name, false)) = parse_generated_definition_ref(reference)
    {
        *counts.entry(name.into_owned()).or_insert(0) += 1;
    }
    visit_subschemas(value, ReferenceSiblings::Visit, &mut |child| {
        scan_whole_definition_refs(child, counts);
    });
}

fn body_references_name(body: &Value, target: &str) -> bool {
    let mut found = false;
    scan_body_references_name(body, target, &mut found);
    found
}

fn scan_body_references_name(value: &Value, target: &str, found: &mut bool) {
    if *found {
        return;
    }
    if let Some(reference) = value.get("$ref").and_then(Value::as_str)
        && let Some((name, _)) = parse_generated_definition_ref(reference)
        && name == target
    {
        *found = true;
        return;
    }
    visit_subschemas(value, ReferenceSiblings::Visit, &mut |child| {
        scan_body_references_name(child, target, found);
    });
}

fn is_pure_not_or_ref(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    object.len() == 1 && (object.contains_key("not") || object.contains_key("$ref"))
}

fn collect_spliceable_conditions(
    value: &Value,
    candidates: &AHashMap<String, Option<&'static str>>,
    selected: &mut BTreeSet<String>,
) {
    if let Some(object) = value.as_object() {
        for keyword in ["allOf", "anyOf"] {
            if let Some(items) = object.get(keyword).and_then(Value::as_array) {
                for item in items {
                    if let Some(name) = condition_junction_reference(item)
                        && let Some(&kind) = candidates.get(name.as_ref())
                        && (kind.is_none() || kind == Some(keyword))
                    {
                        selected.insert(name.into_owned());
                    }
                }
            }
        }
    }
    visit_subschemas(value, ReferenceSiblings::Visit, &mut |child| {
        collect_spliceable_conditions(child, candidates, selected);
    });
}

fn apply_condition_splices(value: &mut Value, extracted: &mut AHashMap<String, Value>) {
    if let Some(object) = value.as_object_mut() {
        for keyword in ["allOf", "anyOf"] {
            if let Some(items) = object.get_mut(keyword).and_then(Value::as_array_mut) {
                let mut pending = std::mem::take(items);
                pending.reverse();
                while let Some(item) = pending.pop() {
                    if let Some(name) = condition_junction_reference(&item)
                        && let Some(mut body) = extracted.remove(name.as_ref())
                    {
                        if let Some(children) = body.get_mut(keyword).and_then(Value::as_array_mut)
                        {
                            pending.extend(std::mem::take(children).into_iter().rev());
                            continue;
                        }
                        pending.push(body);
                        continue;
                    }
                    items.push(item);
                }
            }
        }
    }
    visit_subschemas_mut(value, ReferenceSiblings::Visit, &mut |child| {
        apply_condition_splices(child, extracted);
    });
}

fn splice_single_use_condition_definitions(
    schema: &mut Value,
    definition_origins: &mut BTreeMap<
        String,
        Vec<helm_schema_json_schema_minify::DefinitionOrigin>,
    >,
    suffix_addressed: &AHashSet<String>,
) -> bool {
    let counts = count_whole_definition_refs(schema);
    let mut candidates: AHashMap<String, Option<&'static str>> = AHashMap::new();
    if let Some(definitions) = schema
        .get(GENERATED_DEFINITIONS.as_str())
        .and_then(Value::as_object)
    {
        for (name, body) in definitions {
            if !is_private_condition_name(name)
                || suffix_addressed.contains(name.as_str())
                || counts.get(name.as_str()).copied() != Some(1)
                || body_references_name(body, name)
            {
                continue;
            }
            if let Some((keyword, _)) = pure_junction(body) {
                candidates.insert(name.clone(), Some(keyword));
            } else if is_pure_not_or_ref(body) {
                candidates.insert(name.clone(), None);
            }
        }
    }
    if candidates.is_empty() {
        return false;
    }

    let mut selected: BTreeSet<String> = BTreeSet::new();
    collect_spliceable_conditions(schema, &candidates, &mut selected);
    if selected.is_empty() {
        return false;
    }

    let mut extracted: AHashMap<String, Value> = AHashMap::with_capacity(selected.len());
    if let Some(definitions) = schema
        .get_mut(GENERATED_DEFINITIONS.as_str())
        .and_then(Value::as_object_mut)
    {
        for name in &selected {
            if let Some(body) = definitions.remove(name) {
                extracted.insert(name.clone(), body);
            }
        }
    }

    apply_condition_splices(schema, &mut extracted);

    // Restore any entry whose parent was itself removed before reaching its site, and drop spliced
    // names from `definition_origins`.
    let mut spliced_any = false;
    if let Some(definitions) = schema
        .get_mut(GENERATED_DEFINITIONS.as_str())
        .and_then(Value::as_object_mut)
    {
        for name in selected {
            if let Some(body) = extracted.remove(&name) {
                definitions.insert(name, body);
            } else {
                definition_origins.remove(&name);
                spliced_any = true;
            }
        }
    }
    spliced_any
}
