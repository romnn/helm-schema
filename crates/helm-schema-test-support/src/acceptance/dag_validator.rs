//! Compiled Draft-07 `$ref` DAG validator with per-call memoization.
//!
//! Compacted Helm schemas are deep Draft-07 DAGs of shared `#/definitions/`
//! references combined through `allOf`, `anyOf`, `not`, and
//! `if`/`then`/`else`. Evaluating `is_valid` without memoizing `(node, value)`
//! subproblems scales exponentially in DAG depth.
//!
//! This module compiles a conservative, explicitly enumerated Draft-07 subset
//! into a compact node arena and memoizes `(NodeId, instance_addr)` at shared
//! `$ref` targets within each `is_valid` and `collect_violations` call. Any
//! schema outside this exact subset returns `None` from
//! [`Draft07DagValidator::try_compile`] so the upstream `jsonschema` crate
//! remains authoritative and decides it.
//!
//! # Eligibility and Supported Keyword Set
//!
//! - **Draft dialect:** root `$schema` must be
//!   `http://json-schema.org/draft-07/schema#` or
//!   `https://json-schema.org/draft-07/schema#` (or absent only when
//!   `force_draft7` is `true`, matching
//!   `jsonschema::options().with_draft(Draft::Draft7)`). Any nested `$schema`
//!   anywhere in a subschema makes the schema ineligible.
//! - **Structural keywords evaluated directly (exact Draft-07 semantics):**
//!   `$ref` (local JSON pointer `#...` only; structurally guarded recursive
//!   cycles allowed, unguarded same-instance cycles rejected via 3-color DFS),
//!   `type` (unique Draft-07 primitive type or type list; `integer` matches
//!   `jsonschema-value` `i64 | u64 | f.fract() == 0.0`), `required`,
//!   `minLength`, `maxLength` (Unicode scalar count, bounds `<= 2^53 - 1`),
//!   `minItems`, `maxItems`, `minProperties`, `maxProperties` (bounds
//!   `<= 2^53 - 1`), `properties`, `patternProperties` (only without a
//!   constraining `additionalProperties` beside it; the patterns themselves are
//!   delegated like `pattern`), `additionalProperties`, `propertyNames`
//!   (pointer memoization disabled for stack-local property names), `items`
//!   (single schema or tuple array), `additionalItems` (only when `items` is a
//!   tuple array), `contains`, `not`, `allOf`, `anyOf`, `oneOf` (non-empty
//!   arrays), and `if` / `then` / `else` (only when `if` is present).
//! - **Leaf keywords delegated verbatim to `jsonschema` Draft-07:**
//!   `pattern`, `format`, `const`, `enum`, `minimum`, `maximum`,
//!   `exclusiveMinimum`, `exclusiveMaximum`, `multipleOf`. Every regex feature,
//!   format check, numeric bound, and compile error in these keywords is
//!   decided by `jsonschema::options().with_draft(Draft::Draft7).build`.
//! - **Non-validating Draft-07 annotation and container keywords accepted:**
//!   root-only `$schema`, root-only `d` (`.helm-ready` shortened definitions
//!   container), `$comment`, `definitions`, `$defs`, `title`, `description`,
//!   `default`, `examples`, `readOnly`, `writeOnly`, OpenAPI `nullable`
//!   (ignored in Draft-07), and `x-kubernetes-*` / `x-helm-schema-*` metadata
//!   extensions.
//! - **Ineligible (falls back to `jsonschema::Validator`):**
//!   `$id`, `id`, `$anchor`, `$vocabulary`, `patternProperties` beside a
//!   constraining `additionalProperties`, `dependencies`, `uniqueItems`,
//!   `contentEncoding`, `contentMediaType`, `contentSchema`,
//!   `dependentRequired`, `dependentSchemas`, `prefixItems`,
//!   `unevaluatedItems`, `unevaluatedProperties`, `minContains`,
//!   `maxContains`, `propertyDependencies`, `$dynamicRef`, `$dynamicAnchor`,
//!   `$recursiveRef`, `$recursiveAnchor`, any `$ref` with validation siblings
//!   or non-local target, any unguarded same-instance `$ref` cycle, any nested
//!   `$schema` or nested `d`, orphan `then`/`else` without `if`,
//!   `additionalItems` without tuple `items`, malformed keyword values, and any
//!   unknown keyword outside the allowlist above.

use std::borrow::Cow;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use ahash::{AHashMap, AHashSet};
use color_eyre::eyre;
use helm_schema_json_schema_walk::local_reference_fragment;
use jsonschema::{Draft, Validator};
use serde_json::{Map, Value};

use crate::helm::adjudication::ValuesViolationKey;

const DRAFT07_HTTP: &str = "http://json-schema.org/draft-07/schema#";
const DRAFT07_HTTPS: &str = "https://json-schema.org/draft-07/schema#";

/// Index of a compiled node inside [`Draft07DagValidator`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct NodeId(u32);

impl NodeId {
    fn index(self) -> usize {
        self.0 as usize
    }
}

/// Bitmask of Draft-07 primitive types.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TypeMask(u8);

impl TypeMask {
    const NULL: u8 = 1 << 0;
    const BOOLEAN: u8 = 1 << 1;
    const INTEGER: u8 = 1 << 2;
    const NUMBER: u8 = 1 << 3;
    const STRING: u8 = 1 << 4;
    const ARRAY: u8 = 1 << 5;
    const OBJECT: u8 = 1 << 6;

    fn from_schema(value: &Value) -> Option<Self> {
        let mut mask = 0_u8;
        match value {
            Value::String(name) => mask |= Self::bit(name)?,
            Value::Array(items) if !items.is_empty() => {
                for item in items {
                    let bit = Self::bit(item.as_str()?)?;
                    if (mask & bit) != 0 {
                        return None;
                    }
                    mask |= bit;
                }
            }
            _ => return None,
        }
        Some(Self(mask))
    }

    fn bit(name: &str) -> Option<u8> {
        match name {
            "null" => Some(Self::NULL),
            "boolean" => Some(Self::BOOLEAN),
            "integer" => Some(Self::INTEGER),
            "number" => Some(Self::NUMBER),
            "string" => Some(Self::STRING),
            "array" => Some(Self::ARRAY),
            "object" => Some(Self::OBJECT),
            _ => None,
        }
    }

    fn is_empty(self) -> bool {
        self.0 == 0
    }

    fn matches(self, instance: &Value) -> bool {
        if self.0 == 0 {
            return true;
        }
        match instance {
            Value::Null => (self.0 & Self::NULL) != 0,
            Value::Bool(_) => (self.0 & Self::BOOLEAN) != 0,
            Value::Number(number) => {
                (self.0 & Self::NUMBER) != 0
                    || ((self.0 & Self::INTEGER) != 0 && number_is_integer(number))
            }
            Value::String(_) => (self.0 & Self::STRING) != 0,
            Value::Array(_) => (self.0 & Self::ARRAY) != 0,
            Value::Object(_) => (self.0 & Self::OBJECT) != 0,
        }
    }
}

fn number_is_integer(number: &serde_json::Number) -> bool {
    if number.is_i64() || number.is_u64() {
        true
    } else if let Some(float) = number.as_f64() {
        float.fract() == 0.0
    } else {
        false
    }
}

enum AdditionalItemsConstraint {
    None,
    False,
    Schema(NodeId),
}

enum ItemsConstraint {
    Single(NodeId),
    Tuple {
        prefix: Vec<NodeId>,
        additional: AdditionalItemsConstraint,
    },
}

enum AdditionalPropertiesConstraint {
    None,
    /// Literal `additionalProperties: false` alongside a `properties` keyword.
    FalseWithProperties,
    /// Literal `additionalProperties: false` with no `properties` keyword.
    FalseWithoutProperties,
    /// Subschema (including `$ref` targets).
    Schema(NodeId),
}

impl AdditionalPropertiesConstraint {
    fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }
}

enum PropertyNamesConstraint {
    None,
    False,
    Schema(NodeId),
}

impl PropertyNamesConstraint {
    fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }
}

struct ObjectNode {
    memoize: bool,
    types: TypeMask,
    required: Vec<String>,
    min_length: Option<usize>,
    max_length: Option<usize>,
    min_items: Option<usize>,
    max_items: Option<usize>,
    min_properties: Option<usize>,
    max_properties: Option<usize>,
    leaf_validator: Option<usize>,
    properties: AHashMap<String, NodeId>,
    pattern_properties: Vec<PatternProperty>,
    additional_properties: AdditionalPropertiesConstraint,
    property_names: PropertyNamesConstraint,
    items: Option<ItemsConstraint>,
    contains: Option<NodeId>,
    not: Option<NodeId>,
    all_of: Vec<NodeId>,
    any_of: Vec<NodeId>,
    one_of: Vec<NodeId>,
    conditional: Option<ConditionalNodes>,
}

/// One `patternProperties` entry.
struct PatternProperty {
    pattern: String,
    /// The leaf validator that matches `pattern` against a property name.
    name: usize,
    value: NodeId,
}

struct ConditionalNodes {
    condition: NodeId,
    then_branch: Option<NodeId>,
    else_branch: Option<NodeId>,
}

enum DagNode {
    True,
    False,
    Alias { target: NodeId, path_index: u32 },
    Object(Box<ObjectNode>),
}

/// Compiled Draft-07 schema supporting fast DAG-memoized `is_valid` and
/// `collect_violations`.
pub struct Draft07DagValidator {
    root: NodeId,
    nodes: Vec<DagNode>,
    ref_paths: Vec<Box<str>>,
    leaves: Vec<Validator>,
    leaf_dedup: AHashMap<String, usize>,
    refs: AHashMap<String, NodeId>,
    restrict_refs_to_definitions: bool,
}

/// Result of evaluating one [`Draft07DagValidator`] root against an instance,
/// retaining the per-call evaluation memo so callers can collect violations
/// without re-evaluating the DAG.
pub(crate) struct DagEvaluation {
    valid: bool,
    memo: AHashMap<(NodeId, usize), bool>,
}

impl DagEvaluation {
    /// Whether the evaluated instance satisfied the schema.
    #[must_use]
    pub(crate) fn is_valid(&self) -> bool {
        self.valid
    }
}

impl Draft07DagValidator {
    /// Attempts to compile `schema` into a DAG-memoized Draft-07 validator.
    ///
    /// Returns `None` when `schema` uses any dialect, `$id` scope, unguarded
    /// `$ref` cycle, nested `$schema`/`d`, or keyword outside the conservative
    /// Draft-07 subset documented at the module level.
    #[must_use]
    pub fn try_compile(schema: &Value, force_draft7: bool) -> Option<Self> {
        if !is_supported_root_dialect(schema, force_draft7) {
            return None;
        }
        let mut compiler = Self {
            root: NodeId(0),
            nodes: Vec::new(),
            ref_paths: Vec::new(),
            leaves: Vec::new(),
            leaf_dedup: AHashMap::new(),
            refs: AHashMap::new(),
            restrict_refs_to_definitions: false,
        };
        let root = compiler.compile_node(schema, schema, true)?;
        if compiler.has_unguarded_cycle() {
            return None;
        }
        compiler.root = root;
        // Compile-time deduplication maps are never consulted after compilation.
        compiler.refs = AHashMap::new();
        compiler.leaf_dedup = AHashMap::new();
        compiler.nodes.shrink_to_fit();
        compiler.ref_paths.shrink_to_fit();
        compiler.leaves.shrink_to_fit();
        Some(compiler)
    }

    /// Creates an empty Draft-07 guard arena bound to `root`'s `$defs`/`definitions`.
    ///
    /// Used by guard discovery to compile only the definitions reachable from
    /// root `if`/`then` arms without cloning or compiling the full root schema.
    pub(crate) fn new_for_root_guards(root: &Value, force_draft7: bool) -> Option<Self> {
        if !is_supported_root_dialect(root, force_draft7) {
            return None;
        }
        if let Some(object) = root.as_object()
            && (object.contains_key("$id") || object.contains_key("id"))
        {
            return None;
        }
        Some(Self {
            root: NodeId(0),
            nodes: Vec::new(),
            ref_paths: Vec::new(),
            leaves: Vec::new(),
            leaf_dedup: AHashMap::new(),
            refs: AHashMap::new(),
            restrict_refs_to_definitions: true,
        })
    }

    /// Compiles an additional root-level `condition` subschema against the
    /// shared `$ref` table of `root`.
    pub(crate) fn compile_condition(&mut self, root: &Value, condition: &Value) -> Option<NodeId> {
        let node = self.compile_node(root, condition, false)?;
        if self.has_unguarded_cycle_from(node) {
            return None;
        }
        Some(node)
    }

    /// Evaluates whether `instance` satisfies the compiled root schema.
    #[must_use]
    pub fn is_valid(&self, instance: &Value) -> bool {
        self.is_valid_node(self.root, instance)
    }

    /// Evaluates the compiled root schema and retains the memo table so a
    /// subsequent [`Self::collect_violations_from`] avoids re-evaluating.
    #[must_use]
    pub(crate) fn evaluate(&self, instance: &Value) -> DagEvaluation {
        let mut memo = AHashMap::with_capacity(64);
        let valid = self.eval(self.root, instance, true, &mut memo);
        DagEvaluation { valid, memo }
    }

    /// Collects the canonical [`ValuesViolationKey`] set for `instance`,
    /// matching upstream `jsonschema::Validator::iter_errors` modulo duplicate
    /// emissions along shared `$ref` paths, in polynomial DAG time.
    #[must_use]
    pub fn collect_violations(&self, instance: &Value) -> Vec<ValuesViolationKey> {
        let mut evaluation = self.evaluate(instance);
        self.collect_violations_from(instance, &mut evaluation)
    }

    /// Collects canonical [`ValuesViolationKey`]s reusing an existing
    /// [`DagEvaluation`] for `instance`.
    #[must_use]
    pub(crate) fn collect_violations_from(
        &self,
        instance: &Value,
        evaluation: &mut DagEvaluation,
    ) -> Vec<ValuesViolationKey> {
        if evaluation.valid {
            return Vec::new();
        }
        let mut error_seen = AHashSet::with_capacity(32);
        let mut out = Vec::new();
        let mut instance_path = String::new();
        let mut schema_path = String::new();
        let mut collector = ViolationCollector {
            instance_path: &mut instance_path,
            schema_path: &mut schema_path,
            memoable: true,
            eval_memo: &mut evaluation.memo,
            error_seen: &mut error_seen,
            out: &mut out,
        };
        self.collect_node_violations(self.root, instance, &mut collector);
        out
    }

    /// Evaluates whether `instance` satisfies compiled node `node`.
    #[must_use]
    pub(crate) fn is_valid_node(&self, node: NodeId, instance: &Value) -> bool {
        let mut memo = AHashMap::with_capacity(64);
        self.eval(node, instance, true, &mut memo)
    }

    fn push_node(&mut self, node: DagNode) -> Option<NodeId> {
        let id = u32::try_from(self.nodes.len()).ok()?;
        self.nodes.push(node);
        Some(NodeId(id))
    }

    fn compile_node(&mut self, root: &Value, schema: &Value, is_root: bool) -> Option<NodeId> {
        match schema {
            Value::Bool(true) => self.push_node(DagNode::True),
            Value::Bool(false) => self.push_node(DagNode::False),
            Value::Object(object) => self.compile_object(root, object, is_root),
            _ => None,
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Draft-07 keyword dispatch reads clearest in one exhaustive match over schema object keys"
    )]
    fn compile_object(
        &mut self,
        root: &Value,
        object: &Map<String, Value>,
        is_root: bool,
    ) -> Option<NodeId> {
        if object.is_empty() {
            return self.push_node(DagNode::True);
        }
        if let Some(reference_value) = object.get("$ref") {
            // Fall back if validation keywords, malformed annotations, or non-root `$schema`/`d` sit beside `$ref`.
            if !object
                .iter()
                .all(|(key, value)| is_valid_ref_sibling(key.as_str(), value, is_root))
            {
                return None;
            }
            let reference = reference_value.as_str()?;
            return self.compile_ref(root, reference);
        }

        let mut types = TypeMask::default();
        let mut required = Vec::new();
        let mut min_length = None;
        let mut max_length = None;
        let mut min_items = None;
        let mut max_items = None;
        let mut min_properties = None;
        let mut max_properties = None;
        let mut leaf_map = Map::new();
        let mut properties = AHashMap::new();
        let mut pattern_properties = Vec::new();
        let mut additional_properties_schema: Option<&Value> = None;
        let mut property_names_schema: Option<&Value> = None;
        let mut items_schema: Option<&Value> = None;
        let mut additional_items_schema: Option<&Value> = None;
        let mut contains = None;
        let mut not = None;
        let mut all_of = Vec::new();
        let mut any_of = Vec::new();
        let mut one_of = Vec::new();
        let mut if_schema: Option<&Value> = None;
        let mut then_schema: Option<&Value> = None;
        let mut else_schema: Option<&Value> = None;
        let has_properties_keyword = object.contains_key("properties");

        for (key, value) in object {
            match key.as_str() {
                "$id"
                | "id"
                | "$anchor"
                | "$vocabulary"
                | "dependencies"
                | "uniqueItems"
                | "contentEncoding"
                | "contentMediaType"
                | "contentSchema"
                | "dependentRequired"
                | "dependentSchemas"
                | "prefixItems"
                | "unevaluatedItems"
                | "unevaluatedProperties"
                | "minContains"
                | "maxContains"
                | "propertyDependencies"
                | "$dynamicRef"
                | "$dynamicAnchor"
                | "$recursiveRef"
                | "$recursiveAnchor" => return None,
                // Root-only dialect declaration.
                "$schema" => {
                    if !is_root || !value.is_string() {
                        return None;
                    }
                }
                // Draft-07 annotations, definition containers, and OpenAPI `nullable` (ignored in Draft-07).
                "$comment" | "title" | "description" => {
                    if !value.is_string() {
                        return None;
                    }
                }
                "readOnly" | "writeOnly" | "nullable" => {
                    if !value.is_boolean() {
                        return None;
                    }
                }
                "examples" => {
                    if !value.is_array() {
                        return None;
                    }
                }
                "definitions" | "$defs" => {
                    if !value.is_object() {
                        return None;
                    }
                }
                "default" => {}
                "type" => types = TypeMask::from_schema(value)?,
                "required" => {
                    let entries = value.as_array()?;
                    let mut seen = AHashSet::with_capacity(entries.len());
                    required.reserve(entries.len());
                    for entry in entries {
                        let name = entry.as_str()?;
                        if !seen.insert(name) {
                            return None;
                        }
                        required.push(name.to_owned());
                    }
                }
                "minLength" => min_length = Some(non_negative_usize(value)?),
                "maxLength" => max_length = Some(non_negative_usize(value)?),
                "minItems" => min_items = Some(non_negative_usize(value)?),
                "maxItems" => max_items = Some(non_negative_usize(value)?),
                "minProperties" => min_properties = Some(non_negative_usize(value)?),
                "maxProperties" => max_properties = Some(non_negative_usize(value)?),
                "pattern" | "format" | "const" | "enum" | "minimum" | "maximum"
                | "exclusiveMinimum" | "exclusiveMaximum" | "multipleOf" => {
                    leaf_map.insert(key.clone(), value.clone());
                }
                "properties" => {
                    let entries = value.as_object()?;
                    properties.reserve(entries.len());
                    for (prop_name, prop_schema) in entries {
                        let child = self.compile_node(root, prop_schema, false)?;
                        properties.insert(prop_name.clone(), child);
                    }
                }
                "patternProperties" => {
                    for (pattern, schema) in value.as_object()? {
                        let mut leaf = Map::new();
                        leaf.insert("pattern".to_owned(), Value::String(pattern.clone()));
                        pattern_properties.push(PatternProperty {
                            pattern: pattern.clone(),
                            name: self.compile_leaf(leaf)?,
                            value: self.compile_node(root, schema, false)?,
                        });
                    }
                }
                "additionalProperties" => additional_properties_schema = Some(value),
                "propertyNames" => property_names_schema = Some(value),
                "items" => items_schema = Some(value),
                "additionalItems" => additional_items_schema = Some(value),
                "contains" => contains = Some(self.compile_node(root, value, false)?),
                "not" => not = Some(self.compile_node(root, value, false)?),
                "allOf" => all_of = self.compile_schema_array(root, value)?,
                "anyOf" => any_of = self.compile_schema_array(root, value)?,
                "oneOf" => one_of = self.compile_schema_array(root, value)?,
                "if" => if_schema = Some(value),
                "then" => then_schema = Some(value),
                "else" => else_schema = Some(value),
                _ => {
                    // Only explicitly recognized Kubernetes and helm-schema metadata extensions are ignored;
                    // any other unknown keyword falls back to `jsonschema`.
                    if !key.starts_with("x-kubernetes-") && !key.starts_with("x-helm-schema-") {
                        return None;
                    }
                }
            }
        }

        if additional_items_schema.is_some() && !matches!(items_schema, Some(Value::Array(_))) {
            return None;
        }
        if if_schema.is_none() && (then_schema.is_some() || else_schema.is_some()) {
            return None;
        }

        let additional_properties = match additional_properties_schema {
            None | Some(Value::Bool(true)) => AdditionalPropertiesConstraint::None,
            Some(Value::Bool(false)) => {
                if has_properties_keyword {
                    AdditionalPropertiesConstraint::FalseWithProperties
                } else {
                    AdditionalPropertiesConstraint::FalseWithoutProperties
                }
            }
            Some(schema_val) => {
                AdditionalPropertiesConstraint::Schema(self.compile_node(root, schema_val, false)?)
            }
        };

        // `additionalProperties` excludes the names a pattern matches; that interplay is not compiled.
        if !pattern_properties.is_empty() && !additional_properties.is_none() {
            return None;
        }

        let property_names = match property_names_schema {
            None | Some(Value::Bool(true)) => PropertyNamesConstraint::None,
            Some(Value::Bool(false)) => PropertyNamesConstraint::False,
            Some(schema_val) => {
                PropertyNamesConstraint::Schema(self.compile_node(root, schema_val, false)?)
            }
        };

        let items = match items_schema {
            None => None,
            Some(Value::Array(tuple_items)) => {
                let mut prefix = Vec::with_capacity(tuple_items.len());
                for item_schema in tuple_items {
                    prefix.push(self.compile_node(root, item_schema, false)?);
                }
                let additional = match additional_items_schema {
                    None | Some(Value::Bool(true)) => AdditionalItemsConstraint::None,
                    Some(Value::Bool(false)) => AdditionalItemsConstraint::False,
                    Some(additional_schema) => AdditionalItemsConstraint::Schema(
                        self.compile_node(root, additional_schema, false)?,
                    ),
                };
                Some(ItemsConstraint::Tuple { prefix, additional })
            }
            Some(single_schema) => Some(ItemsConstraint::Single(self.compile_node(
                root,
                single_schema,
                false,
            )?)),
        };

        let conditional = match if_schema {
            Some(condition) => {
                let if_node = self.compile_node(root, condition, false)?;
                let then_node = match then_schema {
                    Some(branch) => Some(self.compile_node(root, branch, false)?),
                    None => None,
                };
                let else_node = match else_schema {
                    Some(branch) => Some(self.compile_node(root, branch, false)?),
                    None => None,
                };
                Some(ConditionalNodes {
                    condition: if_node,
                    then_branch: then_node,
                    else_branch: else_node,
                })
            }
            None => None,
        };

        let leaf_validator = if leaf_map.is_empty() {
            None
        } else {
            Some(self.compile_leaf(leaf_map)?)
        };

        if types.is_empty()
            && required.is_empty()
            && min_length.is_none()
            && max_length.is_none()
            && min_items.is_none()
            && max_items.is_none()
            && min_properties.is_none()
            && max_properties.is_none()
            && leaf_validator.is_none()
            && properties.is_empty()
            && pattern_properties.is_empty()
            && additional_properties.is_none()
            && property_names.is_none()
            && items.is_none()
            && contains.is_none()
            && not.is_none()
            && all_of.is_empty()
            && any_of.is_empty()
            && one_of.is_empty()
            && conditional.is_none()
        {
            return self.push_node(DagNode::True);
        }

        self.push_node(DagNode::Object(Box::new(ObjectNode {
            memoize: false,
            types,
            required,
            min_length,
            max_length,
            min_items,
            max_items,
            min_properties,
            max_properties,
            leaf_validator,
            properties,
            pattern_properties,
            additional_properties,
            property_names,
            items,
            contains,
            not,
            all_of,
            any_of,
            one_of,
            conditional,
        })))
    }

    fn compile_ref(&mut self, root: &Value, reference: &str) -> Option<NodeId> {
        let pointer = local_reference_fragment(reference)?;
        if !pointer.is_empty() && !pointer.starts_with('/') {
            return None;
        }
        if self.restrict_refs_to_definitions
            && !pointer.starts_with("/definitions/")
            && !pointer.starts_with("/$defs/")
        {
            return None;
        }
        if let Some(&target) = self.refs.get(pointer.as_str()) {
            return Some(target);
        }
        let target_schema = resolve_local_pointer(root, pointer.as_str())?;
        // Pre-allocate a slot so structurally guarded recursive `$ref`s (e.g. `additionalProperties`
        // and `items` cycles like `helm-marker-free`) resolve to the same node; unguarded cycles
        // are rejected after compilation by `has_unguarded_cycle`.
        let slot = self.push_node(DagNode::True)?;
        let path_index = u32::try_from(self.ref_paths.len()).ok()?;
        self.ref_paths.push(pointer.clone().into_boxed_str());
        let target_is_root = pointer.is_empty();
        self.refs.insert(pointer, slot);
        let target = self.compile_node(root, target_schema, target_is_root)?;
        if target == slot {
            return None;
        }
        if let Some(DagNode::Object(object)) = self.nodes.get_mut(target.index()) {
            object.memoize = true;
        }
        if let Some(slot_node) = self.nodes.get_mut(slot.index()) {
            *slot_node = DagNode::Alias { target, path_index };
        }
        Some(slot)
    }

    fn has_unguarded_cycle(&self) -> bool {
        let mut color = vec![0_u8; self.nodes.len()];
        for index in 0..self.nodes.len() {
            if color.get(index) == Some(&0)
                && let Ok(id) = u32::try_from(index)
                && self.dfs_unguarded_cycle(NodeId(id), &mut color)
            {
                return true;
            }
        }
        false
    }

    fn has_unguarded_cycle_from(&self, start: NodeId) -> bool {
        let mut color = vec![0_u8; self.nodes.len()];
        self.dfs_unguarded_cycle(start, &mut color)
    }

    /// Detects any cycle reachable purely through same-instance edges (without stepping into
    /// a strictly smaller JSON child via `properties`, `additionalProperties`, `items`,
    /// `contains`, or `propertyNames`).
    fn dfs_unguarded_cycle(&self, start: NodeId, color: &mut [u8]) -> bool {
        let mut stack: Vec<(NodeId, bool)> = vec![(start, false)];
        while let Some((node_id, exiting)) = stack.pop() {
            let idx = node_id.index();
            if exiting {
                if let Some(slot) = color.get_mut(idx) {
                    *slot = 2;
                }
                continue;
            }
            match color.get(idx).copied() {
                Some(1) => return true,
                Some(2) | None => continue,
                Some(_) => {}
            }
            if let Some(slot) = color.get_mut(idx) {
                *slot = 1;
            }
            stack.push((node_id, true));
            let Some(node) = self.nodes.get(idx) else {
                continue;
            };
            match node {
                DagNode::True | DagNode::False => {}
                DagNode::Alias {
                    target,
                    path_index: _,
                } => stack.push((*target, false)),
                DagNode::Object(object) => {
                    if let Some(not_node) = object.not {
                        stack.push((not_node, false));
                    }
                    for &child in &object.all_of {
                        stack.push((child, false));
                    }
                    for &child in &object.any_of {
                        stack.push((child, false));
                    }
                    for &child in &object.one_of {
                        stack.push((child, false));
                    }
                    if let Some(conditional) = &object.conditional {
                        stack.push((conditional.condition, false));
                        if let Some(then_node) = conditional.then_branch {
                            stack.push((then_node, false));
                        }
                        if let Some(else_node) = conditional.else_branch {
                            stack.push((else_node, false));
                        }
                    }
                }
            }
        }
        false
    }

    fn compile_schema_array(&mut self, root: &Value, value: &Value) -> Option<Vec<NodeId>> {
        let items = value.as_array()?;
        if items.is_empty() {
            return None;
        }
        let mut compiled = Vec::with_capacity(items.len());
        for item in items {
            compiled.push(self.compile_node(root, item, false)?);
        }
        Some(compiled)
    }

    fn compile_leaf(&mut self, leaf_map: Map<String, Value>) -> Option<usize> {
        let leaf_value = Value::Object(leaf_map);
        let key = serde_json::to_string(&leaf_value).ok()?;
        if let Some(&index) = self.leaf_dedup.get(&key) {
            return Some(index);
        }
        let validator = jsonschema::options()
            .with_draft(Draft::Draft7)
            .build(&leaf_value)
            .ok()?;
        let index = self.leaves.len();
        self.leaves.push(validator);
        self.leaf_dedup.insert(key, index);
        Some(index)
    }

    fn eval(
        &self,
        node_id: NodeId,
        instance: &Value,
        memoable: bool,
        memo: &mut AHashMap<(NodeId, usize), bool>,
    ) -> bool {
        let Some(node) = self.nodes.get(node_id.index()) else {
            return false;
        };
        match node {
            DagNode::True => true,
            DagNode::False => false,
            DagNode::Alias {
                target,
                path_index: _,
            } => self.eval(*target, instance, memoable, memo),
            DagNode::Object(object) => {
                if memoable && object.memoize {
                    let key = (node_id, std::ptr::from_ref(instance).addr());
                    if let Some(&cached) = memo.get(&key) {
                        return cached;
                    }
                    let valid = self.eval_object(object, instance, true, memo);
                    memo.insert(key, valid);
                    valid
                } else {
                    self.eval_object(object, instance, memoable, memo)
                }
            }
        }
    }

    fn eval_object(
        &self,
        object: &ObjectNode,
        instance: &Value,
        memoable: bool,
        memo: &mut AHashMap<(NodeId, usize), bool>,
    ) -> bool {
        if !object.types.matches(instance) {
            return false;
        }
        if let Some(leaf_index) = object.leaf_validator
            && !self
                .leaves
                .get(leaf_index)
                .is_some_and(|validator| validator.is_valid(instance))
        {
            return false;
        }

        match instance {
            Value::String(text) => {
                if object.min_length.is_some() || object.max_length.is_some() {
                    let length = text.chars().count();
                    if object.min_length.is_some_and(|min| length < min)
                        || object.max_length.is_some_and(|max| length > max)
                    {
                        return false;
                    }
                }
            }
            Value::Array(items) => {
                if !self.eval_array(object, items, memoable, memo) {
                    return false;
                }
            }
            Value::Object(map) => {
                if !self.eval_map(object, map, memoable, memo) {
                    return false;
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }

        self.eval_combinators(object, instance, memoable, memo)
    }

    fn eval_array(
        &self,
        object: &ObjectNode,
        items: &[Value],
        memoable: bool,
        memo: &mut AHashMap<(NodeId, usize), bool>,
    ) -> bool {
        if object.min_items.is_some_and(|min| items.len() < min)
            || object.max_items.is_some_and(|max| items.len() > max)
        {
            return false;
        }
        if let Some(contains_node) = object.contains
            && !items
                .iter()
                .any(|item| self.eval(contains_node, item, memoable, memo))
        {
            return false;
        }
        if let Some(constraint) = &object.items {
            match constraint {
                ItemsConstraint::Single(item_node) => {
                    for item in items {
                        if !self.eval(*item_node, item, memoable, memo) {
                            return false;
                        }
                    }
                }
                ItemsConstraint::Tuple { prefix, additional } => {
                    for (index, item) in items.iter().enumerate() {
                        if let Some(&schema_node) = prefix.get(index) {
                            if !self.eval(schema_node, item, memoable, memo) {
                                return false;
                            }
                        } else {
                            match additional {
                                AdditionalItemsConstraint::None => {}
                                AdditionalItemsConstraint::False => return false,
                                AdditionalItemsConstraint::Schema(additional_node) => {
                                    if !self.eval(*additional_node, item, memoable, memo) {
                                        return false;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        true
    }

    fn eval_map(
        &self,
        object: &ObjectNode,
        map: &Map<String, Value>,
        memoable: bool,
        memo: &mut AHashMap<(NodeId, usize), bool>,
    ) -> bool {
        if object.min_properties.is_some_and(|min| map.len() < min)
            || object.max_properties.is_some_and(|max| map.len() > max)
        {
            return false;
        }
        for key in &object.required {
            if !map.contains_key(key) {
                return false;
            }
        }
        if object.additional_properties.is_none() && object.properties.len() < map.len() {
            for (prop_name, &prop_node) in &object.properties {
                if let Some(prop_value) = map.get(prop_name)
                    && !self.eval(prop_node, prop_value, memoable, memo)
                {
                    return false;
                }
            }
        } else if !object.properties.is_empty() || !object.additional_properties.is_none() {
            for (prop_name, prop_value) in map {
                if let Some(&prop_node) = object.properties.get(prop_name) {
                    if !self.eval(prop_node, prop_value, memoable, memo) {
                        return false;
                    }
                } else {
                    match object.additional_properties {
                        AdditionalPropertiesConstraint::None => {}
                        AdditionalPropertiesConstraint::FalseWithProperties
                        | AdditionalPropertiesConstraint::FalseWithoutProperties => {
                            return false;
                        }
                        AdditionalPropertiesConstraint::Schema(additional_node) => {
                            if !self.eval(additional_node, prop_value, memoable, memo) {
                                return false;
                            }
                        }
                    }
                }
            }
        }
        for (prop_node, _, prop_value) in self.pattern_matches(object, map) {
            if !self.eval(prop_node, prop_value, memoable, memo) {
                return false;
            }
        }
        match object.property_names {
            PropertyNamesConstraint::None => {}
            PropertyNamesConstraint::False => {
                if !map.is_empty() {
                    return false;
                }
            }
            PropertyNamesConstraint::Schema(names_node) => {
                // Stack-local key values reuse addresses across iterations, so disable pointer memoization.
                for prop_name in map.keys() {
                    let key_value = Value::String(prop_name.clone());
                    if !self.eval(names_node, &key_value, false, memo) {
                        return false;
                    }
                }
            }
        }
        true
    }

    /// The `patternProperties` entries that apply to `map`, with the property each one matched.
    fn pattern_matches<'a>(
        &'a self,
        object: &'a ObjectNode,
        map: &'a Map<String, Value>,
    ) -> impl Iterator<Item = (NodeId, (&'a str, &'a str), &'a Value)> {
        object.pattern_properties.iter().flat_map(move |entry| {
            let PatternProperty {
                pattern,
                name,
                value,
            } = entry;
            map.iter()
                .filter(move |(prop_name, _)| {
                    self.leaves
                        .get(*name)
                        .is_some_and(|leaf| leaf.is_valid(&Value::String((*prop_name).clone())))
                })
                .map(move |(prop_name, prop_value)| {
                    (*value, (pattern.as_str(), prop_name.as_str()), prop_value)
                })
        })
    }

    fn eval_combinators(
        &self,
        object: &ObjectNode,
        instance: &Value,
        memoable: bool,
        memo: &mut AHashMap<(NodeId, usize), bool>,
    ) -> bool {
        if let Some(not_node) = object.not
            && self.eval(not_node, instance, memoable, memo)
        {
            return false;
        }
        for &child in &object.all_of {
            if !self.eval(child, instance, memoable, memo) {
                return false;
            }
        }
        if !object.any_of.is_empty()
            && !object
                .any_of
                .iter()
                .any(|&child| self.eval(child, instance, memoable, memo))
        {
            return false;
        }
        if !object.one_of.is_empty() {
            let mut matches = 0_usize;
            for &child in &object.one_of {
                if self.eval(child, instance, memoable, memo) {
                    matches += 1;
                    if matches > 1 {
                        return false;
                    }
                }
            }
            if matches != 1 {
                return false;
            }
        }
        if let Some(conditional) = &object.conditional {
            if self.eval(conditional.condition, instance, memoable, memo) {
                if let Some(then_node) = conditional.then_branch
                    && !self.eval(then_node, instance, memoable, memo)
                {
                    return false;
                }
            } else if let Some(else_node) = conditional.else_branch
                && !self.eval(else_node, instance, memoable, memo)
            {
                return false;
            }
        }
        true
    }

    fn collect_node_violations(
        &self,
        node_id: NodeId,
        instance: &Value,
        collector: &mut ViolationCollector<'_>,
    ) {
        let Some(node) = self.nodes.get(node_id.index()) else {
            return;
        };
        match node {
            DagNode::True => {}
            DagNode::False => {
                if collector.memoable
                    && !collector
                        .error_seen
                        .insert((node_id, std::ptr::from_ref(instance).addr()))
                {
                    return;
                }
                collector.out.push(ValuesViolationKey {
                    instance_path: collector.instance_path.clone(),
                    schema_path: collector.schema_path.clone(),
                    keyword: "falseSchema".to_owned(),
                    detail: instance_detail(instance),
                });
            }
            DagNode::Alias { target, path_index } => {
                let target_path = self
                    .ref_paths
                    .get(*path_index as usize)
                    .map_or("", Box::as_ref);
                let saved = std::mem::replace(collector.schema_path, target_path.to_owned());
                self.collect_node_violations(*target, instance, collector);
                *collector.schema_path = saved;
            }
            DagNode::Object(object) => {
                if collector.memoable
                    && object.memoize
                    && !collector
                        .error_seen
                        .insert((node_id, std::ptr::from_ref(instance).addr()))
                {
                    return;
                }
                self.collect_object_violations(object, instance, collector);
            }
        }
    }

    fn collect_object_violations(
        &self,
        object: &ObjectNode,
        instance: &Value,
        collector: &mut ViolationCollector<'_>,
    ) {
        if !object.types.matches(instance) {
            collector.push("type", instance_detail(instance));
        }
        if let Some(leaf_index) = object.leaf_validator
            && let Some(leaf) = self.leaves.get(leaf_index)
            && !leaf.is_valid(instance)
        {
            for error in leaf.iter_errors(instance) {
                let mut key = ValuesViolationKey::new(&error);
                key.instance_path = collector.instance_path.clone();
                key.schema_path = format!("{}{}", collector.schema_path, key.schema_path);
                collector.out.push(key);
            }
        }
        match instance {
            Value::String(text) => {
                if object.min_length.is_some() || object.max_length.is_some() {
                    let length = text.chars().count();
                    if object.min_length.is_some_and(|min| length < min) {
                        collector.push("minLength", instance_detail(instance));
                    }
                    if object.max_length.is_some_and(|max| length > max) {
                        collector.push("maxLength", instance_detail(instance));
                    }
                }
            }
            Value::Array(items) => {
                self.collect_array_violations(object, items, collector);
            }
            Value::Object(map) => {
                self.collect_map_violations(object, map, collector);
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
        self.collect_combinator_violations(object, instance, collector);
    }

    fn collect_array_violations(
        &self,
        object: &ObjectNode,
        items: &[Value],
        collector: &mut ViolationCollector<'_>,
    ) {
        if object.min_items.is_some_and(|min| items.len() < min) {
            collector.push("minItems", "array".to_owned());
        }
        if object.max_items.is_some_and(|max| items.len() > max) {
            collector.push("maxItems", "array".to_owned());
        }
        if let Some(contains_node) = object.contains
            && !items
                .iter()
                .any(|item| self.eval(contains_node, item, collector.memoable, collector.eval_memo))
        {
            collector.push("contains", "array".to_owned());
        }
        let Some(constraint) = &object.items else {
            return;
        };
        match constraint {
            ItemsConstraint::Single(item_node) => {
                let saved_schema = collector.schema_path.len();
                push_pointer_segment(collector.schema_path, "items");
                for (index, item) in items.iter().enumerate() {
                    if !self.eval(*item_node, item, collector.memoable, collector.eval_memo) {
                        let saved_inst = collector.instance_path.len();
                        push_pointer_index(collector.instance_path, index);
                        self.collect_node_violations(*item_node, item, collector);
                        collector.instance_path.truncate(saved_inst);
                    }
                }
                collector.schema_path.truncate(saved_schema);
            }
            ItemsConstraint::Tuple { prefix, additional } => {
                let mut emitted_additional_false = false;
                for (index, item) in items.iter().enumerate() {
                    if let Some(&schema_node) = prefix.get(index) {
                        if !self.eval(schema_node, item, collector.memoable, collector.eval_memo) {
                            let saved_inst = collector.instance_path.len();
                            let saved_schema = collector.schema_path.len();
                            push_pointer_index(collector.instance_path, index);
                            push_pointer_segment(collector.schema_path, "items");
                            push_pointer_index(collector.schema_path, index);
                            self.collect_node_violations(schema_node, item, collector);
                            collector.schema_path.truncate(saved_schema);
                            collector.instance_path.truncate(saved_inst);
                        }
                    } else {
                        match additional {
                            AdditionalItemsConstraint::None => {}
                            AdditionalItemsConstraint::False => {
                                if !emitted_additional_false {
                                    emitted_additional_false = true;
                                    collector.push("additionalItems", "array".to_owned());
                                }
                            }
                            AdditionalItemsConstraint::Schema(additional_node) => {
                                if !self.eval(
                                    *additional_node,
                                    item,
                                    collector.memoable,
                                    collector.eval_memo,
                                ) {
                                    let saved_inst = collector.instance_path.len();
                                    let saved_schema = collector.schema_path.len();
                                    push_pointer_index(collector.instance_path, index);
                                    push_pointer_segment(collector.schema_path, "additionalItems");
                                    self.collect_node_violations(*additional_node, item, collector);
                                    collector.schema_path.truncate(saved_schema);
                                    collector.instance_path.truncate(saved_inst);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    fn collect_map_violations(
        &self,
        object: &ObjectNode,
        map: &Map<String, Value>,
        collector: &mut ViolationCollector<'_>,
    ) {
        if object.min_properties.is_some_and(|min| map.len() < min) {
            collector.push("minProperties", "object".to_owned());
        }
        if object.max_properties.is_some_and(|max| map.len() > max) {
            collector.push("maxProperties", "object".to_owned());
        }
        for key in &object.required {
            if !map.contains_key(key) {
                collector.push("required", Value::String(key.clone()).to_string());
            }
        }
        let mut unexpected = Vec::new();
        let mut emitted_false_without_props = false;
        for (prop_name, prop_value) in map {
            if let Some(&prop_node) = object.properties.get(prop_name) {
                if !self.eval(
                    prop_node,
                    prop_value,
                    collector.memoable,
                    collector.eval_memo,
                ) {
                    let saved_inst = collector.instance_path.len();
                    let saved_schema = collector.schema_path.len();
                    push_pointer_segment(collector.instance_path, prop_name);
                    push_pointer_segment(collector.schema_path, "properties");
                    push_pointer_segment(collector.schema_path, prop_name);
                    self.collect_node_violations(prop_node, prop_value, collector);
                    collector.schema_path.truncate(saved_schema);
                    collector.instance_path.truncate(saved_inst);
                }
            } else {
                match object.additional_properties {
                    AdditionalPropertiesConstraint::None => {}
                    AdditionalPropertiesConstraint::FalseWithProperties => {
                        unexpected.push(prop_name.as_str());
                    }
                    AdditionalPropertiesConstraint::FalseWithoutProperties => {
                        if !emitted_false_without_props {
                            emitted_false_without_props = true;
                            collector.out.push(ValuesViolationKey {
                                instance_path: collector.instance_path.clone(),
                                schema_path: join_pointer(
                                    collector.schema_path,
                                    "additionalProperties",
                                ),
                                keyword: "falseSchema".to_owned(),
                                detail: instance_detail(prop_value),
                            });
                        }
                    }
                    AdditionalPropertiesConstraint::Schema(additional_node) => {
                        if !self.eval(
                            additional_node,
                            prop_value,
                            collector.memoable,
                            collector.eval_memo,
                        ) {
                            let saved_inst = collector.instance_path.len();
                            let saved_schema = collector.schema_path.len();
                            push_pointer_segment(collector.instance_path, prop_name);
                            push_pointer_segment(collector.schema_path, "additionalProperties");
                            self.collect_node_violations(additional_node, prop_value, collector);
                            collector.schema_path.truncate(saved_schema);
                            collector.instance_path.truncate(saved_inst);
                        }
                    }
                }
            }
        }
        if !unexpected.is_empty() {
            collector.push("additionalProperties", unexpected.join(", "));
        }
        for (prop_node, (pattern, prop_name), prop_value) in self.pattern_matches(object, map) {
            if !self.eval(
                prop_node,
                prop_value,
                collector.memoable,
                collector.eval_memo,
            ) {
                let saved_inst = collector.instance_path.len();
                let saved_schema = collector.schema_path.len();
                push_pointer_segment(collector.instance_path, prop_name);
                push_pointer_segment(collector.schema_path, "patternProperties");
                push_pointer_segment(collector.schema_path, pattern);
                self.collect_node_violations(prop_node, prop_value, collector);
                collector.schema_path.truncate(saved_schema);
                collector.instance_path.truncate(saved_inst);
            }
        }
        self.collect_property_names_violations(object, map, collector);
    }

    fn collect_property_names_violations(
        &self,
        object: &ObjectNode,
        map: &Map<String, Value>,
        collector: &mut ViolationCollector<'_>,
    ) {
        match object.property_names {
            PropertyNamesConstraint::None => {}
            PropertyNamesConstraint::False => {
                if !map.is_empty() {
                    collector.out.push(ValuesViolationKey {
                        instance_path: collector.instance_path.clone(),
                        schema_path: join_pointer(collector.schema_path, "propertyNames"),
                        keyword: "falseSchema".to_owned(),
                        detail: "object".to_owned(),
                    });
                }
            }
            PropertyNamesConstraint::Schema(names_node) => {
                for prop_name in map.keys() {
                    let key_value = Value::String(prop_name.clone());
                    if !self.eval(names_node, &key_value, false, collector.eval_memo) {
                        let mut key_violations = Vec::new();
                        let mut key_path = collector.instance_path.clone();
                        let mut key_schema_path =
                            join_pointer(collector.schema_path, "propertyNames");
                        let mut key_collector = ViolationCollector {
                            instance_path: &mut key_path,
                            schema_path: &mut key_schema_path,
                            memoable: false,
                            eval_memo: collector.eval_memo,
                            error_seen: collector.error_seen,
                            out: &mut key_violations,
                        };
                        self.collect_node_violations(names_node, &key_value, &mut key_collector);
                        for inner in key_violations {
                            collector.out.push(ValuesViolationKey {
                                instance_path: collector.instance_path.clone(),
                                schema_path: inner.schema_path,
                                keyword: "propertyNames".to_owned(),
                                detail: "object".to_owned(),
                            });
                        }
                    }
                }
            }
        }
    }

    fn collect_combinator_violations(
        &self,
        object: &ObjectNode,
        instance: &Value,
        collector: &mut ViolationCollector<'_>,
    ) {
        if let Some(not_node) = object.not
            && self.eval(not_node, instance, collector.memoable, collector.eval_memo)
        {
            collector.push("not", instance_detail(instance));
        }
        if !object.all_of.is_empty() {
            let saved_all = collector.schema_path.len();
            push_pointer_segment(collector.schema_path, "allOf");
            let base_len = collector.schema_path.len();
            for (index, &child) in object.all_of.iter().enumerate() {
                if !self.eval(child, instance, collector.memoable, collector.eval_memo) {
                    push_pointer_index(collector.schema_path, index);
                    self.collect_node_violations(child, instance, collector);
                    collector.schema_path.truncate(base_len);
                }
            }
            collector.schema_path.truncate(saved_all);
        }
        if !object.any_of.is_empty()
            && !object
                .any_of
                .iter()
                .any(|&child| self.eval(child, instance, collector.memoable, collector.eval_memo))
        {
            collector.push("anyOf", instance_detail(instance));
        }
        if !object.one_of.is_empty() {
            let mut matches = 0_usize;
            for &child in &object.one_of {
                if self.eval(child, instance, collector.memoable, collector.eval_memo) {
                    matches += 1;
                    if matches > 1 {
                        break;
                    }
                }
            }
            if matches != 1 {
                collector.push("oneOf", instance_detail(instance));
            }
        }
        if let Some(conditional) = &object.conditional {
            let (branch_key, active_branch) = if self.eval(
                conditional.condition,
                instance,
                collector.memoable,
                collector.eval_memo,
            ) {
                ("then", conditional.then_branch)
            } else {
                ("else", conditional.else_branch)
            };
            if let Some(branch) = active_branch
                && !self.eval(branch, instance, collector.memoable, collector.eval_memo)
            {
                let saved_schema = collector.schema_path.len();
                push_pointer_segment(collector.schema_path, branch_key);
                self.collect_node_violations(branch, instance, collector);
                collector.schema_path.truncate(saved_schema);
            }
        }
    }
}

struct ViolationCollector<'a> {
    instance_path: &'a mut String,
    schema_path: &'a mut String,
    memoable: bool,
    eval_memo: &'a mut AHashMap<(NodeId, usize), bool>,
    error_seen: &'a mut AHashSet<(NodeId, usize)>,
    out: &'a mut Vec<ValuesViolationKey>,
}

impl ViolationCollector<'_> {
    fn push(&mut self, keyword: &str, detail: String) {
        self.out.push(ValuesViolationKey {
            instance_path: self.instance_path.clone(),
            schema_path: join_pointer(self.schema_path, keyword),
            keyword: keyword.to_owned(),
            detail,
        });
    }
}

fn instance_detail(instance: &Value) -> String {
    match instance {
        Value::Object(_) => "object".to_owned(),
        Value::Array(_) => "array".to_owned(),
        scalar => scalar.to_string(),
    }
}

fn push_pointer_segment(path: &mut String, segment: &str) {
    path.push('/');
    if !segment.contains('~') && !segment.contains('/') {
        path.push_str(segment);
        return;
    }
    for ch in segment.chars() {
        match ch {
            '~' => path.push_str("~0"),
            '/' => path.push_str("~1"),
            other => path.push(other),
        }
    }
}

fn push_pointer_index(path: &mut String, index: usize) {
    use std::fmt::Write as _;
    let _ = write!(path, "/{index}");
}

fn join_pointer(base: &str, segment: &str) -> String {
    let mut joined = String::with_capacity(base.len() + segment.len() + 1);
    joined.push_str(base);
    push_pointer_segment(&mut joined, segment);
    joined
}

fn is_valid_ref_sibling(key: &str, value: &Value, is_root: bool) -> bool {
    match key {
        "$schema" => is_root && value.is_string(),
        "$ref" | "$comment" | "title" | "description" => value.is_string(),
        "readOnly" | "writeOnly" => value.is_boolean(),
        "examples" => value.is_array(),
        "definitions" | "$defs" => value.is_object(),
        "default" => true,
        _ => false,
    }
}

fn has_scope_or_nested_dialect(object: &Map<String, Value>, is_root: bool) -> bool {
    object.contains_key("$id")
        || object.contains_key("id")
        || object.contains_key("$anchor")
        || object.contains_key("$dynamicAnchor")
        || object.contains_key("$recursiveAnchor")
        || (!is_root && object.contains_key("$schema"))
}

fn decode_pointer_segment(segment: &str) -> Option<Cow<'_, str>> {
    if !segment.contains('~') {
        return Some(Cow::Borrowed(segment));
    }
    let mut decoded = String::with_capacity(segment.len());
    let mut chars = segment.chars();
    while let Some(ch) = chars.next() {
        if ch == '~' {
            match chars.next()? {
                '0' => decoded.push('~'),
                '1' => decoded.push('/'),
                _ => return None,
            }
        } else {
            decoded.push(ch);
        }
    }
    Some(Cow::Owned(decoded))
}

fn resolve_local_pointer<'a>(root: &'a Value, pointer: &str) -> Option<&'a Value> {
    if pointer.is_empty() {
        return Some(root);
    }
    let rest = pointer.strip_prefix('/')?;
    let mut current = root;
    let mut in_subschema_map = false;
    for (depth, raw_segment) in rest.split('/').enumerate() {
        let segment = decode_pointer_segment(raw_segment)?;
        match current {
            Value::Object(object) => {
                if in_subschema_map {
                    in_subschema_map = false;
                } else {
                    if has_scope_or_nested_dialect(object, depth == 0) {
                        return None;
                    }
                    in_subschema_map =
                        matches!(segment.as_ref(), "properties" | "definitions" | "$defs");
                }
                current = object.get(segment.as_ref())?;
            }
            Value::Array(items) => {
                if segment.len() > 1 && segment.starts_with('0') {
                    return None;
                }
                let index: usize = segment.parse().ok()?;
                current = items.get(index)?;
                in_subschema_map = false;
            }
            _ => return None,
        }
    }
    Some(current)
}

fn is_supported_root_dialect(schema: &Value, force_draft7: bool) -> bool {
    match schema {
        Value::Bool(_) => true,
        Value::Object(object) => {
            if has_scope_or_nested_dialect(object, true) {
                return false;
            }
            match object.get("$schema") {
                Some(Value::String(dialect)) => {
                    matches!(dialect.as_str(), DRAFT07_HTTP | DRAFT07_HTTPS)
                }
                Some(_) => false,
                None => force_draft7,
            }
        }
        _ => false,
    }
}

fn non_negative_usize(value: &Value) -> Option<usize> {
    if let Some(n) = value.as_u64() {
        return usize::try_from(n).ok();
    }
    if let Some(f) = value.as_f64()
        && f.is_finite()
        && f >= 0.0
        && f.fract() == 0.0
        && f <= 9_007_199_254_740_991.0
    {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "checked finite, non-negative, zero-fraction float bounded by 2^53 - 1"
        )]
        return usize::try_from(f as u64).ok();
    }
    None
}

/// Validator backed by [`Draft07DagValidator`] for `is_valid` and a lazily
/// compiled `jsonschema::Validator` for `iter_errors`.
pub(crate) struct FastValidator {
    dag: Option<Draft07DagValidator>,
    schema: Arc<Value>,
    force_draft7: bool,
    full: OnceLock<Validator>,
    full_init: Mutex<()>,
}

impl FastValidator {
    /// Compiles `schema` using auto-detected dialect (`jsonschema::validator_for`).
    ///
    /// # Errors
    ///
    /// Returns an error when `schema` fails JSON Schema compilation.
    pub(crate) fn compile(schema: &Value, label: &str) -> eyre::Result<Self> {
        Self::compile_with_mode(schema, label, false)
    }

    /// Compiles `schema` pinned to Draft-07 (`jsonschema::options().with_draft(Draft::Draft7)`).
    ///
    /// # Errors
    ///
    /// Returns an error when `schema` fails JSON Schema compilation.
    pub(crate) fn compile_draft7(schema: &Value, label: &str) -> eyre::Result<Self> {
        Self::compile_with_mode(schema, label, true)
    }

    fn compile_with_mode(schema: &Value, label: &str, force_draft7: bool) -> eyre::Result<Self> {
        let dag = Draft07DagValidator::try_compile(schema, force_draft7);
        let full = OnceLock::new();
        if dag.is_none() {
            let compiled = build_jsonschema(schema, force_draft7)
                .map_err(|err| eyre::eyre!("compile {label}: {err}"))?;
            let _ = full.set(compiled);
        }
        Ok(Self {
            dag,
            schema: Arc::new(schema.clone()),
            force_draft7,
            full,
            full_init: Mutex::new(()),
        })
    }

    /// Returns whether `instance` satisfies the schema.
    #[must_use]
    pub(crate) fn is_valid(&self, instance: &Value) -> bool {
        if let Some(dag) = &self.dag {
            dag.is_valid(instance)
        } else if let Some(validator) = self.full.get() {
            validator.is_valid(instance)
        } else {
            false
        }
    }

    /// Collects canonical [`ValuesViolationKey`]s via [`Draft07DagValidator`]
    /// when the schema is DAG-eligible, returning `None` otherwise so callers
    /// fall back to [`Self::full_validator`].
    #[must_use]
    pub(crate) fn collect_violations(&self, instance: &Value) -> Option<Vec<ValuesViolationKey>> {
        self.dag
            .as_ref()
            .map(|dag| dag.collect_violations(instance))
    }

    /// Evaluates `instance` via [`Draft07DagValidator`] when eligible, keeping
    /// the memo table for zero-rework [`Self::collect_violations_from`].
    #[must_use]
    pub(crate) fn evaluate_dag(&self, instance: &Value) -> Option<DagEvaluation> {
        self.dag.as_ref().map(|dag| dag.evaluate(instance))
    }

    /// Collects canonical [`ValuesViolationKey`]s reusing a [`DagEvaluation`]
    /// produced by [`Self::evaluate_dag`] on the same `instance`.
    #[must_use]
    pub(crate) fn collect_violations_from(
        &self,
        instance: &Value,
        evaluation: &mut DagEvaluation,
    ) -> Vec<ValuesViolationKey> {
        self.dag.as_ref().map_or_else(Vec::new, |dag| {
            dag.collect_violations_from(instance, evaluation)
        })
    }

    /// Returns the underlying `jsonschema::Validator` for full error enumeration,
    /// compiling it lazily at most once on first demand.
    ///
    /// # Errors
    ///
    /// Returns an error if lazy compilation fails.
    pub(crate) fn full_validator(&self) -> eyre::Result<&Validator> {
        if let Some(validator) = self.full.get() {
            return Ok(validator);
        }
        let _guard = self
            .full_init
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(validator) = self.full.get() {
            return Ok(validator);
        }
        let compiled = build_jsonschema(&self.schema, self.force_draft7)
            .map_err(|err| eyre::eyre!("compile schema for errors: {err}"))?;
        Ok(self.full.get_or_init(|| compiled))
    }
}

fn build_jsonschema(
    schema: &Value,
    force_draft7: bool,
) -> Result<Validator, jsonschema::ValidationError<'static>> {
    if force_draft7 {
        jsonschema::options()
            .with_draft(Draft::Draft7)
            .build(schema)
    } else {
        jsonschema::validator_for(schema)
    }
}
