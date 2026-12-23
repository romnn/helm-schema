//! Algebraic and structural compaction for large Draft-07 schemas.
//!
//! Preserves exact Draft-07 validation semantics without introducing plain-name
//! `$id` fragment anchors. Runs on private (anonymous) definitions before
//! readable naming so both the readable schema and its bijectively shortened
//! Helm-ready form stay compact.

mod paths;

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use ahash::AHashSet;
use helm_schema_json_schema_walk::{
    DefinitionReferenceParts, DefinitionsKeyword, ReferenceSiblings, SchemaTraversalContext,
    canonical_json_string, map_is_always_sorted, parse_definition_reference_parts,
    schema_child_context_for_keyword, visit_subschemas, visit_subschemas_mut,
};
use serde_json::{Map, Value};

use crate::{
    DefinitionOrigin, ExactValueBucket, FastIntKeyMap, FastIntKeySet, FastStrMap, FastStrSet,
    IdentityU64Map, exact_value_eq, exact_value_hash, existing_definition_names,
    extract_repeated_subschemas_with_scope, has_reference_scope, next_planning_id,
    reference_schema,
};

const DEFINITIONS_REF_PREFIX: &str = "#/definitions/";

/// Maximum JSON container depth allowed by inlining and distributive factoring,
/// keeping compacted schemas well below `serde_json`'s 128-level parser limit.
const MAX_JSON_DEPTH: usize = 96;

/// Maximum nested distributive factoring levels within one junction.
const MAX_DISTRIBUTIVE_DEPTH: usize = 6;

/// Estimated serialized byte cost of a single `#/d/<short>` `$ref` arm (without comma).
const SHORT_REF_BYTES: usize = 19;

/// Estimated serialized byte cost of a single `#/d/<short>` `$ref` arm plus comma.
const REF_ARM_COST: usize = SHORT_REF_BYTES + 1;

/// Definition count above which `minimize_schema` runs Draft-07 structural compaction.
pub(crate) const COMPACT_DEFINITION_THRESHOLD: usize = 1_000;

#[derive(Clone, Copy)]
struct CompactScope {
    plain_refs_only: bool,
    has_scoped: bool,
    canonical_refs_only: bool,
}

/// Factors property assertions before subtree extraction can hide their use sites.
#[cfg(test)]
pub(crate) fn compact_property_tests(schema: &mut Value) {
    compact_property_tests_with_scope(schema, true);
}

/// Factors property assertions, reusing a caller-verified non-root reference-scope flag.
pub(crate) fn compact_property_tests_with_scope(schema: &mut Value, caller_has_scoped: bool) {
    if is_plain_draft07(schema)
        && let Some((pinned, false, _)) = inspect_references_and_scope(schema, caller_has_scoped)
    {
        paths::compact_unscoped(schema, &pinned);
    }
}

/// Compacts a large Draft-07 schema in place using exact boolean/structural
/// rewrites, unprofitable-definition inlining/splicing, repeated-subtree
/// extraction, and Re-Pair junction sharing.
///
/// Newly created private definitions are recorded in `anonymous` with empty
/// origin lists so readable naming assigns them stable names.
#[cfg(test)]
pub(crate) fn compact(schema: &mut Value, anonymous: &mut BTreeMap<String, Vec<DefinitionOrigin>>) {
    compact_with_scope(schema, anonymous, true);
}

#[tracing::instrument(skip_all)]
pub(crate) fn compact_with_scope(
    schema: &mut Value,
    anonymous: &mut BTreeMap<String, Vec<DefinitionOrigin>>,
    caller_has_scoped: bool,
) {
    if !is_plain_draft07(schema) {
        return;
    }
    let Some((suffix_referenced, has_scoped, canonical_refs_only)) =
        inspect_references_and_scope(schema, caller_has_scoped)
    else {
        return;
    };
    let mut private = private_definition_keys(anonymous, &suffix_referenced);
    if private.is_empty() {
        return;
    }

    let plain_refs_only = suffix_referenced.is_empty() && !has_scoped;
    let scope = CompactScope {
        plain_refs_only,
        has_scoped,
        canonical_refs_only,
    };
    compact_assertions(schema, anonymous, &suffix_referenced, &mut private, scope);
    if !plain_refs_only {
        return;
    }
    let plain_scope = CompactScope {
        plain_refs_only: true,
        has_scoped: false,
        canonical_refs_only,
    };
    share_guard_groups(schema, anonymous, &mut private, true, false);
    compact_assertions(
        schema,
        anonymous,
        &suffix_referenced,
        &mut private,
        plain_scope,
    );
    share_guard_groups(schema, anonymous, &mut private, true, false);
    compact_junctions(
        schema,
        anonymous,
        &suffix_referenced,
        &mut private,
        plain_scope,
    );
    let taken = std::mem::replace(schema, Value::Null);
    let (extracted, generated) =
        extract_repeated_subschemas_with_scope(taken, plain_scope.plain_refs_only, false);
    *schema = extracted;
    if !generated.is_empty() {
        for id in generated {
            anonymous.entry(id.clone()).or_default();
            private.insert(id);
        }
        dedup_private_definitions(schema, &private, false, plain_scope.canonical_refs_only);
        if inline_unprofitable_waves(schema, &private, 2, false, plain_scope.canonical_refs_only) {
            dedup_private_definitions(schema, &private, false, plain_scope.canonical_refs_only);
        }
        prune_unused_private_definitions(schema, &private, false);
    }
}

fn share_guard_groups(
    schema: &mut Value,
    anonymous: &mut BTreeMap<String, Vec<DefinitionOrigin>>,
    private: &mut FastStrSet<String>,
    plain_refs_only: bool,
    has_scoped: bool,
) {
    // Sharing a sub-conjunction exposes it as one predicate to every caller.
    for name in
        crate::junction_groups::share_groups_with_mode(schema, 2, plain_refs_only, has_scoped)
    {
        anonymous.entry(name.clone()).or_default();
        private.insert(name);
    }
}

fn compact_assertions(
    schema: &mut Value,
    anonymous: &mut BTreeMap<String, Vec<DefinitionOrigin>>,
    suffix_referenced: &BTreeSet<String>,
    private: &mut FastStrSet<String>,
    scope: CompactScope,
) {
    for _ in 0..2 {
        let mut changed = simplify_document(schema, suffix_referenced, scope.has_scoped);
        changed |=
            dedup_private_definitions(schema, private, scope.has_scoped, scope.canonical_refs_only);
        if inline_unprofitable_waves(
            schema,
            private,
            4,
            scope.has_scoped,
            scope.canonical_refs_only,
        ) {
            changed = true;
            dedup_private_definitions(schema, private, scope.has_scoped, scope.canonical_refs_only);
        }
        if !changed {
            break;
        }
    }

    {
        let taken = std::mem::replace(schema, Value::Null);
        let (extracted, generated) =
            extract_repeated_subschemas_with_scope(taken, scope.plain_refs_only, scope.has_scoped);
        *schema = extracted;
        if !generated.is_empty() {
            for id in generated {
                anonymous.entry(id.clone()).or_default();
                private.insert(id);
            }
            dedup_private_definitions(schema, private, scope.has_scoped, scope.canonical_refs_only);
        }
    }

    compact_junctions(schema, anonymous, suffix_referenced, private, scope);
}

fn compact_junctions(
    schema: &mut Value,
    anonymous: &mut BTreeMap<String, Vec<DefinitionOrigin>>,
    suffix_referenced: &BTreeSet<String>,
    private: &mut FastStrSet<String>,
    scope: CompactScope,
) {
    repair_junction_pairs(schema, anonymous, private, scope.has_scoped);
    crate::definition_graph::compact_with_canonical_junctions_with_mode(
        schema,
        anonymous,
        true,
        scope.plain_refs_only,
        scope.has_scoped,
    );

    simplify_document(schema, suffix_referenced, scope.has_scoped);
    dedup_private_definitions(schema, private, scope.has_scoped, scope.canonical_refs_only);
    if inline_unprofitable_waves(
        schema,
        private,
        3,
        scope.has_scoped,
        scope.canonical_refs_only,
    ) {
        simplify_document(schema, suffix_referenced, scope.has_scoped);
        dedup_private_definitions(schema, private, scope.has_scoped, scope.canonical_refs_only);
    }

    prune_unused_private_definitions(schema, private, scope.has_scoped);
}

pub(crate) fn can_share_predicates(schema: &Value) -> bool {
    is_plain_draft07(schema)
        && !paths::has_scoped_child(schema)
        && !value_height_exceeds(schema, MAX_JSON_DEPTH + 12)
        && inspect_references_and_scope(schema, false)
            .is_some_and(|(pinned, scoped, _)| pinned.is_empty() && !scoped)
}

pub(crate) fn can_share_predicates_plain(schema: &Value) -> bool {
    is_plain_draft07(schema) && !value_height_exceeds(schema, MAX_JSON_DEPTH + 12)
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

#[inline]
fn contains_slash_tilde_percent(bytes: &[u8]) -> bool {
    const SLASH: u64 = u64::from_ne_bytes([b'/'; 8]);
    const TILDE: u64 = u64::from_ne_bytes([b'~'; 8]);
    const PERCENT: u64 = u64::from_ne_bytes([b'%'; 8]);
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;
    let (chunks, tail) = bytes.as_chunks::<8>();
    for &chunk in chunks {
        let word = u64::from_ne_bytes(chunk);
        let s = word ^ SLASH;
        let t = word ^ TILDE;
        let p = word ^ PERCENT;
        let hit =
            ((s.wrapping_sub(LO) & !s) | (t.wrapping_sub(LO) & !t) | (p.wrapping_sub(LO) & !p))
                & HI;
        if hit != 0 {
            return true;
        }
    }
    tail.iter().any(|&b| b == b'/' || b == b'~' || b == b'%')
}

#[inline]
fn contains_tilde_or_percent(bytes: &[u8]) -> bool {
    const TILDE: u64 = u64::from_ne_bytes([b'~'; 8]);
    const PERCENT: u64 = u64::from_ne_bytes([b'%'; 8]);
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;
    let (chunks, tail) = bytes.as_chunks::<8>();
    for &chunk in chunks {
        let word = u64::from_ne_bytes(chunk);
        let t = word ^ TILDE;
        let p = word ^ PERCENT;
        let hit = ((t.wrapping_sub(LO) & !t) | (p.wrapping_sub(LO) & !p)) & HI;
        if hit != 0 {
            return true;
        }
    }
    tail.iter().any(|&b| b == b'%' || b == b'~')
}

/// Returns true when `s` contains percent-encoding or a non-canonical `~` escape
/// (not `~0`/`~1`), so its spelling might differ from `DefinitionsKeyword::reference`.
#[inline]
fn has_noncanonical_ref_byte(s: &str) -> bool {
    let bytes = s.as_bytes();
    if !contains_tilde_or_percent(bytes) {
        return false;
    }
    let mut i = 0;
    while let Some(&b) = bytes.get(i) {
        if b == b'%' {
            return true;
        }
        if b == b'~' {
            if matches!(bytes.get(i + 1), Some(b'0' | b'1')) {
                i += 2;
                continue;
            }
            return true;
        }
        i += 1;
    }
    false
}

/// Verifies that every reference outside nested resources targets a root
/// `definitions` entry, collects definition names referenced with a pointer
/// suffix or sibling keywords (which must not be inlined or structurally
/// rewritten), reports whether any non-root subschema introduces a scope, and
/// reports whether every visited `$ref` uses exact canonical `#/definitions/<k>` spelling.
fn inspect_references_and_scope(
    schema: &Value,
    caller_has_scoped: bool,
) -> Option<(BTreeSet<String>, bool, bool)> {
    struct InspectState<'a> {
        def_names: FastStrSet<&'a str>,
        def_refs: FastStrSet<String>,
        caller_has_scoped: bool,
        pinned: BTreeSet<String>,
        has_scoped: bool,
        canonical_refs_only: bool,
    }

    fn walk(node: &Value, is_root: bool, state: &mut InspectState<'_>) -> bool {
        let Some(object) = node.as_object() else {
            return true;
        };
        if object.len() == 1
            && let Some((key, value)) = object.iter().next()
            && key == "$ref"
            && let Some(reference) = value.as_str()
        {
            if state.def_refs.contains(reference) {
                return true;
            }
            state.canonical_refs_only = false;
            let Some(DefinitionReferenceParts {
                keyword,
                name,
                suffix,
            }) = parse_definition_reference_parts(reference)
            else {
                return false;
            };
            if keyword != DefinitionsKeyword::Definitions
                || !state.def_names.contains(name.as_ref())
            {
                return false;
            }
            if !suffix.is_empty() {
                state.pinned.insert(name.into_owned());
            }
            return true;
        }
        if !is_root && state.caller_has_scoped && has_reference_scope(node) {
            state.has_scoped = true;
            state.canonical_refs_only = false;
            return true;
        }
        if let Some(reference) = object.get("$ref").and_then(Value::as_str) {
            if !state.def_refs.contains(reference) {
                state.canonical_refs_only = false;
            }
            let Some(DefinitionReferenceParts {
                keyword,
                name,
                suffix,
            }) = parse_definition_reference_parts(reference)
            else {
                return false;
            };
            if keyword != DefinitionsKeyword::Definitions
                || !state.def_names.contains(name.as_ref())
            {
                return false;
            }
            if !suffix.is_empty() || object.len() != 1 {
                state.pinned.insert(name.into_owned());
            }
        }
        let mut ok = true;
        visit_subschemas(node, ReferenceSiblings::Visit, &mut |child| {
            if ok && !walk(child, false, state) {
                ok = false;
            }
        });
        ok
    }

    let definitions = schema.get("definitions").and_then(Value::as_object)?;
    let mut def_names: FastStrSet<&str> = FastStrSet::with_capacity_and_hasher(
        definitions.len(),
        std::hash::BuildHasherDefault::default(),
    );
    let mut def_refs: FastStrSet<String> = FastStrSet::with_capacity_and_hasher(
        definitions.len(),
        std::hash::BuildHasherDefault::default(),
    );
    for name in definitions.keys() {
        def_names.insert(name.as_str());
        def_refs.insert(DefinitionsKeyword::Definitions.reference(name));
    }
    let mut state = InspectState {
        def_names,
        def_refs,
        caller_has_scoped,
        pinned: BTreeSet::new(),
        has_scoped: false,
        canonical_refs_only: true,
    };
    walk(schema, true, &mut state).then_some((
        state.pinned,
        state.has_scoped,
        state.canonical_refs_only,
    ))
}

fn private_definition_keys(
    anonymous: &BTreeMap<String, Vec<DefinitionOrigin>>,
    pinned: &BTreeSet<String>,
) -> FastStrSet<String> {
    anonymous
        .iter()
        .filter(|(name, origins)| origins.is_empty() && !pinned.contains(*name))
        .map(|(name, _)| name.clone())
        .collect()
}

#[inline]
pub(super) fn pure_def_ref_borrowed(value: &Value) -> Option<Cow<'_, str>> {
    let object = value.as_object()?;
    if object.len() != 1 {
        return None;
    }
    let (key, val) = object.iter().next()?;
    if key != "$ref" {
        return None;
    }
    let reference = val.as_str()?;
    let DefinitionReferenceParts {
        keyword,
        name,
        suffix,
    } = parse_definition_reference_parts(reference)?;
    (keyword == DefinitionsKeyword::Definitions && suffix.is_empty()).then_some(name)
}

#[inline]
fn pure_ref_str(value: &Value) -> Option<&str> {
    let object = value.as_object()?;
    if object.len() != 1 {
        return None;
    }
    let (key, val) = object.iter().next()?;
    (key == "$ref").then(|| val.as_str()).flatten()
}

fn is_true_schema(value: &Value) -> bool {
    value == &Value::Bool(true) || value.as_object().is_some_and(Map::is_empty)
}

fn is_false_schema(value: &Value) -> bool {
    value == &Value::Bool(false)
}

fn simplify_document(schema: &mut Value, pinned: &BTreeSet<String>, has_scoped: bool) -> bool {
    let Some(root) = schema.as_object_mut() else {
        return false;
    };
    let mut changed = false;
    if !root.contains_key("$ref") && root.get("additionalProperties").is_some_and(is_true_schema) {
        root.remove("additionalProperties");
        changed = true;
    }
    let definitions = root.remove("definitions");
    let pure_defs: AHashSet<String> = definitions
        .as_ref()
        .and_then(Value::as_object)
        .map(|defs| {
            let annotated = paths::annotated_definitions(defs);
            defs.keys()
                .filter(|name| !annotated.contains(name.as_str()))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    visit_subschemas_mut(schema, ReferenceSiblings::Visit, &mut |child| {
        if !has_scoped || !has_reference_scope(child) {
            changed |= simplify_node(child, false, 2, has_scoped, &pure_defs);
        }
    });
    changed |= simplify_root_junctions(schema, &pure_defs);
    if let Some(mut definitions) = definitions {
        if let Some(defs) = definitions.as_object_mut() {
            for (name, body) in defs.iter_mut() {
                if !pinned.contains(name) && (!has_scoped || !has_reference_scope(body)) {
                    changed |= simplify_node(body, false, 2, has_scoped, &pure_defs);
                }
            }
        }
        if let Some(root) = schema.as_object_mut() {
            root.insert("definitions".to_owned(), definitions);
        }
    }
    changed
}

fn simplify_root_junctions(schema: &mut Value, pure_defs: &AHashSet<String>) -> bool {
    let Some(object) = schema.as_object_mut() else {
        return false;
    };
    let mut changed = false;
    for (kw, other) in [("allOf", "anyOf"), ("anyOf", "allOf")] {
        if let Some(Value::Array(items)) = object.get_mut(kw) {
            let before_len = items.len();
            let (outcome, mutated) =
                simplify_junction_outcome(std::mem::take(items), kw, other, 2, pure_defs);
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

/// Simplifies a single-key schema object when its sole keyword has a direct handler.
/// Returns `Some(changed)` when handled, or `None` to fall back to the general path.
fn simplify_single_key_node(
    node: &mut Value,
    depth: usize,
    has_scoped: bool,
    pure_defs: &AHashSet<String>,
) -> Option<bool> {
    let object = node.as_object_mut()?;
    if object.len() != 1 {
        return None;
    }
    let (key, value) = object.iter_mut().next()?;
    let child_depth = depth.saturating_add(2);
    match key.as_str() {
        "$ref" | "type" | "const" | "enum" | "required" | "pattern" | "description" | "title"
        | "default" | "format" | "minimum" | "maximum" | "exclusiveMinimum"
        | "exclusiveMaximum" | "multipleOf" | "minLength" | "maxLength" | "minItems"
        | "maxItems" | "uniqueItems" | "minProperties" | "maxProperties" => Some(false),
        "not" => {
            let mut changed = false;
            if value.is_object() || value.is_boolean() {
                changed |= simplify_node(value, false, child_depth, has_scoped, pure_defs);
            }
            if simplify_not_shallow(node) {
                return Some(true);
            }
            Some(changed)
        }
        "allOf" | "anyOf" => {
            let mut changed = false;
            if let Value::Array(items) = value {
                for item in items {
                    if item.is_object() || item.is_boolean() {
                        changed |= simplify_node(item, false, child_depth, has_scoped, pure_defs);
                    }
                }
            }
            changed |= simplify_junctions_shallow(node, depth, pure_defs);
            Some(changed)
        }
        "properties" => {
            let mut changed = false;
            if let Value::Object(props) = value {
                for child in props.values_mut() {
                    if child.is_object() || child.is_boolean() {
                        changed |= simplify_node(child, false, child_depth, has_scoped, pure_defs);
                    }
                }
            }
            Some(changed)
        }
        "items" => {
            let mut changed = false;
            match value {
                Value::Array(items) => {
                    for item in items {
                        if item.is_object() || item.is_boolean() {
                            changed |=
                                simplify_node(item, false, child_depth, has_scoped, pure_defs);
                        }
                    }
                }
                _ if value.is_object() || value.is_boolean() => {
                    changed |= simplify_node(value, false, child_depth, has_scoped, pure_defs);
                }
                _ => {}
            }
            Some(changed)
        }
        "additionalProperties" => {
            if is_true_schema(value) {
                object.clear();
                return Some(true);
            }
            if value.is_object() || value.is_boolean() {
                return Some(simplify_node(
                    value,
                    false,
                    child_depth,
                    has_scoped,
                    pure_defs,
                ));
            }
            Some(false)
        }
        _ => None,
    }
}

fn simplify_child_schema_value(
    key: &str,
    value: &mut Value,
    child_depth: usize,
    has_scoped: bool,
    pure_defs: &AHashSet<String>,
) -> bool {
    let mut changed = false;
    match schema_child_context_for_keyword(key) {
        SchemaTraversalContext::Schema => match value {
            Value::Array(items) => {
                for item in items {
                    if item.is_object() || item.is_boolean() {
                        changed |= simplify_node(item, false, child_depth, has_scoped, pure_defs);
                    }
                }
            }
            _ if value.is_object() || value.is_boolean() => {
                changed |= simplify_node(value, false, child_depth, has_scoped, pure_defs);
            }
            _ => {}
        },
        SchemaTraversalContext::SchemaArray => {
            if let Value::Array(items) = value {
                for item in items {
                    if item.is_object() || item.is_boolean() {
                        changed |= simplify_node(item, false, child_depth, has_scoped, pure_defs);
                    }
                }
            }
        }
        SchemaTraversalContext::SchemaMapValues => {
            if let Value::Object(map) = value {
                for child in map.values_mut() {
                    if child.is_object() || child.is_boolean() {
                        changed |= simplify_node(child, false, child_depth, has_scoped, pure_defs);
                    }
                }
            }
        }
        SchemaTraversalContext::Data | SchemaTraversalContext::Ref => {}
    }
    changed
}

fn simplify_node(
    node: &mut Value,
    is_root: bool,
    depth: usize,
    has_scoped: bool,
    pure_defs: &AHashSet<String>,
) -> bool {
    if !is_root && has_scoped && has_reference_scope(node) {
        return false;
    }
    if let Some(changed) = simplify_single_key_node(node, depth, has_scoped, pure_defs) {
        return changed;
    }
    let Some(object) = node.as_object_mut() else {
        return false;
    };
    if object.is_empty() {
        return false;
    }

    let mut changed = false;
    let mut has_ref = false;
    let mut has_true_additional_props = false;
    let mut has_if = false;
    let mut has_junction = false;
    let child_depth = depth.saturating_add(2);

    // Single pass over keys: inspect structural flags and recurse into child subschemas.
    for (key, value) in object.iter_mut() {
        let key_str = key.as_str();
        match key_str {
            "$ref" => has_ref = true,
            "additionalProperties" => {
                if is_true_schema(value) {
                    has_true_additional_props = true;
                } else if value.is_object() || value.is_boolean() {
                    changed |= simplify_node(value, false, child_depth, has_scoped, pure_defs);
                }
            }
            "if" => {
                has_if = true;
                if value.is_object() || value.is_boolean() {
                    changed |= simplify_node(value, false, child_depth, has_scoped, pure_defs);
                }
            }
            "allOf" | "anyOf" => {
                if let Value::Array(items) = value {
                    has_junction = true;
                    for item in items {
                        if item.is_object() || item.is_boolean() {
                            changed |=
                                simplify_node(item, false, child_depth, has_scoped, pure_defs);
                        }
                    }
                }
            }
            _ => {
                changed |=
                    simplify_child_schema_value(key_str, value, child_depth, has_scoped, pure_defs);
            }
        }
    }

    // Strip no-op `"additionalProperties": {}` or `true` in Draft-07.
    if !has_ref && has_true_additional_props {
        object.remove("additionalProperties");
        changed = true;
    }
    let single_key_now = object.len() == 1;

    // Double negation and constant negation.
    if single_key_now && simplify_not_shallow(node) {
        return true;
    }

    // Pure `if`/`then`/`else` algebraic rewrites (loop shallowly without re-walking children).
    if has_if {
        while let Some(rewritten) = simplify_if_then_else(node, pure_defs) {
            *node = rewritten;
            changed = true;
            simplify_not_shallow(node);
            if let Some(cond) = node.get_mut("if") {
                simplify_junctions_shallow(cond, depth.saturating_add(2), pure_defs);
            }
            simplify_junctions_shallow(node, depth, pure_defs);
        }
    }

    if has_junction {
        changed |= simplify_junctions_shallow(node, depth, pure_defs);
    }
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

fn simplify_junctions_shallow(
    node: &mut Value,
    depth: usize,
    pure_defs: &AHashSet<String>,
) -> bool {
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
            simplify_junction_outcome(original, kw, other, depth.saturating_add(2), pure_defs);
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

fn build_simplified_junction(
    items: Vec<Value>,
    kw: &str,
    other: &str,
    depth: usize,
    pure_defs: &AHashSet<String>,
) -> Value {
    match simplify_junction_outcome(items, kw, other, depth.saturating_add(2), pure_defs).0 {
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

fn simplify_if_then_else(node: &Value, pure_defs: &AHashSet<String>) -> Option<Value> {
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
    if else_true
        && let Some(then_obj) = then_branch.and_then(Value::as_object)
        && then_obj.len() == 1
        && let Some(inner_not) = then_obj.get("not")
        && !may_annotate(cond, pure_defs)
        && !may_annotate(inner_not, pure_defs)
    {
        return Some(Value::Object(Map::from_iter([(
            "not".to_owned(),
            Value::Object(Map::from_iter([(
                "allOf".to_owned(),
                Value::Array(vec![cond.clone(), inner_not.clone()]),
            )])),
        )])));
    }

    simplify_nested_if_then_else(cond, then_branch, else_branch, pure_defs)
        .or_else(|| factor_common_if_branch_arms(node, cond, then_branch, else_branch, pure_defs))
}

fn build_if_then_else(
    cond: Value,
    then_branch: Option<&Value>,
    else_branch: Option<&Value>,
) -> Value {
    let mut rebuilt = Map::new();
    rebuilt.insert("if".to_owned(), cond);
    if let Some(then_val) = then_branch {
        rebuilt.insert("then".to_owned(), then_val.clone());
    }
    if let Some(else_val) = else_branch {
        rebuilt.insert("else".to_owned(), else_val.clone());
    }
    Value::Object(rebuilt)
}

fn simplify_nested_if_then_else(
    cond: &Value,
    then_branch: Option<&Value>,
    else_branch: Option<&Value>,
    pure_defs: &AHashSet<String>,
) -> Option<Value> {
    // `if A then (if B then T else E) else E` -> `if allOf[A, B] then T else E`, and the swapped
    // `if A then (if B then E else T) else E` -> `if allOf[A, not(B)] then T else E`.
    if let Some(then_obj) = then_branch.and_then(Value::as_object)
        && then_obj.contains_key("if")
        && then_obj
            .keys()
            .all(|key| matches!(key.as_str(), "if" | "then" | "else"))
        && let Some(inner_if) = then_obj.get("if")
    {
        if branches_equal(then_obj.get("else"), else_branch) {
            let new_cond = Value::Object(Map::from_iter([(
                "allOf".to_owned(),
                Value::Array(vec![cond.clone(), inner_if.clone()]),
            )]));
            return Some(build_if_then_else(
                new_cond,
                then_obj.get("then"),
                else_branch,
            ));
        }
        if branches_equal(then_obj.get("then"), else_branch)
            && !may_annotate(cond, pure_defs)
            && !may_annotate(inner_if, pure_defs)
        {
            let new_cond = Value::Object(Map::from_iter([(
                "allOf".to_owned(),
                Value::Array(vec![
                    cond.clone(),
                    Value::Object(Map::from_iter([("not".to_owned(), inner_if.clone())])),
                ]),
            )]));
            return Some(build_if_then_else(
                new_cond,
                then_obj.get("else"),
                else_branch,
            ));
        }
    }

    // `if A then T else (if B then T else E)` -> `if anyOf[A, B] then T else E`, and the swapped
    // `if A then T else (if B then E else T)` -> `if allOf[not(A), B] then E else T`.
    if let Some(else_obj) = else_branch.and_then(Value::as_object)
        && else_obj.contains_key("if")
        && else_obj
            .keys()
            .all(|key| matches!(key.as_str(), "if" | "then" | "else"))
        && let Some(inner_if) = else_obj.get("if")
    {
        if branches_equal(else_obj.get("then"), then_branch) {
            let new_cond = Value::Object(Map::from_iter([(
                "anyOf".to_owned(),
                Value::Array(vec![cond.clone(), inner_if.clone()]),
            )]));
            return Some(build_if_then_else(
                new_cond,
                then_branch,
                else_obj.get("else"),
            ));
        }
        if branches_equal(else_obj.get("else"), then_branch)
            && !may_annotate(cond, pure_defs)
            && !may_annotate(inner_if, pure_defs)
        {
            let new_cond = Value::Object(Map::from_iter([(
                "allOf".to_owned(),
                Value::Array(vec![
                    Value::Object(Map::from_iter([("not".to_owned(), cond.clone())])),
                    inner_if.clone(),
                ]),
            )]));
            return Some(build_if_then_else(
                new_cond,
                else_obj.get("then"),
                then_branch,
            ));
        }
    }

    None
}

fn if_branch_arms<'a>(branch: &'a Value, kw: &str) -> &'a [Value] {
    if let Some(obj) = branch.as_object()
        && obj.len() == 1
        && let Some(Value::Array(items)) = obj.get(kw)
        && !items.is_empty()
    {
        items.as_slice()
    } else {
        std::slice::from_ref(branch)
    }
}

/// Factors common `allOf` or `anyOf` arms out of a pure `if`/`then`/`else` decision:
/// `if C then allOf[X, A] else allOf[X, B]` -> `allOf[X, if C then A else B]`, and the `anyOf`
/// dual.
fn factor_common_if_branch_arms(
    node: &Value,
    cond: &Value,
    then_branch: Option<&Value>,
    else_branch: Option<&Value>,
    pure_defs: &AHashSet<String>,
) -> Option<Value> {
    let (Some(then_val), Some(else_val)) = (then_branch, else_branch) else {
        return None;
    };
    if may_annotate(node, pure_defs) {
        return None;
    }
    for kw in ["allOf", "anyOf"] {
        let t_arms = if_branch_arms(then_val, kw);
        let e_arms = if_branch_arms(else_val, kw);
        if t_arms.len() == 1 && e_arms.len() == 1 {
            continue;
        }
        let mut common: Vec<Value> = Vec::new();
        let mut t_rem: Vec<Value> = Vec::new();
        for t in t_arms {
            if e_arms.iter().any(|e| exact_value_eq(t, e)) {
                if !common.iter().any(|c| exact_value_eq(c, t)) {
                    common.push(t.clone());
                }
            } else {
                t_rem.push(t.clone());
            }
        }
        if common.is_empty() {
            continue;
        }
        let e_rem: Vec<Value> = e_arms
            .iter()
            .filter(|e| !common.iter().any(|c| exact_value_eq(c, e)))
            .cloned()
            .collect();
        let identity = if kw == "allOf" {
            Value::Object(Map::new())
        } else {
            Value::Bool(false)
        };
        let pack = |mut rem: Vec<Value>| -> Value {
            if rem.is_empty() {
                identity.clone()
            } else if rem.len() == 1 {
                rem.pop().unwrap_or_else(|| identity.clone())
            } else {
                Value::Object(Map::from_iter([(kw.to_owned(), Value::Array(rem))]))
            }
        };
        let mut inner_if = Value::Object(Map::from_iter([
            ("if".to_owned(), cond.clone()),
            ("then".to_owned(), pack(t_rem)),
            ("else".to_owned(), pack(e_rem)),
        ]));
        if let Some(rewritten) = simplify_if_then_else(&inner_if, pure_defs) {
            inner_if = rewritten;
        }
        common.push(inner_if);
        return Some(Value::Object(Map::from_iter([(
            kw.to_owned(),
            Value::Array(common),
        )])));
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

fn may_annotate(schema: &Value, pure_defs: &AHashSet<String>) -> bool {
    let Some(object) = schema.as_object() else {
        return false;
    };
    if object.len() == 1
        && object.contains_key("$ref")
        && let Some(name) = pure_def_ref_borrowed(schema)
    {
        return !pure_defs.contains(name.as_ref());
    }
    if object.contains_key("$ref") || !crate::assertion_keywords(object) {
        return true;
    }
    let mut annotated = false;
    visit_subschemas(schema, ReferenceSiblings::Skip, &mut |child| {
        annotated = annotated || may_annotate(child, pure_defs);
    });
    annotated
}

fn dedup_junction_arms(
    items: Vec<Value>,
    kw: &str,
    pure_defs: &AHashSet<String>,
) -> (JunctionOutcome, bool) {
    let all = kw == "allOf";
    let absorbing = if all { is_false_schema } else { is_true_schema };
    if items.iter().any(absorbing) {
        let before = items.len();
        let constant = if all {
            Value::Bool(false)
        } else {
            Value::Object(Map::new())
        };
        let mut annotated: Vec<_> = items
            .into_iter()
            .filter(|item| may_annotate(item, pure_defs))
            .collect();
        if annotated.is_empty() {
            return (JunctionOutcome::Const(constant), true);
        }
        // A constant determines validity, but its siblings still carry documentation.
        annotated.push(constant);
        let changed = annotated.len() != before;
        return (JunctionOutcome::Arms(annotated), changed);
    }
    let mut mutated = false;
    let mut uniq: Vec<Value> = Vec::with_capacity(items.len());
    if items.len() <= 8 {
        for item in items {
            if (all && is_true_schema(&item)) || (!all && is_false_schema(&item)) {
                mutated = true;
                continue;
            }
            if uniq.iter().any(|existing| exact_value_eq(existing, &item)) {
                mutated = true;
            } else {
                uniq.push(item);
            }
        }
    } else {
        let mut seen: IdentityU64Map<ExactValueBucket<usize>> =
            IdentityU64Map::with_capacity_and_hasher(
                items.len(),
                std::hash::BuildHasherDefault::default(),
            );
        for item in items {
            if (all && is_true_schema(&item)) || (!all && is_false_schema(&item)) {
                mutated = true;
                continue;
            }
            let hash = exact_value_hash(&item);
            match seen.entry(hash) {
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    let dup = entry.get().as_slice().iter().any(|&idx| {
                        uniq.get(idx)
                            .is_some_and(|existing| exact_value_eq(existing, &item))
                    });
                    if dup {
                        mutated = true;
                    } else {
                        let idx = uniq.len();
                        uniq.push(item);
                        entry.get_mut().push(idx);
                    }
                }
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let idx = uniq.len();
                    uniq.push(item);
                    entry.insert(ExactValueBucket::One(idx));
                }
            }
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

fn fold_negated_arms(
    arms: Vec<Value>,
    kw: &str,
    other: &str,
    depth: usize,
    pure_defs: &AHashSet<String>,
) -> (Vec<Value>, bool) {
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
    let inner = build_simplified_junction(nots, other, kw, depth.saturating_add(1), pure_defs);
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
    pure_defs: &AHashSet<String>,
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

    let (mut uniq, dedup_changed) = match dedup_junction_arms(flat, kw, pure_defs) {
        (JunctionOutcome::Const(constant), _) => return (JunctionOutcome::Const(constant), true),
        (JunctionOutcome::Arms(arms), changed) => (arms, changed),
    };
    mutated |= dedup_changed;

    let len_before = uniq.len();
    if kw == "anyOf" {
        uniq = factor_single_property_wrappers_in_any_of(uniq, depth, pure_defs);
    } else {
        uniq = merge_object_wrappers_in_all_of(uniq, depth, pure_defs);
        uniq = merge_if_then_in_all_of(uniq, depth, pure_defs);
        uniq = merge_req_and_not_prop_in_all_of(uniq, pure_defs);
    }
    if uniq.len() != len_before {
        mutated = true;
    }

    let (folded, not_changed) = fold_negated_arms(uniq, kw, other, depth, pure_defs);
    uniq = folded;
    mutated |= not_changed;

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

    let (outcome, _) = dedup_junction_arms(uniq, kw, pure_defs);
    (outcome, true)
}

fn is_single_property_wrapper(arm: &Value) -> bool {
    let Some(object) = arm.as_object() else {
        return false;
    };
    object
        .keys()
        .all(|key| matches!(key.as_str(), "type" | "required" | "properties"))
        && object
            .get("properties")
            .and_then(Value::as_object)
            .is_some_and(|props| props.len() == 1)
        && object
            .get("type")
            .is_none_or(|value| value.as_str().is_some())
        && object.get("required").is_none_or(|value| {
            value
                .as_array()
                .is_some_and(|items| items.iter().all(Value::is_string))
        })
}

fn factor_single_property_wrappers_in_any_of(
    arms: Vec<Value>,
    depth: usize,
    pure_defs: &AHashSet<String>,
) -> Vec<Value> {
    type Sig = (Option<String>, Vec<String>, String);
    if !arms.iter().any(is_single_property_wrapper) {
        return arms;
    }
    let mut groups: BTreeMap<Sig, Vec<Value>> = BTreeMap::new();
    let mut others = Vec::with_capacity(arms.len());
    for arm in arms {
        if is_single_property_wrapper(&arm)
            && let Value::Object(ref object) = arm
            && let Some(props) = object.get("properties").and_then(Value::as_object)
            && let Some((prop_key, prop_val)) = props.iter().next()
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
            build_simplified_junction(values, "anyOf", "allOf", depth.saturating_add(2), pure_defs)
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

fn is_pure_object_wrapper(arm: &Value) -> bool {
    let Some(object) = arm.as_object() else {
        return false;
    };
    !object.is_empty()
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
        })
}

fn merge_object_wrappers_in_all_of(
    arms: Vec<Value>,
    depth: usize,
    pure_defs: &AHashSet<String>,
) -> Vec<Value> {
    if !arms.iter().any(is_pure_object_wrapper) {
        return arms;
    }
    let mut by_type: BTreeMap<Option<String>, Vec<Map<String, Value>>> = BTreeMap::new();
    let mut others = Vec::with_capacity(arms.len());
    for arm in arms {
        if is_pure_object_wrapper(&arm)
            && let Value::Object(object) = arm
        {
            let type_key = object
                .get("type")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            by_type.entry(type_key).or_default().push(object);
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
                    build_simplified_junction(
                        values,
                        "allOf",
                        "anyOf",
                        depth.saturating_add(2),
                        pure_defs,
                    )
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

fn is_pure_if_then(arm: &Value) -> bool {
    arm.as_object().is_some_and(|object| {
        object.len() == 2 && object.contains_key("if") && object.contains_key("then")
    })
}

fn merge_if_then_in_all_of(
    arms: Vec<Value>,
    depth: usize,
    pure_defs: &AHashSet<String>,
) -> Vec<Value> {
    if !arms.iter().any(is_pure_if_then) {
        return arms;
    }
    let mut by_if: BTreeMap<String, (Value, Vec<Value>)> = BTreeMap::new();
    let mut others = Vec::with_capacity(arms.len());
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
            build_simplified_junction(thens, "allOf", "anyOf", depth.saturating_add(2), pure_defs)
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
            build_simplified_junction(conds, "anyOf", "allOf", depth.saturating_add(2), pure_defs)
        };
        let mut clause = Value::Object(Map::from_iter([
            ("if".to_owned(), cond),
            ("then".to_owned(), then_val),
        ]));
        if let Some(rewritten) = simplify_if_then_else(&clause, pure_defs) {
            clause = rewritten;
            simplify_not_shallow(&mut clause);
            simplify_junctions_shallow(&mut clause, depth, pure_defs);
        } else if let Value::Object(ref obj) = clause
            && obj.len() == 2
            && let (Some(c), Some(t)) = (obj.get("if"), obj.get("then"))
            && !may_annotate(c, pure_defs)
            && !may_annotate(t, pure_defs)
            && (c
                .as_object()
                .is_some_and(|o| o.len() == 1 && o.contains_key("allOf"))
                || t.as_object()
                    .is_some_and(|o| o.len() == 1 && o.contains_key("properties")))
        {
            // Fold pure `if C then T` into `not(allOf[C, not(T)])` so sibling negated rules in
            // this `allOf` merge into one `not(anyOf[...])` for distributive factoring and
            // nested property-path collapsing.
            let mut neg_t = Value::Object(Map::from_iter([("not".to_owned(), t.clone())]));
            simplify_not_shallow(&mut neg_t);
            let inner = build_simplified_junction(
                vec![c.clone(), neg_t],
                "allOf",
                "anyOf",
                depth.saturating_add(1),
                pure_defs,
            );
            clause = Value::Object(Map::from_iter([("not".to_owned(), inner)]));
            simplify_not_shallow(&mut clause);
        }
        others.push(clause);
    }
    others
}

/// Merges `allOf` pairs of `{properties:{k:A}, required:[k]}` (optionally with `type:"object"`)
/// and `{not:{properties:{k:B}}}` into `{not:{properties:{k:anyOf([not(A), B])}}}` when `A` is a
/// pure assertion. On non-objects and objects missing `k`, both sides are false; on objects with
/// `k: v`, `A(v) && !B(v) == !(!A(v) || B(v))`.
fn merge_req_and_not_prop_in_all_of(arms: Vec<Value>, pure_defs: &AHashSet<String>) -> Vec<Value> {
    fn not_prop_key(arm: &Value) -> Option<&str> {
        let inner = arm
            .as_object()
            .filter(|o| o.len() == 1)?
            .get("not")?
            .as_object()
            .filter(|o| o.len() == 1)?;
        let props = inner.get("properties")?.as_object()?;
        (props.len() == 1)
            .then(|| props.keys().next().map(String::as_str))
            .flatten()
    }
    fn req_prop_key<'a>(arm: &'a Value, pure_defs: &AHashSet<String>) -> Option<&'a str> {
        let obj = arm.as_object()?;
        if !obj
            .keys()
            .all(|k| matches!(k.as_str(), "type" | "required" | "properties"))
            || obj
                .get("type")
                .is_some_and(|v| v.as_str() != Some("object"))
        {
            return None;
        }
        let props = obj.get("properties")?.as_object()?;
        let req = obj.get("required")?.as_array()?;
        if props.len() != 1 || req.len() != 1 {
            return None;
        }
        let key = props.keys().next()?.as_str();
        (req.first().and_then(Value::as_str) == Some(key) && !may_annotate(arm, pure_defs))
            .then_some(key)
    }
    let mut has_not_key: AHashSet<String> = AHashSet::new();
    for arm in &arms {
        if let Some(k) = not_prop_key(arm) {
            has_not_key.insert(k.to_owned());
        }
    }
    if has_not_key.is_empty() {
        return arms;
    }
    let mut out = Vec::with_capacity(arms.len());
    for mut arm in arms {
        if let Some(key) = req_prop_key(&arm, pure_defs).map(ToOwned::to_owned)
            && has_not_key.contains(&key)
            && let Value::Object(ref mut obj) = arm
            && let Some(Value::Object(mut props)) = obj.remove("properties")
            && let Some(val) = props.remove(&key)
        {
            let mut neg_val = Value::Object(Map::from_iter([("not".to_owned(), val)]));
            simplify_not_shallow(&mut neg_val);
            let mut new_props = Map::new();
            new_props.insert(key, neg_val);
            let wrapped = Value::Object(Map::from_iter([(
                "not".to_owned(),
                Value::Object(Map::from_iter([(
                    "properties".to_owned(),
                    Value::Object(new_props),
                )])),
            )]));
            out.push(wrapped);
        } else {
            out.push(arm);
        }
    }
    out
}

#[derive(Default)]
struct FactorPartTable<'a> {
    by_ref: FastStrMap<&'a str, u32>,
    by_hash: IdentityU64Map<ExactValueBucket<u32>>,
    values: Vec<&'a Value>,
    byte_lens: Vec<usize>,
    canonical: Vec<Option<String>>,
}

impl<'a> FactorPartTable<'a> {
    fn intern(&mut self, value: &'a Value) -> u32 {
        if let Some(reference) = pure_ref_str(value) {
            return match self.by_ref.entry(reference) {
                std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let id = u32::try_from(self.values.len()).unwrap_or(u32::MAX);
                    self.values.push(value);
                    self.byte_lens.push(0);
                    self.canonical.push(None);
                    entry.insert(id);
                    id
                }
            };
        }
        let hash = exact_value_hash(value);
        match self.by_hash.entry(hash) {
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                for &id in entry.get().as_slice() {
                    if self
                        .values
                        .get(id as usize)
                        .is_some_and(|existing| exact_value_eq(existing, value))
                    {
                        return id;
                    }
                }
                let id = u32::try_from(self.values.len()).unwrap_or(u32::MAX);
                self.values.push(value);
                self.byte_lens.push(0);
                self.canonical.push(None);
                entry.get_mut().push(id);
                id
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                let id = u32::try_from(self.values.len()).unwrap_or(u32::MAX);
                self.values.push(value);
                self.byte_lens.push(0);
                self.canonical.push(None);
                entry.insert(ExactValueBucket::One(id));
                id
            }
        }
    }

    fn byte_len(&mut self, id: u32) -> Option<usize> {
        let index = id as usize;
        let cached = *self.byte_lens.get(index)?;
        if cached != 0 {
            return Some(cached);
        }
        let value = *self.values.get(index)?;
        let len = shortened_byte_len(value);
        if let Some(slot) = self.byte_lens.get_mut(index) {
            *slot = len;
        }
        Some(len)
    }

    fn ensure_canonical(&mut self, id: u32) -> Option<()> {
        let index = id as usize;
        if self.canonical.get(index)?.is_none() {
            let value = *self.values.get(index)?;
            let encoded = canonical_json_string(value);
            if let Some(slot) = self.canonical.get_mut(index) {
                *slot = Some(encoded);
            }
        }
        Some(())
    }

    fn canonical_str(&self, id: u32) -> Option<&str> {
        self.canonical.get(id as usize)?.as_deref()
    }
}

/// Returns whether every element of sorted slice `smaller` occurs in sorted slice `larger`.
fn is_sorted_subset(smaller: &[u32], larger: &[u32]) -> bool {
    if smaller.len() > larger.len() {
        return false;
    }
    let mut j = 0usize;
    for &needle in smaller {
        while let Some(&candidate) = larger.get(j) {
            match candidate.cmp(&needle) {
                std::cmp::Ordering::Less => j += 1,
                std::cmp::Ordering::Equal => break,
                std::cmp::Ordering::Greater => return false,
            }
        }
        if larger.get(j) != Some(&needle) {
            return false;
        }
        j += 1;
    }
    true
}

fn split_and_subsume_arms<'a>(
    arms: &'a [Value],
    inner: &str,
) -> (FactorPartTable<'a>, Vec<Vec<u32>>, Vec<usize>) {
    let mut table = FactorPartTable::default();
    let mut parts_per_arm: Vec<Vec<u32>> = Vec::with_capacity(arms.len());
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
        let parts = if let [only] = raw_slice {
            vec![table.intern(only)]
        } else {
            let mut parts = Vec::with_capacity(raw_slice.len());
            for part in raw_slice {
                let id = table.intern(part);
                if !parts.contains(&id) {
                    parts.push(id);
                }
            }
            parts
        };
        parts_per_arm.push(parts);
    }

    let mut order: Vec<usize> = (0..arms.len()).collect();
    order.sort_by_key(|&index| (parts_per_arm.get(index).map_or(0, Vec::len), index));

    let mut kept_indices: Vec<usize> = Vec::with_capacity(arms.len());
    let mut kept_sets: Vec<Vec<u32>> = Vec::new();
    let exact_dedup_only = arms.len() > 256;
    let mut seen_exact: AHashSet<Vec<u32>> = AHashSet::new();

    for index in order {
        let Some(parts) = parts_per_arm.get(index) else {
            continue;
        };
        let mut sorted = parts.clone();
        sorted.sort_unstable();
        if exact_dedup_only {
            if seen_exact.insert(sorted) {
                kept_indices.push(index);
            }
        } else {
            if kept_sets
                .iter()
                .any(|smaller| is_sorted_subset(smaller, &sorted))
            {
                continue;
            }
            kept_indices.push(index);
            kept_sets.push(sorted);
        }
    }

    (table, parts_per_arm, kept_indices)
}

struct FactorContext<'a> {
    outer: &'a str,
    inner: &'a str,
    depth: usize,
    max_levels: usize,
}

fn build_factored_group(
    table: &mut FactorPartTable<'_>,
    parts_per_arm: &[Vec<u32>],
    kept_indices: &[usize],
    group_positions: &[usize],
    ctx: &FactorContext<'_>,
) -> Option<Value> {
    let &first_arm_index = group_positions
        .first()
        .and_then(|&pos| kept_indices.get(pos))?;
    let mut common_ids: Vec<u32> = parts_per_arm.get(first_arm_index)?.clone();
    common_ids.sort_unstable();
    let mut arm_sorted = Vec::new();
    for &pos in group_positions.iter().skip(1) {
        if let Some(&arm_index) = kept_indices.get(pos)
            && let Some(parts) = parts_per_arm.get(arm_index)
        {
            arm_sorted.clear();
            arm_sorted.extend_from_slice(parts);
            arm_sorted.sort_unstable();
            common_ids.retain(|id| arm_sorted.binary_search(id).is_ok());
        }
    }

    let mut common_ordered = common_ids.clone();
    if common_ordered.len() > 1 {
        for &id in &common_ordered {
            let _ = table.ensure_canonical(id);
        }
        common_ordered.sort_unstable_by(|&a, &b| {
            let left = table.canonical_str(a);
            let right = table.canonical_str(b);
            left.cmp(&right)
        });
    }
    let common_values: Vec<Value> = common_ordered
        .iter()
        .filter_map(|&id| table.values.get(id as usize).map(|value| (*value).clone()))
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
            .filter(|id| common_ids.binary_search(id).is_err())
            .filter_map(|&id| table.values.get(id as usize).map(|value| (*value).clone()))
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

fn is_sole_inner_junction(arm: &Value, inner: &str) -> bool {
    arm.as_object().is_some_and(|object| {
        object.len() == 1
            && object
                .get(inner)
                .and_then(Value::as_array)
                .is_some_and(|nested| !nested.is_empty())
    })
}

fn select_best_factor_group(
    table: &mut FactorPartTable<'_>,
    parts_per_arm: &[Vec<u32>],
    active: &[usize],
    occurrences: &mut [Vec<usize>],
    touched: &mut Vec<u32>,
) -> Option<u32> {
    for &id in touched.iter() {
        if let Some(slot) = occurrences.get_mut(id as usize) {
            slot.clear();
        }
    }
    touched.clear();
    for (pos, &arm_index) in active.iter().enumerate() {
        let Some(parts) = parts_per_arm.get(arm_index) else {
            continue;
        };
        for &id in parts {
            if let Some(slot) = occurrences.get_mut(id as usize) {
                if slot.is_empty() {
                    touched.push(id);
                }
                slot.push(pos);
            }
        }
    }

    let mut best: Option<(u32, usize)> = None;
    for &id in touched.iter() {
        let Some(positions) = occurrences.get(id as usize) else {
            continue;
        };
        if positions.len() >= 2
            && let Some(key_len) = table.byte_len(id)
        {
            let gross = (positions.len() - 1).saturating_mul(key_len + 1);
            if gross > 16 {
                let is_better = match best {
                    None => true,
                    Some((best_id, best_score)) => match gross.cmp(&best_score) {
                        std::cmp::Ordering::Greater => true,
                        std::cmp::Ordering::Equal => {
                            let _ = table.ensure_canonical(id);
                            let _ = table.ensure_canonical(best_id);
                            table
                                .canonical_str(id)
                                .zip(table.canonical_str(best_id))
                                .is_some_and(|(key, best_key)| key < best_key)
                        }
                        std::cmp::Ordering::Less => false,
                    },
                };
                if is_better {
                    best = Some((id, gross));
                }
            }
        }
    }
    best.map(|(best_id, _)| best_id)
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
    if !arms.iter().any(|arm| is_sole_inner_junction(arm, inner)) {
        return (arms, false);
    }
    let orig_len = arms.len();
    let started_exact_dedup = orig_len > 256;
    let ctx = FactorContext {
        outer,
        inner,
        depth,
        max_levels,
    };

    let (active, result, subsumed, factored_any) = {
        let (mut table, parts_per_arm, kept_indices) = split_and_subsume_arms(&arms, inner);
        let subsumed = kept_indices.len() != orig_len;
        if kept_indices.len() <= 1 || max_levels == 0 {
            (kept_indices, Vec::new(), subsumed, false)
        } else {
            let heights: Vec<usize> = arms.iter().map(value_height).collect();
            let mut active = kept_indices;
            let mut result: Vec<Value> = Vec::new();
            let mut factored_any = false;
            let mut occurrences: Vec<Vec<usize>> = vec![Vec::new(); table.values.len()];
            let mut touched: Vec<u32> = Vec::new();

            loop {
                if active.len() <= 1
                    || !active
                        .iter()
                        .filter_map(|&index| arms.get(index))
                        .any(|arm| is_sole_inner_junction(arm, inner))
                {
                    break;
                }
                // Preserve exact transition from exact-dedup (>256 arms) to subset-subsumption (<=256 arms).
                if started_exact_dedup && factored_any && active.len() <= 256 {
                    let remaining: Vec<Value> = active
                        .iter()
                        .filter_map(|&index| arms.get(index).cloned())
                        .collect();
                    let (rest, _) = factor_distributive(remaining, outer, inner, depth, max_levels);
                    result.extend(rest);
                    return (result, true);
                }
                let max_arm_height = active
                    .iter()
                    .filter_map(|&index| heights.get(index).copied())
                    .max()
                    .unwrap_or(0);
                if depth.saturating_add(4).saturating_add(max_arm_height) > MAX_JSON_DEPTH {
                    break;
                }

                let Some(best_id) = select_best_factor_group(
                    &mut table,
                    &parts_per_arm,
                    &active,
                    &mut occurrences,
                    &mut touched,
                ) else {
                    break;
                };
                let Some(group_positions) = occurrences.get(best_id as usize) else {
                    break;
                };
                let Some(factored) = build_factored_group(
                    &mut table,
                    &parts_per_arm,
                    &active,
                    group_positions,
                    &ctx,
                ) else {
                    break;
                };

                result.push(factored);
                factored_any = true;

                // `group_positions` is strictly increasing; filter remaining arms in O(active.len()).
                let mut group_iter = group_positions.iter().copied().peekable();
                let mut next_active =
                    Vec::with_capacity(active.len().saturating_sub(group_positions.len()));
                for (pos, arm_index) in active.into_iter().enumerate() {
                    if group_iter.peek() == Some(&pos) {
                        group_iter.next();
                    } else {
                        next_active.push(arm_index);
                    }
                }
                active = next_active;
                if active.is_empty() {
                    return (result, true);
                }
            }
            (active, result, subsumed, factored_any)
        }
    };

    if !factored_any {
        return finish_unfactored(arms, &active, subsumed);
    }
    let mut result = result;
    for arm_index in active {
        if let Some(arm) = arms.get(arm_index) {
            result.push(arm.clone());
        }
    }
    (result, true)
}

fn dedup_private_definitions(
    schema: &mut Value,
    private: &FastStrSet<String>,
    has_scoped: bool,
    canonical_refs_only: bool,
) -> bool {
    let Some(defs) = schema.get("definitions").and_then(Value::as_object) else {
        return false;
    };
    let mut by_body: IdentityU64Map<ExactValueBucket<(&str, &Value)>> =
        IdentityU64Map::with_capacity_and_hasher(
            defs.len(),
            std::hash::BuildHasherDefault::default(),
        );
    let mut remap: FastStrMap<String, String> = FastStrMap::default();

    // Seed with non-private definitions first so private duplicates merge into them.
    for (name, body) in defs {
        if !private.contains(name) {
            let hash = exact_value_hash(body);
            match by_body.entry(hash) {
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    if !entry
                        .get()
                        .as_slice()
                        .iter()
                        .any(|(_, existing)| exact_value_eq(existing, body))
                    {
                        entry.get_mut().push((name.as_str(), body));
                    }
                }
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(ExactValueBucket::One((name.as_str(), body)));
                }
            }
        }
    }

    for (name, body) in defs {
        if !private.contains(name) {
            continue;
        }
        if let Some(target) = pure_def_ref_borrowed(body)
            && target.as_ref() != name.as_str()
            && defs.contains_key(target.as_ref())
        {
            remap.insert(name.clone(), target.into_owned());
            continue;
        }
        let hash = exact_value_hash(body);
        match by_body.entry(hash) {
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                if let Some(&(existing_name, _)) = entry
                    .get()
                    .as_slice()
                    .iter()
                    .find(|(_, existing)| exact_value_eq(existing, body))
                {
                    remap.insert(name.clone(), existing_name.to_owned());
                } else {
                    entry.get_mut().push((name.as_str(), body));
                }
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(ExactValueBucket::One((name.as_str(), body)));
            }
        }
    }

    if remap.is_empty() {
        return false;
    }

    // Resolve alias chains safely without looping on cycles.
    let mut resolved =
        FastStrMap::with_capacity_and_hasher(remap.len(), std::hash::BuildHasherDefault::default());
    for start in remap.keys() {
        let mut current = start.as_str();
        let mut seen = FastStrSet::default();
        while let Some(next) = remap.get(current) {
            if !seen.insert(current) {
                break;
            }
            current = next.as_str();
        }
        if current != start {
            resolved.insert(
                start.clone(),
                DefinitionsKeyword::Definitions.reference(current),
            );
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
    let remap_index = RefRemap::from_name_map(resolved, canonical_refs_only);
    rewrite_def_refs(schema, &remap_index, has_scoped);
    true
}

struct RefRemap {
    by_escaped: FastStrMap<String, String>,
    by_name: FastStrMap<String, String>,
    len_mask: u64,
    min_escaped_len: usize,
    max_escaped_len: usize,
    canonical_refs_only: bool,
}

impl RefRemap {
    fn from_name_map(by_name: FastStrMap<String, String>, canonical_refs_only: bool) -> Self {
        let mut by_escaped = FastStrMap::with_capacity_and_hasher(
            by_name.len(),
            std::hash::BuildHasherDefault::default(),
        );
        let mut fast_by_name = FastStrMap::with_capacity_and_hasher(
            by_name.len(),
            std::hash::BuildHasherDefault::default(),
        );
        let mut len_mask = 0_u64;
        let mut min_escaped_len = usize::MAX;
        let mut max_escaped_len = 0_usize;
        for (name, target) in by_name {
            let full = DefinitionsKeyword::Definitions.reference(&name);
            let escaped = full
                .strip_prefix(DEFINITIONS_REF_PREFIX)
                .unwrap_or(&full)
                .to_owned();
            if escaped.len() < 64 {
                len_mask |= 1_u64 << escaped.len();
            }
            min_escaped_len = min_escaped_len.min(escaped.len());
            max_escaped_len = max_escaped_len.max(escaped.len());
            by_escaped.insert(escaped, target.clone());
            if !canonical_refs_only {
                fast_by_name.insert(name, target);
            }
        }
        Self {
            by_escaped,
            by_name: fast_by_name,
            len_mask,
            min_escaped_len,
            max_escaped_len,
            canonical_refs_only,
        }
    }

    #[inline]
    fn get(&self, reference: &str) -> Option<&String> {
        if let Some(escaped) = reference.strip_prefix(DEFINITIONS_REF_PREFIX) {
            let len = escaped.len();
            if len >= self.min_escaped_len
                && len <= self.max_escaped_len
                && (len >= 64 || (self.len_mask & (1_u64 << len)) != 0)
                && let Some(target) = self.by_escaped.get(escaped)
            {
                return Some(target);
            }
            if self.canonical_refs_only || !has_noncanonical_ref_byte(escaped) {
                return None;
            }
        } else if self.canonical_refs_only || !has_noncanonical_ref_byte(reference) {
            return None;
        }
        let DefinitionReferenceParts {
            keyword: DefinitionsKeyword::Definitions,
            name,
            suffix,
        } = parse_definition_reference_parts(reference)?
        else {
            return None;
        };
        suffix
            .is_empty()
            .then(|| self.by_name.get(name.as_ref()))
            .flatten()
    }
}

fn rewrite_def_refs(node: &mut Value, remap: &RefRemap, has_scoped: bool) {
    if let Value::Object(object) = node {
        if object.len() == 1
            && let Some((key, val)) = object.iter_mut().next()
        {
            match key.as_str() {
                "$ref" => {
                    if let Value::String(reference) = val
                        && let Some(replacement_ref) = remap.get(reference)
                    {
                        reference.clone_from(replacement_ref);
                    }
                    return;
                }
                "allOf" | "anyOf" => {
                    if let Value::Array(items) = val {
                        for item in items {
                            if (item.is_object() || item.is_boolean())
                                && (!has_scoped || !has_reference_scope(item))
                            {
                                rewrite_def_refs(item, remap, has_scoped);
                            }
                        }
                    }
                    return;
                }
                "not" => {
                    if (val.is_object() || val.is_boolean())
                        && (!has_scoped || !has_reference_scope(val))
                    {
                        rewrite_def_refs(val, remap, has_scoped);
                    }
                    return;
                }
                "properties" => {
                    if let Value::Object(props) = val {
                        for child in props.values_mut() {
                            if (child.is_object() || child.is_boolean())
                                && (!has_scoped || !has_reference_scope(child))
                            {
                                rewrite_def_refs(child, remap, has_scoped);
                            }
                        }
                    }
                    return;
                }
                "type" | "const" | "enum" | "required" | "pattern" | "description" | "title"
                | "default" | "format" | "minimum" | "maximum" | "exclusiveMinimum"
                | "exclusiveMaximum" | "multipleOf" | "minLength" | "maxLength" | "minItems"
                | "maxItems" | "uniqueItems" | "minProperties" | "maxProperties" => {
                    return;
                }
                _ => {}
            }
        } else if (object.len() == 2 || object.len() == 3)
            && object
                .keys()
                .all(|k| matches!(k.as_str(), "if" | "then" | "else"))
        {
            for child in object.values_mut() {
                if (child.is_object() || child.is_boolean())
                    && (!has_scoped || !has_reference_scope(child))
                {
                    rewrite_def_refs(child, remap, has_scoped);
                }
            }
            return;
        }
    }
    visit_subschemas_mut(node, ReferenceSiblings::Visit, &mut |child| {
        if !has_scoped || !has_reference_scope(child) {
            rewrite_def_refs(child, remap, has_scoped);
        }
    });
}

#[derive(Clone, Copy, Default)]
struct UsageCounts {
    total: usize,
    in_all_of: usize,
    in_any_of: usize,
    max_site_depth: usize,
}

#[derive(Clone, Copy)]
enum ParentJunction {
    None,
    AllOf,
    AnyOf,
}

struct UsageCollector<'a> {
    plain: FastStrMap<Cow<'a, str>, UsageCounts>,
    fallback: FastStrMap<&'a str, UsageCounts>,
}

#[inline]
fn record_usage_ref<'a>(
    reference: &'a str,
    depth: usize,
    pure_junction: Option<ParentJunction>,
    collector: &mut UsageCollector<'a>,
) {
    let counts = if let Some(rest) = reference.strip_prefix(DEFINITIONS_REF_PREFIX)
        && !rest.is_empty()
        && !contains_slash_tilde_percent(rest.as_bytes())
    {
        if let Some(counts) = collector.plain.get_mut(rest) {
            counts
        } else {
            collector.plain.entry(Cow::Borrowed(rest)).or_default()
        }
    } else {
        collector.fallback.entry(reference).or_default()
    };
    counts.total += 1;
    if depth > counts.max_site_depth {
        counts.max_site_depth = depth;
    }
    if let Some(junction) = pure_junction {
        match junction {
            ParentJunction::AllOf => counts.in_all_of += 1,
            ParentJunction::AnyOf => counts.in_any_of += 1,
            ParentJunction::None => {}
        }
    }
}

#[inline]
fn collect_usage_child<'a>(
    child: &'a Value,
    depth: usize,
    junction: ParentJunction,
    has_scoped: bool,
    collector: &mut UsageCollector<'a>,
) {
    if let Some(reference) = pure_ref_str(child) {
        record_usage_ref(reference, depth, Some(junction), collector);
    } else if child.is_object() {
        collect_usage_walk(child, depth, false, junction, has_scoped, collector);
    }
}

fn collect_usage_single_key<'a>(
    key: &str,
    val: &'a Value,
    depth: usize,
    next_depth: usize,
    junction: ParentJunction,
    has_scoped: bool,
    collector: &mut UsageCollector<'a>,
) -> bool {
    match key {
        "$ref" => {
            if let Value::String(reference) = val {
                record_usage_ref(reference, depth, Some(junction), collector);
            }
            true
        }
        "allOf" | "anyOf" => {
            if let Value::Array(values) = val {
                let child_junction = if key == "allOf" {
                    ParentJunction::AllOf
                } else {
                    ParentJunction::AnyOf
                };
                for child in values {
                    collect_usage_child(child, next_depth, child_junction, has_scoped, collector);
                }
            }
            true
        }
        "not" => {
            collect_usage_child(val, next_depth, ParentJunction::None, has_scoped, collector);
            true
        }
        "properties" => {
            if let Value::Object(props) = val {
                for child in props.values() {
                    collect_usage_child(
                        child,
                        next_depth,
                        ParentJunction::None,
                        has_scoped,
                        collector,
                    );
                }
            }
            true
        }
        "type" | "const" | "enum" | "required" | "pattern" | "description" | "title"
        | "default" | "format" | "minimum" | "maximum" | "exclusiveMinimum"
        | "exclusiveMaximum" | "multipleOf" | "minLength" | "maxLength" | "minItems"
        | "maxItems" | "uniqueItems" | "minProperties" | "maxProperties" => true,
        _ => false,
    }
}

fn collect_usage_walk<'a>(
    node: &'a Value,
    depth: usize,
    is_root: bool,
    junction: ParentJunction,
    has_scoped: bool,
    collector: &mut UsageCollector<'a>,
) {
    if !is_root && has_scoped && has_reference_scope(node) {
        return;
    }
    let Value::Object(object) = node else {
        return;
    };
    let next_depth = depth.saturating_add(2);
    if object.len() == 1
        && let Some((key, val)) = object.iter().next()
        && collect_usage_single_key(
            key.as_str(),
            val,
            depth,
            next_depth,
            junction,
            has_scoped,
            collector,
        )
    {
        return;
    }
    for (key, value) in object {
        match schema_child_context_for_keyword(key) {
            SchemaTraversalContext::Ref => {
                if let Value::String(reference) = value {
                    record_usage_ref(reference, depth, None, collector);
                }
            }
            SchemaTraversalContext::Schema => match value {
                Value::Array(values) => {
                    for child in values {
                        collect_usage_child(
                            child,
                            next_depth,
                            ParentJunction::None,
                            has_scoped,
                            collector,
                        );
                    }
                }
                _ => {
                    collect_usage_child(
                        value,
                        next_depth,
                        ParentJunction::None,
                        has_scoped,
                        collector,
                    );
                }
            },
            SchemaTraversalContext::SchemaArray => {
                if let Value::Array(values) = value {
                    let child_junction = match key.as_str() {
                        "allOf" => ParentJunction::AllOf,
                        "anyOf" => ParentJunction::AnyOf,
                        _ => ParentJunction::None,
                    };
                    for child in values {
                        collect_usage_child(
                            child,
                            next_depth,
                            child_junction,
                            has_scoped,
                            collector,
                        );
                    }
                }
            }
            SchemaTraversalContext::SchemaMapValues => {
                if let Value::Object(values) = value {
                    for child in values.values() {
                        collect_usage_child(
                            child,
                            next_depth,
                            ParentJunction::None,
                            has_scoped,
                            collector,
                        );
                    }
                }
            }
            SchemaTraversalContext::Data => {}
        }
    }
}

fn collect_usage(schema: &Value, has_scoped: bool) -> FastStrMap<Cow<'_, str>, UsageCounts> {
    let capacity = schema
        .get("definitions")
        .and_then(Value::as_object)
        .map_or(0, Map::len);
    let mut collector = UsageCollector {
        plain: FastStrMap::with_capacity_and_hasher(
            capacity,
            std::hash::BuildHasherDefault::default(),
        ),
        fallback: FastStrMap::default(),
    };
    collect_usage_walk(
        schema,
        0,
        true,
        ParentJunction::None,
        has_scoped,
        &mut collector,
    );
    let UsageCollector {
        mut plain,
        fallback,
    } = collector;
    for (reference, raw) in fallback {
        let Some(DefinitionReferenceParts {
            keyword: DefinitionsKeyword::Definitions,
            name,
            suffix,
        }) = parse_definition_reference_parts(reference)
        else {
            continue;
        };
        let entry = plain.entry(name).or_default();
        entry.total += raw.total;
        if raw.max_site_depth > entry.max_site_depth {
            entry.max_site_depth = raw.max_site_depth;
        }
        if suffix.is_empty() {
            entry.in_all_of += raw.in_all_of;
            entry.in_any_of += raw.in_any_of;
        }
    }
    plain
}

fn value_height(value: &Value) -> usize {
    match value {
        Value::Object(map) => 1 + map.values().map(value_height).max().unwrap_or(0),
        Value::Array(items) => 1 + items.iter().map(value_height).max().unwrap_or(0),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => 0,
    }
}

fn value_height_exceeds(value: &Value, max_height: usize) -> bool {
    match value {
        Value::Object(map) => {
            if max_height == 0 {
                return true;
            }
            let child_limit = max_height - 1;
            map.values()
                .any(|child| value_height_exceeds(child, child_limit))
        }
        Value::Array(items) => {
            if max_height == 0 {
                return true;
            }
            let child_limit = max_height - 1;
            items
                .iter()
                .any(|child| value_height_exceeds(child, child_limit))
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => false,
    }
}

fn direct_def_refs_borrowed<'a>(
    node: &'a Value,
    has_scoped: bool,
    out: &mut FastStrSet<Cow<'a, str>>,
) {
    if let Some(object) = node.as_object()
        && object.len() == 1
        && let Some((key, val)) = object.iter().next()
        && key == "$ref"
    {
        if let Some(reference) = val.as_str()
            && let Some(DefinitionReferenceParts {
                keyword: DefinitionsKeyword::Definitions,
                name,
                suffix,
            }) = parse_definition_reference_parts(reference)
            && suffix.is_empty()
        {
            out.insert(name);
        }
        return;
    }
    visit_subschemas(node, ReferenceSiblings::Visit, &mut |child| {
        if !has_scoped || !has_reference_scope(child) {
            direct_def_refs_borrowed(child, has_scoped, out);
        }
    });
}

fn collect_direct_def_ref_ids(
    node: &Value,
    ref_to_id: &FastStrMap<String, u32>,
    name_to_id: &FastStrMap<&str, u32>,
    has_scoped: bool,
    out: &mut Vec<u32>,
) {
    if let Some(object) = node.as_object()
        && object.len() == 1
        && let Some((key, val)) = object.iter().next()
        && key == "$ref"
    {
        if let Some(reference) = val.as_str() {
            if let Some(&target_id) = ref_to_id.get(reference) {
                out.push(target_id);
            } else if has_noncanonical_ref_byte(reference)
                && let Some(DefinitionReferenceParts {
                    keyword: DefinitionsKeyword::Definitions,
                    name,
                    suffix,
                }) = parse_definition_reference_parts(reference)
                && suffix.is_empty()
                && let Some(&target_id) = name_to_id.get(name.as_ref())
            {
                out.push(target_id);
            }
        }
        return;
    }
    visit_subschemas(node, ReferenceSiblings::Visit, &mut |child| {
        if !has_scoped || !has_reference_scope(child) {
            collect_direct_def_ref_ids(child, ref_to_id, name_to_id, has_scoped, out);
        }
    });
}

fn build_definition_adjacency<'a>(
    defs: &'a Map<String, Value>,
    has_scoped: bool,
) -> (Vec<&'a str>, Vec<Vec<u32>>) {
    let count = defs.len();
    let mut names: Vec<&'a str> = Vec::with_capacity(count);
    let mut name_to_id: FastStrMap<&'a str, u32> =
        FastStrMap::with_capacity_and_hasher(count, std::hash::BuildHasherDefault::default());
    let mut ref_to_id: FastStrMap<String, u32> =
        FastStrMap::with_capacity_and_hasher(count, std::hash::BuildHasherDefault::default());
    for (idx, name) in defs.keys().enumerate() {
        let id = u32::try_from(idx).unwrap_or(u32::MAX);
        names.push(name.as_str());
        name_to_id.insert(name.as_str(), id);
        ref_to_id.insert(DefinitionsKeyword::Definitions.reference(name), id);
    }

    let mut adj: Vec<Vec<u32>> = Vec::with_capacity(count);
    for body in defs.values() {
        let mut targets = Vec::new();
        collect_direct_def_ref_ids(body, &ref_to_id, &name_to_id, has_scoped, &mut targets);
        targets.sort_unstable();
        targets.dedup();
        adj.push(targets);
    }
    (names, adj)
}

fn cyclic_definitions(defs: &Map<String, Value>, has_scoped: bool) -> FastStrSet<String> {
    const UNVISITED: u32 = u32::MAX;
    let count = defs.len();
    let (names, adj) = build_definition_adjacency(defs, has_scoped);

    // Iterative Tarjan SCC on dense `u32` node IDs.
    let mut index_counter = 0u32;
    let mut indices = vec![UNVISITED; count];
    let mut lowlink = vec![UNVISITED; count];
    let mut on_stack = vec![false; count];
    let mut stack: Vec<u32> = Vec::new();
    let mut call_stack: Vec<(u32, usize)> = Vec::new();
    let mut cyclic: FastStrSet<String> = FastStrSet::default();

    for start in 0..count {
        if indices.get(start).copied() != Some(UNVISITED) {
            continue;
        }
        let start_id = u32::try_from(start).unwrap_or(u32::MAX);
        call_stack.push((start_id, 0));
        while let Some((node, edge_idx)) = call_stack.last_mut() {
            let node_id = *node;
            let node_idx = node_id as usize;
            if *edge_idx == 0 && indices.get(node_idx).copied() == Some(UNVISITED) {
                if let Some(slot) = indices.get_mut(node_idx) {
                    *slot = index_counter;
                }
                if let Some(slot) = lowlink.get_mut(node_idx) {
                    *slot = index_counter;
                }
                index_counter += 1;
                stack.push(node_id);
                if let Some(slot) = on_stack.get_mut(node_idx) {
                    *slot = true;
                }
            }
            let next_opt = adj
                .get(node_idx)
                .and_then(|neighbors| neighbors.get(*edge_idx))
                .copied();
            if let Some(next_id) = next_opt {
                *edge_idx += 1;
                let next_idx = next_id as usize;
                if indices.get(next_idx).copied() == Some(UNVISITED) {
                    call_stack.push((next_id, 0));
                } else if on_stack.get(next_idx).copied() == Some(true) {
                    let next_ord = indices.get(next_idx).copied().unwrap_or(UNVISITED);
                    if let Some(low) = lowlink.get_mut(node_idx)
                        && next_ord < *low
                    {
                        *low = next_ord;
                    }
                }
            } else {
                call_stack.pop();
                let finished_low = lowlink.get(node_idx).copied().unwrap_or(UNVISITED);
                if let Some(&(parent, _)) = call_stack.last()
                    && let Some(parent_low) = lowlink.get_mut(parent as usize)
                    && finished_low < *parent_low
                {
                    *parent_low = finished_low;
                }
                if indices.get(node_idx).copied() == Some(finished_low) {
                    let mut component = Vec::new();
                    while let Some(member) = stack.pop() {
                        if let Some(slot) = on_stack.get_mut(member as usize) {
                            *slot = false;
                        }
                        component.push(member);
                        if member == node_id {
                            break;
                        }
                    }
                    let is_cycle = component.len() > 1
                        || (component.len() == 1
                            && adj
                                .get(node_idx)
                                .is_some_and(|targets| targets.binary_search(&node_id).is_ok()));
                    if is_cycle {
                        for member in component {
                            if let Some(&name) = names.get(member as usize) {
                                cyclic.insert(name.to_owned());
                            }
                        }
                    }
                }
            }
        }
    }
    cyclic
}

/// Allocation-free decimal length of a `u64`.
#[inline]
const fn u64_decimal_len(mut value: u64) -> usize {
    let mut len = 1;
    while value >= 10 {
        value /= 10;
        len += 1;
    }
    len
}

/// Allocation-free estimate of compact JSON byte length for inlining cost comparisons.
fn json_byte_len(value: &Value) -> usize {
    match value {
        Value::Null | Value::Bool(true) => 4,
        Value::Bool(false) => 5,
        Value::Number(num) => {
            if let Some(u) = num.as_u64() {
                u64_decimal_len(u)
            } else if let Some(i) = num.as_i64() {
                usize::from(i < 0) + u64_decimal_len(i.unsigned_abs())
            } else {
                num.to_string().len()
            }
        }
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

/// Allocation-free estimate of shortened compact JSON byte length (`#/d/<short>` refs),
/// returning `None` as soon as the running total exceeds `limit`.
fn shortened_byte_len_bounded(value: &Value, limit: usize) -> Option<usize> {
    fn accumulate(value: &Value, total: &mut usize, limit: usize) -> bool {
        if pure_ref_str(value).is_some() {
            *total = total.saturating_add(SHORT_REF_BYTES);
            return *total <= limit;
        }
        let added = match value {
            Value::Null | Value::Bool(true) => 4,
            Value::Bool(false) => 5,
            Value::Number(num) => {
                if let Some(u) = num.as_u64() {
                    u64_decimal_len(u)
                } else if let Some(i) = num.as_i64() {
                    usize::from(i < 0) + u64_decimal_len(i.unsigned_abs())
                } else {
                    num.to_string().len()
                }
            }
            Value::String(text) => text.len().saturating_add(2),
            Value::Array(items) => {
                *total = total.saturating_add(2 + items.len().saturating_sub(1));
                if *total > limit {
                    return false;
                }
                for item in items {
                    if !accumulate(item, total, limit) {
                        return false;
                    }
                }
                return true;
            }
            Value::Object(map) => {
                *total = total.saturating_add(2 + map.len().saturating_sub(1));
                if *total > limit {
                    return false;
                }
                for (key, val) in map {
                    *total = total.saturating_add(key.len().saturating_add(3));
                    if *total > limit || !accumulate(val, total, limit) {
                        return false;
                    }
                }
                return true;
            }
        };
        *total = total.saturating_add(added);
        *total <= limit
    }

    let mut total = 0usize;
    accumulate(value, &mut total, limit).then_some(total)
}

fn shortened_byte_len(value: &Value) -> usize {
    shortened_byte_len_bounded(value, usize::MAX).unwrap_or_else(|| json_byte_len(value))
}

fn inline_unprofitable_waves(
    schema: &mut Value,
    private: &FastStrSet<String>,
    max_waves: usize,
    has_scoped: bool,
    canonical_refs_only: bool,
) -> bool {
    let cyclic = schema
        .get("definitions")
        .and_then(Value::as_object)
        .map(|defs| cyclic_definitions(defs, has_scoped))
        .unwrap_or_default();
    let mut any_changed = false;
    for _ in 0..max_waves {
        if !inline_unprofitable_definitions(
            schema,
            private,
            &cyclic,
            has_scoped,
            canonical_refs_only,
        ) {
            break;
        }
        any_changed = true;
    }
    any_changed
}

fn is_profitable_to_inline(body: &Value, counts: UsageCounts) -> bool {
    let uses = counts.total;
    if uses == 1 {
        return true;
    }
    let same = if let Some(object) = body.as_object()
        && object.len() == 1
        && let Some((key, val)) = object.iter().next()
        && val.is_array()
    {
        match key.as_str() {
            "allOf" => counts.in_all_of,
            "anyOf" => counts.in_any_of,
            _ => 0,
        }
    } else {
        0
    };
    // For `body_len >= 11`, `spliced_cost = body_len * uses - 11 * same` and
    // `def_cost = body_len + 7 + REF_ARM_COST * uses`, so `spliced_cost <= def_cost`
    // requires `body_len <= (7 + REF_ARM_COST * uses + 11 * same) / (uses - 1)`.
    let max_body_len = (7u128 + (REF_ARM_COST as u128) * (uses as u128) + 11u128 * (same as u128))
        / ((uses - 1) as u128);
    let body_len = match usize::try_from(max_body_len) {
        Ok(limit) => {
            let Some(len) = shortened_byte_len_bounded(body, limit.max(11)) else {
                return false;
            };
            len
        }
        Err(_) => shortened_byte_len(body),
    };
    let def_cost = body_len + 7 + REF_ARM_COST.saturating_mul(uses);
    let spliced_cost = if same > 0 {
        let inner_len = body_len.saturating_sub(11);
        let other = uses.saturating_sub(same);
        inner_len
            .saturating_mul(same)
            .saturating_add(body_len.saturating_mul(other))
    } else {
        body_len.saturating_mul(uses)
    };
    spliced_cost <= def_cost
}

fn inline_unprofitable_definitions(
    schema: &mut Value,
    private: &FastStrSet<String>,
    cyclic: &FastStrSet<String>,
    has_scoped: bool,
    canonical_refs_only: bool,
) -> bool {
    let (zero_keys, wave_names) = {
        let usage = collect_usage(schema, has_scoped);
        let Some(defs) = schema.get("definitions").and_then(Value::as_object) else {
            return false;
        };
        let mut zero_keys: Vec<String> = Vec::new();
        let mut candidates: Vec<(&str, &Value)> = Vec::new();
        for (name, body) in defs {
            if !private.contains(name) {
                continue;
            }
            let counts = usage.get(name.as_str()).copied().unwrap_or_default();
            if counts.total == 0 {
                zero_keys.push(name.clone());
                continue;
            }
            if cyclic.contains(name)
                || !is_profitable_to_inline(body, counts)
                || value_height_exceeds(body, MAX_JSON_DEPTH.saturating_sub(counts.max_site_depth))
            {
                continue;
            }
            candidates.push((name.as_str(), body));
        }

        // Choose an independent set in the reference graph so one substitution pass
        // can never leave a dangling `$ref` into another member removed in the same wave.
        let mut wave_names: Vec<String> = Vec::new();
        if !candidates.is_empty() {
            let mut wave_set: FastStrSet<&str> = FastStrSet::default();
            let mut referenced_by_wave: FastStrSet<Cow<'_, str>> = FastStrSet::default();
            let mut refs: FastStrSet<Cow<'_, str>> = FastStrSet::default();
            for (name, body) in candidates {
                if referenced_by_wave.contains(name) {
                    continue;
                }
                refs.clear();
                direct_def_refs_borrowed(body, has_scoped, &mut refs);
                if !refs.contains(name)
                    && !refs.iter().any(|target| wave_set.contains(target.as_ref()))
                {
                    referenced_by_wave.extend(refs.drain());
                    wave_set.insert(name);
                    wave_names.push(name.to_owned());
                }
            }
        }
        (zero_keys, wave_names)
    };

    let removed_zero = !zero_keys.is_empty();
    if let Some(defs) = schema.get_mut("definitions").and_then(Value::as_object_mut) {
        for key in zero_keys {
            defs.remove(&key);
        }
    }

    if wave_names.is_empty() {
        return removed_zero;
    }

    let mut wave_bodies = WaveBodies::with_capacity(wave_names.len(), canonical_refs_only);
    if let Some(defs) = schema.get_mut("definitions").and_then(Value::as_object_mut) {
        for name in wave_names {
            if let Some(body) = defs.remove(&name) {
                wave_bodies.insert(name, body);
            }
        }
    }
    substitute_and_splice(schema, &wave_bodies, true, has_scoped);
    true
}

struct WaveBodies {
    by_escaped: FastStrMap<String, Value>,
    name_to_escaped: FastStrMap<String, String>,
    len_mask: u64,
    min_escaped_len: usize,
    max_escaped_len: usize,
    canonical_refs_only: bool,
}

impl WaveBodies {
    fn with_capacity(capacity: usize, canonical_refs_only: bool) -> Self {
        Self {
            by_escaped: FastStrMap::with_capacity_and_hasher(
                capacity,
                std::hash::BuildHasherDefault::default(),
            ),
            name_to_escaped: if canonical_refs_only {
                FastStrMap::default()
            } else {
                FastStrMap::with_capacity_and_hasher(
                    capacity,
                    std::hash::BuildHasherDefault::default(),
                )
            },
            len_mask: 0,
            min_escaped_len: usize::MAX,
            max_escaped_len: 0,
            canonical_refs_only,
        }
    }

    fn insert(&mut self, name: String, body: Value) {
        let reference = DefinitionsKeyword::Definitions.reference(&name);
        let escaped = reference
            .strip_prefix(DEFINITIONS_REF_PREFIX)
            .unwrap_or(&reference)
            .to_owned();
        if escaped.len() < 64 {
            self.len_mask |= 1_u64 << escaped.len();
        }
        self.min_escaped_len = self.min_escaped_len.min(escaped.len());
        self.max_escaped_len = self.max_escaped_len.max(escaped.len());
        if !self.canonical_refs_only {
            self.name_to_escaped.insert(name, escaped.clone());
        }
        self.by_escaped.insert(escaped, body);
    }

    #[inline]
    fn get(&self, reference: &str) -> Option<&Value> {
        if let Some(escaped) = reference.strip_prefix(DEFINITIONS_REF_PREFIX) {
            let len = escaped.len();
            if len >= self.min_escaped_len
                && len <= self.max_escaped_len
                && (len >= 64 || (self.len_mask & (1_u64 << len)) != 0)
                && let Some(body) = self.by_escaped.get(escaped)
            {
                return Some(body);
            }
            if self.canonical_refs_only || !has_noncanonical_ref_byte(escaped) {
                return None;
            }
        } else if self.canonical_refs_only || !has_noncanonical_ref_byte(reference) {
            return None;
        }
        let DefinitionReferenceParts {
            keyword: DefinitionsKeyword::Definitions,
            name,
            suffix,
        } = parse_definition_reference_parts(reference)?
        else {
            return None;
        };
        if !suffix.is_empty() {
            return None;
        }
        let canonical = self.name_to_escaped.get(name.as_ref())?;
        self.by_escaped.get(canonical)
    }
}

fn splice_nested_junction(items: &mut Vec<Value>, kw: &str) {
    if items.iter().any(|item| {
        item.as_object()
            .is_some_and(|child| child.len() == 1 && child.get(kw).is_some_and(Value::is_array))
    }) {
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

fn substitute_and_splice(node: &mut Value, bodies: &WaveBodies, is_root: bool, has_scoped: bool) {
    if !is_root && has_scoped && has_reference_scope(node) {
        return;
    }
    if let Some(object) = node.as_object()
        && object.len() == 1
        && let Some((key, val)) = object.iter().next()
    {
        match key.as_str() {
            "$ref" => {
                if let Some(reference) = val.as_str()
                    && let Some(replacement) = bodies.get(reference)
                {
                    node.clone_from(replacement);
                }
                return;
            }
            "allOf" | "anyOf" => {
                if let Some(object) = node.as_object_mut()
                    && let Some((key, Value::Array(items))) = object.iter_mut().next()
                {
                    let kw = if key == "allOf" { "allOf" } else { "anyOf" };
                    for item in items.iter_mut() {
                        if item.is_object() || item.is_boolean() {
                            substitute_and_splice(item, bodies, false, has_scoped);
                        }
                    }
                    splice_nested_junction(items, kw);
                }
                return;
            }
            "not" => {
                if let Some(object) = node.as_object_mut()
                    && let Some((_, inner)) = object.iter_mut().next()
                    && (inner.is_object() || inner.is_boolean())
                {
                    substitute_and_splice(inner, bodies, false, has_scoped);
                }
                return;
            }
            "properties" => {
                if let Some(object) = node.as_object_mut()
                    && let Some((_, Value::Object(props))) = object.iter_mut().next()
                {
                    for child in props.values_mut() {
                        if child.is_object() || child.is_boolean() {
                            substitute_and_splice(child, bodies, false, has_scoped);
                        }
                    }
                }
                return;
            }
            "type" | "const" | "enum" | "required" | "pattern" | "description" | "title"
            | "default" | "format" | "minimum" | "maximum" | "exclusiveMinimum"
            | "exclusiveMaximum" | "multipleOf" | "minLength" | "maxLength" | "minItems"
            | "maxItems" | "uniqueItems" | "minProperties" | "maxProperties" => {
                return;
            }
            _ => {}
        }
    } else if let Some(object) = node.as_object()
        && (object.len() == 2 || object.len() == 3)
        && object
            .keys()
            .all(|k| matches!(k.as_str(), "if" | "then" | "else"))
    {
        if let Some(object) = node.as_object_mut() {
            for child in object.values_mut() {
                if child.is_object() || child.is_boolean() {
                    substitute_and_splice(child, bodies, false, has_scoped);
                }
            }
        }
        return;
    }
    visit_subschemas_mut(node, ReferenceSiblings::Visit, &mut |child| {
        substitute_and_splice(child, bodies, false, has_scoped);
    });
    if let Some(object) = node.as_object_mut()
        && (!map_is_always_sorted()
            || object
                .keys()
                .next()
                .is_some_and(|first| first.as_str() <= "anyOf"))
    {
        for kw in ["allOf", "anyOf"] {
            if let Some(Value::Array(items)) = object.get_mut(kw) {
                splice_nested_junction(items, kw);
            }
        }
    }
}

#[derive(Default)]
struct PairInterner<'a> {
    by_ref: FastStrMap<&'a str, u32>,
    by_hash: IdentityU64Map<ExactValueBucket<u32>>,
    values: Vec<&'a Value>,
    byte_lens: Vec<usize>,
    keys: Vec<Option<String>>,
}

impl<'a> PairInterner<'a> {
    fn intern(&mut self, value: &'a Value) -> u32 {
        if let Some(reference) = pure_ref_str(value) {
            return match self.by_ref.entry(reference) {
                std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let id = u32::try_from(self.values.len()).unwrap_or(u32::MAX);
                    self.values.push(value);
                    self.byte_lens.push(0);
                    self.keys.push(None);
                    entry.insert(id);
                    id
                }
            };
        }
        let hash = exact_value_hash(value);
        match self.by_hash.entry(hash) {
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                for &id in entry.get().as_slice() {
                    if self
                        .values
                        .get(id as usize)
                        .is_some_and(|existing| exact_value_eq(existing, value))
                    {
                        return id;
                    }
                }
                let id = u32::try_from(self.values.len()).unwrap_or(u32::MAX);
                self.values.push(value);
                self.byte_lens.push(0);
                self.keys.push(None);
                entry.get_mut().push(id);
                id
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                let id = u32::try_from(self.values.len()).unwrap_or(u32::MAX);
                self.values.push(value);
                self.byte_lens.push(0);
                self.keys.push(None);
                entry.insert(ExactValueBucket::One(id));
                id
            }
        }
    }

    fn byte_len(&mut self, id: u32) -> Option<usize> {
        let index = id as usize;
        let cached = *self.byte_lens.get(index)?;
        if cached != 0 {
            return Some(cached);
        }
        let value = *self.values.get(index)?;
        let len = shortened_byte_len(value);
        if let Some(slot) = self.byte_lens.get_mut(index) {
            *slot = len;
        }
        Some(len)
    }

    fn ensure_key(&mut self, id: u32) -> Option<()> {
        let index = id as usize;
        if self.keys.get(index)?.is_none() {
            let value = *self.values.get(index)?;
            let encoded = canonical_json_string(value);
            if let Some(slot) = self.keys.get_mut(index) {
                *slot = Some(encoded);
            }
        }
        Some(())
    }

    fn key_str(&self, id: u32) -> Option<&str> {
        self.keys.get(id as usize)?.as_deref()
    }
}

#[inline]
fn pack_junction_pair_key(kw_tag: u8, a: u32, b: u32) -> u64 {
    (u64::from(kw_tag) << 62) | (u64::from(a & 0x7fff_ffff) << 31) | u64::from(b & 0x7fff_ffff)
}

#[inline]
fn unpack_junction_pair_key(key: u64) -> (u8, u32, u32) {
    let kw_tag = u8::try_from(key >> 62).unwrap_or(0);
    let a = u32::try_from((key >> 31) & 0x7fff_ffff).unwrap_or(0);
    let b = u32::try_from(key & 0x7fff_ffff).unwrap_or(0);
    (kw_tag, a, b)
}

#[inline]
fn pack_used_element_key(kw_tag: u8, id: u32) -> u64 {
    (u64::from(kw_tag) << 32) | u64::from(id)
}

fn rank_junction_pairs(
    interner: &mut PairInterner<'_>,
    pair_counts: FastIntKeyMap<u64, usize>,
) -> Vec<((u8, u32, u32), usize)> {
    let mut candidates: Vec<((u8, u32, u32), usize)> = Vec::new();
    for (packed_key, count) in pair_counts {
        if count < 2 {
            continue;
        }
        let (kw_tag, raw_a, raw_b) = unpack_junction_pair_key(packed_key);
        let (Some(len_a), Some(len_b)) = (interner.byte_len(raw_a), interner.byte_len(raw_b))
        else {
            continue;
        };
        let pair_bytes = len_a + len_b + 1;
        let saved = pair_bytes
            .saturating_sub(REF_ARM_COST)
            .saturating_mul(count);
        let overhead = len_a + len_b + 19;
        if saved <= overhead {
            continue;
        }
        let _ = interner.ensure_key(raw_a);
        let _ = interner.ensure_key(raw_b);
        let (Some(key_a), Some(key_b)) = (interner.key_str(raw_a), interner.key_str(raw_b)) else {
            continue;
        };
        let (left, right) = if key_a <= key_b {
            (raw_a, raw_b)
        } else {
            (raw_b, raw_a)
        };
        candidates.push(((kw_tag, left, right), count));
    }
    candidates.sort_unstable_by(
        |((left_kw, left_a, left_b), left_count), ((right_kw, right_a, right_b), right_count)| {
            right_count.cmp(left_count).then_with(|| {
                let left_s = (
                    left_kw,
                    interner.key_str(*left_a),
                    interner.key_str(*left_b),
                );
                let right_s = (
                    right_kw,
                    interner.key_str(*right_a),
                    interner.key_str(*right_b),
                );
                left_s.cmp(&right_s)
            })
        },
    );
    candidates
}

fn repair_junction_pairs(
    schema: &mut Value,
    anonymous: &mut BTreeMap<String, Vec<DefinitionOrigin>>,
    private: &mut FastStrSet<String>,
    has_scoped: bool,
) {
    let mut existing = existing_definition_names(schema, DefinitionsKeyword::Definitions);
    let mut next_id = 1usize;

    for _ in 0..8 {
        let (chosen_all_of, chosen_any_of, new_defs) = {
            let mut interner = PairInterner::default();
            let mut pair_counts: FastIntKeyMap<u64, usize> = FastIntKeyMap::default();
            let mut ids_scratch: Vec<u32> = Vec::new();

            scan_junction_pairs(
                schema,
                true,
                has_scoped,
                &mut interner,
                &mut pair_counts,
                &mut ids_scratch,
            );

            let ranked = rank_junction_pairs(&mut interner, pair_counts);

            let mut chosen_all_of: BTreeMap<(String, String), (Value, Value, Value)> =
                BTreeMap::new();
            let mut chosen_any_of: BTreeMap<(String, String), (Value, Value, Value)> =
                BTreeMap::new();
            let mut new_defs: Vec<(String, Value)> = Vec::new();
            let mut used_elements: FastIntKeySet<u64> = FastIntKeySet::default();

            for ((kw_tag, left_id, right_id), _) in ranked {
                let left_used = pack_used_element_key(kw_tag, left_id);
                let right_used = pack_used_element_key(kw_tag, right_id);
                if used_elements.contains(&left_used) || used_elements.contains(&right_used) {
                    continue;
                }
                let (Some(left_key), Some(right_key), Some(&left_val), Some(&right_val)) = (
                    interner.key_str(left_id),
                    interner.key_str(right_id),
                    interner.values.get(left_id as usize),
                    interner.values.get(right_id as usize),
                ) else {
                    continue;
                };
                used_elements.insert(left_used);
                used_elements.insert(right_used);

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
                let entry_val = (left_val.clone(), right_val.clone(), reference);
                if kw_tag == 0 {
                    chosen_all_of.insert((left_key.to_owned(), right_key.to_owned()), entry_val);
                } else {
                    chosen_any_of.insert((left_key.to_owned(), right_key.to_owned()), entry_val);
                }
            }
            (chosen_all_of, chosen_any_of, new_defs)
        };

        if new_defs.is_empty() {
            break;
        }

        let all_of_index = PairReplacementIndex::from_map(chosen_all_of);
        let any_of_index = PairReplacementIndex::from_map(chosen_any_of);
        let new_def_names: FastStrSet<String> =
            new_defs.iter().map(|(name, _)| name.clone()).collect();
        apply_pair_replacements(
            schema,
            true,
            has_scoped,
            &all_of_index,
            &any_of_index,
            &new_def_names,
        );
        if let Some(defs) = schema.get_mut("definitions").and_then(Value::as_object_mut) {
            for (name, body) in new_defs {
                defs.insert(name, body);
            }
        }
    }
}

struct ChosenPair {
    left: Value,
    right: Value,
    reference: Value,
    same_sides: bool,
}

/// Disjoint pair-replacement index keyed by pure `$ref` string and exact value hash so
/// `apply_pair_replacements` is `O(arms)` per junction with zero JSON serialization or rescanning.
struct PairReplacementIndex {
    pairs: Vec<ChosenPair>,
    ref_to_pair: FastStrMap<String, (usize, bool)>,
    element_to_pair: IdentityU64Map<ExactValueBucket<(usize, bool)>>,
}

impl PairReplacementIndex {
    fn from_map(map: BTreeMap<(String, String), (Value, Value, Value)>) -> Self {
        let mut pairs = Vec::with_capacity(map.len());
        let mut ref_to_pair: FastStrMap<String, (usize, bool)> = FastStrMap::default();
        let mut element_to_pair: IdentityU64Map<ExactValueBucket<(usize, bool)>> =
            IdentityU64Map::default();
        for (_, (left, right, reference)) in map {
            let index = pairs.len();
            let same_sides = exact_value_eq(&left, &right);
            if let Some(ref_str) = pure_ref_str(&left) {
                ref_to_pair.insert(ref_str.to_owned(), (index, false));
            } else {
                let left_hash = exact_value_hash(&left);
                match element_to_pair.entry(left_hash) {
                    std::collections::hash_map::Entry::Occupied(mut e) => {
                        e.get_mut().push((index, false));
                    }
                    std::collections::hash_map::Entry::Vacant(e) => {
                        e.insert(ExactValueBucket::One((index, false)));
                    }
                }
            }
            if !same_sides {
                if let Some(ref_str) = pure_ref_str(&right) {
                    ref_to_pair.insert(ref_str.to_owned(), (index, true));
                } else {
                    let right_hash = exact_value_hash(&right);
                    match element_to_pair.entry(right_hash) {
                        std::collections::hash_map::Entry::Occupied(mut e) => {
                            e.get_mut().push((index, true));
                        }
                        std::collections::hash_map::Entry::Vacant(e) => {
                            e.insert(ExactValueBucket::One((index, true)));
                        }
                    }
                }
            }
            pairs.push(ChosenPair {
                left,
                right,
                reference,
                same_sides,
            });
        }
        Self {
            pairs,
            ref_to_pair,
            element_to_pair,
        }
    }

    fn is_empty(&self) -> bool {
        self.pairs.is_empty()
    }

    #[inline]
    fn lookup_pair(&self, value: &Value) -> Option<(usize, bool)> {
        if let Some(ref_str) = pure_ref_str(value) {
            return self.ref_to_pair.get(ref_str).copied();
        }
        if self.element_to_pair.is_empty() {
            return None;
        }
        let hash = exact_value_hash(value);
        let bucket = self.element_to_pair.get(&hash)?;
        for &(pair_idx, is_right) in bucket.as_slice() {
            if let Some(pair) = self.pairs.get(pair_idx) {
                let target = if is_right { &pair.right } else { &pair.left };
                if exact_value_eq(target, value) {
                    return Some((pair_idx, is_right));
                }
            }
        }
        None
    }
}

fn count_junction_array_pairs<'a>(
    kw_tag: u8,
    items: &'a [Value],
    interner: &mut PairInterner<'a>,
    counts: &mut FastIntKeyMap<u64, usize>,
    ids: &mut Vec<u32>,
) {
    if !(2..=96).contains(&items.len()) {
        return;
    }
    ids.clear();
    ids.extend(items.iter().map(|item| interner.intern(item)));
    for left_idx in 0..ids.len() {
        let Some(&left_id) = ids.get(left_idx) else {
            continue;
        };
        for right_idx in (left_idx + 1)..ids.len() {
            let Some(&right_id) = ids.get(right_idx) else {
                continue;
            };
            let (a, b) = if left_id <= right_id {
                (left_id, right_id)
            } else {
                (right_id, left_id)
            };
            *counts
                .entry(pack_junction_pair_key(kw_tag, a, b))
                .or_insert(0) += 1;
        }
    }
}

fn scan_junction_pairs<'a>(
    node: &'a Value,
    is_root: bool,
    has_scoped: bool,
    interner: &mut PairInterner<'a>,
    counts: &mut FastIntKeyMap<u64, usize>,
    ids: &mut Vec<u32>,
) {
    if !is_root && has_scoped && has_reference_scope(node) {
        return;
    }
    let Some(object) = node.as_object() else {
        return;
    };
    if !is_root
        && object.len() == 1
        && let Some((key, val)) = object.iter().next()
    {
        match key.as_str() {
            "$ref" | "type" | "const" | "enum" | "required" | "pattern" | "description"
            | "title" | "default" | "format" | "minimum" | "maximum" | "exclusiveMinimum"
            | "exclusiveMaximum" | "multipleOf" | "minLength" | "maxLength" | "minItems"
            | "maxItems" | "uniqueItems" | "minProperties" | "maxProperties" => {
                return;
            }
            "allOf" | "anyOf" => {
                if let Value::Array(items) = val {
                    let kw_tag = u8::from(key == "anyOf");
                    count_junction_array_pairs(kw_tag, items, interner, counts, ids);
                    for child in items {
                        if child.is_object() {
                            scan_junction_pairs(child, false, has_scoped, interner, counts, ids);
                        }
                    }
                }
                return;
            }
            "not" => {
                if val.is_object() {
                    scan_junction_pairs(val, false, has_scoped, interner, counts, ids);
                }
                return;
            }
            "properties" => {
                if let Value::Object(props) = val {
                    for child in props.values() {
                        if child.is_object() {
                            scan_junction_pairs(child, false, has_scoped, interner, counts, ids);
                        }
                    }
                }
                return;
            }
            _ => {}
        }
    }
    if !is_root
        && (object.len() == 2 || object.len() == 3)
        && object
            .keys()
            .all(|k| matches!(k.as_str(), "if" | "then" | "else"))
    {
        for child in object.values() {
            if child.is_object() {
                scan_junction_pairs(child, false, has_scoped, interner, counts, ids);
            }
        }
        return;
    }
    for (kw_tag, kw) in [(0u8, "allOf"), (1u8, "anyOf")] {
        if let Some(Value::Array(items)) = object.get(kw) {
            count_junction_array_pairs(kw_tag, items, interner, counts, ids);
        }
    }
    visit_subschemas(node, ReferenceSiblings::Visit, &mut |child| {
        scan_junction_pairs(child, false, has_scoped, interner, counts, ids);
    });
}

fn replace_pairs_in_array(items: &mut Vec<Value>, index: &PairReplacementIndex) {
    struct PairHit {
        pair_idx: usize,
        left_pos: Option<usize>,
        right_pos: Option<usize>,
    }

    let mut hits: Vec<PairHit> = Vec::new();
    for (pos, item) in items.iter().enumerate() {
        let Some((pair_idx, is_right)) = index.lookup_pair(item) else {
            continue;
        };
        if index
            .pairs
            .get(pair_idx)
            .is_some_and(|pair| pair.same_sides)
        {
            continue;
        }
        if let Some(hit) = hits.iter_mut().find(|hit| hit.pair_idx == pair_idx) {
            if is_right {
                hit.right_pos.get_or_insert(pos);
            } else {
                hit.left_pos.get_or_insert(pos);
            }
        } else {
            hits.push(PairHit {
                pair_idx,
                left_pos: (!is_right).then_some(pos),
                right_pos: is_right.then_some(pos),
            });
        }
    }
    let mut matched: Vec<(usize, usize, usize)> = hits
        .into_iter()
        .filter_map(|hit| Some((hit.pair_idx, hit.left_pos?, hit.right_pos?)))
        .collect();
    if matched.is_empty() {
        return;
    }
    if let &[(pair_idx, left_pos, right_pos)] = matched.as_slice() {
        if let Some(pair) = index.pairs.get(pair_idx) {
            let (high, low) = if left_pos > right_pos {
                (left_pos, right_pos)
            } else {
                (right_pos, left_pos)
            };
            items.remove(high);
            items.remove(low);
            items.push(pair.reference.clone());
        }
        return;
    }
    matched.sort_unstable_by_key(|&(pair_idx, _, _)| pair_idx);
    let mut removed: Vec<usize> = Vec::with_capacity(matched.len() * 2);
    for &(_, left_pos, right_pos) in &matched {
        removed.push(left_pos);
        removed.push(right_pos);
    }
    removed.sort_unstable();
    removed.dedup();
    let mut remove_cursor = 0usize;
    let mut idx = 0usize;
    items.retain(|_| {
        let current = idx;
        idx += 1;
        if removed.get(remove_cursor) == Some(&current) {
            remove_cursor += 1;
            false
        } else {
            true
        }
    });
    for (pair_idx, _, _) in matched {
        if let Some(pair) = index.pairs.get(pair_idx) {
            items.push(pair.reference.clone());
        }
    }
}

fn apply_pair_replacements_fast(
    object: &mut Map<String, Value>,
    has_scoped: bool,
    all_of_pairs: &PairReplacementIndex,
    any_of_pairs: &PairReplacementIndex,
    skip_defs: &FastStrSet<String>,
) -> bool {
    if object.len() == 1
        && let Some((key, val)) = object.iter_mut().next()
    {
        match key.as_str() {
            "$ref" | "type" | "const" | "enum" | "required" | "pattern" | "description"
            | "title" | "default" | "format" | "minimum" | "maximum" | "exclusiveMinimum"
            | "exclusiveMaximum" | "multipleOf" | "minLength" | "maxLength" | "minItems"
            | "maxItems" | "uniqueItems" | "minProperties" | "maxProperties" => {
                return true;
            }
            "allOf" | "anyOf" => {
                let index = if key == "allOf" {
                    all_of_pairs
                } else {
                    any_of_pairs
                };
                if let Value::Array(items) = val {
                    if !index.is_empty() && items.len() >= 2 {
                        replace_pairs_in_array(items, index);
                    }
                    for child in items {
                        if child.is_object() {
                            apply_pair_replacements(
                                child,
                                false,
                                has_scoped,
                                all_of_pairs,
                                any_of_pairs,
                                skip_defs,
                            );
                        }
                    }
                }
                return true;
            }
            "not" => {
                if val.is_object() {
                    apply_pair_replacements(
                        val,
                        false,
                        has_scoped,
                        all_of_pairs,
                        any_of_pairs,
                        skip_defs,
                    );
                }
                return true;
            }
            "properties" => {
                if let Value::Object(props) = val {
                    for child in props.values_mut() {
                        if child.is_object() {
                            apply_pair_replacements(
                                child,
                                false,
                                has_scoped,
                                all_of_pairs,
                                any_of_pairs,
                                skip_defs,
                            );
                        }
                    }
                }
                return true;
            }
            _ => return false,
        }
    }
    if (object.len() == 2 || object.len() == 3)
        && object
            .keys()
            .all(|k| matches!(k.as_str(), "if" | "then" | "else"))
    {
        for child in object.values_mut() {
            if child.is_object() {
                apply_pair_replacements(
                    child,
                    false,
                    has_scoped,
                    all_of_pairs,
                    any_of_pairs,
                    skip_defs,
                );
            }
        }
        return true;
    }
    false
}

fn apply_pair_replacements(
    node: &mut Value,
    is_root: bool,
    has_scoped: bool,
    all_of_pairs: &PairReplacementIndex,
    any_of_pairs: &PairReplacementIndex,
    skip_defs: &FastStrSet<String>,
) {
    if !is_root && has_scoped && has_reference_scope(node) {
        return;
    }
    if let Some(object) = node.as_object_mut() {
        if !is_root
            && apply_pair_replacements_fast(
                object,
                has_scoped,
                all_of_pairs,
                any_of_pairs,
                skip_defs,
            )
        {
            return;
        }
        for (kw, index) in [("allOf", all_of_pairs), ("anyOf", any_of_pairs)] {
            if !index.is_empty()
                && let Some(Value::Array(items)) = object.get_mut(kw)
                && items.len() >= 2
            {
                replace_pairs_in_array(items, index);
            }
        }
        if is_root {
            let definitions = object.remove("definitions");
            visit_subschemas_mut(node, ReferenceSiblings::Visit, &mut |child| {
                apply_pair_replacements(
                    child,
                    false,
                    has_scoped,
                    all_of_pairs,
                    any_of_pairs,
                    skip_defs,
                );
            });
            if let Some(mut definitions) = definitions {
                if let Some(defs) = definitions.as_object_mut() {
                    for (name, body) in defs.iter_mut() {
                        if !skip_defs.contains(name) {
                            apply_pair_replacements(
                                body,
                                false,
                                has_scoped,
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
        apply_pair_replacements(
            child,
            false,
            has_scoped,
            all_of_pairs,
            any_of_pairs,
            skip_defs,
        );
    });
}

fn decrement_removed_body_refs(
    node: &Value,
    has_scoped: bool,
    private: &FastStrSet<String>,
    total: &mut FastStrMap<String, usize>,
    queue: &mut Vec<String>,
) {
    if has_scoped && has_reference_scope(node) {
        return;
    }
    if let Some(object) = node.as_object() {
        if let Some(reference) = object.get("$ref").and_then(Value::as_str)
            && let Some(DefinitionReferenceParts {
                keyword: DefinitionsKeyword::Definitions,
                name,
                suffix: _,
            }) = parse_definition_reference_parts(reference)
            && let Some(count) = total.get_mut(name.as_ref())
            && *count > 0
        {
            *count -= 1;
            if *count == 0 && private.contains(name.as_ref()) {
                queue.push(name.into_owned());
            }
        }
        if object.len() == 1 && object.contains_key("$ref") {
            return;
        }
    }
    visit_subschemas(node, ReferenceSiblings::Visit, &mut |child| {
        decrement_removed_body_refs(child, has_scoped, private, total, queue);
    });
}

fn prune_unused_private_definitions(
    schema: &mut Value,
    private: &FastStrSet<String>,
    has_scoped: bool,
) {
    let (mut total, mut queue) = {
        let usage = collect_usage(schema, has_scoped);
        let Some(defs) = schema.get("definitions").and_then(Value::as_object) else {
            return;
        };
        let mut total: FastStrMap<String, usize> = FastStrMap::with_capacity_and_hasher(
            usage.len(),
            std::hash::BuildHasherDefault::default(),
        );
        for (name, counts) in usage {
            total.insert(name.into_owned(), counts.total);
        }
        let queue: Vec<String> = defs
            .keys()
            .filter(|name| private.contains(*name) && total.get(*name).copied().unwrap_or(0) == 0)
            .cloned()
            .collect();
        (total, queue)
    };
    if queue.is_empty() {
        return;
    }
    let Some(defs) = schema.get_mut("definitions").and_then(Value::as_object_mut) else {
        return;
    };
    while let Some(name) = queue.pop() {
        if let Some(body) = defs.remove(&name) {
            decrement_removed_body_refs(&body, has_scoped, private, &mut total, &mut queue);
        }
    }
}

#[cfg(test)]
#[path = "tests/compact_draft07.rs"]
mod tests;
