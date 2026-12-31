//! Automatic Helm delivery ladder: readable pretty JSON while it fits, then
//! wrapped first-use inline sharing (`"$ref": "#d-root"` -> `"$id": "#d-root"`
//! and inline `"$id": "#..."` anchors) directly when it does not.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::Write;

mod facts;
mod rule;

use helm_schema_json_schema_walk::{
    DefinitionsKeyword, compact_json_byte_len, parse_definition_reference_parts,
};
use rule::{Op, Rule, Rules};
use serde_json::{Map, Value, json};

use crate::{
    DefinitionNames, HELM_MAX_CHART_FILE_BYTES, ShortenedSchema, base62, draft7, minimize_schema,
    naming,
};

/// Minimum length of a content-derived shared anchor name (`52 * 62^2 = 199,888` slots).
const MIN_STABLE_ANCHOR_LEN: usize = 3;

/// Base length of a content-derived depth-break definition name.
const DEPTH_BREAK_ANCHOR_LEN: usize = 6;

/// Root anchor name wrapping shared documents so Draft-07 readers crawl anchors once on entry.
const ROOT_ANCHOR: &str = "d-root";

/// Length of the bijective 128-bit base-62 token (`52 * 62^21 > 2^128`).
const DIGEST_TOKEN_LEN: usize = 22;

/// A complete document produced by the automatic Helm delivery ladder.
#[derive(Debug, Clone, PartialEq)]
pub struct DeliveredSchema {
    /// Serialized JSON bytes, including the trailing newline.
    pub bytes: Vec<u8>,
    /// Whether oversized pretty output required compacting.
    pub compacted: bool,
    /// Whether any definition names changed.
    pub shortened: bool,
    /// Each short key's readable name; empty when untouched, partial when shared inline.
    pub readable_names: BTreeMap<String, String>,
    /// Whether descriptions had to be removed to fit.
    pub omitted_descriptions: bool,
    /// Whether inline identifiers replaced root definitions.
    pub shared: bool,
}

/// Delivers `schema` for automatic CLI output, including its trailing newline.
///
/// Pretty JSON stays untouched while it fits within [`HELM_MAX_CHART_FILE_BYTES`].
/// Above that limit, eligible Draft-07 documents jump directly to the first-use
/// shared form, keeping descriptions while they fit and stripping them only when
/// needed.
/// Other documents fall back to reversible compaction.
///
/// # Errors
///
/// Returns an error if JSON serialization fails.
pub fn deliver_for_helm(schema: &Value) -> Result<DeliveredSchema, serde_json::Error> {
    deliver_with(schema, compact_oversized)
}

/// Delivers `schema` with pretty JSON while it fits, otherwise reversible short
/// definition names.
///
/// Callers with explicit reference, minimization, or name-map flags use this
/// ladder instead of [`deliver_for_helm`] so the output stays invertible.
///
/// # Errors
///
/// Returns an error if JSON serialization fails.
pub fn deliver_reversible(schema: &Value) -> Result<DeliveredSchema, serde_json::Error> {
    deliver_with(schema, |value, _| naming::shorten_definition_names(value))
}

fn deliver_with(
    schema: &Value,
    compact_when_oversized: fn(&Value, usize) -> ShortenedSchema,
) -> Result<DeliveredSchema, serde_json::Error> {
    let limit = HELM_MAX_CHART_FILE_BYTES - 1;
    if let Some(mut bytes) = try_pretty_json(schema, limit)? {
        bytes.push(b'\n');
        return Ok(DeliveredSchema {
            bytes,
            compacted: false,
            shortened: false,
            readable_names: BTreeMap::new(),
            omitted_descriptions: false,
            shared: false,
        });
    }
    let output = compact_when_oversized(schema, limit);
    let mut bytes = serde_json::to_vec(&output.schema)?;
    bytes.push(b'\n');
    Ok(DeliveredSchema {
        bytes,
        compacted: true,
        shortened: output.shortened,
        readable_names: output.readable_names,
        omitted_descriptions: output.omitted_descriptions,
        shared: output.shared,
    })
}

/// Chooses the delivered document for automatic output, including its final newline.
#[must_use]
pub fn compact_for_helm(schema: &Value) -> ShortenedSchema {
    compact(schema, HELM_MAX_CHART_FILE_BYTES - 1)
}

/// Chooses the delivered copy for the Helm wrapper, which writes no newline.
#[must_use]
pub fn compact_for_wrapper(schema: &Value) -> ShortenedSchema {
    compact(schema, HELM_MAX_CHART_FILE_BYTES)
}

fn compact(schema: &Value, limit: usize) -> ShortenedSchema {
    if pretty_fits(schema, limit) {
        return ShortenedSchema::unchanged(schema);
    }
    compact_oversized(schema, limit)
}

/// Compacts a schema whose pretty form exceeds `limit`.
///
/// Eligible Draft-07 documents jump directly to the wrapped first-use shared form.
fn compact_oversized(schema: &Value, limit: usize) -> ShortenedSchema {
    if naming::can_carry_plain_names(schema)
        && let Some(shared) = share_within_limit(schema.clone(), limit)
    {
        let shared_size = compact_json_byte_len(&shared.schema);
        if shared_size <= limit {
            return shared;
        }
        let mut reduced = schema.clone();
        if draft7::strip_schema_descriptions(&mut reduced)
            && let Some(mut stripped_shared) = share_within_limit(reduced, limit)
        {
            let stripped_size = compact_json_byte_len(&stripped_shared.schema);
            if stripped_size <= limit {
                stripped_shared.omitted_descriptions = true;
                return stripped_shared;
            }
            // Even without descriptions the schema exceeds the limit.
            // Keep the stripped shared copy only when sharing compacted it further;
            // an unshared oversized document keeps its descriptions.
            if stripped_shared.shared && stripped_size < shared_size {
                stripped_shared.omitted_descriptions = true;
                return stripped_shared;
            }
        }
        let complete_size = compact_json_byte_len(schema);
        if shared_size < complete_size {
            return shared;
        }
        return ShortenedSchema::unchanged(schema);
    }
    compact_without_sharing(schema, limit)
}

fn reversible(schema: &Value, limit: usize) -> ShortenedSchema {
    if compact_json_byte_len(schema) <= limit {
        return ShortenedSchema::unchanged(schema);
    }
    naming::shorten_to_limit(schema, limit)
}

/// Fallback ladder for documents that cannot move assertions to Draft-07 plain names.
fn compact_without_sharing(schema: &Value, limit: usize) -> ShortenedSchema {
    let complete = reversible(schema, limit);
    if compact_json_byte_len(&complete.schema) <= limit {
        return complete;
    }
    let mut reduced = schema.clone();
    if draft7::strip_schema_descriptions(&mut reduced) {
        let mut copy = reversible(&reduced, limit);
        if compact_json_byte_len(&copy.schema) > limit {
            // Different descriptions can have hidden identical rules from the first pass.
            let minimized =
                minimize_schema(reduced.clone(), &BTreeMap::new(), DefinitionNames::Source);
            copy = reversible(&minimized, limit);
        }
        if compact_json_byte_len(&copy.schema) <= limit {
            copy.omitted_descriptions = true;
            return copy;
        }
        // Stripping a sibling `description` beside `$ref` can make Draft-07 sharing eligible.
        if naming::can_carry_plain_names(&reduced)
            && let Some(mut shared) = share_within_limit(reduced, limit)
            && compact_json_byte_len(&shared.schema) < compact_json_byte_len(&complete.schema)
        {
            shared.omitted_descriptions = true;
            return shared;
        }
    }
    complete
}

fn try_pretty_json(schema: &Value, max_len: usize) -> Result<Option<Vec<u8>>, serde_json::Error> {
    let mut writer = BoundedVecWriter {
        bytes: Vec::new(),
        max_len,
        exceeded: false,
    };
    let result = serde_json::to_writer_pretty(&mut writer, schema);
    if writer.exceeded {
        return Ok(None);
    }
    result?;
    Ok(Some(writer.bytes))
}

fn pretty_fits(schema: &Value, max_len: usize) -> bool {
    let mut counter = BoundedByteCounter {
        written: 0,
        max_len,
        exceeded: false,
    };
    serde_json::to_writer_pretty(&mut counter, schema).is_ok() && !counter.exceeded
}

struct BoundedVecWriter {
    bytes: Vec<u8>,
    max_len: usize,
    exceeded: bool,
}

impl Write for BoundedVecWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.bytes.len().saturating_add(buf.len()) > self.max_len {
            self.exceeded = true;
            return Err(std::io::Error::other("pretty schema exceeds limit"));
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct BoundedByteCounter {
    written: usize,
    max_len: usize,
    exceeded: bool,
}

impl Write for BoundedByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let next = self.written.saturating_add(buf.len());
        if next > self.max_len {
            self.exceeded = true;
            return Err(std::io::Error::other("pretty schema exceeds limit"));
        }
        self.written = next;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// Each slot is a boolean schema until the corresponding edge is filled.
// Literal objects, including those inside const and enum, stay in the key.
#[derive(Default)]
struct Graph {
    bodies: Map<String, Value>,
    targets: BTreeMap<String, usize>,
    nodes: Rules,
}

impl Graph {
    fn intern(&mut self, mut value: Value, depth: usize) -> Option<usize> {
        if depth > 512 {
            return None;
        }
        if let Some(reference) = value.get("$ref") {
            if !crate::is_pure_ref_object(&value) {
                return None;
            }
            let parsed = parse_definition_reference_parts(reference.as_str()?)?;
            if parsed.keyword != DefinitionsKeyword::Definitions || !parsed.suffix.is_empty() {
                return None;
            }
            let key = parsed.name.as_ref();
            if let Some(&id) = self.targets.get(key) {
                return Some(id);
            }
            let body = self.bodies.get_mut(key)?;
            if !body.is_null() {
                let body = body.take();
                let id = self.intern(body, depth + 1)?;
                self.targets.insert(key.to_owned(), id);
                return Some(id);
            }
            // A back edge keeps its pointer until every alias has a target.
        }
        let mut edges = Vec::new();
        draft7::children(&mut value, |child, _, _| {
            edges.push(self.intern(child.take(), depth + 1)?);
            *child = Value::Bool(false);
            Some(())
        })?;
        Some(self.nodes.insert(Rule::new(value, edges)))
    }
}

struct Node {
    body: Value,
    edges: Vec<usize>,
    uses: usize,
    depth: usize,
    back_edge_target: Option<usize>,
}

#[derive(Clone, Copy)]
enum AnchorNaming {
    /// Content-derived prefixes from each node's canonical structural digest.
    Stable,
    /// Frequency-packed shortest base-62 names for documents right at the byte limit.
    Packed,
}

struct PendingDefinition {
    id: usize,
    name: String,
}

struct DigestEntry {
    id: usize,
    token: [u8; DIGEST_TOKEN_LEN],
}

struct SharedGraph<'a> {
    nodes: &'a [Node],
    root: usize,
    targets: &'a BTreeMap<String, usize>,
    recursive_targets: &'a [usize],
    shared_ids: &'a [usize],
    digests: &'a [u128],
    had_definitions: bool,
}

struct EmitState<'a> {
    names: Vec<Option<String>>,
    placed: Vec<bool>,
    pending: VecDeque<PendingDefinition>,
    digests: &'a [u128],
    used_depth_names: BTreeSet<String>,
    naming: AnchorNaming,
}

impl EmitState<'_> {
    fn stable_depth_name(&mut self, digest: u128) -> String {
        let token = digest_token(digest);
        for len in DEPTH_BREAK_ANCHOR_LEN..=token.len() {
            if let Some(slice) = token.get(..len)
                && let Ok(text) = std::str::from_utf8(slice)
            {
                let candidate = format!("d-{text}");
                if self.used_depth_names.insert(candidate.clone()) {
                    return candidate;
                }
            }
        }
        let base = std::str::from_utf8(&token).unwrap_or("depth");
        let mut suffix = 2usize;
        loop {
            let candidate = format!("d-{base}_{suffix}");
            if self.used_depth_names.insert(candidate.clone()) {
                return candidate;
            }
            suffix += 1;
        }
    }
}

#[cfg(test)]
fn share(root: Value) -> Option<ShortenedSchema> {
    share_within_limit(root, usize::MAX)
}

fn share_within_limit(mut root: Value, limit: usize) -> Option<ShortenedSchema> {
    let bodies = match root.as_object_mut()?.remove("definitions") {
        Some(Value::Object(bodies)) => bodies,
        None => Map::new(),
        _ => return None,
    };
    let had_definitions = !bodies.is_empty();
    let mut graph = Graph {
        bodies,
        ..Graph::default()
    };
    let root = graph.intern(root, 0)?;
    let mut ordered: Vec<_> = graph.nodes.ordered().collect();
    let mut recursive = Vec::new();
    for rule in &ordered {
        if let Op::Other(body) = &rule.op
            && let Some(reference) = body.get("$ref")
        {
            let parsed = parse_definition_reference_parts(reference.as_str()?)?;
            recursive.push(*graph.targets.get(parsed.name.as_ref())?);
        }
    }
    facts::specialize(&mut ordered, root, &recursive)?;
    let mut reduced = Rules::default();
    let mut remap = Vec::with_capacity(ordered.len());
    for mut rule in ordered {
        for edge in &mut rule.edges {
            *edge = *remap.get(*edge)?;
        }
        remap.push(reduced.reduce(rule)?);
    }
    let root = *remap.get(root)?;
    for target in graph.targets.values_mut() {
        *target = *remap.get(*target)?;
    }
    let mut nodes: Vec<_> = reduced
        .ordered()
        .map(|rule| {
            let (body, edges) = rule.into_parts();
            Node {
                body,
                edges,
                uses: 0,
                depth: usize::MAX,
                back_edge_target: None,
            }
        })
        .collect();
    place(&mut nodes, root, &graph.targets, had_definitions, limit)
}

fn place(
    nodes: &mut [Node],
    root: usize,
    targets: &BTreeMap<String, usize>,
    had_definitions: bool,
    limit: usize,
) -> Option<ShortenedSchema> {
    nodes.get_mut(root)?.depth = 0;
    for i in (0..nodes.len()).rev() {
        let (children, parents) = nodes.split_at_mut(i);
        let parent = parents.first()?;
        if parent.depth == usize::MAX {
            continue;
        }
        for &edge in &parent.edges {
            let child = children.get_mut(edge)?;
            child.uses += 1;
            child.depth = child.depth.min(parent.depth + 1);
        }
    }
    let mut recursive_targets = Vec::new();
    for i in 0..nodes.len() {
        if nodes.get(i)?.depth == usize::MAX {
            continue;
        }
        let Some(reference) = nodes.get(i)?.body.get("$ref") else {
            continue;
        };
        let parsed = parse_definition_reference_parts(reference.as_str()?)?;
        let target_id = *targets.get(parsed.name.as_ref())?;
        if crate::is_pure_ref_object(&nodes.get(target_id)?.body) {
            return None;
        }
        nodes.get_mut(i)?.back_edge_target = Some(target_id);
        if !recursive_targets.contains(&target_id) {
            recursive_targets.push(target_id);
        }
    }
    order_junction_arms_by_work(nodes)?;
    let digests = compute_node_digests(nodes)?;
    let shared_ids = select_shared_nodes(nodes, &recursive_targets)?;

    let graph = SharedGraph {
        nodes,
        root,
        targets,
        recursive_targets: &recursive_targets,
        shared_ids: &shared_ids,
        digests: &digests,
        had_definitions,
    };
    let stable = emit_named(&graph, AnchorNaming::Stable)?;
    let stable_size = compact_json_byte_len(&stable.schema);
    if stable_size <= limit || shared_ids.is_empty() {
        return Some(stable);
    }
    // Fall back to frequency-packed names only when stable hashes push the
    // document past the byte limit.
    let packed = emit_named(&graph, AnchorNaming::Packed)?;
    if compact_json_byte_len(&packed.schema) < stable_size {
        Some(packed)
    } else {
        Some(stable)
    }
}

fn order_junction_arms_by_work(nodes: &mut [Node]) -> Option<()> {
    let mut work = Vec::with_capacity(nodes.len());
    for node in nodes.iter_mut() {
        let mut visits = 1usize;
        for &child in &node.edges {
            visits = visits.saturating_add(*work.get(child)?);
        }
        work.push(visits);
        if let Some(object) = node.body.as_object()
            && object.len() == 1
            && (object.contains_key("allOf") || object.contains_key("anyOf"))
        {
            node.edges.sort_by_key(|&id| work.get(id).copied());
        }
    }
    Some(())
}

fn compute_node_digests(nodes: &[Node]) -> Option<Vec<u128>> {
    const MIX: u128 = 0x9e37_79b9_7f4a_7c15_f39c_c060_5ced_c835;
    let mut digests: Vec<u128> = Vec::with_capacity(nodes.len());
    for node in nodes {
        let mut hash = crate::logical_sort_digest(&node.body);
        for &edge in &node.edges {
            let child_digest = *digests.get(edge)?;
            crate::fnv_update_bytes_mut(&mut hash, &child_digest.to_le_bytes());
        }
        hash ^= hash >> 64;
        hash = hash.wrapping_mul(MIX);
        hash ^= hash >> 64;
        digests.push(hash);
    }
    Some(digests)
}

fn select_shared_nodes(nodes: &[Node], recursive_targets: &[usize]) -> Option<Vec<usize>> {
    // A three-letter reference costs 15 bytes and its identifier adds 13.
    let mut is_recursive = vec![false; nodes.len()];
    for &id in recursive_targets {
        *is_recursive.get_mut(id)? = true;
    }
    let mut costs = Vec::with_capacity(nodes.len());
    let mut shared = Vec::new();
    for (i, node) in nodes.iter().enumerate() {
        let mut cost = compact_json_byte_len(&node.body) - 5 * node.edges.len();
        for &child in &node.edges {
            cost = cost.saturating_add(*costs.get(child)?);
        }
        if *is_recursive.get(i)? {
            cost = 15;
        } else if !crate::is_pure_ref_object(&node.body)
            && node
                .uses
                .saturating_sub(1)
                .saturating_mul(cost.saturating_sub(15))
                > 13
        {
            shared.push(i);
            cost = 15;
        }
        costs.push(cost);
    }
    Some(shared)
}

fn emit_named(graph: &SharedGraph<'_>, naming: AnchorNaming) -> Option<ShortenedSchema> {
    let mut names = vec![None; graph.nodes.len()];
    match naming {
        AnchorNaming::Stable => {
            assign_digest_names(
                graph.recursive_targets,
                graph.digests,
                "r-",
                MIN_STABLE_ANCHOR_LEN,
                &mut names,
            )?;
            assign_digest_names(
                graph.shared_ids,
                graph.digests,
                "",
                MIN_STABLE_ANCHOR_LEN,
                &mut names,
            )?;
        }
        AnchorNaming::Packed => {
            for (next, &id) in graph.recursive_targets.iter().enumerate() {
                *names.get_mut(id)? = Some(format!("r-{next}"));
            }
            let mut ranked = graph.shared_ids.to_vec();
            ranked.sort_by_key(|&id| std::cmp::Reverse(graph.nodes.get(id).map(|node| node.uses)));
            let packed_names = (1..)
                .map(base62)
                .filter(|name| name.starts_with(|first: char| first.is_ascii_alphabetic()));
            for (id, name) in ranked.into_iter().zip(packed_names) {
                *names.get_mut(id)? = Some(name);
            }
        }
    }
    let mut state = EmitState {
        names,
        placed: vec![false; graph.nodes.len()],
        pending: VecDeque::new(),
        digests: graph.digests,
        used_depth_names: BTreeSet::from([ROOT_ANCHOR.to_owned()]),
        naming,
    };
    let mut schema = emit(graph.nodes, graph.root, 0, &mut state)?;
    let mut definitions = Map::new();
    while let Some(PendingDefinition { id, name }) = state.pending.pop_front() {
        *state.placed.get_mut(id)? = false;
        let body = emit(graph.nodes, id, 0, &mut state)?;
        definitions.insert(name, body);
    }
    let has_anchors = state.names.iter().any(Option::is_some);
    if has_anchors {
        wrap_root_anchor(&mut schema, &mut definitions)?;
    } else if !definitions.is_empty() {
        schema
            .as_object_mut()?
            .insert("definitions".into(), Value::Object(definitions));
    }
    draft7::check_shared_references(&mut schema)?;
    let mut readable_names = BTreeMap::new();
    for (label, &id) in graph.targets {
        if let Some(name) = state.names.get(id).and_then(Option::as_deref) {
            readable_names
                .entry(name.to_owned())
                .or_insert_with(|| label.clone());
        }
    }
    Some(ShortenedSchema {
        schema,
        shortened: has_anchors || !readable_names.is_empty(),
        shared: has_anchors || graph.had_definitions,
        readable_names,
        omitted_descriptions: false,
    })
}

/// Moves the root schema body into `definitions["d-root"]` behind a single root
/// `"$ref": "#d-root"` so Draft-07 readers crawl the document's anchors once on
/// entry instead of re-crawling on every top-level reference.
///
/// Only `$schema`, `$ref`, and `definitions` remain at the root.
/// Every assertion and metadata keyword (`title`, `description`, `x-helm-schema-*`)
/// moves into the target definition where Draft-07 validators and editors read it.
fn wrap_root_anchor(schema: &mut Value, definitions: &mut Map<String, Value>) -> Option<()> {
    let Value::Object(mut body) = schema.take() else {
        return None;
    };
    if body.contains_key("$ref") {
        if !definitions.is_empty() {
            body.insert(
                "definitions".into(),
                Value::Object(std::mem::take(definitions)),
            );
        }
        *schema = Value::Object(body);
        return Some(());
    }
    let schema_uri = body.remove("$schema");
    let root_name = match body
        .get("$id")
        .and_then(Value::as_str)
        .and_then(|id| id.strip_prefix('#'))
    {
        Some(existing) if !existing.is_empty() => existing.to_owned(),
        _ => {
            body.insert("$id".into(), Value::String(format!("#{ROOT_ANCHOR}")));
            ROOT_ANCHOR.to_owned()
        }
    };
    if definitions.contains_key(&root_name) {
        return None;
    }
    definitions.insert(root_name.clone(), Value::Object(body));
    let mut root = Map::new();
    if let Some(uri) = schema_uri {
        root.insert("$schema".into(), uri);
    }
    root.insert("$ref".into(), Value::String(format!("#{root_name}")));
    root.insert(
        "definitions".into(),
        Value::Object(std::mem::take(definitions)),
    );
    *schema = Value::Object(root);
    Some(())
}

fn assign_digest_names(
    ids: &[usize],
    digests: &[u128],
    prefix: &str,
    min_len: usize,
    names: &mut [Option<String>],
) -> Option<()> {
    if ids.is_empty() {
        return Some(());
    }
    let mut entries = Vec::with_capacity(ids.len());
    for &id in ids {
        entries.push(DigestEntry {
            id,
            token: digest_token(*digests.get(id)?),
        });
    }
    entries.sort_by_key(|entry| (entry.token, entry.id));
    let mut exact_run = 0usize;
    for pos in 0..entries.len() {
        let current = entries.get(pos)?;
        let prev_clash = pos
            .checked_sub(1)
            .and_then(|prev| entries.get(prev))
            .map_or(0, |prev| common_prefix_len(&prev.token, &current.token));
        let next_clash = entries
            .get(pos + 1)
            .map_or(0, |next| common_prefix_len(&current.token, &next.token));
        let clash = prev_clash.max(next_clash);
        let name = if clash < current.token.len() {
            exact_run = 0;
            let len = (clash + 1).max(min_len);
            let slice = std::str::from_utf8(current.token.get(..len)?).ok()?;
            format!("{prefix}{slice}")
        } else {
            // Identical 128-bit digests across distinct nodes; disambiguate deterministically.
            if prev_clash == current.token.len() {
                exact_run += 1;
            } else {
                exact_run = 0;
            }
            let full = std::str::from_utf8(&current.token).ok()?;
            if exact_run == 0 {
                format!("{prefix}{full}")
            } else {
                format!("{prefix}{full}_{exact_run}")
            }
        };
        *names.get_mut(current.id)? = Some(name);
    }
    Some(())
}

fn digest_token(mut digest: u128) -> [u8; DIGEST_TOKEN_LEN] {
    const ALPHA: &[u8; 52] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    const BASE62: &[u8; 62] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";

    let mut out = [b'a'; DIGEST_TOKEN_LEN];
    let (first, rest) = out.split_at_mut(1);
    if let (Some(slot), Some(&byte)) = (
        first.first_mut(),
        usize::try_from(digest % 52)
            .ok()
            .and_then(|index| ALPHA.get(index)),
    ) {
        *slot = byte;
    }
    digest /= 52;
    for slot in rest {
        if let Some(&byte) = usize::try_from(digest % 62)
            .ok()
            .and_then(|index| BASE62.get(index))
        {
            *slot = byte;
        }
        digest /= 62;
    }
    out
}

fn common_prefix_len(left: &[u8], right: &[u8]) -> usize {
    left.iter()
        .zip(right.iter())
        .take_while(|(a, b)| a == b)
        .count()
}

fn emit(nodes: &[Node], id: usize, depth: usize, state: &mut EmitState<'_>) -> Option<Value> {
    let node = nodes.get(id)?;
    if let Some(target_id) = node.back_edge_target {
        let target_name = state.names.get(target_id)?.as_ref()?;
        return Some(json!({"$ref": format!("#{target_name}")}));
    }
    let placed = *state.placed.get(id)?;
    if let Some(name) = state.names.get(id)?.as_ref()
        && (placed || depth > node.depth)
    {
        return Some(json!({"$ref": format!("#{name}")}));
    }
    // A schema edge can cost two JSON levels.
    // Restart long paths in definitions before readers hit their 128-level recursion limit.
    if depth == 48 && node.body.is_object() && !crate::is_pure_ref_object(&node.body) {
        let name = if let Some(existing) = state.names.get(id)?.as_ref() {
            existing.clone()
        } else {
            let generated = match state.naming {
                AnchorNaming::Stable => state.stable_depth_name(*state.digests.get(id)?),
                AnchorNaming::Packed => format!("d-{id}"),
            };
            *state.names.get_mut(id)? = Some(generated.clone());
            generated
        };
        *state.placed.get_mut(id)? = true;
        state.pending.push_back(PendingDefinition {
            id,
            name: name.clone(),
        });
        return Some(json!({"$ref": format!("#{name}")}));
    }
    *state.placed.get_mut(id)? = true;
    let mut body = node.body.clone();
    let mut edges = node.edges.iter();
    draft7::children(&mut body, |child, _, _| {
        *child = emit(nodes, *edges.next()?, depth + 1, state)?;
        Some(())
    })?;
    if let Value::Object(object) = &mut body {
        combine(object);
        if let Some(name) = state.names.get(id)?.as_ref() {
            object.insert("$id".into(), Value::String(format!("#{name}")));
        }
    }
    Some(body)
}

fn combine(object: &mut Map<String, Value>) {
    // Helm can stop at an early failure only while the choice is still in the list.
    if object.len() != 1
        || object
            .get("allOf")
            .and_then(Value::as_array)
            .is_none_or(|arms| arms.iter().any(|arm| arm.get("anyOf").is_some()))
    {
        return;
    }
    let Some(Value::Array(mut arms)) = object.remove("allOf") else {
        return;
    };
    arms.retain_mut(|arm| {
        let Some(child) = arm.as_object_mut() else {
            return true;
        };
        let independent = child
            .keys()
            .all(|k| matches!(k.as_str(), "properties" | "not"))
            || (child.len() == 2 && child.contains_key("if") && child.contains_key("then"));
        if independent && child.keys().all(|key| !object.contains_key(key)) {
            object.append(child);
            false
        } else {
            true
        }
    });
    if !arms.is_empty() {
        object.insert("allOf".into(), Value::Array(arms));
    }
}

#[cfg(test)]
#[path = "tests/facts.rs"]
mod tests;
