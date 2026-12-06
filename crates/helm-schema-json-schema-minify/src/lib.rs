//! JSON Schema output minimization.
//!
//! This crate is deliberately independent of Helm. It treats the input as a
//! JSON Schema document, finds repeated schema subtrees, and rewrites repeated
//! occurrences to internal definitions and `$ref` entries.

mod compact_draft07;
mod definition_graph;
mod junction_groups;
mod naming;
mod single_use;

use std::collections::{BTreeMap, BTreeSet};
use std::hash::Hasher as _;

use ahash::{AHashMap, AHashSet, AHasher};
use helm_schema_json_schema_walk::{
    DefinitionReferenceParts, DefinitionsKeyword, ReferenceSiblings, SchemaMetadataIndex,
    compact_json_byte_len, local_reference_fragment, map_is_always_sorted,
    parse_definition_reference_parts, visit_subschemas, visit_subschemas_mut,
};
use serde_json::{Map, Value};

pub use naming::{
    DefinitionNames, DefinitionOrigin, ShortenedSchema, expand_short_definition_names,
    name_definitions, rename_definitions, shorten_definition_names,
};

/// The maximum size of a chart file, including its final newline, accepted by Helm.
pub const HELM_MAX_CHART_FILE_BYTES: usize = 5 * 1024 * 1024;

/// Deduplicate repeated JSON Schema subtrees into root-level definitions.
///
/// Only schema-position objects are eligible. Data arrays and objects used as
/// keyword payloads, such as `required`, `enum`, `type`, or Kubernetes
/// extension metadata, are never replaced with `$ref`.
///
/// Subtree extraction uses the caller's private definition handles and
/// private planning ids. After naming the definitions, repeated junction
/// operands share new definitions only when they save serialized bytes.
#[must_use]
#[tracing::instrument(skip_all)]
pub fn minimize_schema(
    mut schema: Value,
    anonymous: &BTreeMap<String, Vec<DefinitionOrigin>>,
    names: DefinitionNames,
) -> Value {
    let has_private_definitions = anonymous.values().any(Vec::is_empty);
    definition_graph::compact(&mut schema, anonymous);
    if has_private_definitions
        && definition_count(&schema) >= compact_draft07::COMPACT_DEFINITION_THRESHOLD
    {
        compact_draft07::compact_property_tests(&mut schema);
    }
    let (mut minimized, generated) = extract_repeated_subschemas(schema);
    let mut anonymous = anonymous.clone();
    for id in generated {
        anonymous.entry(id).or_default();
    }
    single_use::inline_single_use_definitions(&mut minimized);
    if has_private_definitions {
        junction_groups::flatten_junctions(&mut minimized);
        if definition_count(&minimized) >= compact_draft07::COMPACT_DEFINITION_THRESHOLD {
            compact_draft07::compact(&mut minimized, &mut anonymous);
        }
    }
    name_definitions(&mut minimized, &anonymous, names);
    if has_private_definitions {
        junction_groups::share_reference_groups(&mut minimized);
    }
    minimized
}

fn definition_count(schema: &Value) -> usize {
    schema
        .get("definitions")
        .and_then(Value::as_object)
        .map_or(0, Map::len)
}

/// Extracts repeated subtrees under planning ids, which are returned.
#[tracing::instrument(skip_all)]
fn extract_repeated_subschemas(schema: Value) -> (Value, BTreeSet<String>) {
    extract_repeated_subschemas_with_scope(schema, false, true)
}

/// Extracts repeated subtrees, optionally reusing caller-verified reference-scope
/// invariants (`plain_refs_only`: every `$ref` is a plain `#/definitions/<k>`
/// with no suffix; `has_scoped`: whether any non-root subschema introduces a
/// reference scope).
pub(crate) fn extract_repeated_subschemas_with_scope(
    mut schema: Value,
    plain_refs_only: bool,
    has_scoped: bool,
) -> (Value, BTreeSet<String>) {
    let keyword = DefinitionsKeyword::for_schema(&schema);
    if !can_insert_generated_definitions(&schema, keyword) {
        return (schema, BTreeSet::new());
    }

    let protected = if plain_refs_only {
        normalize_logical_schema_at_scoped(&mut schema, None, true, has_scoped);
        None
    } else {
        let Some(protected) = normalize_logical_schema(&mut schema) else {
            return (schema, BTreeSet::new());
        };
        Some(protected)
    };
    let protected_ref = protected.as_ref();
    let min_ref_bytes = min_reference_bytes(keyword);
    let metadata = SchemaMetadataIndex::new_schema_objects(&schema);
    let mut fingerprint_counts = AHashMap::new();
    collect_candidate_fingerprints(
        &schema,
        &metadata,
        protected_ref,
        min_ref_bytes,
        true,
        has_scoped,
        &mut fingerprint_counts,
    );
    fingerprint_counts.retain(|_, occurrences| *occurrences > 1);
    if fingerprint_counts.is_empty() {
        return (schema, BTreeSet::new());
    }
    let planned = {
        let mut candidates = AHashMap::new();
        collect_exact_candidates(
            &schema,
            &metadata,
            protected_ref,
            min_ref_bytes,
            true,
            has_scoped,
            &fingerprint_counts,
            &mut candidates,
        );
        let existing_names = existing_definition_names(&schema, keyword);
        plan_definitions(existing_names, candidates, keyword)
    };
    if planned.is_empty() {
        return (schema, BTreeSet::new());
    }

    let mut definitions = BTreeMap::new();
    rewrite_schema_in_place(
        &mut schema,
        true,
        &metadata,
        protected_ref,
        min_ref_bytes,
        has_scoped,
        &planned,
        &mut definitions,
        keyword,
    );
    inline_unprofitable_definitions(&mut schema, &mut definitions, &planned, keyword, has_scoped);
    let generated = definitions.keys().cloned().collect::<BTreeSet<_>>();
    insert_definitions(&mut schema, definitions, keyword);
    (schema, generated)
}

#[inline]
const fn min_reference_bytes(keyword: DefinitionsKeyword) -> usize {
    // Shortest planning id is base62(1) = "1" (length 1):
    // `{"$ref":"#/<keyword>/1"}` -> 14 + keyword.len() + 1 bytes.
    15 + keyword.as_str().len()
}

fn can_insert_generated_definitions(schema: &Value, keyword: DefinitionsKeyword) -> bool {
    match schema {
        Value::Object(object) => object
            .get(keyword.as_str())
            .is_none_or(serde_json::Value::is_object),
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
struct CandidateFingerprint {
    digest: u128,
    byte_len: usize,
}

#[derive(Debug)]
struct ExactCandidate<'a> {
    schema: &'a Value,
    byte_len: usize,
    occurrences: usize,
}

/// An extraction decision, keyed by a private planning id that is replaced by
/// the definition's readable name once extraction is final.
#[derive(Debug)]
struct PlannedDefinition {
    schema: Value,
    id: String,
}

#[derive(Debug, Default)]
struct PlannedDefinitions {
    by_fingerprint: AHashMap<CandidateFingerprint, Vec<PlannedDefinition>>,
}

impl PlannedDefinitions {
    fn is_empty(&self) -> bool {
        self.by_fingerprint.is_empty()
    }

    fn definition_id(&self, fingerprint: CandidateFingerprint, schema: &Value) -> Option<&String> {
        self.by_fingerprint
            .get(&fingerprint)?
            .iter()
            .find(|definition| definition.schema == *schema)
            .map(|definition| &definition.id)
    }
}

#[inline]
fn is_pure_ref_object(schema: &Value) -> bool {
    schema.as_object().is_some_and(|object| {
        object.len() == 1 && object.keys().next().map(String::as_str) == Some("$ref")
    })
}

fn collect_candidate_fingerprints(
    schema: &Value,
    metadata: &SchemaMetadataIndex,
    protected: Option<&AHashSet<usize>>,
    min_ref_bytes: usize,
    is_root: bool,
    has_scoped: bool,
    candidates: &mut AHashMap<CandidateFingerprint, usize>,
) {
    if !is_root && has_scoped && has_reference_scope(schema) {
        return;
    }
    if !is_root
        && !protected.is_some_and(|set| set.contains(&value_address(schema)))
        && let Some(fingerprint) = candidate_fingerprint(schema, metadata, min_ref_bytes)
    {
        *candidates.entry(fingerprint).or_insert(0) += 1;
    }
    if !is_root && is_pure_ref_object(schema) {
        return;
    }

    visit_subschemas(schema, ReferenceSiblings::Visit, &mut |subschema| {
        collect_candidate_fingerprints(
            subschema,
            metadata,
            protected,
            min_ref_bytes,
            false,
            has_scoped,
            candidates,
        );
    });
}

#[allow(
    clippy::too_many_arguments,
    reason = "internal recursive walker threading immutable extraction context"
)]
fn collect_exact_candidates<'a>(
    schema: &'a Value,
    metadata: &SchemaMetadataIndex,
    protected: Option<&AHashSet<usize>>,
    min_ref_bytes: usize,
    is_root: bool,
    has_scoped: bool,
    selected: &AHashMap<CandidateFingerprint, usize>,
    candidates: &mut AHashMap<CandidateFingerprint, Vec<ExactCandidate<'a>>>,
) {
    if !is_root && has_scoped && has_reference_scope(schema) {
        return;
    }
    if !is_root
        && !protected.is_some_and(|set| set.contains(&value_address(schema)))
        && let Some(fingerprint) = candidate_fingerprint(schema, metadata, min_ref_bytes)
        && selected.contains_key(&fingerprint)
    {
        let bucket = candidates.entry(fingerprint).or_default();
        if let Some(candidate) = bucket
            .iter_mut()
            .find(|candidate| exact_value_eq(candidate.schema, schema))
        {
            candidate.occurrences += 1;
        } else {
            bucket.push(ExactCandidate {
                schema,
                byte_len: fingerprint.byte_len,
                occurrences: 1,
            });
        }
    }
    if !is_root && is_pure_ref_object(schema) {
        return;
    }

    visit_subschemas(schema, ReferenceSiblings::Visit, &mut |subschema| {
        collect_exact_candidates(
            subschema,
            metadata,
            protected,
            min_ref_bytes,
            false,
            has_scoped,
            selected,
            candidates,
        );
    });
}

fn plan_definitions(
    mut existing_names: BTreeSet<String>,
    candidates: AHashMap<CandidateFingerprint, Vec<ExactCandidate<'_>>>,
    keyword: DefinitionsKeyword,
) -> PlannedDefinitions {
    let mut repeated: Vec<(CandidateFingerprint, ExactCandidate<'_>)> = candidates
        .into_iter()
        .flat_map(|(fingerprint, candidates)| {
            candidates
                .into_iter()
                .filter(|candidate| candidate.occurrences > 1)
                .map(move |candidate| (fingerprint, candidate))
        })
        .collect();
    // Largest subtree first, then most occurrences; tie-break by canonical JSON
    // string only within groups sharing identical `(byte_len, occurrences)`.
    repeated.sort_unstable_by(|(_, left), (_, right)| {
        right
            .byte_len
            .cmp(&left.byte_len)
            .then_with(|| right.occurrences.cmp(&left.occurrences))
    });
    let mut group_start = 0usize;
    while group_start < repeated.len() {
        let Some((_, first)) = repeated.get(group_start) else {
            break;
        };
        let key = (first.byte_len, first.occurrences);
        let mut group_end = group_start + 1;
        while let Some((_, next)) = repeated.get(group_end) {
            if (next.byte_len, next.occurrences) != key {
                break;
            }
            group_end += 1;
        }
        if group_end - group_start > 1
            && let Some(group) = repeated.get_mut(group_start..group_end)
        {
            group.sort_by_cached_key(|(_, candidate)| {
                helm_schema_json_schema_walk::canonical_json_string(candidate.schema)
            });
        }
        group_start = group_end;
    }

    let mut planned = PlannedDefinitions::default();
    let mut next_id = 1usize;
    for (fingerprint, candidate) in repeated {
        let (id, following_id) = next_planning_id(&existing_names, next_id);
        if estimated_savings(candidate.byte_len, candidate.occurrences, &id, keyword) <= 0 {
            continue;
        }
        existing_names.insert(id.clone());
        next_id = following_id;
        planned
            .by_fingerprint
            .entry(fingerprint)
            .or_default()
            .push(PlannedDefinition {
                schema: candidate.schema.clone(),
                id,
            });
    }
    planned
}

fn next_planning_id(existing_names: &BTreeSet<String>, next_id: usize) -> (String, usize) {
    let mut id = next_id;
    loop {
        let candidate = base62(id);
        id += 1;
        if !existing_names.contains(&candidate) {
            return (candidate, id);
        }
    }
}

fn base62(mut value: usize) -> String {
    const DIGITS: &[u8; 62] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";

    let mut reversed = Vec::new();
    loop {
        let Some(digit) = DIGITS.get(value % DIGITS.len()) else {
            return String::new();
        };
        reversed.push(char::from(*digit));
        value /= DIGITS.len();
        if value == 0 {
            break;
        }
    }
    reversed.into_iter().rev().collect()
}

fn estimated_savings(
    schema_bytes: usize,
    occurrences: usize,
    name: &str,
    keyword: DefinitionsKeyword,
) -> i128 {
    let ref_bytes = if name.bytes().all(|b| b.is_ascii_alphanumeric()) {
        14 + keyword.as_str().len() + name.len()
    } else {
        helm_schema_json_schema_walk::canonical_json_string(&reference_schema(name, keyword)).len()
    };
    let original = schema_bytes.saturating_mul(occurrences);
    let rewritten = schema_bytes
        .saturating_add(ref_bytes.saturating_mul(occurrences))
        .saturating_add(name.len())
        .saturating_add(keyword.as_str().len())
        .saturating_add(16);
    original as i128 - rewritten as i128
}

#[allow(
    clippy::too_many_arguments,
    reason = "internal recursive walker threading immutable extraction context"
)]
fn rewrite_schema_in_place(
    node: &mut Value,
    is_root: bool,
    metadata: &SchemaMetadataIndex,
    protected: Option<&AHashSet<usize>>,
    min_ref_bytes: usize,
    has_scoped: bool,
    planned: &PlannedDefinitions,
    definitions: &mut BTreeMap<String, Value>,
    keyword: DefinitionsKeyword,
) {
    if !is_root && has_scoped && has_reference_scope(node) {
        return;
    }
    if !is_root
        && !protected.is_some_and(|set| set.contains(&value_address(node)))
        && let Some(fingerprint) = candidate_fingerprint(node, metadata, min_ref_bytes)
        && let Some(name) = planned.definition_id(fingerprint, node)
    {
        let name = name.clone();
        if definitions.contains_key(&name) {
            *node = reference_schema(&name, keyword);
        } else {
            // Rewrite children in place while every child still occupies its
            // original indexed address, then move the completed body out.
            visit_subschemas_mut(node, ReferenceSiblings::Visit, &mut |child| {
                rewrite_schema_in_place(
                    child,
                    false,
                    metadata,
                    protected,
                    min_ref_bytes,
                    has_scoped,
                    planned,
                    definitions,
                    keyword,
                );
            });
            let body = std::mem::replace(node, reference_schema(&name, keyword));
            definitions.insert(name, body);
        }
        return;
    }
    if !is_root && is_pure_ref_object(node) {
        return;
    }
    visit_subschemas_mut(node, ReferenceSiblings::Visit, &mut |child| {
        rewrite_schema_in_place(
            child,
            false,
            metadata,
            protected,
            min_ref_bytes,
            has_scoped,
            planned,
            definitions,
            keyword,
        );
    });
}

#[tracing::instrument(skip_all)]
fn inline_unprofitable_definitions(
    schema: &mut Value,
    definitions: &mut BTreeMap<String, Value>,
    planned: &PlannedDefinitions,
    keyword: DefinitionsKeyword,
    has_scoped: bool,
) {
    let names = definitions.keys().cloned().collect::<AHashSet<_>>();
    let mut counts = AHashMap::new();
    count_generated_references(schema, &names, &mut counts, keyword, has_scoped);
    for body in definitions.values() {
        count_generated_references(body, &names, &mut counts, keyword, has_scoped);
    }
    // A generated body references only strictly smaller extracted subtrees.
    // Resolve its children before measuring the body's actual emitted size.
    let mut order = planned
        .by_fingerprint
        .iter()
        .flat_map(|(fingerprint, candidates)| {
            candidates
                .iter()
                .map(|candidate| (fingerprint.byte_len, candidate.id.clone()))
        })
        .collect::<Vec<_>>();
    order.sort();
    let mut removed = AHashMap::new();
    for (_, name) in order {
        let Some(mut body) = definitions.remove(&name) else {
            continue;
        };
        inline_generated_references(&mut body, &removed, keyword, has_scoped);
        let uses = counts.get(&name).copied().unwrap_or_default();
        if estimated_savings(compact_json_byte_len(&body), uses, &name, keyword) > 0 {
            definitions.insert(name, body);
            continue;
        }
        let mut children = AHashMap::new();
        count_generated_references(&body, &names, &mut children, keyword, has_scoped);
        for (child, references) in children {
            let count = counts.entry(child).or_default();
            *count = count
                .saturating_sub(references)
                .saturating_add(references.saturating_mul(uses));
        }
        removed.insert(name, body);
    }
    inline_generated_references(schema, &removed, keyword, has_scoped);
}

fn inline_generated_references(
    schema: &mut Value,
    replacements: &AHashMap<String, Value>,
    keyword: DefinitionsKeyword,
    has_scoped: bool,
) {
    if replacements.is_empty() {
        return;
    }
    if let Some(object) = schema.as_object() {
        if let Some(reference) = object.get("$ref").and_then(Value::as_str)
            && let Some(DefinitionReferenceParts {
                keyword: ref_keyword,
                name,
                suffix,
            }) = parse_definition_reference_parts(reference)
            && ref_keyword == keyword
            && suffix.is_empty()
            && let Some(replacement) = replacements.get(name.as_ref())
        {
            // Replacement bodies already contain their resolved smaller subtrees.
            // Substitution is one step, so inserted bodies are not visited again.
            schema.clone_from(replacement);
            return;
        }
        if object.len() == 1 && object.contains_key("$ref") {
            return;
        }
    }
    visit_subschemas_mut(schema, ReferenceSiblings::Visit, &mut |subschema| {
        if !has_scoped || !has_reference_scope(subschema) {
            inline_generated_references(subschema, replacements, keyword, has_scoped);
        }
    });
}

fn count_generated_references(
    schema: &Value,
    generated_names: &AHashSet<String>,
    counts: &mut AHashMap<String, usize>,
    keyword: DefinitionsKeyword,
    has_scoped: bool,
) {
    if let Some(object) = schema.as_object() {
        if let Some(reference) = object.get("$ref").and_then(Value::as_str)
            && let Some(DefinitionReferenceParts {
                keyword: ref_keyword,
                name,
                suffix,
            }) = parse_definition_reference_parts(reference)
            && ref_keyword == keyword
            && suffix.is_empty()
            && generated_names.contains(name.as_ref())
        {
            if let Some(count) = counts.get_mut(name.as_ref()) {
                *count += 1;
            } else {
                counts.insert(name.into_owned(), 1);
            }
        }
        if object.len() == 1 && object.contains_key("$ref") {
            return;
        }
    }
    visit_subschemas(schema, ReferenceSiblings::Visit, &mut |subschema| {
        if !has_scoped || !has_reference_scope(subschema) {
            count_generated_references(subschema, generated_names, counts, keyword, has_scoped);
        }
    });
}

fn insert_definitions(
    schema: &mut Value,
    definitions: BTreeMap<String, Value>,
    keyword: DefinitionsKeyword,
) {
    let Value::Object(root) = schema else {
        return;
    };
    let entry = root
        .entry(keyword.as_str().to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let Value::Object(existing) = entry else {
        return;
    };
    for (name, value) in definitions {
        existing.insert(name, value);
    }
}

fn candidate_fingerprint(
    schema: &Value,
    metadata: &SchemaMetadataIndex,
    min_ref_bytes: usize,
) -> Option<CandidateFingerprint> {
    if !matches!(schema, Value::Object(_)) {
        return None;
    }
    let metadata = metadata.get(schema)?;
    if metadata.contains_unsafe_reference_scope_keyword() {
        return None;
    }
    let canonical = metadata.canonical();
    if canonical.byte_len() <= min_ref_bytes {
        return None;
    }
    Some(CandidateFingerprint {
        digest: canonical.digest(),
        byte_len: canonical.byte_len(),
    })
}

#[tracing::instrument(skip_all)]
fn normalize_logical_schema(schema: &mut Value) -> Option<AHashSet<usize>> {
    let protected = protected_reference_targets(schema)?;
    let root_addr = value_address(schema);
    let defs_addr = schema.get("definitions").map(value_address);
    let dollar_defs_addr = schema.get("$defs").map(value_address);
    let only_root_containers = protected.iter().all(|&addr| {
        addr == root_addr || Some(addr) == defs_addr || Some(addr) == dollar_defs_addr
    });
    normalize_logical_schema_at_scoped(schema, Some(&protected), true, true);
    if only_root_containers {
        // Normalization only rewrites `allOf`/`anyOf` arrays, never moving root or root containers.
        Some(protected)
    } else {
        protected_reference_targets(schema)
    }
}

pub(crate) fn normalize_logical_schema_at_scoped(
    schema: &mut Value,
    protected: Option<&AHashSet<usize>>,
    is_root: bool,
    has_scoped: bool,
) {
    if !is_root && has_scoped && has_reference_scope(schema) {
        return;
    }
    if !is_root && is_pure_ref_object(schema) {
        return;
    }
    visit_subschemas_mut(schema, ReferenceSiblings::Visit, &mut |child| {
        normalize_logical_schema_at_scoped(child, protected, false, has_scoped);
    });
    let Value::Object(object) = schema else {
        return;
    };
    for keyword in ["allOf", "anyOf"] {
        let Some(array) = object.get_mut(keyword) else {
            continue;
        };
        if protected.is_some_and(|set| set.contains(&value_address(array))) {
            continue;
        }
        let Value::Array(items) = array else {
            continue;
        };
        if items.len() == 1
            && items.first().is_some_and(|item| {
                !item.as_object().is_some_and(|child| {
                    child.len() == 1 && child.get(keyword).is_some_and(Value::is_array)
                })
            })
        {
            continue;
        }
        let mut flattened = Vec::with_capacity(items.len());
        for mut item in std::mem::take(items) {
            let nested = match &mut item {
                Value::Object(child) if child.len() == 1 => {
                    child.get_mut(keyword).and_then(Value::as_array_mut)
                }
                _ => None,
            };
            if let Some(nested) = nested {
                flattened.append(nested);
            } else {
                flattened.push(item);
            }
        }
        if flattened.len() <= 1 {
            *items = flattened;
            continue;
        }
        if flattened.len() == 2 {
            let mut iter = flattened.into_iter();
            if let (Some(left), Some(right)) = (iter.next(), iter.next()) {
                let left_digest = logical_sort_digest(&left);
                let right_digest = logical_sort_digest(&right);
                *items = match left_digest.cmp(&right_digest) {
                    std::cmp::Ordering::Less => vec![left, right],
                    std::cmp::Ordering::Greater => vec![right, left],
                    std::cmp::Ordering::Equal => {
                        if left == right {
                            vec![left]
                        } else if helm_schema_json_schema_walk::canonical_json_string(&left)
                            <= helm_schema_json_schema_walk::canonical_json_string(&right)
                        {
                            vec![left, right]
                        } else {
                            vec![right, left]
                        }
                    }
                };
            }
            continue;
        }
        let mut buckets = BTreeMap::<u128, Vec<Value>>::new();
        for item in flattened {
            let bucket = buckets.entry(logical_sort_digest(&item)).or_default();
            if !bucket.contains(&item) {
                bucket.push(item);
            }
        }
        *items = buckets
            .into_values()
            .flat_map(|mut bucket| {
                if bucket.len() > 1 {
                    bucket.sort_by_cached_key(helm_schema_json_schema_walk::canonical_json_string);
                }
                bucket
            })
            .collect();
    }
}

/// Exact structural equality matching `canonical_json_string(left) == canonical_json_string(right)`,
/// including distinguishing `-0.0` from `0.0`.
#[inline]
pub(crate) fn exact_value_eq(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(a), Value::Bool(b)) => a == b,
        (Value::Number(a), Value::Number(b)) => {
            if a == b {
                match (a.as_f64(), b.as_f64()) {
                    (Some(fa), Some(fb)) => fa.to_bits() == fb.to_bits(),
                    _ => true,
                }
            } else {
                false
            }
        }
        (Value::String(a), Value::String(b)) => a == b,
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| exact_value_eq(x, y))
        }
        (Value::Object(a), Value::Object(b)) => {
            if a.len() != b.len() {
                return false;
            }
            if map_is_always_sorted() {
                a.iter()
                    .zip(b.iter())
                    .all(|((ka, va), (kb, vb))| ka == kb && exact_value_eq(va, vb))
            } else {
                a.iter()
                    .all(|(ka, va)| b.get(ka).is_some_and(|vb| exact_value_eq(va, vb)))
            }
        }
        _ => false,
    }
}

/// Order-independent fast structural hash consistent with [`exact_value_eq`].
#[inline]
pub(crate) fn exact_value_hash(value: &Value) -> u64 {
    fn hash_into(state: &mut AHasher, value: &Value, sorted_maps: bool) {
        match value {
            Value::Null => state.write_u8(0),
            Value::Bool(b) => {
                state.write_u8(1);
                state.write_u8(u8::from(*b));
            }
            Value::Number(n) => {
                state.write_u8(2);
                if let Some(u) = n.as_u64() {
                    state.write_u8(0);
                    state.write_u64(u);
                } else if let Some(i) = n.as_i64() {
                    state.write_u8(1);
                    state.write_i64(i);
                } else if let Some(f) = n.as_f64() {
                    state.write_u8(2);
                    state.write_u64(f.to_bits());
                } else {
                    state.write_u8(3);
                    state.write(n.to_string().as_bytes());
                }
            }
            Value::String(s) => {
                state.write_u8(3);
                state.write_usize(s.len());
                state.write(s.as_bytes());
            }
            Value::Array(items) => {
                state.write_u8(4);
                state.write_usize(items.len());
                for item in items {
                    hash_into(state, item, sorted_maps);
                }
            }
            Value::Object(map) => {
                state.write_u8(5);
                state.write_usize(map.len());
                if sorted_maps {
                    for (key, val) in map {
                        state.write_usize(key.len());
                        state.write(key.as_bytes());
                        hash_into(state, val, sorted_maps);
                    }
                } else {
                    let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
                    keys.sort_unstable();
                    for key in keys {
                        state.write_usize(key.len());
                        state.write(key.as_bytes());
                        if let Some(val) = map.get(key) {
                            hash_into(state, val, sorted_maps);
                        }
                    }
                }
            }
        }
    }

    let mut hasher = AHasher::default();
    hash_into(&mut hasher, value, map_is_always_sorted());
    hasher.finish()
}

/// Zero-heap-allocation single-item bucket for `u64`-hashed exact-value tables.
pub(crate) enum ExactValueBucket<T> {
    One(T),
    Many(Vec<T>),
}

impl<T> ExactValueBucket<T> {
    #[inline]
    pub(crate) fn as_slice(&self) -> &[T] {
        match self {
            Self::One(item) => std::slice::from_ref(item),
            Self::Many(items) => items.as_slice(),
        }
    }

    #[inline]
    pub(crate) fn push(&mut self, item: T) {
        match self {
            Self::One(_) => {
                let placeholder = Self::Many(Vec::new());
                let prev = std::mem::replace(self, placeholder);
                if let Self::One(first) = prev {
                    *self = Self::Many(vec![first, item]);
                }
            }
            Self::Many(items) => items.push(item),
        }
    }
}

fn value_address(value: &Value) -> usize {
    std::ptr::from_ref(value).addr()
}

fn assertion_keywords(object: &Map<String, Value>) -> bool {
    object.keys().all(|keyword| {
        matches!(
            keyword.as_str(),
            "$ref"
                | "allOf"
                | "anyOf"
                | "oneOf"
                | "not"
                | "if"
                | "then"
                | "else"
                | "type"
                | "enum"
                | "const"
                | "required"
                | "properties"
                | "additionalProperties"
                | "patternProperties"
                | "propertyNames"
                | "dependencies"
                | "maximum"
                | "minimum"
                | "exclusiveMaximum"
                | "exclusiveMinimum"
                | "multipleOf"
                | "pattern"
                | "minLength"
                | "maxLength"
                | "minItems"
                | "maxItems"
                | "uniqueItems"
                | "items"
                | "additionalItems"
                | "contains"
                | "minProperties"
                | "maxProperties"
        )
    })
}

#[inline]
fn is_reference_scope_keyword(key: &str) -> bool {
    match key.as_bytes().first() {
        Some(&b'$') => matches!(
            key,
            "$id"
                | "$anchor"
                | "$dynamicAnchor"
                | "$recursiveAnchor"
                | "$dynamicRef"
                | "$recursiveRef"
                | "$schema"
        ),
        Some(&b'i') => key == "id",
        _ => false,
    }
}

#[inline]
fn has_reference_scope(schema: &Value) -> bool {
    let Some(object) = schema.as_object() else {
        return false;
    };
    let len = object.len();
    if len == 0 {
        return false;
    }
    if len == 1 {
        return object
            .keys()
            .next()
            .is_some_and(|key| is_reference_scope_keyword(key));
    }
    if map_is_always_sorted()
        && let (Some(first), Some(last)) = (object.keys().next(), object.keys().next_back())
    {
        if first.as_str() > "id" || last.as_str() < "$anchor" {
            return false;
        }
        if first.as_bytes().first().is_some_and(|&byte| byte > b'$') {
            if last.as_str() < "id" {
                return false;
            }
            return first == "id" || last == "id" || object.contains_key("id");
        }
    }
    object.keys().any(|key| is_reference_scope_keyword(key))
}

/// Whether a subschema starts a resource that resolves its own `#` references.
///
/// A fragment-only identifier such as `"$id": "#entry"` names a location in
/// the enclosing resource; it does not start a new one.
#[inline]
fn is_nested_resource(schema: &Value) -> bool {
    let Some(object) = schema.as_object() else {
        return false;
    };
    if object.len() == 1 && object.contains_key("$ref") {
        return false;
    }
    ["$id", "id"].into_iter().any(|keyword| {
        object
            .get(keyword)
            .and_then(Value::as_str)
            .is_some_and(|identifier| !identifier.starts_with('#'))
    })
}

/// Protect the address-bearing ancestors of reference targets from relocation.
///
/// References outside the document require a resource resolver, so this local
/// transformation leaves those documents unchanged.
/// Targets outside lexical schema positions can introduce unindexed references,
/// so documents using those targets are also left unchanged.
#[tracing::instrument(skip_all)]
fn protected_reference_targets(schema: &Value) -> Option<AHashSet<usize>> {
    fn collect_refs<'a>(
        node: &'a Value,
        nested_resource: bool,
        references: &mut AHashSet<&'a str>,
    ) {
        if let Some(object) = node.as_object() {
            if let Some(reference) = object.get("$ref").and_then(Value::as_str)
                && (!nested_resource || !reference.starts_with('#'))
            {
                references.insert(reference);
            }
            if object.len() == 1 && object.contains_key("$ref") {
                return;
            }
        }
        visit_subschemas(node, ReferenceSiblings::Visit, &mut |child| {
            let nested_resource = nested_resource || is_nested_resource(child);
            collect_refs(child, nested_resource, references);
        });
    }

    fn collect_positions(node: &Value, schema_positions: &mut AHashSet<usize>) {
        schema_positions.insert(value_address(node));
        if is_pure_ref_object(node) {
            return;
        }
        visit_subschemas(node, ReferenceSiblings::Visit, &mut |child| {
            collect_positions(child, schema_positions);
        });
    }

    // Each distinct reference protects the same targets wherever it occurs.
    let mut references = AHashSet::new();
    collect_refs(schema, false, &mut references);
    let root_addr = value_address(schema);
    let defs_container = schema
        .get(DefinitionsKeyword::Definitions.as_str())
        .and_then(|value| value.as_object().map(|map| (value_address(value), map)));
    let dollar_defs_container = schema
        .get(DefinitionsKeyword::Defs.as_str())
        .and_then(|value| value.as_object().map(|map| (value_address(value), map)));
    let mut protected = AHashSet::new();
    let mut non_plain = Vec::new();
    for reference in references {
        // Fast path for direct root `#/definitions/<k>` and `#/$defs/<k>` references:
        // their only pointer-ancestor addresses are `{addr(root), addr(container)}`,
        // and every object/boolean entry directly under the container is a schema position.
        if let Some(DefinitionReferenceParts {
            keyword,
            name,
            suffix,
        }) = parse_definition_reference_parts(reference)
            && suffix.is_empty()
        {
            let container = match keyword {
                DefinitionsKeyword::Definitions => defs_container,
                DefinitionsKeyword::Defs => dollar_defs_container,
            };
            let (container_addr, map) = container?;
            let target = map.get(name.as_ref())?;
            if !(target.is_object() || target.is_boolean()) {
                return None;
            }
            protected.insert(root_addr);
            protected.insert(container_addr);
            continue;
        }
        non_plain.push(reference);
    }
    if !non_plain.is_empty() {
        let mut schema_positions = AHashSet::new();
        collect_positions(schema, &mut schema_positions);
        for reference in non_plain {
            let pointer = local_reference_fragment(reference)?;
            if !pointer.is_empty() && !pointer.starts_with('/') {
                continue;
            }
            let target = schema.pointer(&pointer)?;
            if !schema_positions.contains(&value_address(target)) {
                return None;
            }
            protected.insert(root_addr);
            for (index, _) in pointer.match_indices('/').skip(1) {
                protected.insert(value_address(schema.pointer(&pointer[..index])?));
            }
        }
    }
    Some(protected)
}

const FNV_OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
const FNV_PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;

const fn fnv_update_bytes(mut hash: u128, mut bytes: &[u8]) -> u128 {
    while let Some((&byte, rest)) = bytes.split_first() {
        hash ^= byte as u128;
        hash = hash.wrapping_mul(FNV_PRIME);
        bytes = rest;
    }
    hash
}

/// Precomputed FNV-1a prefix for `{"$ref": <string>}` up through the string tag `[3]`.
const LOGICAL_SORT_REF_PREFIX: u128 = {
    let mut h = FNV_OFFSET;
    h = fnv_update_bytes(h, &[5]);
    h = fnv_update_bytes(h, &1u64.to_be_bytes());
    h = fnv_update_bytes(h, &4u64.to_be_bytes());
    h = fnv_update_bytes(h, b"$ref");
    fnv_update_bytes(h, &[3])
};

/// Precomputed FNV-1a prefix for `{"not": {"$ref": <string>}}` up through the string tag `[3]`.
const LOGICAL_SORT_NOT_REF_PREFIX: u128 = {
    let mut h = FNV_OFFSET;
    h = fnv_update_bytes(h, &[5]);
    h = fnv_update_bytes(h, &1u64.to_be_bytes());
    h = fnv_update_bytes(h, &3u64.to_be_bytes());
    h = fnv_update_bytes(h, b"not");
    h = fnv_update_bytes(h, &[5]);
    h = fnv_update_bytes(h, &1u64.to_be_bytes());
    h = fnv_update_bytes(h, &4u64.to_be_bytes());
    h = fnv_update_bytes(h, b"$ref");
    fnv_update_bytes(h, &[3])
};

/// Precomputed FNV-1a prefix for `{"type": <string>}` up through the string tag `[3]`.
const LOGICAL_SORT_TYPE_PREFIX: u128 = {
    let mut h = FNV_OFFSET;
    h = fnv_update_bytes(h, &[5]);
    h = fnv_update_bytes(h, &1u64.to_be_bytes());
    h = fnv_update_bytes(h, &4u64.to_be_bytes());
    h = fnv_update_bytes(h, b"type");
    fnv_update_bytes(h, &[3])
};

const fn fnv_type_string_digest(name: &[u8]) -> u128 {
    let len = name.len() as u64;
    let h = fnv_update_bytes(LOGICAL_SORT_TYPE_PREFIX, &len.to_be_bytes());
    fnv_update_bytes(h, name)
}

const LOGICAL_SORT_TYPE_NULL: u128 = fnv_type_string_digest(b"null");
const LOGICAL_SORT_TYPE_BOOLEAN: u128 = fnv_type_string_digest(b"boolean");
const LOGICAL_SORT_TYPE_INTEGER: u128 = fnv_type_string_digest(b"integer");
const LOGICAL_SORT_TYPE_NUMBER: u128 = fnv_type_string_digest(b"number");
const LOGICAL_SORT_TYPE_STRING: u128 = fnv_type_string_digest(b"string");
const LOGICAL_SORT_TYPE_ARRAY: u128 = fnv_type_string_digest(b"array");
const LOGICAL_SORT_TYPE_OBJECT: u128 = fnv_type_string_digest(b"object");

fn fnv_update_number(hash: &mut u128, value: &serde_json::Number) {
    if let Some(n) = value.as_u64() {
        let mut buf = [0u8; 24];
        let mut pos = buf.len();
        let mut v = n;
        loop {
            pos -= 1;
            if let Some(slot) = buf.get_mut(pos) {
                *slot = b'0' + u8::try_from(v % 10).unwrap_or(0);
            }
            v /= 10;
            if v == 0 {
                break;
            }
        }
        fnv_update_sized_mut(hash, buf.get(pos..).unwrap_or(&[]));
    } else if let Some(n) = value.as_i64() {
        let mut buf = [0u8; 24];
        let neg = n < 0;
        let mut mag = n.unsigned_abs();
        let mut pos = buf.len();
        loop {
            pos -= 1;
            if let Some(slot) = buf.get_mut(pos) {
                *slot = b'0' + u8::try_from(mag % 10).unwrap_or(0);
            }
            mag /= 10;
            if mag == 0 {
                break;
            }
        }
        if neg {
            pos -= 1;
            if let Some(slot) = buf.get_mut(pos) {
                *slot = b'-';
            }
        }
        fnv_update_sized_mut(hash, buf.get(pos..).unwrap_or(&[]));
    } else {
        fnv_update_sized_mut(hash, value.to_string().as_bytes());
    }
}

#[inline]
fn fnv_update_len_mut(hash: &mut u128, len: usize) {
    fnv_update_bytes_mut(hash, &u64::try_from(len).unwrap_or(u64::MAX).to_be_bytes());
}

#[inline]
fn fnv_update_sized_mut(hash: &mut u128, bytes: &[u8]) {
    fnv_update_len_mut(hash, bytes.len());
    fnv_update_bytes_mut(hash, bytes);
}

#[inline]
fn fnv_update_bytes_mut(hash: &mut u128, bytes: &[u8]) {
    for byte in bytes {
        *hash ^= u128::from(*byte);
        *hash = hash.wrapping_mul(FNV_PRIME);
    }
}

fn logical_sort_digest(value: &Value) -> u128 {
    fn update(hash: &mut u128, value: &Value, sorted_maps: bool) {
        match value {
            Value::Null => fnv_update_bytes_mut(hash, &[0]),
            Value::Bool(value) => fnv_update_bytes_mut(hash, &[1, u8::from(*value)]),
            Value::Number(value) => {
                fnv_update_bytes_mut(hash, &[2]);
                fnv_update_number(hash, value);
            }
            Value::String(value) => {
                fnv_update_bytes_mut(hash, &[3]);
                fnv_update_sized_mut(hash, value.as_bytes());
            }
            Value::Array(values) => {
                fnv_update_bytes_mut(hash, &[4]);
                fnv_update_len_mut(hash, values.len());
                for value in values {
                    update(hash, value, sorted_maps);
                }
            }
            Value::Object(object) => {
                fnv_update_bytes_mut(hash, &[5]);
                fnv_update_len_mut(hash, object.len());
                if sorted_maps {
                    for (key, value) in object {
                        fnv_update_sized_mut(hash, key.as_bytes());
                        update(hash, value, sorted_maps);
                    }
                } else {
                    let mut keys = object.keys().collect::<Vec<_>>();
                    keys.sort();
                    for key in keys {
                        fnv_update_sized_mut(hash, key.as_bytes());
                        if let Some(value) = object.get(key) {
                            update(hash, value, sorted_maps);
                        }
                    }
                }
            }
        }
    }

    if let Value::Object(object) = value
        && object.len() == 1
        && let Some((key, val)) = object.iter().next()
    {
        match (key.as_str(), val) {
            ("$ref", Value::String(reference)) => {
                let mut hash = LOGICAL_SORT_REF_PREFIX;
                fnv_update_sized_mut(&mut hash, reference.as_bytes());
                return hash;
            }
            ("type", Value::String(kind)) => {
                return match kind.as_str() {
                    "null" => LOGICAL_SORT_TYPE_NULL,
                    "boolean" => LOGICAL_SORT_TYPE_BOOLEAN,
                    "integer" => LOGICAL_SORT_TYPE_INTEGER,
                    "number" => LOGICAL_SORT_TYPE_NUMBER,
                    "string" => LOGICAL_SORT_TYPE_STRING,
                    "array" => LOGICAL_SORT_TYPE_ARRAY,
                    "object" => LOGICAL_SORT_TYPE_OBJECT,
                    other => {
                        let mut hash = LOGICAL_SORT_TYPE_PREFIX;
                        fnv_update_sized_mut(&mut hash, other.as_bytes());
                        hash
                    }
                };
            }
            ("not", Value::Object(inner)) if inner.len() == 1 => {
                if let Some((inner_key, Value::String(reference))) = inner.iter().next()
                    && inner_key == "$ref"
                {
                    let mut hash = LOGICAL_SORT_NOT_REF_PREFIX;
                    fnv_update_sized_mut(&mut hash, reference.as_bytes());
                    return hash;
                }
            }
            _ => {}
        }
    }

    let mut hash = FNV_OFFSET;
    update(&mut hash, value, map_is_always_sorted());
    hash
}

fn existing_definition_names(schema: &Value, keyword: DefinitionsKeyword) -> BTreeSet<String> {
    schema
        .get(keyword.as_str())
        .and_then(Value::as_object)
        .map(|definitions| definitions.keys().cloned().collect())
        .unwrap_or_default()
}

fn reference_schema(name: &str, keyword: DefinitionsKeyword) -> Value {
    Value::Object(Map::from_iter([(
        "$ref".to_string(),
        Value::String(keyword.reference(name)),
    )]))
}

#[cfg(test)]
#[path = "tests/lib.rs"]
mod tests;
