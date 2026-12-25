use std::collections::{HashMap, HashSet};

use helm_schema_core::{DYNAMIC_MAPPING_KEY_SEGMENT, DYNAMIC_MAPPING_VALUE_SEGMENT};
use helm_schema_json_schema_walk::{SchemaTraversalContext, schema_child_context_for_keyword};
use serde_json::{Map, Value};

use crate::schema_doc::{SchemaDoc, strip_ref};

/// `$ref` resolution context. Holds previously-loaded documents and a
/// stack of (filename, json-pointer) pairs to break cycles.
///
/// The context is short-lived: one per top-level provider fragment lookup.
/// The provider supplies a loader that knows how to fetch a
/// neighboring schema file by relative filename (typically by mapping
/// the filename through the same provider fetch/cache path the
/// resource doc came from).
pub(crate) struct ResolveCtx<F: FnMut(&str) -> Option<SchemaDoc>> {
    loader: F,
    docs: HashMap<String, SchemaDoc>,
    stack: HashSet<(String, String)>,
}

/// Source location of a schema node inside the provider document graph.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SchemaNodeLocation {
    filename: String,
    pointer: String,
}

impl SchemaNodeLocation {
    fn root(filename: impl Into<String>) -> Self {
        Self {
            filename: filename.into(),
            pointer: String::new(),
        }
    }

    fn child(&self, segment: impl AsRef<str>) -> Self {
        Self {
            filename: self.filename.clone(),
            pointer: append_json_pointer_segment(&self.pointer, segment.as_ref()),
        }
    }

    #[must_use]
    pub fn filename(&self) -> &str {
        &self.filename
    }

    #[must_use]
    pub fn pointer(&self) -> &str {
        &self.pointer
    }
}

/// Schema node plus the provider-document location it was read from.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ResolvedSchemaNode {
    location: SchemaNodeLocation,
    schema: Value,
}

impl ResolvedSchemaNode {
    #[cfg(test)]
    fn root(filename: impl Into<String>, schema: Value) -> Self {
        Self {
            location: SchemaNodeLocation::root(filename),
            schema,
        }
    }

    fn child(&self, segment: impl AsRef<str>, schema: Value) -> Self {
        Self {
            location: self.location.child(segment),
            schema,
        }
    }

    fn nested_child(
        &self,
        first_segment: impl AsRef<str>,
        second_segment: impl AsRef<str>,
        schema: Value,
    ) -> Self {
        Self {
            location: self.location.child(first_segment).child(second_segment),
            schema,
        }
    }

    fn at(location: SchemaNodeLocation, schema: Value) -> Self {
        Self { location, schema }
    }

    #[must_use]
    pub fn into_schema(self) -> Value {
        self.schema
    }

    #[must_use]
    pub fn location(&self) -> &SchemaNodeLocation {
        &self.location
    }
}

/// Path lookup result with both the materialized leaf and original source leaf.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ResolvedSchemaLeaf {
    pub(crate) location: SchemaNodeLocation,
    pub(crate) source_schema: Value,
    pub(crate) schema: Value,
    pub(crate) required_in_parent: bool,
}

impl ResolvedSchemaLeaf {
    fn new(
        location: SchemaNodeLocation,
        source_schema: Value,
        schema: Value,
        required_in_parent: bool,
    ) -> Self {
        Self {
            location,
            source_schema,
            schema,
            required_in_parent,
        }
    }

    /// Whether the resolved path's final segment is listed in its parent
    /// object's `required` array.
    #[cfg(test)]
    #[must_use]
    pub fn required_in_parent(&self) -> bool {
        self.required_in_parent
    }

    #[must_use]
    pub fn location(&self) -> &SchemaNodeLocation {
        &self.location
    }

    #[must_use]
    pub fn source_schema(&self) -> &Value {
        &self.source_schema
    }

    #[cfg(test)]
    #[must_use]
    pub fn schema(&self) -> &Value {
        &self.schema
    }
}

impl<F: FnMut(&str) -> Option<SchemaDoc>> ResolveCtx<F> {
    pub fn new(loader: F, root_filename: String, root_doc: SchemaDoc) -> Self {
        let mut docs = HashMap::new();
        docs.insert(root_filename, root_doc);
        Self {
            loader,
            docs,
            stack: HashSet::new(),
        }
    }

    #[cfg(test)]
    pub fn doc(&self, filename: &str) -> Option<&Value> {
        self.docs.get(filename).map(SchemaDoc::root)
    }

    fn load_doc_shared(&mut self, filename: &str) -> Option<SchemaDoc> {
        if let Some(doc) = self.docs.get(filename) {
            return Some(doc.clone());
        }
        let doc = (self.loader)(filename)?;
        self.docs.insert(filename.to_string(), doc.clone());
        Some(doc)
    }

    pub(crate) fn resolve_ref(
        &mut self,
        current_filename: &str,
        reference: &str,
    ) -> Option<ResolvedSchemaNode> {
        let (filename, pointer) = split_reference(current_filename, reference);
        let doc = self.load_doc_shared(&filename)?;
        let schema = if pointer.is_empty() {
            doc.root().clone()
        } else {
            doc.root().pointer(&pointer)?.clone()
        };
        Some(ResolvedSchemaNode::at(
            SchemaNodeLocation { filename, pointer },
            schema,
        ))
    }
}

/// Split a `$ref` into the `(filename, json-pointer)` pair it targets,
/// resolving same-document references against `current_filename`. The pair is
/// also the cycle-stack key for that reference.
fn split_reference(current_filename: &str, reference: &str) -> (String, String) {
    if let Some(pointer) = reference.strip_prefix('#') {
        return (current_filename.to_string(), pointer.to_string());
    }
    let (file, pointer) = reference.split_once('#').unwrap_or((reference, ""));
    (
        normalize_ref_filename(current_filename, file),
        pointer.to_string(),
    )
}

fn normalize_ref_filename(current_filename: &str, file: &str) -> String {
    if file.is_empty() {
        return current_filename.to_string();
    }
    let trimmed = file.trim().trim_start_matches("./");
    trimmed.rsplit('/').next().unwrap_or(trimmed).to_string()
}

fn append_json_pointer_segment(pointer: &str, segment: &str) -> String {
    let escaped = helm_schema_json_schema_walk::escape_json_pointer_segment(segment);
    if pointer.is_empty() {
        format!("/{escaped}")
    } else {
        format!("{pointer}/{escaped}")
    }
}

fn expand_schema_node_at<F: FnMut(&str) -> Option<SchemaDoc>>(
    ctx: &mut ResolveCtx<F>,
    node: ResolvedSchemaNode,
    depth: usize,
) -> ResolvedSchemaNode {
    if depth > 64 {
        return node;
    }

    if let Some(reference) = node.schema.get("$ref").and_then(|v| v.as_str()) {
        let key = split_reference(node.location.filename(), reference);

        if ctx.stack.contains(&key) {
            return ResolvedSchemaNode::at(node.location, strip_ref(&node.schema));
        }
        ctx.stack.insert(key.clone());

        let out = if let Some(target) = ctx.resolve_ref(node.location.filename(), reference) {
            expand_schema_node_at(ctx, target, depth + 1)
        } else {
            ResolvedSchemaNode::at(node.location, strip_ref(&node.schema))
        };

        ctx.stack.remove(&key);
        return out;
    }

    let mut obj = match node.schema.as_object() {
        Some(o) => o.clone(),
        None => return node,
    };

    for (key, value) in node.schema.as_object().into_iter().flat_map(Map::iter) {
        let expanded = match schema_child_context_for_keyword(key) {
            SchemaTraversalContext::Schema if value.is_boolean() => continue,
            SchemaTraversalContext::Schema => match value {
                Value::Array(values) => expand_schema_array_at(ctx, &node, key, values, depth + 1),
                _ => expand_schema_node_at(ctx, node.child(key, value.clone()), depth + 1)
                    .into_schema(),
            },
            SchemaTraversalContext::SchemaArray => {
                let Some(values) = value.as_array() else {
                    continue;
                };
                expand_schema_array_at(ctx, &node, key, values, depth + 1)
            }
            SchemaTraversalContext::SchemaMapValues => {
                let Some(values) = value.as_object() else {
                    continue;
                };
                Value::Object(
                    values
                        .iter()
                        .map(|(entry_key, schema)| {
                            (
                                entry_key.clone(),
                                expand_schema_node_at(
                                    ctx,
                                    node.nested_child(key, entry_key, schema.clone()),
                                    depth + 1,
                                )
                                .into_schema(),
                            )
                        })
                        .collect(),
                )
            }
            SchemaTraversalContext::Data | SchemaTraversalContext::Ref => continue,
        };
        obj.insert(key.clone(), expanded);
    }

    ResolvedSchemaNode::at(node.location, Value::Object(obj))
}

fn expand_schema_array_at<F: FnMut(&str) -> Option<SchemaDoc>>(
    ctx: &mut ResolveCtx<F>,
    node: &ResolvedSchemaNode,
    key: &str,
    values: &[Value],
    depth: usize,
) -> Value {
    Value::Array(
        values
            .iter()
            .enumerate()
            .map(|(index, schema)| {
                expand_schema_node_at(
                    ctx,
                    node.nested_child(key, index.to_string(), schema.clone()),
                    depth,
                )
                .into_schema()
            })
            .collect(),
    )
}

#[derive(Clone, Copy)]
struct BorrowedSchemaNode<'a> {
    location: &'a SchemaNodeLocation,
    schema: &'a Value,
    exact_path: bool,
}

impl BorrowedSchemaNode<'_> {
    fn with_exact_path(mut self, exact_path: bool) -> Self {
        self.exact_path = exact_path;
        self
    }

    fn proves_key_domain(&self) -> bool {
        self.exact_path
            && self.schema.get("x-kubernetes-preserve-unknown-fields") != Some(&Value::Bool(true))
            && self
                .schema
                .get("patternProperties")
                .is_none_or(|patterns| patterns.as_object().is_some_and(Map::is_empty))
    }
}

#[derive(Clone, Copy)]
struct RemainingPath<'a> {
    segments: &'a [String],
    depth: usize,
    final_required_segment: Option<&'a str>,
    parent_required_for_final: bool,
}

enum SegmentDescent {
    NoMatch,
    Matched(Option<ResolvedSchemaLeaf>),
}

fn schema_has_expandable_ref(schema: &Value, depth: usize) -> bool {
    if depth > 64 {
        return false;
    }
    let Some(object) = schema.as_object() else {
        return false;
    };
    if object.get("$ref").and_then(Value::as_str).is_some() {
        return true;
    }
    for (key, value) in object {
        let has_ref = match schema_child_context_for_keyword(key) {
            SchemaTraversalContext::Schema if value.is_boolean() => false,
            SchemaTraversalContext::Schema => match value {
                Value::Array(values) => values
                    .iter()
                    .any(|child| schema_has_expandable_ref(child, depth + 1)),
                _ => schema_has_expandable_ref(value, depth + 1),
            },
            SchemaTraversalContext::SchemaArray => value.as_array().is_some_and(|values| {
                values
                    .iter()
                    .any(|child| schema_has_expandable_ref(child, depth + 1))
            }),
            SchemaTraversalContext::SchemaMapValues => value.as_object().is_some_and(|values| {
                values
                    .values()
                    .any(|child| schema_has_expandable_ref(child, depth + 1))
            }),
            SchemaTraversalContext::Data | SchemaTraversalContext::Ref => false,
        };
        if has_ref {
            return true;
        }
    }
    false
}

fn finish_leaf<F: FnMut(&str) -> Option<SchemaDoc>>(
    ctx: &mut ResolveCtx<F>,
    location: &SchemaNodeLocation,
    schema: &Value,
    exact_path: bool,
    required_in_parent: bool,
) -> Option<ResolvedSchemaLeaf> {
    let location = location.clone();
    let source_schema = schema.clone();
    let expanded = if schema_has_expandable_ref(schema, 0) {
        let node = ResolvedSchemaNode::at(location.clone(), schema.clone());
        expand_schema_node_at(ctx, node, 0).into_schema()
    } else {
        source_schema.clone()
    };
    if !exact_path && expanded == Value::Bool(false) {
        return None;
    }
    Some(ResolvedSchemaLeaf::new(
        location,
        source_schema,
        expanded,
        required_in_parent,
    ))
}

pub(crate) fn descend_schema_path_expanding_leaf_with_location<
    F: FnMut(&str) -> Option<SchemaDoc>,
>(
    ctx: &mut ResolveCtx<F>,
    current_filename: &str,
    schema: &Value,
    path: &[String],
) -> Option<ResolvedSchemaLeaf> {
    let root_location = SchemaNodeLocation::root(current_filename.to_string());
    let final_required_segment = final_required_property_segment(path);
    descend_borrowed_path(
        ctx,
        BorrowedSchemaNode {
            location: &root_location,
            schema,
            exact_path: true,
        },
        RemainingPath {
            segments: path,
            depth: 0,
            final_required_segment,
            parent_required_for_final: false,
        },
    )
}

/// The path's final segment when it is a plain property name that can be
/// checked against its parent object's `required` array. Item segments
/// (`x[*]`) and dynamic mapping segments are never provider-required.
fn final_required_property_segment(path: &[String]) -> Option<&str> {
    let (leaf_segment, _) = path.split_last()?;
    if leaf_segment.ends_with("[*]")
        || matches!(
            leaf_segment.as_str(),
            DYNAMIC_MAPPING_KEY_SEGMENT | DYNAMIC_MAPPING_VALUE_SEGMENT
        )
    {
        return None;
    }
    Some(leaf_segment.as_str())
}

fn schema_requires_property(parent_schema: &Value, leaf_segment: &str) -> bool {
    parent_schema
        .get("required")
        .and_then(Value::as_array)
        .is_some_and(|required| {
            required
                .iter()
                .any(|member| member.as_str() == Some(leaf_segment))
        })
}

fn descend_borrowed_path<F: FnMut(&str) -> Option<SchemaDoc>>(
    ctx: &mut ResolveCtx<F>,
    node: BorrowedSchemaNode<'_>,
    remaining: RemainingPath<'_>,
) -> Option<ResolvedSchemaLeaf> {
    let Some((segment, rest)) = remaining.segments.split_first() else {
        return finish_leaf(
            ctx,
            node.location,
            node.schema,
            node.exact_path,
            remaining.parent_required_for_final,
        );
    };
    if remaining.depth > 64 {
        return remaining
            .segments
            .last()
            .is_none_or(|last| last != DYNAMIC_MAPPING_KEY_SEGMENT)
            .then(|| {
                finish_leaf(
                    ctx,
                    node.location,
                    node.schema,
                    false,
                    remaining.parent_required_for_final,
                )
            })
            .flatten();
    }
    if node.schema == &Value::Bool(false) && node.exact_path {
        return finish_leaf(ctx, node.location, node.schema, true, false);
    }
    let next_remaining = RemainingPath {
        segments: rest,
        depth: remaining.depth + 1,
        final_required_segment: remaining.final_required_segment,
        parent_required_for_final: false,
    };
    match descend_one_segment_borrowed(ctx, node, segment, remaining.depth, next_remaining) {
        SegmentDescent::NoMatch => None,
        SegmentDescent::Matched(leaf) => leaf,
    }
}

fn descend_one_segment_borrowed<F: FnMut(&str) -> Option<SchemaDoc>>(
    ctx: &mut ResolveCtx<F>,
    node: BorrowedSchemaNode<'_>,
    segment: &str,
    ref_depth: usize,
    next_remaining: RemainingPath<'_>,
) -> SegmentDescent {
    let mut seen = Vec::new();
    with_resolved_direct_ref(ctx, node, ref_depth, &mut seen, |ctx, resolved| {
        descend_resolved_segment(ctx, resolved, segment, ref_depth, next_remaining)
    })
}

fn descend_resolved_segment<F: FnMut(&str) -> Option<SchemaDoc>>(
    ctx: &mut ResolveCtx<F>,
    node: BorrowedSchemaNode<'_>,
    segment: &str,
    ref_depth: usize,
    next_remaining: RemainingPath<'_>,
) -> SegmentDescent {
    for keyword in ["allOf", "anyOf", "oneOf"] {
        if let Some(branches) = node.schema.get(keyword).and_then(Value::as_array) {
            for (index, branch) in branches.iter().enumerate() {
                let branch_location = node.location.child(keyword).child(index.to_string());
                let branch_node = BorrowedSchemaNode {
                    location: &branch_location,
                    schema: branch,
                    exact_path: false,
                };
                if let SegmentDescent::Matched(leaf) = descend_one_segment_borrowed(
                    ctx,
                    branch_node,
                    segment,
                    ref_depth + 1,
                    next_remaining,
                ) {
                    return SegmentDescent::Matched(leaf);
                }
            }
        }
    }

    let next_remaining = next_remaining_for_parent(next_remaining, node.schema);

    if segment == DYNAMIC_MAPPING_KEY_SEGMENT {
        if node.schema.get("additionalProperties") != Some(&Value::Bool(false))
            || !node.proves_key_domain()
        {
            return SegmentDescent::NoMatch;
        }
        let names = node
            .schema
            .get("properties")
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(Map::keys)
            .collect::<Vec<_>>();
        let schema = if names.is_empty() {
            Value::Bool(false)
        } else {
            serde_json::json!({"enum": names})
        };
        let key_location = node.location.child("additionalProperties");
        let key_node = BorrowedSchemaNode {
            location: &key_location,
            schema: &schema,
            exact_path: node.exact_path,
        };
        return SegmentDescent::Matched(descend_borrowed_path(ctx, key_node, next_remaining));
    }

    let (key, is_array_item) = segment
        .strip_suffix("[*]")
        .map_or((segment, false), |key| (key, true));
    let properties = node.schema.get("properties").and_then(Value::as_object);
    let is_dynamic_mapping_value = key == DYNAMIC_MAPPING_VALUE_SEGMENT;
    if is_dynamic_mapping_value && properties.is_some_and(|properties| !properties.is_empty()) {
        // The key may be one of the declared names, each with a schema of its own.
        return SegmentDescent::NoMatch;
    }
    let direct_property = properties.and_then(|properties| properties.get(key));

    let (next_location, next_schema) = if let Some(prop_schema) = direct_property {
        (node.location.child("properties").child(key), prop_schema)
    } else if let Some(additional_properties) = node.schema.get("additionalProperties") {
        match additional_properties {
            Value::Bool(false) if !is_dynamic_mapping_value && node.proves_key_domain() => (
                node.location.child("additionalProperties"),
                additional_properties,
            ),
            Value::Bool(_) => return SegmentDescent::NoMatch,
            _ => (
                node.location.child("additionalProperties"),
                additional_properties,
            ),
        }
    } else {
        return SegmentDescent::NoMatch;
    };

    let next_node = BorrowedSchemaNode {
        location: &next_location,
        schema: next_schema,
        exact_path: !is_dynamic_mapping_value && node.exact_path,
    };

    if is_array_item && next_node.schema != &Value::Bool(false) {
        return descend_array_item_borrowed(ctx, next_node, ref_depth + 1, next_remaining);
    }

    SegmentDescent::Matched(descend_borrowed_path(ctx, next_node, next_remaining))
}

fn next_remaining_for_parent<'a>(
    next_remaining: RemainingPath<'a>,
    parent_schema: &Value,
) -> RemainingPath<'a> {
    let parent_required_for_final =
        if next_remaining.segments.is_empty() || next_remaining.depth == 65 {
            next_remaining
                .final_required_segment
                .is_some_and(|leaf| schema_requires_property(parent_schema, leaf))
        } else {
            false
        };
    RemainingPath {
        parent_required_for_final,
        ..next_remaining
    }
}

fn descend_array_item_borrowed<F: FnMut(&str) -> Option<SchemaDoc>>(
    ctx: &mut ResolveCtx<F>,
    array_node: BorrowedSchemaNode<'_>,
    ref_depth: usize,
    next_remaining: RemainingPath<'_>,
) -> SegmentDescent {
    let mut seen = Vec::new();
    with_resolved_direct_ref(
        ctx,
        array_node,
        ref_depth,
        &mut seen,
        |ctx, array_schema| {
            if let Some(items) = array_schema.schema.get("items") {
                let item_location = array_schema.location.child("items");
                let item_node = BorrowedSchemaNode {
                    location: &item_location,
                    schema: items,
                    exact_path: array_schema.exact_path,
                };
                SegmentDescent::Matched(descend_borrowed_path(ctx, item_node, next_remaining))
            } else if let Some(first_prefix_item) = array_schema
                .schema
                .get("prefixItems")
                .and_then(Value::as_array)
                .and_then(|items| items.first())
            {
                let item_location = array_schema.location.child("prefixItems").child("0");
                let item_node = BorrowedSchemaNode {
                    location: &item_location,
                    schema: first_prefix_item,
                    exact_path: false,
                };
                SegmentDescent::Matched(descend_borrowed_path(ctx, item_node, next_remaining))
            } else {
                SegmentDescent::NoMatch
            }
        },
    )
}

fn with_resolved_direct_ref<F: FnMut(&str) -> Option<SchemaDoc>, R>(
    ctx: &mut ResolveCtx<F>,
    node: BorrowedSchemaNode<'_>,
    depth: usize,
    seen: &mut Vec<(String, String)>,
    continue_with: impl FnOnce(&mut ResolveCtx<F>, BorrowedSchemaNode<'_>) -> R,
) -> R {
    if depth > 64 {
        return continue_with(ctx, node.with_exact_path(false));
    }
    let Some(reference) = node.schema.get("$ref").and_then(Value::as_str) else {
        return continue_with(ctx, node);
    };

    let key = split_reference(node.location.filename(), reference);
    if seen.contains(&key) {
        let stripped = strip_ref(node.schema);
        return continue_with(
            ctx,
            BorrowedSchemaNode {
                location: node.location,
                schema: &stripped,
                exact_path: false,
            },
        );
    }

    let (filename, pointer) = key;
    if let Some(target_doc) = ctx.load_doc_shared(&filename) {
        let target_schema = if pointer.is_empty() {
            Some(target_doc.root())
        } else {
            target_doc.root().pointer(&pointer)
        };
        if let Some(target_schema) = target_schema {
            let target_location = SchemaNodeLocation {
                filename: filename.clone(),
                pointer: pointer.clone(),
            };
            seen.push((filename, pointer));
            let out = with_resolved_direct_ref(
                ctx,
                BorrowedSchemaNode {
                    location: &target_location,
                    schema: target_schema,
                    exact_path: node.exact_path,
                },
                depth + 1,
                seen,
                continue_with,
            );
            seen.pop();
            return out;
        }
    }

    let stripped = strip_ref(node.schema);
    continue_with(
        ctx,
        BorrowedSchemaNode {
            location: node.location,
            schema: &stripped,
            exact_path: false,
        },
    )
}

#[cfg(test)]
#[path = "tests/resolve_ctx.rs"]
mod tests;
