//! JSON Schema output minimization.
//!
//! This crate is deliberately independent of Helm. It treats the input as a
//! JSON Schema document, finds repeated schema subtrees, and rewrites repeated
//! occurrences to internal definitions and `$ref` entries.

mod compact_draft07;
mod definition_graph;
mod delivery;
mod draft7;
mod junction_groups;
mod naming;
mod single_use;
mod test_order;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};

use ahash::AHashSet;
use helm_schema_json_schema_walk::{
    DefinitionReferenceParts, DefinitionsKeyword, ReferenceSiblings, SchemaMetadataIndex,
    compact_json_byte_len, local_reference_fragment, map_is_always_sorted,
    parse_definition_reference_parts, visit_subschemas, visit_subschemas_mut,
};
use serde_json::{Map, Value};

pub use delivery::{
    DeliveredSchema, compact_for_helm, compact_for_wrapper, deliver_for_helm, deliver_reversible,
};
pub use draft7::{restore_helm_pointers, strip_schema_descriptions};
pub use naming::{
    DefinitionNames, DefinitionOrigin, ShortenedSchema, expand_definition_fragments,
    expand_short_definition_names, name_definitions, rename_definitions,
    restore_definition_pointers, shorten_definition_names,
};

/// The maximum size of a chart file, including its final newline, accepted by Helm before 4.3.0.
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
    // None of the compaction/extraction passes introduce reference-scope keywords
    // on non-root subschemas, so one upfront scan certifies the whole pipeline.
    let has_scoped = has_nested_reference_scope(&schema);
    definition_graph::compact_with_scope(&mut schema, anonymous, has_scoped);
    if has_private_definitions
        && definition_count(&schema) >= compact_draft07::COMPACT_DEFINITION_THRESHOLD
    {
        compact_draft07::compact_property_tests_with_scope(&mut schema, has_scoped);
    }
    let (mut minimized, generated) =
        extract_repeated_subschemas_with_scope(schema, false, has_scoped);
    let mut anonymous = anonymous.clone();
    for id in generated {
        anonymous.entry(id).or_default();
    }
    single_use::inline_single_use_definitions_with_scope(&mut minimized, has_scoped);
    if has_private_definitions {
        junction_groups::flatten_junctions_with_scope(&mut minimized, has_scoped);
        if definition_count(&minimized) >= compact_draft07::COMPACT_DEFINITION_THRESHOLD {
            compact_draft07::compact_with_scope(&mut minimized, &mut anonymous, has_scoped);
        }
    }
    name_definitions(&mut minimized, &anonymous, names);
    if has_private_definitions {
        junction_groups::share_reference_groups_with_scope(&mut minimized, has_scoped);
        test_order::put_cheap_tests_first_with_scope(&mut minimized, has_scoped);
    }
    minimized
}

fn has_nested_reference_scope(schema: &Value) -> bool {
    let mut scoped = false;
    visit_subschemas(schema, ReferenceSiblings::Visit, &mut |child| {
        if !scoped {
            scoped = has_reference_scope(child) || has_nested_reference_scope(child);
        }
    });
    scoped
}

fn definition_count(schema: &Value) -> usize {
    schema
        .get("definitions")
        .and_then(Value::as_object)
        .map_or(0, Map::len)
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
        let Some(protected) = normalize_logical_schema_with_scope(&mut schema, has_scoped) else {
            return (schema, BTreeSet::new());
        };
        Some(protected)
    };
    let protected_ref = protected.as_ref();
    let min_ref_bytes = min_reference_bytes(keyword);
    let metadata = SchemaMetadataIndex::new_schema_objects(&schema);
    let mut candidates = DigestMap::default();
    collect_candidates_single_pass(
        &schema,
        &metadata,
        protected_ref,
        min_ref_bytes,
        true,
        has_scoped,
        &mut candidates,
    );
    let planned = {
        let existing_names = existing_definition_names(&schema, keyword);
        plan_definitions(existing_names, candidates, keyword)
    };
    if planned.is_empty() {
        return (schema, BTreeSet::new());
    }

    let mut definitions = FastStrMap::with_capacity_and_hasher(
        planned.by_fingerprint.len(),
        BuildHasherDefault::default(),
    );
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CandidateFingerprint {
    digest: u128,
    byte_len: usize,
}

impl std::hash::Hash for CandidateFingerprint {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u128(self.digest);
    }
}

/// 2-instruction hasher for pre-mixed 128-bit structural digests (`CandidateFingerprint`).
#[derive(Default)]
struct DigestHasher(u64);

impl Hasher for DigestHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        self.0 = hash_bytes(self.0 ^ WY_SEED, bytes);
    }

    #[inline]
    fn write_u128(&mut self, value: u128) {
        let [
            b0,
            b1,
            b2,
            b3,
            b4,
            b5,
            b6,
            b7,
            b8,
            b9,
            b10,
            b11,
            b12,
            b13,
            b14,
            b15,
        ] = value.to_le_bytes();
        let lo = u64::from_le_bytes([b0, b1, b2, b3, b4, b5, b6, b7]);
        let hi = u64::from_le_bytes([b8, b9, b10, b11, b12, b13, b14, b15]);
        self.0 = lo ^ hi;
    }
}

type DigestMap<V> = HashMap<CandidateFingerprint, V, BuildHasherDefault<DigestHasher>>;

#[derive(Debug)]
struct ExactCandidate<'a> {
    schema: &'a Value,
    byte_len: usize,
    occurrences: usize,
}

#[derive(Debug)]
enum CandidateBucket<'a> {
    One(ExactCandidate<'a>),
    Many(Vec<ExactCandidate<'a>>),
}

impl<'a> CandidateBucket<'a> {
    #[inline]
    fn record(&mut self, schema: &'a Value, byte_len: usize) {
        match self {
            Self::One(existing) => {
                if exact_value_eq(existing.schema, schema) {
                    existing.occurrences += 1;
                } else {
                    let prev = ExactCandidate {
                        schema: existing.schema,
                        byte_len: existing.byte_len,
                        occurrences: existing.occurrences,
                    };
                    *self = Self::Many(vec![
                        prev,
                        ExactCandidate {
                            schema,
                            byte_len,
                            occurrences: 1,
                        },
                    ]);
                }
            }
            Self::Many(items) => {
                if let Some(existing) = items
                    .iter_mut()
                    .find(|candidate| exact_value_eq(candidate.schema, schema))
                {
                    existing.occurrences += 1;
                } else {
                    items.push(ExactCandidate {
                        schema,
                        byte_len,
                        occurrences: 1,
                    });
                }
            }
        }
    }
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
    by_fingerprint: DigestMap<Vec<PlannedDefinition>>,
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

#[inline]
fn is_leaf_schema_keyword(key: &str) -> bool {
    matches!(
        key,
        "$ref"
            | "type"
            | "const"
            | "enum"
            | "required"
            | "pattern"
            | "description"
            | "title"
            | "default"
            | "format"
            | "minimum"
            | "maximum"
            | "exclusiveMinimum"
            | "exclusiveMaximum"
            | "multipleOf"
            | "minLength"
            | "maxLength"
            | "minItems"
            | "maxItems"
            | "uniqueItems"
            | "minProperties"
            | "maxProperties"
    )
}

fn visit_object_subschemas_fast<'a>(node: &'a Value, visit: &mut impl FnMut(&'a Value)) {
    if let Some(object) = node.as_object() {
        if object.len() == 1
            && let Some((key, val)) = object.iter().next()
        {
            let key_str = key.as_str();
            if is_leaf_schema_keyword(key_str) {
                return;
            }
            match key_str {
                "allOf" | "anyOf" => {
                    if let Value::Array(items) = val {
                        for child in items {
                            if child.is_object() {
                                visit(child);
                            }
                        }
                    }
                    return;
                }
                "not" => {
                    if val.is_object() {
                        visit(val);
                    }
                    return;
                }
                "properties" => {
                    if let Value::Object(props) = val {
                        for child in props.values() {
                            if child.is_object() {
                                visit(child);
                            }
                        }
                    }
                    return;
                }
                _ => {}
            }
        } else if (object.len() == 2 || object.len() == 3)
            && object
                .keys()
                .all(|k| matches!(k.as_str(), "if" | "then" | "else"))
        {
            for child in object.values() {
                if child.is_object() {
                    visit(child);
                }
            }
            return;
        }
    }
    visit_subschemas(node, ReferenceSiblings::Visit, &mut |child| {
        if child.is_object() {
            visit(child);
        }
    });
}

fn visit_object_subschemas_fast_mut(node: &mut Value, visit: &mut impl FnMut(&mut Value)) {
    if let Value::Object(object) = node {
        if object.len() == 1
            && let Some((key, val)) = object.iter_mut().next()
        {
            let key_str = key.as_str();
            if is_leaf_schema_keyword(key_str) {
                return;
            }
            match key_str {
                "allOf" | "anyOf" => {
                    if let Value::Array(items) = val {
                        for child in items {
                            if child.is_object() {
                                visit(child);
                            }
                        }
                    }
                    return;
                }
                "not" => {
                    if val.is_object() {
                        visit(val);
                    }
                    return;
                }
                "properties" => {
                    if let Value::Object(props) = val {
                        for child in props.values_mut() {
                            if child.is_object() {
                                visit(child);
                            }
                        }
                    }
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
                if child.is_object() {
                    visit(child);
                }
            }
            return;
        }
    }
    visit_subschemas_mut(node, ReferenceSiblings::Visit, &mut |child| {
        if child.is_object() {
            visit(child);
        }
    });
}

fn collect_candidates_single_pass<'a>(
    schema: &'a Value,
    metadata: &SchemaMetadataIndex,
    protected: Option<&AHashSet<usize>>,
    min_ref_bytes: usize,
    is_root: bool,
    has_scoped: bool,
    candidates: &mut DigestMap<CandidateBucket<'a>>,
) {
    if !is_root && has_scoped && has_reference_scope(schema) {
        return;
    }
    if !schema.is_object() {
        return;
    }
    if !is_root
        && !protected.is_some_and(|set| set.contains(&value_address(schema)))
        && let Some(fingerprint) = candidate_fingerprint(schema, metadata, min_ref_bytes)
    {
        match candidates.entry(fingerprint) {
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                entry.get_mut().record(schema, fingerprint.byte_len);
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(CandidateBucket::One(ExactCandidate {
                    schema,
                    byte_len: fingerprint.byte_len,
                    occurrences: 1,
                }));
            }
        }
    }
    visit_object_subschemas_fast(schema, &mut |subschema| {
        collect_candidates_single_pass(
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

fn plan_definitions(
    mut existing_names: FastStrSet<String>,
    candidates: DigestMap<CandidateBucket<'_>>,
    keyword: DefinitionsKeyword,
) -> PlannedDefinitions {
    let mut repeated: Vec<(CandidateFingerprint, ExactCandidate<'_>)> = Vec::new();
    for (fingerprint, bucket) in candidates {
        match bucket {
            CandidateBucket::One(candidate) => {
                if candidate.occurrences > 1 {
                    repeated.push((fingerprint, candidate));
                }
            }
            CandidateBucket::Many(items) => {
                for candidate in items {
                    if candidate.occurrences > 1 {
                        repeated.push((fingerprint, candidate));
                    }
                }
            }
        }
    }
    if repeated.is_empty() {
        return PlannedDefinitions::default();
    }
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

fn next_planning_id(existing_names: &FastStrSet<String>, next_id: usize) -> (String, usize) {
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
    definitions: &mut FastStrMap<String, Value>,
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
        if definitions.contains_key(name.as_str()) {
            *node = reference_schema(name, keyword);
        } else {
            let name = name.clone();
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
    visit_object_subschemas_fast_mut(node, &mut |child| {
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
    definitions: &mut FastStrMap<String, Value>,
    planned: &PlannedDefinitions,
    keyword: DefinitionsKeyword,
    has_scoped: bool,
) {
    let names = definitions.keys().cloned().collect::<FastStrSet<_>>();
    let mut counts = FastStrMap::default();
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
    let mut removed = FastStrMap::default();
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
        let mut children = FastStrMap::default();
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
    replacements: &FastStrMap<String, Value>,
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
    generated_names: &FastStrSet<String>,
    counts: &mut FastStrMap<String, usize>,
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
    definitions: FastStrMap<String, Value>,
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
    if map_is_always_sorted() {
        for (name, value) in definitions {
            existing.insert(name, value);
        }
    } else {
        let mut ordered: Vec<(String, Value)> = definitions.into_iter().collect();
        ordered.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
        for (name, value) in ordered {
            existing.insert(name, value);
        }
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

#[cfg(test)]
fn normalize_logical_schema(schema: &mut Value) -> Option<AHashSet<usize>> {
    normalize_logical_schema_with_scope(schema, true)
}

#[tracing::instrument(skip_all)]
fn normalize_logical_schema_with_scope(
    schema: &mut Value,
    has_scoped: bool,
) -> Option<AHashSet<usize>> {
    let protected = protected_reference_targets_with_scope(schema, has_scoped)?;
    let root_addr = value_address(schema);
    let defs_addr = schema.get("definitions").map(value_address);
    let dollar_defs_addr = schema.get("$defs").map(value_address);
    let only_root_containers = protected.iter().all(|&addr| {
        addr == root_addr || Some(addr) == defs_addr || Some(addr) == dollar_defs_addr
    });
    normalize_logical_schema_at_scoped(schema, Some(&protected), true, has_scoped);
    if only_root_containers {
        // Normalization only rewrites `allOf`/`anyOf` arrays, never moving root or root containers.
        Some(protected)
    } else {
        protected_reference_targets_with_scope(schema, has_scoped)
    }
}

fn dedup_and_sort_junction_items(flattened: Vec<Value>) -> Vec<Value> {
    let mut keyed = flattened
        .into_iter()
        .map(|item| (logical_sort_digest(&item), item))
        .collect::<Vec<_>>();
    keyed.sort_unstable_by_key(|&(digest, _)| digest);
    let mut out = Vec::with_capacity(keyed.len());
    let mut idx = 0_usize;
    while idx < keyed.len() {
        let digest = keyed.get(idx).map_or(0, |&(d, _)| d);
        let mut end = idx + 1;
        while keyed.get(end).is_some_and(|&(d, _)| d == digest) {
            end += 1;
        }
        if end - idx == 1 {
            if let Some((_, item)) = keyed.get_mut(idx) {
                out.push(std::mem::take(item));
            }
        } else {
            let mut bucket = Vec::with_capacity(end - idx);
            for slot in keyed.get_mut(idx..end).unwrap_or_default() {
                let item = std::mem::take(&mut slot.1);
                if !bucket.contains(&item) {
                    bucket.push(item);
                }
            }
            if bucket.len() > 1 {
                bucket.sort_by_cached_key(helm_schema_json_schema_walk::canonical_json_string);
            }
            out.extend(bucket);
        }
        idx = end;
    }
    out
}

fn normalize_junction_array(array: &mut Value, keyword: &str, protected: Option<&AHashSet<usize>>) {
    if protected.is_some_and(|set| set.contains(&value_address(array))) {
        return;
    }
    let Value::Array(items) = array else {
        return;
    };
    let has_nested = items.iter().any(|item| {
        item.as_object().is_some_and(|child| {
            child.len() == 1 && child.get(keyword).is_some_and(Value::is_array)
        })
    });
    if items.len() <= 1 && !has_nested {
        return;
    }
    let flattened = if has_nested {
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
        flattened
    } else {
        std::mem::take(items)
    };
    if flattened.len() <= 1 {
        *items = flattened;
        return;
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
        return;
    }
    *items = dedup_and_sort_junction_items(flattened);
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
    if !is_root && let Value::Object(object) = schema {
        if object.len() == 1
            && let Some((key, val)) = object.iter_mut().next()
        {
            let key_str = key.as_str();
            if is_leaf_schema_keyword(key_str) {
                return;
            }
            match key_str {
                "allOf" | "anyOf" => {
                    let kw = if key_str == "allOf" { "allOf" } else { "anyOf" };
                    if let Value::Array(items) = val {
                        for child in items {
                            if child.is_object() {
                                normalize_logical_schema_at_scoped(
                                    child, protected, false, has_scoped,
                                );
                            }
                        }
                    }
                    normalize_junction_array(val, kw, protected);
                    return;
                }
                "not" => {
                    if val.is_object() {
                        normalize_logical_schema_at_scoped(val, protected, false, has_scoped);
                    }
                    return;
                }
                "properties" => {
                    if let Value::Object(props) = val {
                        for child in props.values_mut() {
                            if child.is_object() {
                                normalize_logical_schema_at_scoped(
                                    child, protected, false, has_scoped,
                                );
                            }
                        }
                    }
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
                if child.is_object() {
                    normalize_logical_schema_at_scoped(child, protected, false, has_scoped);
                }
            }
            return;
        }
    }
    visit_subschemas_mut(schema, ReferenceSiblings::Visit, &mut |child| {
        if child.is_object() {
            normalize_logical_schema_at_scoped(child, protected, false, has_scoped);
        }
    });
    let Value::Object(object) = schema else {
        return;
    };
    if map_is_always_sorted()
        && object
            .keys()
            .next()
            .is_some_and(|first| first.as_str() > "anyOf")
    {
        return;
    }
    for keyword in ["allOf", "anyOf"] {
        if let Some(array) = object.get_mut(keyword) {
            normalize_junction_array(array, keyword, protected);
        }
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
            a == b
                && match (a.as_f64(), b.as_f64()) {
                    (Some(fa), Some(fb)) => fa.to_bits() == fb.to_bits(),
                    _ => true,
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

const WY_SEED: u64 = 0x2d35_8dcc_aa6c_78a5;
const WY_SECRET_0: u64 = 0xa076_1d64_78bd_642f;
const WY_SECRET_1: u64 = 0xe703_7ed1_a0b4_28db;
const WY_SECRET_2: u64 = 0x8ebc_6af0_9c88_c6e3;

#[inline]
const fn wy_mix(a: u64, b: u64) -> u64 {
    let [
        b0,
        b1,
        b2,
        b3,
        b4,
        b5,
        b6,
        b7,
        b8,
        b9,
        b10,
        b11,
        b12,
        b13,
        b14,
        b15,
    ] = (a as u128).wrapping_mul(b as u128).to_le_bytes();
    let lo = u64::from_le_bytes([b0, b1, b2, b3, b4, b5, b6, b7]);
    let hi = u64::from_le_bytes([b8, b9, b10, b11, b12, b13, b14, b15]);
    lo ^ hi
}

#[inline]
const fn hash_u64_const(seed: u64, value: u64) -> u64 {
    wy_mix(seed ^ value, WY_SECRET_0)
}

#[inline]
const fn hash_short_const(seed: u64, bytes: &[u8]) -> u64 {
    match bytes {
        [b0, b1, b2, b3] => {
            let half = u32::from_le_bytes([*b0, *b1, *b2, *b3]) as u64;
            let word = half | (half << 32);
            wy_mix(seed ^ word, WY_SECRET_1 ^ 4)
        }
        [b0, b1, b2] => {
            let word = (*b0 as u64) | ((*b1 as u64) << 8) | ((*b2 as u64) << 16);
            wy_mix(seed ^ word, WY_SECRET_2 ^ 3)
        }
        _ => wy_mix(seed, WY_SECRET_0),
    }
}

#[inline]
fn hash_bytes(seed: u64, bytes: &[u8]) -> u64 {
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if let (Some(&head), Some(&tail)) = (bytes.first_chunk::<8>(), bytes.last_chunk::<8>()) {
        if bytes.len() == 8 {
            return wy_mix(seed ^ u64::from_le_bytes(head), WY_SECRET_1 ^ 8);
        }
        if bytes.len() <= 16 {
            let a = u64::from_le_bytes(head);
            let b = u64::from_le_bytes(tail);
            return wy_mix(seed ^ a, WY_SECRET_1 ^ b ^ len);
        }
        let mut acc = seed;
        let (chunks16, rem) = bytes.as_chunks::<16>();
        for &[
            b0,
            b1,
            b2,
            b3,
            b4,
            b5,
            b6,
            b7,
            b8,
            b9,
            b10,
            b11,
            b12,
            b13,
            b14,
            b15,
        ] in chunks16
        {
            let a = u64::from_le_bytes([b0, b1, b2, b3, b4, b5, b6, b7]);
            let b = u64::from_le_bytes([b8, b9, b10, b11, b12, b13, b14, b15]);
            acc = wy_mix(acc ^ a, WY_SECRET_1 ^ b);
        }
        if let Some(&mid) = rem.first_chunk::<8>() {
            acc = wy_mix(acc ^ u64::from_le_bytes(mid), WY_SECRET_1);
        }
        return wy_mix(acc ^ u64::from_le_bytes(tail), WY_SECRET_2 ^ len);
    }
    if let (Some(&head), Some(&tail)) = (bytes.first_chunk::<4>(), bytes.last_chunk::<4>()) {
        let word =
            u64::from(u32::from_le_bytes(head)) | (u64::from(u32::from_le_bytes(tail)) << 32);
        return wy_mix(seed ^ word, WY_SECRET_1 ^ len);
    }
    if let (Some(&first), Some(&last)) = (bytes.first(), bytes.last()) {
        let mid = bytes.get(bytes.len() >> 1).copied().unwrap_or(0);
        let word = u64::from(first) | (u64::from(mid) << 8) | (u64::from(last) << 16);
        return wy_mix(seed ^ word, WY_SECRET_2 ^ len);
    }
    wy_mix(seed, WY_SECRET_0)
}

const EXACT_OBJ1_PREFIX: u64 = hash_u64_const(hash_u64_const(WY_SEED, 5), 1);
const EXACT_REF_PREFIX: u64 = hash_u64_const(hash_short_const(EXACT_OBJ1_PREFIX, b"$ref"), 3);
const EXACT_NOT_REF_PREFIX: u64 = hash_u64_const(
    hash_short_const(
        hash_u64_const(
            hash_u64_const(hash_short_const(EXACT_OBJ1_PREFIX, b"not"), 5),
            1,
        ),
        b"$ref",
    ),
    3,
);
const EXACT_TYPE_PREFIX: u64 = hash_u64_const(hash_short_const(EXACT_OBJ1_PREFIX, b"type"), 3);

/// Fast non-cryptographic word-chunked hasher for internal string/reference tables.
#[derive(Default)]
pub(crate) struct FastStrHasher(u64);

impl Hasher for FastStrHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        self.0 = hash_bytes(self.0 ^ WY_SEED, bytes);
    }

    #[inline]
    fn write_u8(&mut self, value: u8) {
        self.0 = (self.0 ^ u64::from(value)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }

    #[inline]
    fn write_usize(&mut self, value: usize) {
        self.0 = hash_u64_const(self.0, u64::try_from(value).unwrap_or(u64::MAX));
    }

    #[inline]
    fn write_u64(&mut self, value: u64) {
        self.0 = hash_u64_const(self.0, value);
    }
}

pub(crate) type FastStrMap<K, V> = HashMap<K, V, BuildHasherDefault<FastStrHasher>>;
pub(crate) type FastStrSet<T> = HashSet<T, BuildHasherDefault<FastStrHasher>>;

/// Zero-cost identity hasher for pre-hashed `u64` keys (e.g. `exact_value_hash`).
#[derive(Default)]
pub(crate) struct IdentityU64Hasher(u64);

impl Hasher for IdentityU64Hasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        self.0 = hash_bytes(self.0 ^ WY_SEED, bytes);
    }

    #[inline]
    fn write_u64(&mut self, value: u64) {
        self.0 = value;
    }
}

pub(crate) type IdentityU64Map<V> = HashMap<u64, V, BuildHasherDefault<IdentityU64Hasher>>;

/// Fast single-multiply hasher for integer / pointer / packed-`u64` keys.
#[derive(Default)]
pub(crate) struct FastIntKeyHasher(u64);

impl Hasher for FastIntKeyHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        self.0 = hash_bytes(self.0 ^ WY_SEED, bytes);
    }

    #[inline]
    fn write_u64(&mut self, value: u64) {
        let mixed = (value ^ (value >> 32)).wrapping_mul(0xd6e8_feb8_6659_fd93);
        self.0 = mixed ^ (mixed >> 32);
    }

    #[inline]
    fn write_usize(&mut self, value: usize) {
        let v = u64::try_from(value).unwrap_or(u64::MAX);
        let mixed = (v ^ (v >> 32)).wrapping_mul(0xd6e8_feb8_6659_fd93);
        self.0 = mixed ^ (mixed >> 32);
    }
}

pub(crate) type FastIntKeyMap<K, V> = HashMap<K, V, BuildHasherDefault<FastIntKeyHasher>>;
pub(crate) type FastIntKeySet<T> = HashSet<T, BuildHasherDefault<FastIntKeyHasher>>;

/// Order-independent fast structural hash consistent with [`exact_value_eq`].
#[inline]
pub(crate) fn exact_value_hash(value: &Value) -> u64 {
    value_hash_impl::<true>(value)
}

/// Order-independent fast structural hash consistent with `serde_json::Value::eq`
/// (normalizing `-0.0` to `0.0`).
#[inline]
pub(crate) fn value_eq_hash(value: &Value) -> u64 {
    value_hash_impl::<false>(value)
}

#[inline]
fn value_hash_impl<const EXACT_NEG_ZERO: bool>(value: &Value) -> u64 {
    fn hash_into<const EXACT_NEG_ZERO: bool, const SORTED_MAPS: bool>(
        mut state: u64,
        value: &Value,
    ) -> u64 {
        match value {
            Value::Null => hash_u64_const(state, 0),
            Value::Bool(b) => hash_u64_const(state, 1 + u64::from(*b)),
            Value::Number(n) => {
                state = hash_u64_const(state, 10);
                if let Some(u) = n.as_u64() {
                    hash_u64_const(hash_u64_const(state, 0), u)
                } else if let Some(i) = n.as_i64() {
                    hash_u64_const(hash_u64_const(state, 1), i.cast_unsigned())
                } else if let Some(f) = n.as_f64() {
                    let bits = if !EXACT_NEG_ZERO && f == 0.0 {
                        0.0_f64.to_bits()
                    } else {
                        f.to_bits()
                    };
                    hash_u64_const(hash_u64_const(state, 2), bits)
                } else {
                    hash_bytes(hash_u64_const(state, 3), n.to_string().as_bytes())
                }
            }
            Value::String(s) => hash_bytes(hash_u64_const(state, 3), s.as_bytes()),
            Value::Array(items) => {
                let len = u64::try_from(items.len()).unwrap_or(u64::MAX);
                state = hash_u64_const(state, (4_u64 << 56) | (len & 0x00ff_ffff_ffff_ffff));
                for item in items {
                    state = hash_into::<EXACT_NEG_ZERO, SORTED_MAPS>(state, item);
                }
                state
            }
            Value::Object(map) => {
                if map.len() == 1
                    && let Some((key, val)) = map.iter().next()
                {
                    if let Value::String(text) = val {
                        if key == "$ref" {
                            return hash_bytes(hash_u64_const(state, 0x0501_0001), text.as_bytes());
                        }
                        if key == "type" {
                            return hash_bytes(hash_u64_const(state, 0x0501_0002), text.as_bytes());
                        }
                    }
                    state = hash_u64_const(state, (5_u64 << 56) | 1);
                    state = hash_bytes(state, key.as_bytes());
                    return hash_into::<EXACT_NEG_ZERO, SORTED_MAPS>(state, val);
                }
                let len = u64::try_from(map.len()).unwrap_or(u64::MAX);
                state = hash_u64_const(state, (5_u64 << 56) | (len & 0x00ff_ffff_ffff_ffff));
                if SORTED_MAPS {
                    for (key, val) in map {
                        state = hash_bytes(state, key.as_bytes());
                        state = hash_into::<EXACT_NEG_ZERO, SORTED_MAPS>(state, val);
                    }
                } else {
                    let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
                    keys.sort_unstable();
                    for key in keys {
                        state = hash_bytes(state, key.as_bytes());
                        if let Some(val) = map.get(key) {
                            state = hash_into::<EXACT_NEG_ZERO, SORTED_MAPS>(state, val);
                        }
                    }
                }
                state
            }
        }
    }

    if let Value::Object(map) = value
        && map.len() == 1
        && let Some((key, val)) = map.iter().next()
    {
        match (key.as_str(), val) {
            ("$ref", Value::String(reference)) => {
                return hash_bytes(EXACT_REF_PREFIX, reference.as_bytes());
            }
            ("type", Value::String(kind)) => {
                return hash_bytes(EXACT_TYPE_PREFIX, kind.as_bytes());
            }
            ("not", Value::Object(inner)) if inner.len() == 1 => {
                if let Some((inner_key, Value::String(reference))) = inner.iter().next()
                    && inner_key == "$ref"
                {
                    return hash_bytes(EXACT_NOT_REF_PREFIX, reference.as_bytes());
                }
            }
            _ => {}
        }
    }
    if map_is_always_sorted() {
        hash_into::<EXACT_NEG_ZERO, true>(WY_SEED, value)
    } else {
        hash_into::<EXACT_NEG_ZERO, false>(WY_SEED, value)
    }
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
    let len = object.len();
    if len == 0 {
        return false;
    }
    if len == 1 {
        let Some((key, value)) = object.iter().next() else {
            return false;
        };
        return (key == "$id" || key == "id")
            && value
                .as_str()
                .is_some_and(|identifier| !identifier.starts_with('#'));
    }
    if map_is_always_sorted()
        && let (Some(first), Some(last)) = (object.keys().next(), object.keys().next_back())
    {
        if first.as_str() > "id" || last.as_str() < "$id" {
            return false;
        }
        if first.as_bytes().first().is_some_and(|&byte| byte > b'$') {
            if last.as_str() < "id" {
                return false;
            }
            return object
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|identifier| !identifier.starts_with('#'));
        }
        if last.as_str() < "id" {
            return object
                .get("$id")
                .and_then(Value::as_str)
                .is_some_and(|identifier| !identifier.starts_with('#'));
        }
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
fn protected_reference_targets(schema: &Value) -> Option<AHashSet<usize>> {
    protected_reference_targets_with_scope(schema, true)
}

#[tracing::instrument(skip_all)]
fn protected_reference_targets_with_scope(
    schema: &Value,
    has_scoped: bool,
) -> Option<AHashSet<usize>> {
    fn collect_refs<'a>(
        node: &'a Value,
        nested_resource: bool,
        has_scoped: bool,
        references: &mut FastStrSet<&'a str>,
    ) {
        let Some(object) = node.as_object() else {
            return;
        };
        if object.len() == 1 {
            if let Some((key, value)) = object.iter().next()
                && key == "$ref"
            {
                if let Some(reference) = value.as_str()
                    && (!nested_resource || !reference.starts_with('#'))
                {
                    references.insert(reference);
                }
                return;
            }
        } else if let Some(reference) = object.get("$ref").and_then(Value::as_str)
            && (!nested_resource || !reference.starts_with('#'))
        {
            references.insert(reference);
        }
        visit_object_subschemas_fast(node, &mut |child| {
            let nested = nested_resource || (has_scoped && is_nested_resource(child));
            collect_refs(child, nested, has_scoped, references);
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
    let mut references = FastStrSet::default();
    collect_refs(schema, false, has_scoped, &mut references);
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

const fn fnv_prime_pow(mut exp: u32) -> u128 {
    let mut result = 1_u128;
    let mut base = FNV_PRIME;
    while exp > 0 {
        if exp & 1 != 0 {
            result = result.wrapping_mul(base);
        }
        base = base.wrapping_mul(base);
        exp >>= 1;
    }
    result
}

const FNV_PRIME_POW8: u128 = fnv_prime_pow(8);
const FNV_PRIME_POW7: u128 = fnv_prime_pow(7);
const FNV_PRIME_POW6: u128 = fnv_prime_pow(6);
const FNV_PRIME_POW2: u128 = fnv_prime_pow(2);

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
fn fnv_update_tag_len_mut(hash: &mut u128, tag: u8, len: usize) {
    if len < 256 {
        *hash ^= u128::from(tag);
        *hash = hash.wrapping_mul(FNV_PRIME_POW8);
        *hash ^= u128::from(u8::try_from(len).unwrap_or(0));
        *hash = hash.wrapping_mul(FNV_PRIME);
    } else if len < 65_536 {
        *hash ^= u128::from(tag);
        *hash = hash.wrapping_mul(FNV_PRIME_POW7);
        *hash ^= u128::from(u8::try_from(len >> 8).unwrap_or(0));
        *hash = hash.wrapping_mul(FNV_PRIME);
        *hash ^= u128::from(u8::try_from(len & 0xff).unwrap_or(0));
        *hash = hash.wrapping_mul(FNV_PRIME);
    } else {
        *hash ^= u128::from(tag);
        *hash = hash.wrapping_mul(FNV_PRIME);
        fnv_update_bytes_mut(hash, &u64::try_from(len).unwrap_or(u64::MAX).to_be_bytes());
    }
}

#[inline]
fn fnv_update_len_mut(hash: &mut u128, len: usize) {
    if len < 256 {
        *hash = hash.wrapping_mul(FNV_PRIME_POW7);
        *hash ^= u128::from(u8::try_from(len).unwrap_or(0));
        *hash = hash.wrapping_mul(FNV_PRIME);
    } else if len < 65_536 {
        *hash = hash.wrapping_mul(FNV_PRIME_POW6);
        *hash ^= u128::from(u8::try_from(len >> 8).unwrap_or(0));
        *hash = hash.wrapping_mul(FNV_PRIME);
        *hash ^= u128::from(u8::try_from(len & 0xff).unwrap_or(0));
        *hash = hash.wrapping_mul(FNV_PRIME);
    } else {
        fnv_update_bytes_mut(hash, &u64::try_from(len).unwrap_or(u64::MAX).to_be_bytes());
    }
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
    fn update<const SORTED_MAPS: bool>(hash: &mut u128, value: &Value) {
        match value {
            Value::Null => {
                *hash = hash.wrapping_mul(FNV_PRIME);
            }
            Value::Bool(false) => {
                *hash ^= 1;
                *hash = hash.wrapping_mul(FNV_PRIME_POW2);
            }
            Value::Bool(true) => {
                *hash ^= 1;
                *hash = hash.wrapping_mul(FNV_PRIME);
                *hash ^= 1;
                *hash = hash.wrapping_mul(FNV_PRIME);
            }
            Value::Number(value) => {
                *hash ^= 2;
                *hash = hash.wrapping_mul(FNV_PRIME);
                fnv_update_number(hash, value);
            }
            Value::String(value) => {
                fnv_update_tag_len_mut(hash, 3, value.len());
                fnv_update_bytes_mut(hash, value.as_bytes());
            }
            Value::Array(values) => {
                fnv_update_tag_len_mut(hash, 4, values.len());
                for value in values {
                    update::<SORTED_MAPS>(hash, value);
                }
            }
            Value::Object(object) => {
                fnv_update_tag_len_mut(hash, 5, object.len());
                if SORTED_MAPS {
                    for (key, value) in object {
                        fnv_update_sized_mut(hash, key.as_bytes());
                        update::<SORTED_MAPS>(hash, value);
                    }
                } else {
                    let mut keys = object.keys().collect::<Vec<_>>();
                    keys.sort();
                    for key in keys {
                        fnv_update_sized_mut(hash, key.as_bytes());
                        if let Some(value) = object.get(key) {
                            update::<SORTED_MAPS>(hash, value);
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
    if map_is_always_sorted() {
        update::<true>(&mut hash, value);
    } else {
        update::<false>(&mut hash, value);
    }
    hash
}

fn existing_definition_names(schema: &Value, keyword: DefinitionsKeyword) -> FastStrSet<String> {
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
