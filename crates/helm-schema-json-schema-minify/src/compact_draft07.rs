//! Algebraic and structural compaction for large Draft-07 schemas.
//!
//! Preserves exact Draft-07 validation semantics without introducing plain-name
//! `$id` fragment anchors. Runs on private (anonymous) definitions before
//! readable naming so both the readable schema and its bijectively shortened
//! Helm-ready form stay compact.

mod paths;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use ahash::{AHashMap, AHashSet};
use helm_schema_json_schema_walk::{
    DefinitionsKeyword, ReferenceSiblings, canonical_json_string, local_reference_fragment,
    parse_definition_reference, visit_subschemas, visit_subschemas_mut,
};
use serde_json::{Map, Value};

use crate::{
    DefinitionOrigin, existing_definition_names, extract_repeated_subschemas, has_reference_scope,
    next_planning_id, reference_schema,
};

/// Maximum JSON container depth allowed by inlining and distributive factoring,
/// keeping compacted schemas well below `serde_json`'s 128-level parser limit.
const MAX_JSON_DEPTH: usize = 96;

/// Maximum nested distributive factoring levels within one junction.
const MAX_DISTRIBUTIVE_DEPTH: usize = 6;

/// Estimated serialized byte cost of a single `#/definitions/<short>` `$ref` arm plus comma.
const REF_ARM_COST: usize = 28;

/// Definition count above which `minimize_schema` runs Draft-07 structural compaction.
pub(crate) const COMPACT_DEFINITION_THRESHOLD: usize = 1_000;

/// Factors property assertions before subtree extraction can hide their use sites.
pub(crate) fn compact_property_tests(schema: &mut Value) {
    if is_plain_draft07(schema)
        && let Some(pinned) = inspect_references(schema)
    {
        paths::compact(schema, &pinned);
    }
}

/// Compacts a large Draft-07 schema in place using exact boolean/structural
/// rewrites, unprofitable-definition inlining/splicing, repeated-subtree
/// extraction, and Re-Pair junction sharing.
///
/// Newly created private definitions are recorded in `anonymous` with empty
/// origin lists so readable naming assigns them stable names.
#[tracing::instrument(skip_all)]
pub(crate) fn compact(schema: &mut Value, anonymous: &mut BTreeMap<String, Vec<DefinitionOrigin>>) {
    if !is_plain_draft07(schema) {
        return;
    }
    let Some(suffix_referenced) = inspect_references(schema) else {
        return;
    };
    let mut private = private_definition_keys(anonymous, &suffix_referenced);
    if private.is_empty() {
        return;
    }

    let share_groups = suffix_referenced.is_empty() && !paths::has_scoped_child(schema);
    compact_assertions(schema, anonymous, &suffix_referenced, &mut private);
    if !share_groups {
        return;
    }
    share_guard_groups(schema, anonymous, &mut private);
    compact_assertions(schema, anonymous, &suffix_referenced, &mut private);
    share_guard_groups(schema, anonymous, &mut private);
    compact_junctions(schema, anonymous, &suffix_referenced, &mut private);
}

fn share_guard_groups(
    schema: &mut Value,
    anonymous: &mut BTreeMap<String, Vec<DefinitionOrigin>>,
    private: &mut BTreeSet<String>,
) {
    // Sharing a sub-conjunction exposes it as one predicate to every caller.
    for name in crate::junction_groups::share_groups(schema, 2) {
        anonymous.entry(name.clone()).or_default();
        private.insert(name);
    }
}

fn compact_assertions(
    schema: &mut Value,
    anonymous: &mut BTreeMap<String, Vec<DefinitionOrigin>>,
    suffix_referenced: &BTreeSet<String>,
    private: &mut BTreeSet<String>,
) {
    for _ in 0..2 {
        let mut changed = simplify_document(schema, suffix_referenced);
        changed |= dedup_private_definitions(schema, private);
        if inline_unprofitable_waves(schema, private, 4) {
            changed = true;
            dedup_private_definitions(schema, private);
        }
        if !changed {
            break;
        }
    }

    {
        let taken = std::mem::replace(schema, Value::Null);
        let (extracted, generated) = extract_repeated_subschemas(taken);
        *schema = extracted;
        if !generated.is_empty() {
            for id in generated {
                anonymous.entry(id.clone()).or_default();
                private.insert(id);
            }
            dedup_private_definitions(schema, private);
        }
    }

    compact_junctions(schema, anonymous, suffix_referenced, private);
}

fn compact_junctions(
    schema: &mut Value,
    anonymous: &mut BTreeMap<String, Vec<DefinitionOrigin>>,
    suffix_referenced: &BTreeSet<String>,
    private: &mut BTreeSet<String>,
) {
    repair_junction_pairs(schema, anonymous, private);
    crate::definition_graph::compact_with_canonical_junctions(schema, anonymous, true);

    simplify_document(schema, suffix_referenced);
    dedup_private_definitions(schema, private);
    if inline_unprofitable_waves(schema, private, 3) {
        dedup_private_definitions(schema, private);
    }

    prune_unused_private_definitions(schema, private);
}

pub(crate) fn can_share_predicates(schema: &Value) -> bool {
    is_plain_draft07(schema)
        && !paths::has_scoped_child(schema)
        && value_height(schema) <= MAX_JSON_DEPTH + 12
        && inspect_references(schema).is_some_and(|pinned| pinned.is_empty())
}

/// The replacement decisions only compare costs through the size of a negated reference.
pub(crate) fn shortened_cost(value: &Value) -> usize {
    const LIMIT: usize = 28;
    if value.get("$ref").is_some() {
        return 18;
    }
    let mut cost;
    match value {
        Value::Array(items) => {
            cost = 2;
            for item in items {
                cost += 1 + shortened_cost(item);
                if cost >= LIMIT {
                    return LIMIT;
                }
            }
        }
        Value::Object(object) => {
            cost = 1;
            for (key, child) in object {
                cost += key.len() + 4 + shortened_cost(child);
                if cost >= LIMIT {
                    return LIMIT;
                }
            }
        }
        Value::String(s) if s.len() >= LIMIT => return LIMIT,
        _ => return json_byte_len(value).min(LIMIT),
    }
    cost
}

fn is_plain_draft07(schema: &Value) -> bool {
    matches!(
        schema.get("$schema").and_then(Value::as_str),
        Some(
            "http://json-schema.org/draft-07/schema#" | "https://json-schema.org/draft-07/schema#"
        )
    ) && schema.get("$id").is_none()
        && schema.get("id").is_none()
        && schema
            .get("definitions")
            .and_then(Value::as_object)
            .is_some()
}

/// Verifies that every reference outside nested resources targets a root
/// `definitions` entry and collects definition names referenced with a pointer
/// suffix or sibling keywords (which must not be inlined or structurally rewritten).
fn inspect_references(schema: &Value) -> Option<BTreeSet<String>> {
    fn walk(
        node: &Value,
        is_root: bool,
        definitions: &Map<String, Value>,
        pinned: &mut BTreeSet<String>,
    ) -> bool {
        if !is_root && has_reference_scope(node) {
            return true;
        }
        if let Some(object) = node.as_object()
            && let Some(reference) = object.get("$ref").and_then(Value::as_str)
        {
            if local_reference_fragment(reference).is_none() {
                return false;
            }
            let Some(parsed) = parse_definition_reference(reference) else {
                return false;
            };
            if parsed.keyword != DefinitionsKeyword::Definitions
                || !definitions.contains_key(&parsed.name)
            {
                return false;
            }
            if !parsed.suffix.is_empty() || object.len() != 1 {
                pinned.insert(parsed.name);
            }
        }
        let mut ok = true;
        visit_subschemas(node, ReferenceSiblings::Visit, &mut |child| {
            if ok && !walk(child, false, definitions, pinned) {
                ok = false;
            }
        });
        ok
    }

    let definitions = schema.get("definitions").and_then(Value::as_object)?;
    let mut pinned = BTreeSet::new();
    walk(schema, true, definitions, &mut pinned).then_some(pinned)
}

fn private_definition_keys(
    anonymous: &BTreeMap<String, Vec<DefinitionOrigin>>,
    pinned: &BTreeSet<String>,
) -> BTreeSet<String> {
    anonymous
        .iter()
        .filter(|(name, origins)| origins.is_empty() && !pinned.contains(*name))
        .map(|(name, _)| name.clone())
        .collect()
}

fn pure_def_ref(value: &Value) -> Option<String> {
    let object = value.as_object()?;
    if object.len() != 1 {
        return None;
    }
    let reference = object.get("$ref")?.as_str()?;
    let parsed = parse_definition_reference(reference)?;
    (parsed.keyword == DefinitionsKeyword::Definitions && parsed.suffix.is_empty())
        .then_some(parsed.name)
}

fn is_true_schema(value: &Value) -> bool {
    value == &Value::Bool(true) || value.as_object().is_some_and(Map::is_empty)
}

fn is_false_schema(value: &Value) -> bool {
    value == &Value::Bool(false)
}

fn simplify_document(schema: &mut Value, pinned: &BTreeSet<String>) -> bool {
    let Some(root) = schema.as_object_mut() else {
        return false;
    };
    let mut changed = false;
    if !root.contains_key("$ref") && root.get("additionalProperties").is_some_and(is_true_schema) {
        root.remove("additionalProperties");
        changed = true;
    }
    let definitions = root.remove("definitions");
    visit_subschemas_mut(schema, ReferenceSiblings::Visit, &mut |child| {
        if !has_reference_scope(child) {
            changed |= simplify_node(child, false, 2);
        }
    });
    changed |= simplify_root_junctions(schema);
    if let Some(mut definitions) = definitions {
        if let Some(defs) = definitions.as_object_mut() {
            for (name, body) in defs.iter_mut() {
                if !pinned.contains(name) && !has_reference_scope(body) {
                    changed |= simplify_node(body, false, 2);
                }
            }
        }
        if let Some(root) = schema.as_object_mut() {
            root.insert("definitions".to_owned(), definitions);
        }
    }
    changed
}

fn simplify_root_junctions(schema: &mut Value) -> bool {
    let Some(object) = schema.as_object_mut() else {
        return false;
    };
    let mut changed = false;
    for (kw, other) in [("allOf", "anyOf"), ("anyOf", "allOf")] {
        if let Some(Value::Array(items)) = object.get_mut(kw) {
            let before_len = items.len();
            let (outcome, mutated) = simplify_junction_outcome(std::mem::take(items), kw, other, 2);
            match outcome {
                JunctionOutcome::Arms(arms) => {
                    changed |= mutated || arms.len() != before_len;
                    *items = arms;
                }
                JunctionOutcome::Const(constant) => {
                    *items = vec![constant];
                    changed = true;
                }
            }
        }
    }
    changed
}

fn simplify_node(node: &mut Value, is_root: bool, depth: usize) -> bool {
    if !is_root && has_reference_scope(node) {
        return false;
    }
    let Some(object) = node.as_object_mut() else {
        return false;
    };
    let mut changed = false;

    // Strip no-op `"additionalProperties": {}` or `true` in Draft-07.
    if !object.contains_key("$ref")
        && object
            .get("additionalProperties")
            .is_some_and(is_true_schema)
    {
        object.remove("additionalProperties");
        changed = true;
    }

    // Recurse into child subschemas.
    let child_depth = depth.saturating_add(2);
    visit_subschemas_mut(node, ReferenceSiblings::Visit, &mut |child| {
        changed |= simplify_node(child, false, child_depth);
    });

    // Double negation and constant negation.
    if simplify_not_shallow(node) {
        return true;
    }

    // Pure `if`/`then`/`else` algebraic rewrites (loop shallowly without re-walking children).
    while let Some(rewritten) = simplify_if_then_else(node) {
        *node = rewritten;
        changed = true;
        simplify_not_shallow(node);
        if let Some(cond) = node.get_mut("if") {
            simplify_junctions_shallow(cond, depth.saturating_add(2));
        }
        simplify_junctions_shallow(node, depth);
    }

    changed |= simplify_junctions_shallow(node, depth);
    changed
}

fn simplify_not_shallow(node: &mut Value) -> bool {
    if let Some(object) = node.as_object()
        && object.len() == 1
        && let Some(inner) = object.get("not")
    {
        if is_true_schema(inner) {
            *node = Value::Bool(false);
            return true;
        }
        if is_false_schema(inner) {
            *node = Value::Object(Map::new());
            return true;
        }
        if let Some(inner_obj) = inner.as_object()
            && inner_obj.len() == 1
            && let Some(double_inner) = inner_obj.get("not")
        {
            *node = double_inner.clone();
            return true;
        }
    }
    false
}

fn simplify_junctions_shallow(node: &mut Value, depth: usize) -> bool {
    let mut changed = false;
    for (kw, other) in [("allOf", "anyOf"), ("anyOf", "allOf")] {
        let has_kw = node
            .as_object()
            .and_then(|object| object.get(kw))
            .is_some_and(Value::is_array);
        if !has_kw {
            continue;
        }
        let sole = node.as_object().is_some_and(|object| object.len() == 1);
        let original = node
            .as_object_mut()
            .and_then(|object| object.get_mut(kw))
            .and_then(Value::as_array_mut)
            .map(std::mem::take)
            .unwrap_or_default();
        let before_len = original.len();
        let (outcome, mutated) =
            simplify_junction_outcome(original, kw, other, depth.saturating_add(2));
        match outcome {
            JunctionOutcome::Const(constant) => {
                if sole {
                    *node = constant;
                    return true;
                }
                if let Some(object) = node.as_object_mut() {
                    if (kw == "allOf" && is_true_schema(&constant))
                        || (kw == "anyOf" && is_false_schema(&constant))
                    {
                        object.remove(kw);
                        changed = true;
                    } else {
                        object.insert(kw.to_owned(), Value::Array(vec![constant]));
                        changed = true;
                    }
                }
            }
            JunctionOutcome::Arms(mut arms) => {
                if arms.len() == 1
                    && sole
                    && let Some(only) = arms.pop()
                {
                    *node = only;
                    return true;
                }
                if mutated || arms.len() != before_len {
                    changed = true;
                }
                if let Some(object) = node.as_object_mut() {
                    object.insert(kw.to_owned(), Value::Array(arms));
                }
            }
        }
    }
    changed
}

fn build_simplified_junction(items: Vec<Value>, kw: &str, other: &str, depth: usize) -> Value {
    match simplify_junction_outcome(items, kw, other, depth.saturating_add(2)).0 {
        JunctionOutcome::Const(constant) => constant,
        JunctionOutcome::Arms(mut arms) => {
            if arms.len() == 1 {
                arms.pop().unwrap_or_else(|| Value::Object(Map::new()))
            } else {
                Value::Object(Map::from_iter([(kw.to_owned(), Value::Array(arms))]))
            }
        }
    }
}

fn simplify_if_then_else(node: &Value) -> Option<Value> {
    let object = node.as_object()?;
    if !object.contains_key("if")
        || !object
            .keys()
            .all(|key| matches!(key.as_str(), "if" | "then" | "else"))
    {
        return None;
    }
    let cond = object.get("if")?;
    let then_branch = object.get("then");
    let else_branch = object.get("else");

    if is_true_schema(cond) {
        return Some(
            then_branch
                .cloned()
                .unwrap_or_else(|| Value::Object(Map::new())),
        );
    }
    if is_false_schema(cond) {
        return Some(
            else_branch
                .cloned()
                .unwrap_or_else(|| Value::Object(Map::new())),
        );
    }

    let then_true = then_branch.is_none_or(is_true_schema);
    let then_false = then_branch.is_some_and(is_false_schema);
    let else_true = else_branch.is_none_or(is_true_schema);
    let else_false = else_branch.is_some_and(is_false_schema);

    if then_true && else_true {
        return Some(Value::Object(Map::new()));
    }
    if then_false && else_false {
        return Some(Value::Bool(false));
    }
    if then_false && else_true {
        return Some(Value::Object(Map::from_iter([(
            "not".to_owned(),
            cond.clone(),
        )])));
    }
    if then_true && else_false {
        return Some(cond.clone());
    }
    if then_true && let Some(else_val) = else_branch {
        return Some(Value::Object(Map::from_iter([(
            "anyOf".to_owned(),
            Value::Array(vec![cond.clone(), else_val.clone()]),
        )])));
    }
    if then_false && let Some(else_val) = else_branch {
        return Some(Value::Object(Map::from_iter([(
            "allOf".to_owned(),
            Value::Array(vec![
                Value::Object(Map::from_iter([("not".to_owned(), cond.clone())])),
                else_val.clone(),
            ]),
        )])));
    }
    if else_false && let Some(then_val) = then_branch {
        return Some(Value::Object(Map::from_iter([(
            "allOf".to_owned(),
            Value::Array(vec![cond.clone(), then_val.clone()]),
        )])));
    }

    simplify_nested_if_then_else(cond, then_branch, else_branch)
}

fn simplify_nested_if_then_else(
    cond: &Value,
    then_branch: Option<&Value>,
    else_branch: Option<&Value>,
) -> Option<Value> {
    // `if A then (if B then T else E) else E` -> `if allOf[A, B] then T else E`.
    if let Some(then_obj) = then_branch.and_then(Value::as_object)
        && then_obj.contains_key("if")
        && then_obj
            .keys()
            .all(|key| matches!(key.as_str(), "if" | "then" | "else"))
        && branches_equal(then_obj.get("else"), else_branch)
        && let Some(inner_if) = then_obj.get("if")
    {
        let mut rebuilt = Map::new();
        rebuilt.insert(
            "if".to_owned(),
            Value::Object(Map::from_iter([(
                "allOf".to_owned(),
                Value::Array(vec![cond.clone(), inner_if.clone()]),
            )])),
        );
        if let Some(inner_then) = then_obj.get("then") {
            rebuilt.insert("then".to_owned(), inner_then.clone());
        }
        if let Some(else_val) = else_branch {
            rebuilt.insert("else".to_owned(), else_val.clone());
        }
        return Some(Value::Object(rebuilt));
    }

    // `if A then T else (if B then T else E)` -> `if anyOf[A, B] then T else E`.
    if let Some(else_obj) = else_branch.and_then(Value::as_object)
        && else_obj.contains_key("if")
        && else_obj
            .keys()
            .all(|key| matches!(key.as_str(), "if" | "then" | "else"))
        && branches_equal(else_obj.get("then"), then_branch)
        && let Some(inner_if) = else_obj.get("if")
    {
        let mut rebuilt = Map::new();
        rebuilt.insert(
            "if".to_owned(),
            Value::Object(Map::from_iter([(
                "anyOf".to_owned(),
                Value::Array(vec![cond.clone(), inner_if.clone()]),
            )])),
        );
        if let Some(then_val) = then_branch {
            rebuilt.insert("then".to_owned(), then_val.clone());
        }
        if let Some(inner_else) = else_obj.get("else") {
            rebuilt.insert("else".to_owned(), inner_else.clone());
        }
        return Some(Value::Object(rebuilt));
    }

    None
}

fn branches_equal(left: Option<&Value>, right: Option<&Value>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(a), Some(b)) => a == b,
        (Some(a), None) | (None, Some(a)) => is_true_schema(a),
    }
}

enum JunctionOutcome {
    Const(Value),
    Arms(Vec<Value>),
}

fn may_annotate(schema: &Value) -> bool {
    let Some(object) = schema.as_object() else {
        return false;
    };
    if object.contains_key("$ref") || !crate::assertion_keywords(object) {
        return true;
    }
    let mut annotated = false;
    visit_subschemas(schema, ReferenceSiblings::Skip, &mut |child| {
        annotated = annotated || may_annotate(child);
    });
    annotated
}

fn dedup_junction_arms(items: Vec<Value>, kw: &str) -> (JunctionOutcome, bool) {
    let all = kw == "allOf";
    let absorbing = if all { is_false_schema } else { is_true_schema };
    if items.iter().any(absorbing) {
        let before = items.len();
        let constant = if all {
            Value::Bool(false)
        } else {
            Value::Object(Map::new())
        };
        let mut annotated: Vec<_> = items.into_iter().filter(may_annotate).collect();
        if annotated.is_empty() {
            return (JunctionOutcome::Const(constant), true);
        }
        // A constant determines validity, but its siblings still carry documentation.
        annotated.push(constant);
        let changed = annotated.len() != before;
        return (JunctionOutcome::Arms(annotated), changed);
    }
    let mut mutated = false;
    let mut uniq = Vec::with_capacity(items.len());
    let mut seen = AHashSet::with_capacity(items.len());
    for item in items {
        if (all && is_true_schema(&item)) || (!all && is_false_schema(&item)) {
            mutated = true;
            continue;
        }
        let key = canonical_json_string(&item);
        if seen.insert(key) {
            uniq.push(item);
        } else {
            mutated = true;
        }
    }
    if uniq.is_empty() {
        return (
            JunctionOutcome::Const(if kw == "allOf" {
                Value::Object(Map::new())
            } else {
                Value::Bool(false)
            }),
            true,
        );
    }
    (JunctionOutcome::Arms(uniq), mutated)
}

fn fold_negated_arms(arms: Vec<Value>, kw: &str, other: &str, depth: usize) -> (Vec<Value>, bool) {
    let not_count = arms
        .iter()
        .filter(|item| {
            item.as_object()
                .is_some_and(|object| object.len() == 1 && object.contains_key("not"))
        })
        .count();
    if not_count < 2 {
        return (arms, false);
    }
    let mut nots = Vec::with_capacity(not_count);
    let mut rest = Vec::with_capacity(arms.len() - not_count + 1);
    for item in arms {
        if let Value::Object(mut object) = item {
            if object.len() == 1
                && let Some(inner) = object.remove("not")
            {
                nots.push(inner);
                continue;
            }
            rest.push(Value::Object(object));
        } else {
            rest.push(item);
        }
    }
    let inner = build_simplified_junction(nots, other, kw, depth.saturating_add(1));
    let mut combined = Value::Object(Map::from_iter([("not".to_owned(), inner)]));
    simplify_not_shallow(&mut combined);
    rest.push(combined);
    (rest, true)
}

fn simplify_junction_outcome(
    items: Vec<Value>,
    kw: &str,
    other: &str,
    depth: usize,
) -> (JunctionOutcome, bool) {
    let mut mutated = false;
    let mut flat = Vec::with_capacity(items.len());
    for mut item in items {
        if let Value::Object(ref mut child) = item
            && child.len() == 1
            && let Some(Value::Array(nested)) = child.get_mut(kw)
        {
            flat.append(nested);
            mutated = true;
        } else {
            flat.push(item);
        }
    }

    let (mut uniq, dedup_changed) = match dedup_junction_arms(flat, kw) {
        (JunctionOutcome::Const(constant), _) => return (JunctionOutcome::Const(constant), true),
        (JunctionOutcome::Arms(arms), changed) => (arms, changed),
    };
    mutated |= dedup_changed;

    let (folded, not_changed) = fold_negated_arms(uniq, kw, other, depth);
    uniq = folded;
    mutated |= not_changed;

    let len_before = uniq.len();
    if kw == "anyOf" {
        uniq = factor_single_property_wrappers_in_any_of(uniq, depth);
    } else {
        uniq = merge_object_wrappers_in_all_of(uniq, depth);
        uniq = merge_if_then_in_all_of(uniq, depth);
    }
    if uniq.len() != len_before {
        mutated = true;
    }

    if uniq.len() >= 2 {
        let before_dist = uniq.len();
        let (factored, dist_changed) =
            factor_distributive(uniq, kw, other, depth, MAX_DISTRIBUTIVE_DEPTH);
        uniq = factored;
        mutated |= dist_changed || uniq.len() != before_dist;
    }

    if !mutated {
        return (JunctionOutcome::Arms(uniq), false);
    }

    let (outcome, _) = dedup_junction_arms(uniq, kw);
    (outcome, true)
}

fn factor_single_property_wrappers_in_any_of(arms: Vec<Value>, depth: usize) -> Vec<Value> {
    type Sig = (Option<String>, Vec<String>, String);
    let mut groups: BTreeMap<Sig, Vec<Value>> = BTreeMap::new();
    let mut others = Vec::new();
    for arm in arms {
        if let Value::Object(ref object) = arm
            && object
                .keys()
                .all(|key| matches!(key.as_str(), "type" | "required" | "properties"))
            && let Some(props) = object.get("properties").and_then(Value::as_object)
            && props.len() == 1
            && let Some((prop_key, prop_val)) = props.iter().next()
            && object
                .get("type")
                .is_none_or(|value| value.as_str().is_some())
            && object.get("required").is_none_or(|value| {
                value
                    .as_array()
                    .is_some_and(|items| items.iter().all(Value::is_string))
            })
        {
            let type_name = object
                .get("type")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let mut required = object
                .get("required")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            required.sort();
            required.dedup();
            groups
                .entry((type_name, required, prop_key.clone()))
                .or_default()
                .push(prop_val.clone());
        } else {
            others.push(arm);
        }
    }
    for ((type_name, required, prop_key), mut values) in groups {
        let inner = if values.len() == 1 {
            values.pop().unwrap_or_else(|| Value::Object(Map::new()))
        } else {
            build_simplified_junction(values, "anyOf", "allOf", depth.saturating_add(2))
        };
        let mut wrapper = Map::new();
        wrapper.insert(
            "properties".to_owned(),
            Value::Object(Map::from_iter([(prop_key, inner)])),
        );
        if !required.is_empty() {
            wrapper.insert(
                "required".to_owned(),
                Value::Array(required.into_iter().map(Value::String).collect()),
            );
        }
        if let Some(type_name) = type_name {
            wrapper.insert("type".to_owned(), Value::String(type_name));
        }
        others.push(Value::Object(wrapper));
    }
    others
}

fn merge_object_wrappers_in_all_of(arms: Vec<Value>, depth: usize) -> Vec<Value> {
    let mut by_type: BTreeMap<Option<String>, Vec<Map<String, Value>>> = BTreeMap::new();
    let mut others = Vec::new();
    for arm in arms {
        if let Value::Object(object) = arm {
            let pure_object_wrapper = !object.is_empty()
                && object
                    .keys()
                    .all(|key| matches!(key.as_str(), "type" | "required" | "properties"))
                && object
                    .get("type")
                    .is_none_or(|value| value.as_str() == Some("object"))
                && object.get("properties").is_none_or(Value::is_object)
                && object.get("required").is_none_or(|value| {
                    value
                        .as_array()
                        .is_some_and(|items| items.iter().all(Value::is_string))
                });
            if pure_object_wrapper {
                let type_key = object
                    .get("type")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                by_type.entry(type_key).or_default().push(object);
            } else {
                others.push(Value::Object(object));
            }
        } else {
            others.push(arm);
        }
    }
    for (type_key, mut group) in by_type {
        if group.len() == 1 {
            if let Some(only) = group.pop() {
                others.push(Value::Object(only));
            }
            continue;
        }
        let mut merged_required = BTreeSet::new();
        let mut merged_props: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        for mut object in group {
            if let Some(Value::Array(reqs)) = object.remove("required") {
                for req in reqs {
                    if let Value::String(name) = req {
                        merged_required.insert(name);
                    }
                }
            }
            if let Some(Value::Object(props)) = object.remove("properties") {
                for (key, value) in props {
                    merged_props.entry(key).or_default().push(value);
                }
            }
        }
        let mut merged = Map::new();
        if !merged_props.is_empty() {
            let mut props_map = Map::new();
            for (key, mut values) in merged_props {
                let value = if values.len() == 1 {
                    values.pop().unwrap_or_else(|| Value::Object(Map::new()))
                } else {
                    build_simplified_junction(values, "allOf", "anyOf", depth.saturating_add(2))
                };
                props_map.insert(key, value);
            }
            merged.insert("properties".to_owned(), Value::Object(props_map));
        }
        if !merged_required.is_empty() {
            merged.insert(
                "required".to_owned(),
                Value::Array(merged_required.into_iter().map(Value::String).collect()),
            );
        }
        if let Some(type_name) = type_key {
            merged.insert("type".to_owned(), Value::String(type_name));
        }
        others.push(Value::Object(merged));
    }
    others
}

fn merge_if_then_in_all_of(arms: Vec<Value>, depth: usize) -> Vec<Value> {
    let mut by_if: BTreeMap<String, (Value, Vec<Value>)> = BTreeMap::new();
    let mut others = Vec::new();
    for arm in arms {
        if let Value::Object(mut object) = arm {
            if object.len() == 2
                && object.contains_key("if")
                && object.contains_key("then")
                && let (Some(cond), Some(then_val)) = (object.remove("if"), object.remove("then"))
            {
                let key = canonical_json_string(&cond);
                by_if
                    .entry(key)
                    .or_insert_with(|| (cond, Vec::new()))
                    .1
                    .push(then_val);
                continue;
            }
            others.push(Value::Object(object));
        } else {
            others.push(arm);
        }
    }
    if by_if.is_empty() {
        return others;
    }

    let mut by_then: BTreeMap<String, (Value, Vec<Value>)> = BTreeMap::new();
    for (_, (cond, mut thens)) in by_if {
        let then_val = if thens.len() == 1 {
            thens.pop().unwrap_or_else(|| Value::Object(Map::new()))
        } else {
            build_simplified_junction(thens, "allOf", "anyOf", depth.saturating_add(2))
        };
        let key = canonical_json_string(&then_val);
        by_then
            .entry(key)
            .or_insert_with(|| (then_val, Vec::new()))
            .1
            .push(cond);
    }

    for (_, (then_val, mut conds)) in by_then {
        let cond = if conds.len() == 1 {
            conds.pop().unwrap_or_else(|| Value::Object(Map::new()))
        } else {
            build_simplified_junction(conds, "anyOf", "allOf", depth.saturating_add(2))
        };
        let mut clause = Value::Object(Map::from_iter([
            ("if".to_owned(), cond),
            ("then".to_owned(), then_val),
        ]));
        if let Some(rewritten) = simplify_if_then_else(&clause) {
            clause = rewritten;
            simplify_not_shallow(&mut clause);
            simplify_junctions_shallow(&mut clause, depth);
        }
        others.push(clause);
    }
    others
}

fn split_and_subsume_arms(arms: &[Value], inner: &str) -> (Vec<Vec<(String, Value)>>, Vec<usize>) {
    let mut parts_per_arm: Vec<Vec<(String, Value)>> = Vec::with_capacity(arms.len());
    for arm in arms {
        let raw_slice: &[Value] = if let Some(object) = arm.as_object()
            && object.len() == 1
            && let Some(Value::Array(nested)) = object.get(inner)
            && !nested.is_empty()
        {
            nested.as_slice()
        } else {
            std::slice::from_ref(arm)
        };
        let mut seen = AHashSet::with_capacity(raw_slice.len());
        let mut parts = Vec::with_capacity(raw_slice.len());
        for part in raw_slice {
            let key = canonical_json_string(part);
            if seen.insert(key.clone()) {
                parts.push((key, part.clone()));
            }
        }
        parts_per_arm.push(parts);
    }

    let mut order: Vec<usize> = (0..arms.len()).collect();
    order.sort_by_key(|&index| (parts_per_arm.get(index).map_or(0, Vec::len), index));

    let mut kept_indices: Vec<usize> = Vec::with_capacity(arms.len());
    let mut kept_sets: Vec<AHashSet<&str>> = Vec::with_capacity(arms.len());
    let exact_dedup_only = arms.len() > 256;
    let mut seen_exact: AHashSet<Vec<&str>> = AHashSet::new();

    for index in order {
        let Some(parts) = parts_per_arm.get(index) else {
            continue;
        };
        if exact_dedup_only {
            let mut sorted: Vec<&str> = parts.iter().map(|(key, _)| key.as_str()).collect();
            sorted.sort_unstable();
            if seen_exact.insert(sorted) {
                kept_indices.push(index);
            }
        } else {
            let set: AHashSet<&str> = parts.iter().map(|(key, _)| key.as_str()).collect();
            if kept_sets.iter().any(|smaller| smaller.is_subset(&set)) {
                continue;
            }
            kept_indices.push(index);
            kept_sets.push(set);
        }
    }

    (parts_per_arm, kept_indices)
}

struct FactorContext<'a> {
    outer: &'a str,
    inner: &'a str,
    depth: usize,
    max_levels: usize,
}

fn build_factored_group(
    parts_per_arm: &[Vec<(String, Value)>],
    kept_indices: &[usize],
    group_positions: &[usize],
    element_by_key: &AHashMap<&str, &Value>,
    ctx: &FactorContext<'_>,
) -> Option<Value> {
    let &first_arm_index = group_positions
        .first()
        .and_then(|&pos| kept_indices.get(pos))?;
    let mut common_keys: BTreeSet<&str> = parts_per_arm
        .get(first_arm_index)
        .into_iter()
        .flatten()
        .map(|(key, _)| key.as_str())
        .collect();
    for &pos in group_positions.iter().skip(1) {
        if let Some(&arm_index) = kept_indices.get(pos)
            && let Some(parts) = parts_per_arm.get(arm_index)
        {
            let arm_keys: AHashSet<&str> = parts.iter().map(|(key, _)| key.as_str()).collect();
            common_keys.retain(|key| arm_keys.contains(key));
        }
    }

    let common_values: Vec<Value> = common_keys
        .iter()
        .filter_map(|key| element_by_key.get(key).map(|value| (*value).clone()))
        .collect();

    let mut remaining_arms = Vec::with_capacity(group_positions.len());
    let mut absorbed = false;
    for &pos in group_positions {
        let Some(&arm_index) = kept_indices.get(pos) else {
            continue;
        };
        let Some(parts) = parts_per_arm.get(arm_index) else {
            continue;
        };
        let mut rest: Vec<Value> = parts
            .iter()
            .filter(|(key, _)| !common_keys.contains(key.as_str()))
            .map(|(_, value)| value.clone())
            .collect();
        if rest.is_empty() {
            absorbed = true;
            break;
        }
        remaining_arms.push(if rest.len() == 1 {
            rest.pop().unwrap_or_else(|| Value::Object(Map::new()))
        } else {
            Value::Object(Map::from_iter([(ctx.inner.to_owned(), Value::Array(rest))]))
        });
    }

    Some(if absorbed {
        if common_values.len() == 1 {
            common_values
                .into_iter()
                .next()
                .unwrap_or_else(|| Value::Object(Map::new()))
        } else {
            Value::Object(Map::from_iter([(
                ctx.inner.to_owned(),
                Value::Array(common_values),
            )]))
        }
    } else {
        let (mut factored_rem, _) = factor_distributive(
            remaining_arms,
            ctx.outer,
            ctx.inner,
            ctx.depth.saturating_add(4),
            ctx.max_levels.saturating_sub(1),
        );
        let rem_node = if factored_rem.len() == 1 {
            factored_rem
                .pop()
                .unwrap_or_else(|| Value::Object(Map::new()))
        } else {
            Value::Object(Map::from_iter([(
                ctx.outer.to_owned(),
                Value::Array(factored_rem),
            )]))
        };
        let mut inner_arms = common_values;
        inner_arms.push(rem_node);
        Value::Object(Map::from_iter([(
            ctx.inner.to_owned(),
            Value::Array(inner_arms),
        )]))
    })
}

fn finish_unfactored(
    arms: Vec<Value>,
    kept_indices: &[usize],
    subsumed: bool,
) -> (Vec<Value>, bool) {
    if !subsumed {
        return (arms, false);
    }
    (
        kept_indices
            .iter()
            .filter_map(|&index| arms.get(index).cloned())
            .collect(),
        true,
    )
}

/// Distributive factoring and subsumption for `outer` (`allOf`/`anyOf`) over
/// `inner` (`anyOf`/`allOf`).
fn factor_distributive(
    arms: Vec<Value>,
    outer: &str,
    inner: &str,
    depth: usize,
    max_levels: usize,
) -> (Vec<Value>, bool) {
    // Fast skip: if no arm is a sole `inner` junction, neither subsumption nor
    // distributive factoring can combine any arms (arms are already deduped).
    if !arms.iter().any(|arm| {
        arm.as_object().is_some_and(|object| {
            object.len() == 1
                && object
                    .get(inner)
                    .and_then(Value::as_array)
                    .is_some_and(|nested| !nested.is_empty())
        })
    }) {
        return (arms, false);
    }
    let orig_len = arms.len();
    let (parts_per_arm, kept_indices) = split_and_subsume_arms(&arms, inner);
    let subsumed = kept_indices.len() != orig_len;
    let max_arm_height = kept_indices
        .iter()
        .filter_map(|&index| arms.get(index))
        .map(value_height)
        .max()
        .unwrap_or(0);
    if kept_indices.len() <= 1
        || max_levels == 0
        || depth.saturating_add(4).saturating_add(max_arm_height) > MAX_JSON_DEPTH
    {
        return finish_unfactored(arms, &kept_indices, subsumed);
    }

    let mut occurrences: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    let mut element_by_key: AHashMap<&str, &Value> = AHashMap::new();
    for (pos, &arm_index) in kept_indices.iter().enumerate() {
        let Some(parts) = parts_per_arm.get(arm_index) else {
            continue;
        };
        for (key, value) in parts {
            occurrences.entry(key.as_str()).or_default().push(pos);
            element_by_key.entry(key.as_str()).or_insert(value);
        }
    }

    let mut best: Option<(&str, usize)> = None;
    for (key, positions) in &occurrences {
        if positions.len() >= 2 {
            let gross = (positions.len() - 1).saturating_mul(key.len() + 1);
            if gross > 16 && best.is_none_or(|(_, best_score)| gross > best_score) {
                best = Some((key, gross));
            }
        }
    }

    let Some((best_key, _)) = best else {
        return finish_unfactored(arms, &kept_indices, subsumed);
    };
    let Some(group_positions) = occurrences.get(best_key) else {
        return (arms, false);
    };
    let ctx = FactorContext {
        outer,
        inner,
        depth,
        max_levels,
    };
    let Some(factored) = build_factored_group(
        &parts_per_arm,
        &kept_indices,
        group_positions,
        &element_by_key,
        &ctx,
    ) else {
        return (arms, false);
    };

    let group_set: AHashSet<usize> = group_positions.iter().copied().collect();
    let other_arms: Vec<Value> = kept_indices
        .iter()
        .enumerate()
        .filter(|(pos, _)| !group_set.contains(pos))
        .filter_map(|(_, &arm_index)| arms.get(arm_index).cloned())
        .collect();

    let mut result = vec![factored];
    if !other_arms.is_empty() {
        result.extend(factor_distributive(other_arms, outer, inner, depth, max_levels).0);
    }
    (result, true)
}

fn dedup_private_definitions(schema: &mut Value, private: &BTreeSet<String>) -> bool {
    let Some(defs) = schema.get("definitions").and_then(Value::as_object) else {
        return false;
    };
    let mut by_canonical: AHashMap<String, String> = AHashMap::new();
    let mut remap: HashMap<String, String> = HashMap::new();

    // Seed with non-private definitions first so private duplicates merge into them.
    for (name, body) in defs {
        if !private.contains(name) {
            by_canonical
                .entry(canonical_json_string(body))
                .or_insert_with(|| name.clone());
        }
    }

    for (name, body) in defs {
        if !private.contains(name) {
            continue;
        }
        if let Some(target) = pure_def_ref(body)
            && target != *name
            && defs.contains_key(&target)
        {
            remap.insert(name.clone(), target);
            continue;
        }
        let key = canonical_json_string(body);
        if let Some(existing) = by_canonical.get(&key) {
            remap.insert(name.clone(), existing.clone());
        } else {
            by_canonical.insert(key, name.clone());
        }
    }

    if remap.is_empty() {
        return false;
    }

    // Resolve alias chains safely without looping on cycles.
    let mut resolved = HashMap::with_capacity(remap.len());
    for start in remap.keys() {
        let mut current = start.as_str();
        let mut seen = HashSet::new();
        while let Some(next) = remap.get(current) {
            if !seen.insert(current) {
                break;
            }
            current = next.as_str();
        }
        if current != start {
            resolved.insert(start.clone(), current.to_owned());
        }
    }
    if resolved.is_empty() {
        return false;
    }

    if let Some(defs) = schema.get_mut("definitions").and_then(Value::as_object_mut) {
        for removed in resolved.keys() {
            defs.remove(removed);
        }
    }
    rewrite_def_refs(schema, &resolved);
    true
}

fn rewrite_def_refs(node: &mut Value, remap: &HashMap<String, String>) {
    if let Some(target) = pure_def_ref(node)
        && let Some(replacement) = remap.get(&target)
        && let Some(object) = node.as_object_mut()
    {
        object.insert(
            "$ref".to_owned(),
            Value::String(DefinitionsKeyword::Definitions.reference(replacement)),
        );
        return;
    }
    visit_subschemas_mut(node, ReferenceSiblings::Visit, &mut |child| {
        if !has_reference_scope(child) {
            rewrite_def_refs(child, remap);
        }
    });
}

#[derive(Default)]
struct DefUsage {
    total: AHashMap<String, usize>,
    in_all_of: AHashMap<String, usize>,
    in_any_of: AHashMap<String, usize>,
    max_site_depth: AHashMap<String, usize>,
}

fn collect_usage(schema: &Value) -> DefUsage {
    fn walk(node: &Value, depth: usize, is_root: bool, usage: &mut DefUsage) {
        if !is_root && has_reference_scope(node) {
            return;
        }
        if let Some(object) = node.as_object() {
            if let Some(reference) = object.get("$ref").and_then(Value::as_str)
                && let Some(parsed) = parse_definition_reference(reference)
                && parsed.keyword == DefinitionsKeyword::Definitions
            {
                *usage.total.entry(parsed.name.clone()).or_insert(0) += 1;
                let entry = usage.max_site_depth.entry(parsed.name).or_insert(0);
                if depth > *entry {
                    *entry = depth;
                }
            }
            if let Some(items) = object.get("allOf").and_then(Value::as_array) {
                for item in items {
                    if let Some(name) = pure_def_ref(item) {
                        *usage.in_all_of.entry(name).or_insert(0) += 1;
                    }
                }
            }
            if let Some(items) = object.get("anyOf").and_then(Value::as_array) {
                for item in items {
                    if let Some(name) = pure_def_ref(item) {
                        *usage.in_any_of.entry(name).or_insert(0) += 1;
                    }
                }
            }
        }
        let next_depth = depth.saturating_add(2);
        visit_subschemas(node, ReferenceSiblings::Visit, &mut |child| {
            walk(child, next_depth, false, usage);
        });
    }

    let mut usage = DefUsage::default();
    walk(schema, 0, true, &mut usage);
    usage
}

fn value_height(value: &Value) -> usize {
    match value {
        Value::Object(map) => 1 + map.values().map(value_height).max().unwrap_or(0),
        Value::Array(items) => 1 + items.iter().map(value_height).max().unwrap_or(0),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => 0,
    }
}

fn direct_def_refs(node: &Value, out: &mut AHashSet<String>) {
    if let Some(name) = pure_def_ref(node) {
        out.insert(name);
        return;
    }
    visit_subschemas(node, ReferenceSiblings::Visit, &mut |child| {
        if !has_reference_scope(child) {
            direct_def_refs(child, out);
        }
    });
}

fn cyclic_definitions(defs: &Map<String, Value>) -> AHashSet<String> {
    let mut adj: AHashMap<&str, Vec<&str>> = AHashMap::with_capacity(defs.len());
    for (name, body) in defs {
        let mut refs = AHashSet::new();
        direct_def_refs(body, &mut refs);
        let targets = refs
            .into_iter()
            .filter_map(|target| defs.get_key_value(&target).map(|(key, _)| key.as_str()))
            .collect();
        adj.insert(name.as_str(), targets);
    }

    // Iterative Tarjan SCC to identify cyclic definitions (including self-loops).
    let mut index_counter = 0usize;
    let mut indices: AHashMap<&str, usize> = AHashMap::new();
    let mut lowlink: AHashMap<&str, usize> = AHashMap::new();
    let mut on_stack: AHashSet<&str> = AHashSet::new();
    let mut stack: Vec<&str> = Vec::new();
    let mut cyclic: AHashSet<String> = AHashSet::new();

    for start in defs.keys() {
        if indices.contains_key(start.as_str()) {
            continue;
        }
        let mut call_stack: Vec<(&str, usize)> = vec![(start.as_str(), 0)];
        while let Some((node, edge_idx)) = call_stack.last_mut() {
            let node_str = *node;
            if *edge_idx == 0 && !indices.contains_key(node_str) {
                indices.insert(node_str, index_counter);
                lowlink.insert(node_str, index_counter);
                index_counter += 1;
                stack.push(node_str);
                on_stack.insert(node_str);
            }
            let neighbors = adj.get(node_str).map_or(&[][..], Vec::as_slice);
            if let Some(&next) = neighbors.get(*edge_idx) {
                *edge_idx += 1;
                if !indices.contains_key(next) {
                    call_stack.push((next, 0));
                } else if on_stack.contains(next) {
                    let next_idx = indices.get(next).copied().unwrap_or(usize::MAX);
                    if let Some(low) = lowlink.get_mut(node_str)
                        && next_idx < *low
                    {
                        *low = next_idx;
                    }
                }
            } else {
                let finished = node_str;
                call_stack.pop();
                let finished_low = lowlink.get(finished).copied().unwrap_or(usize::MAX);
                if let Some((parent, _)) = call_stack.last()
                    && let Some(parent_low) = lowlink.get_mut(*parent)
                    && finished_low < *parent_low
                {
                    *parent_low = finished_low;
                }
                if indices.get(finished).copied() == Some(finished_low) {
                    let mut component = Vec::new();
                    while let Some(member) = stack.pop() {
                        on_stack.remove(member);
                        component.push(member);
                        if member == finished {
                            break;
                        }
                    }
                    let is_cycle = component.len() > 1
                        || (component.len() == 1
                            && adj
                                .get(finished)
                                .is_some_and(|targets| targets.contains(&finished)));
                    if is_cycle {
                        for member in component {
                            cyclic.insert(member.to_owned());
                        }
                    }
                }
            }
        }
    }
    cyclic
}

/// Allocation-free estimate of compact JSON byte length for inlining cost comparisons.
fn json_byte_len(value: &Value) -> usize {
    match value {
        Value::Null | Value::Bool(true) => 4,
        Value::Bool(false) => 5,
        Value::Number(num) => num.to_string().len(),
        Value::String(text) => text.len() + 2,
        Value::Array(items) => {
            2 + items.len().saturating_sub(1) + items.iter().map(json_byte_len).sum::<usize>()
        }
        Value::Object(map) => {
            2 + map.len().saturating_sub(1)
                + map
                    .iter()
                    .map(|(key, val)| key.len() + 3 + json_byte_len(val))
                    .sum::<usize>()
        }
    }
}

fn inline_unprofitable_waves(
    schema: &mut Value,
    private: &BTreeSet<String>,
    max_waves: usize,
) -> bool {
    let cyclic = schema
        .get("definitions")
        .and_then(Value::as_object)
        .map(cyclic_definitions)
        .unwrap_or_default();
    let mut any_changed = false;
    for _ in 0..max_waves {
        if !inline_unprofitable_definitions(schema, private, &cyclic) {
            break;
        }
        any_changed = true;
    }
    any_changed
}

fn inline_unprofitable_definitions(
    schema: &mut Value,
    private: &BTreeSet<String>,
    cyclic: &AHashSet<String>,
) -> bool {
    let usage = collect_usage(schema);
    let mut removed_zero = false;
    if let Some(defs) = schema.get_mut("definitions").and_then(Value::as_object_mut) {
        let zero_keys: Vec<String> = defs
            .keys()
            .filter(|name| {
                private.contains(*name) && usage.total.get(*name).copied().unwrap_or(0) == 0
            })
            .cloned()
            .collect();
        for key in zero_keys {
            defs.remove(&key);
            removed_zero = true;
        }
    }

    let Some(defs) = schema.get("definitions").and_then(Value::as_object) else {
        return removed_zero;
    };

    let mut candidates: Vec<String> = Vec::new();
    for (name, body) in defs {
        if !private.contains(name) || cyclic.contains(name) {
            continue;
        }
        let uses = usage.total.get(name).copied().unwrap_or(0);
        if uses == 0 {
            continue;
        }
        let max_depth = usage.max_site_depth.get(name).copied().unwrap_or(0);
        if max_depth.saturating_add(value_height(body)) > MAX_JSON_DEPTH {
            continue;
        }
        if uses == 1 {
            candidates.push(name.clone());
            continue;
        }
        let body_len = json_byte_len(body);
        let def_cost = body_len + 7 + REF_ARM_COST.saturating_mul(uses);
        let spliced_cost = if let Some(object) = body.as_object()
            && object.len() == 1
        {
            if object.get("allOf").is_some_and(Value::is_array) {
                let inner_len = body_len.saturating_sub(11);
                let same = usage.in_all_of.get(name).copied().unwrap_or(0);
                let other = uses.saturating_sub(same);
                inner_len
                    .saturating_mul(same)
                    .saturating_add(body_len.saturating_mul(other))
            } else if object.get("anyOf").is_some_and(Value::is_array) {
                let inner_len = body_len.saturating_sub(11);
                let same = usage.in_any_of.get(name).copied().unwrap_or(0);
                let other = uses.saturating_sub(same);
                inner_len
                    .saturating_mul(same)
                    .saturating_add(body_len.saturating_mul(other))
            } else {
                body_len.saturating_mul(uses)
            }
        } else {
            body_len.saturating_mul(uses)
        };
        if spliced_cost <= def_cost {
            candidates.push(name.clone());
        }
    }

    if candidates.is_empty() {
        return removed_zero;
    }

    // Choose an independent set in the reference graph so one substitution pass
    // can never leave a dangling `$ref` into another member removed in the same wave.
    let mut wave_names: AHashSet<String> = AHashSet::new();
    let mut referenced_by_wave: AHashSet<String> = AHashSet::new();
    for name in candidates {
        if referenced_by_wave.contains(&name) {
            continue;
        }
        let Some(body) = defs.get(&name) else {
            continue;
        };
        let mut refs = AHashSet::new();
        direct_def_refs(body, &mut refs);
        if !refs.contains(&name) && !refs.iter().any(|target| wave_names.contains(target)) {
            referenced_by_wave.extend(refs);
            wave_names.insert(name);
        }
    }

    if wave_names.is_empty() {
        return removed_zero;
    }

    let mut wave_bodies: AHashMap<String, Value> = AHashMap::with_capacity(wave_names.len());
    if let Some(defs) = schema.get_mut("definitions").and_then(Value::as_object_mut) {
        for name in &wave_names {
            if let Some(body) = defs.remove(name) {
                wave_bodies.insert(name.clone(), body);
            }
        }
    }
    substitute_and_splice(schema, &wave_bodies, true);
    true
}

fn substitute_and_splice(node: &mut Value, bodies: &AHashMap<String, Value>, is_root: bool) {
    if !is_root && has_reference_scope(node) {
        return;
    }
    if let Some(name) = pure_def_ref(node)
        && let Some(replacement) = bodies.get(&name)
    {
        node.clone_from(replacement);
        return;
    }
    visit_subschemas_mut(node, ReferenceSiblings::Visit, &mut |child| {
        substitute_and_splice(child, bodies, false);
    });
    if let Some(object) = node.as_object_mut() {
        for kw in ["allOf", "anyOf"] {
            if let Some(Value::Array(items)) = object.get_mut(kw)
                && items.iter().any(|item| {
                    item.as_object().is_some_and(|child| {
                        child.len() == 1 && child.get(kw).is_some_and(Value::is_array)
                    })
                })
            {
                let mut rebuilt = Vec::with_capacity(items.len());
                for mut item in std::mem::take(items) {
                    if let Value::Object(ref mut child) = item
                        && child.len() == 1
                        && let Some(Value::Array(nested)) = child.get_mut(kw)
                    {
                        rebuilt.append(nested);
                    } else {
                        rebuilt.push(item);
                    }
                }
                *items = rebuilt;
            }
        }
    }
}

#[derive(Default)]
struct PairInterner {
    ids: AHashMap<String, u32>,
    keys: Vec<String>,
    values: Vec<Value>,
}

impl PairInterner {
    fn intern(&mut self, value: &Value) -> u32 {
        let key = canonical_json_string(value);
        if let Some(&id) = self.ids.get(&key) {
            return id;
        }
        let id = u32::try_from(self.keys.len()).unwrap_or(u32::MAX);
        self.ids.insert(key.clone(), id);
        self.keys.push(key);
        self.values.push(value.clone());
        id
    }
}

fn repair_junction_pairs(
    schema: &mut Value,
    anonymous: &mut BTreeMap<String, Vec<DefinitionOrigin>>,
    private: &mut BTreeSet<String>,
) {
    let mut existing = existing_definition_names(schema, DefinitionsKeyword::Definitions);
    let mut next_id = 1usize;

    for _ in 0..3 {
        let mut interner = PairInterner::default();
        let mut pair_counts: AHashMap<(u8, u32, u32), usize> = AHashMap::new();

        scan_junction_pairs(schema, true, &mut interner, &mut pair_counts);

        let mut ranked: Vec<((u8, u32, u32), usize)> = pair_counts
            .into_iter()
            .filter(|((_, left, right), count)| {
                if *count < 3 {
                    return false;
                }
                let left_len = interner.keys.get(*left as usize).map_or(0, String::len);
                let right_len = interner.keys.get(*right as usize).map_or(0, String::len);
                let pair_bytes = left_len + right_len + 1;
                let saved = pair_bytes
                    .saturating_sub(REF_ARM_COST)
                    .saturating_mul(*count);
                let overhead = left_len + right_len + 22;
                saved > overhead
            })
            .collect();
        ranked.sort_unstable_by(|(left_key, left_count), (right_key, right_count)| {
            right_count.cmp(left_count).then_with(|| {
                let left_s = (
                    left_key.0,
                    interner.keys.get(left_key.1 as usize).map(String::as_str),
                    interner.keys.get(left_key.2 as usize).map(String::as_str),
                );
                let right_s = (
                    right_key.0,
                    interner.keys.get(right_key.1 as usize).map(String::as_str),
                    interner.keys.get(right_key.2 as usize).map(String::as_str),
                );
                left_s.cmp(&right_s)
            })
        });

        let mut chosen_all_of: BTreeMap<(String, String), Value> = BTreeMap::new();
        let mut chosen_any_of: BTreeMap<(String, String), Value> = BTreeMap::new();
        let mut new_defs: Vec<(String, Value)> = Vec::new();
        let mut used_elements: AHashSet<(u8, u32)> = AHashSet::new();

        for ((kw_tag, left_id, right_id), _) in ranked {
            if used_elements.contains(&(kw_tag, left_id))
                || used_elements.contains(&(kw_tag, right_id))
            {
                continue;
            }
            let (Some(left_key), Some(right_key), Some(left_val), Some(right_val)) = (
                interner.keys.get(left_id as usize),
                interner.keys.get(right_id as usize),
                interner.values.get(left_id as usize),
                interner.values.get(right_id as usize),
            ) else {
                continue;
            };
            used_elements.insert((kw_tag, left_id));
            used_elements.insert((kw_tag, right_id));

            let (id, following) = next_planning_id(&existing, next_id);
            existing.insert(id.clone());
            next_id = following;
            anonymous.entry(id.clone()).or_default();
            private.insert(id.clone());

            let kw = if kw_tag == 0 { "allOf" } else { "anyOf" };
            let body = Value::Object(Map::from_iter([(
                kw.to_owned(),
                Value::Array(vec![left_val.clone(), right_val.clone()]),
            )]));
            new_defs.push((id.clone(), body));
            let reference = reference_schema(&id, DefinitionsKeyword::Definitions);
            if kw_tag == 0 {
                chosen_all_of.insert((left_key.clone(), right_key.clone()), reference);
            } else {
                chosen_any_of.insert((left_key.clone(), right_key.clone()), reference);
            }
        }

        if new_defs.is_empty() {
            break;
        }

        let new_def_names: AHashSet<String> =
            new_defs.iter().map(|(name, _)| name.clone()).collect();
        apply_pair_replacements(schema, true, &chosen_all_of, &chosen_any_of, &new_def_names);
        if let Some(defs) = schema.get_mut("definitions").and_then(Value::as_object_mut) {
            for (name, body) in new_defs {
                defs.insert(name, body);
            }
        }
    }
}

fn scan_junction_pairs(
    node: &Value,
    is_root: bool,
    interner: &mut PairInterner,
    counts: &mut AHashMap<(u8, u32, u32), usize>,
) {
    if !is_root && has_reference_scope(node) {
        return;
    }
    if let Some(object) = node.as_object() {
        for (kw_tag, kw) in [(0u8, "allOf"), (1u8, "anyOf")] {
            if let Some(Value::Array(items)) = object.get(kw)
                && (2..=48).contains(&items.len())
            {
                let ids: Vec<u32> = items.iter().map(|item| interner.intern(item)).collect();
                for left_idx in 0..ids.len() {
                    let Some(&left_id) = ids.get(left_idx) else {
                        continue;
                    };
                    for right_idx in (left_idx + 1)..ids.len() {
                        let Some(&right_id) = ids.get(right_idx) else {
                            continue;
                        };
                        let (a, b) = if interner.keys.get(left_id as usize)
                            <= interner.keys.get(right_id as usize)
                        {
                            (left_id, right_id)
                        } else {
                            (right_id, left_id)
                        };
                        *counts.entry((kw_tag, a, b)).or_insert(0) += 1;
                    }
                }
            }
        }
    }
    visit_subschemas(node, ReferenceSiblings::Visit, &mut |child| {
        scan_junction_pairs(child, false, interner, counts);
    });
}

fn apply_pair_replacements(
    node: &mut Value,
    is_root: bool,
    all_of_pairs: &BTreeMap<(String, String), Value>,
    any_of_pairs: &BTreeMap<(String, String), Value>,
    skip_defs: &AHashSet<String>,
) {
    if !is_root && has_reference_scope(node) {
        return;
    }
    if let Some(object) = node.as_object_mut() {
        for (kw, pairs) in [("allOf", all_of_pairs), ("anyOf", any_of_pairs)] {
            if pairs.is_empty() {
                continue;
            }
            if let Some(Value::Array(items)) = object.get_mut(kw)
                && items.len() >= 2
            {
                let mut keys: Vec<String> = items.iter().map(canonical_json_string).collect();
                let mut present: AHashSet<String> = keys.iter().cloned().collect();
                for ((left, right), reference) in pairs {
                    if !present.contains(left) || !present.contains(right) {
                        continue;
                    }
                    let left_pos = keys.iter().position(|key| key == left);
                    let right_pos = keys.iter().position(|key| key == right);
                    if let (Some(left_pos), Some(right_pos)) = (left_pos, right_pos)
                        && left_pos != right_pos
                    {
                        let (high, low) = if left_pos > right_pos {
                            (left_pos, right_pos)
                        } else {
                            (right_pos, left_pos)
                        };
                        items.remove(high);
                        keys.remove(high);
                        items.remove(low);
                        keys.remove(low);
                        present.remove(left);
                        present.remove(right);
                        let ref_key = canonical_json_string(reference);
                        present.insert(ref_key.clone());
                        items.push(reference.clone());
                        keys.push(ref_key);
                    }
                }
            }
        }
        if is_root {
            let definitions = object.remove("definitions");
            visit_subschemas_mut(node, ReferenceSiblings::Visit, &mut |child| {
                apply_pair_replacements(child, false, all_of_pairs, any_of_pairs, skip_defs);
            });
            if let Some(mut definitions) = definitions {
                if let Some(defs) = definitions.as_object_mut() {
                    for (name, body) in defs.iter_mut() {
                        if !skip_defs.contains(name) {
                            apply_pair_replacements(
                                body,
                                false,
                                all_of_pairs,
                                any_of_pairs,
                                skip_defs,
                            );
                        }
                    }
                }
                if let Some(root) = node.as_object_mut() {
                    root.insert("definitions".to_owned(), definitions);
                }
            }
            return;
        }
    }
    visit_subschemas_mut(node, ReferenceSiblings::Visit, &mut |child| {
        apply_pair_replacements(child, false, all_of_pairs, any_of_pairs, skip_defs);
    });
}

fn prune_unused_private_definitions(schema: &mut Value, private: &BTreeSet<String>) {
    loop {
        let usage = collect_usage(schema);
        let Some(defs) = schema.get_mut("definitions").and_then(Value::as_object_mut) else {
            return;
        };
        let dead: Vec<String> = defs
            .keys()
            .filter(|name| {
                private.contains(*name) && usage.total.get(*name).copied().unwrap_or(0) == 0
            })
            .cloned()
            .collect();
        if dead.is_empty() {
            return;
        }
        for name in dead {
            defs.remove(&name);
        }
    }
}

#[cfg(test)]
#[path = "tests/compact_draft07.rs"]
mod tests;
