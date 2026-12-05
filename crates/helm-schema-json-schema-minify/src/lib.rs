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

use ahash::{AHashMap, AHashSet};
use helm_schema_json_schema_walk::{
    DefinitionReferenceParts, DefinitionsKeyword, ReferenceSiblings, SchemaMetadataIndex,
    local_reference_fragment, map_is_always_sorted, parse_definition_reference_parts,
    visit_subschemas, visit_subschemas_mut,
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
fn extract_repeated_subschemas(mut schema: Value) -> (Value, BTreeSet<String>) {
    let keyword = DefinitionsKeyword::for_schema(&schema);
    if !can_insert_generated_definitions(&schema, keyword) {
        return (schema, BTreeSet::new());
    }

    let Some(protected) = normalize_logical_schema(&mut schema) else {
        return (schema, BTreeSet::new());
    };
    let metadata = SchemaMetadataIndex::new(&schema);
    let mut fingerprint_counts = AHashMap::new();
    collect_candidate_fingerprints(
        &schema,
        &metadata,
        &protected,
        true,
        &mut fingerprint_counts,
    );
    fingerprint_counts.retain(|_, occurrences| *occurrences > 1);
    let mut candidates = AHashMap::new();
    collect_exact_candidates(
        &schema,
        &metadata,
        &protected,
        true,
        &fingerprint_counts,
        &mut candidates,
    );
    let existing_names = existing_definition_names(&schema, keyword);
    let planned = plan_definitions(existing_names, candidates, keyword);
    if planned.is_empty() {
        return (schema, BTreeSet::new());
    }

    let mut definitions = BTreeMap::new();
    rewrite_schema_in_place(
        &mut schema,
        true,
        &metadata,
        &protected,
        &planned,
        &mut definitions,
        keyword,
    );
    inline_unprofitable_definitions(&mut schema, &mut definitions, &planned, keyword);
    let generated = definitions.keys().cloned().collect::<BTreeSet<_>>();
    insert_definitions(&mut schema, definitions, keyword);
    (schema, generated)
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
struct ExactCandidate {
    schema: Value,
    canonical: String,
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

fn collect_candidate_fingerprints(
    schema: &Value,
    metadata: &SchemaMetadataIndex,
    protected: &AHashSet<usize>,
    is_root: bool,
    candidates: &mut AHashMap<CandidateFingerprint, usize>,
) {
    if !is_root && has_reference_scope(schema) {
        return;
    }
    if !is_root
        && !protected.contains(&value_address(schema))
        && let Some(fingerprint) = candidate_fingerprint(schema, metadata)
    {
        *candidates.entry(fingerprint).or_insert(0) += 1;
    }

    visit_subschemas(schema, ReferenceSiblings::Visit, &mut |subschema| {
        collect_candidate_fingerprints(subschema, metadata, protected, false, candidates);
    });
}

fn collect_exact_candidates(
    schema: &Value,
    metadata: &SchemaMetadataIndex,
    protected: &AHashSet<usize>,
    is_root: bool,
    selected: &AHashMap<CandidateFingerprint, usize>,
    candidates: &mut AHashMap<CandidateFingerprint, Vec<ExactCandidate>>,
) {
    if !is_root && has_reference_scope(schema) {
        return;
    }
    if !is_root
        && !protected.contains(&value_address(schema))
        && let Some(fingerprint) = candidate_fingerprint(schema, metadata)
        && selected.contains_key(&fingerprint)
    {
        let bucket = candidates.entry(fingerprint).or_default();
        if let Some(candidate) = bucket
            .iter_mut()
            .find(|candidate| candidate.schema == *schema)
        {
            candidate.occurrences += 1;
        } else {
            bucket.push(ExactCandidate {
                schema: schema.clone(),
                canonical: helm_schema_json_schema_walk::canonical_json_string(schema),
                occurrences: 1,
            });
        }
    }

    visit_subschemas(schema, ReferenceSiblings::Visit, &mut |subschema| {
        collect_exact_candidates(subschema, metadata, protected, false, selected, candidates);
    });
}

fn plan_definitions(
    mut existing_names: BTreeSet<String>,
    candidates: AHashMap<CandidateFingerprint, Vec<ExactCandidate>>,
    keyword: DefinitionsKeyword,
) -> PlannedDefinitions {
    let mut repeated: Vec<(CandidateFingerprint, ExactCandidate)> = candidates
        .into_iter()
        .flat_map(|(fingerprint, candidates)| {
            candidates
                .into_iter()
                .filter(|candidate| candidate.occurrences > 1)
                .map(move |candidate| (fingerprint, candidate))
        })
        .collect();
    // Largest subtree first (the canonical string is the subtree, so its
    // length is the subtree's byte size), then most occurrences.
    repeated.sort_by(|(_, left), (_, right)| {
        right
            .canonical
            .len()
            .cmp(&left.canonical.len())
            .then_with(|| right.occurrences.cmp(&left.occurrences))
            .then_with(|| left.canonical.cmp(&right.canonical))
    });

    let mut planned = PlannedDefinitions::default();
    let mut next_id = 1usize;
    for (fingerprint, candidate) in repeated {
        let (id, following_id) = next_planning_id(&existing_names, next_id);
        if estimated_savings(
            candidate.canonical.len(),
            candidate.occurrences,
            &id,
            keyword,
        ) <= 0
        {
            continue;
        }
        existing_names.insert(id.clone());
        next_id = following_id;
        planned
            .by_fingerprint
            .entry(fingerprint)
            .or_default()
            .push(PlannedDefinition {
                schema: candidate.schema,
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
    let ref_bytes =
        helm_schema_json_schema_walk::canonical_json_string(&reference_schema(name, keyword)).len();
    let original = schema_bytes.saturating_mul(occurrences);
    let rewritten = schema_bytes
        .saturating_add(ref_bytes.saturating_mul(occurrences))
        .saturating_add(name.len())
        .saturating_add(keyword.as_str().len())
        .saturating_add(16);
    original as i128 - rewritten as i128
}

fn rewrite_schema_in_place(
    node: &mut Value,
    is_root: bool,
    metadata: &SchemaMetadataIndex,
    protected: &AHashSet<usize>,
    planned: &PlannedDefinitions,
    definitions: &mut BTreeMap<String, Value>,
    keyword: DefinitionsKeyword,
) {
    if !is_root && has_reference_scope(node) {
        return;
    }
    if !is_root
        && !protected.contains(&value_address(node))
        && let Some(fingerprint) = candidate_fingerprint(node, metadata)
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
    visit_subschemas_mut(node, ReferenceSiblings::Visit, &mut |child| {
        rewrite_schema_in_place(
            child,
            false,
            metadata,
            protected,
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
) {
    let names = definitions.keys().cloned().collect::<AHashSet<_>>();
    let mut counts = AHashMap::new();
    count_generated_references(schema, &names, &mut counts, keyword);
    for body in definitions.values() {
        count_generated_references(body, &names, &mut counts, keyword);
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
        inline_generated_references(&mut body, &removed, keyword);
        let uses = counts.get(&name).copied().unwrap_or_default();
        if estimated_savings(body.to_string().len(), uses, &name, keyword) > 0 {
            definitions.insert(name, body);
            continue;
        }
        let mut children = AHashMap::new();
        count_generated_references(&body, &names, &mut children, keyword);
        for (child, references) in children {
            let count = counts.entry(child).or_default();
            *count = count
                .saturating_sub(references)
                .saturating_add(references.saturating_mul(uses));
        }
        removed.insert(name, body);
    }
    inline_generated_references(schema, &removed, keyword);
}

fn inline_generated_references(
    schema: &mut Value,
    replacements: &AHashMap<String, Value>,
    keyword: DefinitionsKeyword,
) {
    if replacements.is_empty() {
        return;
    }
    if let Some(reference) = schema.get("$ref").and_then(Value::as_str)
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
    visit_subschemas_mut(schema, ReferenceSiblings::Visit, &mut |subschema| {
        if !has_reference_scope(subschema) {
            inline_generated_references(subschema, replacements, keyword);
        }
    });
}

fn count_generated_references(
    schema: &Value,
    generated_names: &AHashSet<String>,
    counts: &mut AHashMap<String, usize>,
    keyword: DefinitionsKeyword,
) {
    if let Some(reference) = schema.get("$ref").and_then(Value::as_str)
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
    visit_subschemas(schema, ReferenceSiblings::Visit, &mut |subschema| {
        if !has_reference_scope(subschema) {
            count_generated_references(subschema, generated_names, counts, keyword);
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
) -> Option<CandidateFingerprint> {
    if !matches!(schema, Value::Object(_)) {
        return None;
    }
    let metadata = metadata.get(schema)?;
    if metadata.contains_unsafe_reference_scope_keyword() {
        return None;
    }
    let canonical = metadata.canonical();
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
    normalize_logical_schema_at(schema, &protected, true);
    if only_root_containers {
        // Normalization only rewrites `allOf`/`anyOf` arrays, never moving root or root containers.
        Some(protected)
    } else {
        protected_reference_targets(schema)
    }
}

fn normalize_logical_schema_at(schema: &mut Value, protected: &AHashSet<usize>, is_root: bool) {
    if !is_root && has_reference_scope(schema) {
        return;
    }
    visit_subschemas_mut(schema, ReferenceSiblings::Visit, &mut |child| {
        normalize_logical_schema_at(child, protected, false);
    });
    let Value::Object(object) = schema else {
        return;
    };
    for keyword in ["allOf", "anyOf"] {
        let Some(array) = object.get_mut(keyword) else {
            continue;
        };
        if protected.contains(&value_address(array)) {
            continue;
        }
        let Value::Array(items) = array else {
            continue;
        };
        let mut flattened = Vec::new();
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

fn has_reference_scope(schema: &Value) -> bool {
    schema.as_object().is_some_and(|object| {
        object.keys().any(|key| {
            matches!(
                key.as_str(),
                "$id"
                    | "id"
                    | "$anchor"
                    | "$dynamicAnchor"
                    | "$recursiveAnchor"
                    | "$dynamicRef"
                    | "$recursiveRef"
                    | "$schema"
            )
        })
    })
}

/// Whether a subschema starts a resource that resolves its own `#` references.
///
/// A fragment-only identifier such as `"$id": "#entry"` names a location in
/// the enclosing resource; it does not start a new one.
fn is_nested_resource(schema: &Value) -> bool {
    ["$id", "id"].into_iter().any(|keyword| {
        schema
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
    fn collect<'a>(
        node: &'a Value,
        nested_resource: bool,
        references: &mut AHashSet<&'a str>,
        schema_positions: &mut AHashSet<usize>,
    ) {
        schema_positions.insert(value_address(node));
        if let Some(reference) = node.get("$ref").and_then(Value::as_str)
            && (!nested_resource || !reference.starts_with('#'))
        {
            references.insert(reference);
        }
        visit_subschemas(node, ReferenceSiblings::Visit, &mut |child| {
            let nested_resource = nested_resource || is_nested_resource(child);
            collect(child, nested_resource, references, schema_positions);
        });
    }

    // Each distinct reference protects the same targets wherever it occurs.
    let mut references = AHashSet::new();
    let mut schema_positions = AHashSet::new();
    collect(schema, false, &mut references, &mut schema_positions);
    let root_addr = value_address(schema);
    let defs_container = schema
        .get(DefinitionsKeyword::Definitions.as_str())
        .and_then(|value| value.as_object().map(|map| (value_address(value), map)));
    let dollar_defs_container = schema
        .get(DefinitionsKeyword::Defs.as_str())
        .and_then(|value| value.as_object().map(|map| (value_address(value), map)));
    let mut protected = AHashSet::new();
    for reference in references {
        // Fast path for direct root `#/definitions/<k>` and `#/$defs/<k>` references:
        // their only pointer-ancestor addresses are `{addr(root), addr(container)}`.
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
            if !schema_positions.contains(&value_address(target)) {
                return None;
            }
            protected.insert(root_addr);
            protected.insert(container_addr);
            continue;
        }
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
    Some(protected)
}

fn logical_sort_digest(value: &Value) -> u128 {
    fn update(hash: &mut u128, value: &Value) {
        match value {
            Value::Null => update_bytes(hash, &[0]),
            Value::Bool(value) => update_bytes(hash, &[1, u8::from(*value)]),
            Value::Number(value) => {
                update_bytes(hash, &[2]);
                update_sized_bytes(hash, value.to_string().as_bytes());
            }
            Value::String(value) => {
                update_bytes(hash, &[3]);
                update_sized_bytes(hash, value.as_bytes());
            }
            Value::Array(values) => {
                update_bytes(hash, &[4]);
                update_len(hash, values.len());
                for value in values {
                    update(hash, value);
                }
            }
            Value::Object(object) => {
                update_bytes(hash, &[5]);
                update_len(hash, object.len());
                if map_is_always_sorted() {
                    for (key, value) in object {
                        update_sized_bytes(hash, key.as_bytes());
                        update(hash, value);
                    }
                } else {
                    let mut keys = object.keys().collect::<Vec<_>>();
                    keys.sort();
                    for key in keys {
                        update_sized_bytes(hash, key.as_bytes());
                        if let Some(value) = object.get(key) {
                            update(hash, value);
                        }
                    }
                }
            }
        }
    }

    fn update_len(hash: &mut u128, len: usize) {
        update_bytes(hash, &u64::try_from(len).unwrap_or(u64::MAX).to_be_bytes());
    }

    fn update_sized_bytes(hash: &mut u128, bytes: &[u8]) {
        update_len(hash, bytes.len());
        update_bytes(hash, bytes);
    }

    fn update_bytes(hash: &mut u128, bytes: &[u8]) {
        const FNV_PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
        for byte in bytes {
            *hash ^= u128::from(*byte);
            *hash = hash.wrapping_mul(FNV_PRIME);
        }
    }

    let mut hash = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    update(&mut hash, value);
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
