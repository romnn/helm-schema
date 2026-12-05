#![doc = "Shared JSON Schema child traversal utilities."]

use fluent_uri::pct_enc::encoder::Fragment;
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::collections::HashMap;
use std::convert::Infallible;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::OnceLock;

const DIGEST_OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
const DIGEST_PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;

/// Fast non-cryptographic hasher for pointer-address (`usize`) keys inside
/// transient per-document indices.
#[derive(Default)]
struct PtrHasher(u64);

impl Hasher for PtrHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = self.0.wrapping_mul(0x517c_c1b7_2722_0a95) ^ u64::from(byte);
        }
    }

    fn write_usize(&mut self, value: usize) {
        let shifted = u64::try_from(value).unwrap_or(u64::MAX) >> 3;
        self.0 = shifted.wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

type PtrMap<V> = HashMap<usize, V, BuildHasherDefault<PtrHasher>>;

/// Reports whether `serde_json::Map` always stores keys in sorted order
/// (true whenever `serde_json`'s `preserve_order` feature is inactive).
#[must_use]
pub fn map_is_always_sorted() -> bool {
    static SORTED: OnceLock<bool> = OnceLock::new();
    *SORTED.get_or_init(|| {
        let mut probe = Map::new();
        probe.insert("b".to_owned(), Value::Null);
        probe.insert("a".to_owned(), Value::Null);
        probe.keys().next().map(String::as_str) == Some("a")
    })
}

/// Canonical structural metadata for one JSON value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CanonicalJsonMetadata {
    digest: u128,
    byte_len: usize,
}

impl CanonicalJsonMetadata {
    /// A deterministic structural digest suitable for prefiltering exact comparisons.
    #[must_use]
    pub fn digest(self) -> u128 {
        self.digest
    }

    /// The exact byte length of [`canonical_json_string`] for the same value.
    #[must_use]
    pub fn byte_len(self) -> usize {
        self.byte_len
    }
}

/// Canonical metadata plus JSON Schema reference-scope safety.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SchemaValueMetadata {
    canonical: CanonicalJsonMetadata,
    contains_unsafe_reference_scope_keyword: bool,
}

impl SchemaValueMetadata {
    /// Canonical structural metadata for this value.
    #[must_use]
    pub fn canonical(self) -> CanonicalJsonMetadata {
        self.canonical
    }

    /// Whether this schema subtree contains a keyword that makes moving it unsafe.
    #[must_use]
    pub fn contains_unsafe_reference_scope_keyword(self) -> bool {
        self.contains_unsafe_reference_scope_keyword
    }
}

/// A transient post-order metadata index for one immutable schema document.
pub struct SchemaMetadataIndex {
    values: PtrMap<SchemaValueMetadata>,
}

impl SchemaMetadataIndex {
    /// Indexes every JSON value while interpreting `schema` as a schema root.
    #[must_use]
    pub fn new(schema: &Value) -> Self {
        let mut values = PtrMap::default();
        index_value(schema, SchemaTraversalContext::Schema, &mut values);
        Self { values }
    }

    /// Returns metadata for a value in the indexed document.
    #[must_use]
    pub fn get(&self, value: &Value) -> Option<SchemaValueMetadata> {
        self.values.get(&value_address(value)).copied()
    }

    /// Computes canonical metadata for an object after excluding selected keys.
    ///
    /// Child metadata comes from the index, so retained subtrees are not revisited.
    #[must_use]
    pub fn object_excluding(
        &self,
        object: &Map<String, Value>,
        excluded: fn(&str) -> bool,
    ) -> Option<CanonicalJsonMetadata> {
        if map_is_always_sorted() {
            let mut count = 0usize;
            for (key, _) in object {
                if !excluded(key) {
                    count += 1;
                }
            }
            let mut digest = DIGEST_OFFSET;
            update_digest(&mut digest, &[5]);
            update_digest_len(&mut digest, count);
            let mut byte_len = 2 + count.saturating_sub(1);
            for (key, value) in object {
                if excluded(key) {
                    continue;
                }
                let child = self.get(value)?.canonical;
                update_digest_sized(&mut digest, key.as_bytes());
                update_digest(&mut digest, &child.digest.to_be_bytes());
                byte_len += json_string_len(key) + 1 + child.byte_len;
            }
            return Some(CanonicalJsonMetadata { digest, byte_len });
        }
        let mut entries = object
            .iter()
            .filter(|(key, _)| !excluded(key))
            .map(|(key, value)| {
                self.get(value)
                    .map(|metadata| (key.as_str(), metadata.canonical))
            })
            .collect::<Option<Vec<_>>>()?;
        entries.sort_by_key(|(key, _)| *key);
        Some(object_metadata(&entries))
    }
}

fn value_address(value: &Value) -> usize {
    std::ptr::from_ref(value).addr()
}

fn index_value(
    value: &Value,
    context: SchemaTraversalContext,
    values: &mut PtrMap<SchemaValueMetadata>,
) -> SchemaValueMetadata {
    let metadata = match value {
        Value::Object(object) => {
            let sorted_maps = map_is_always_sorted();
            let mut child_scope = false;
            let canonical = if sorted_maps {
                let mut digest = DIGEST_OFFSET;
                update_digest(&mut digest, &[5]);
                update_digest_len(&mut digest, object.len());
                let mut byte_len = 2 + object.len().saturating_sub(1);
                for (key, value) in object {
                    let child_context = match context {
                        SchemaTraversalContext::SchemaMapValues => SchemaTraversalContext::Schema,
                        SchemaTraversalContext::Schema | SchemaTraversalContext::SchemaArray => {
                            schema_child_context_for_keyword(key)
                        }
                        SchemaTraversalContext::Data | SchemaTraversalContext::Ref => {
                            SchemaTraversalContext::Data
                        }
                    };
                    let child = index_value(value, child_context, values);
                    child_scope |= child.contains_unsafe_reference_scope_keyword;
                    update_digest_sized(&mut digest, key.as_bytes());
                    update_digest(&mut digest, &child.canonical.digest.to_be_bytes());
                    byte_len += json_string_len(key) + 1 + child.canonical.byte_len;
                }
                CanonicalJsonMetadata { digest, byte_len }
            } else {
                let mut children = Vec::with_capacity(object.len());
                for (key, value) in object {
                    let child_context = match context {
                        SchemaTraversalContext::SchemaMapValues => SchemaTraversalContext::Schema,
                        SchemaTraversalContext::Schema | SchemaTraversalContext::SchemaArray => {
                            schema_child_context_for_keyword(key)
                        }
                        SchemaTraversalContext::Data | SchemaTraversalContext::Ref => {
                            SchemaTraversalContext::Data
                        }
                    };
                    let child = index_value(value, child_context, values);
                    child_scope |= child.contains_unsafe_reference_scope_keyword;
                    children.push((key.as_str(), child.canonical));
                }
                children.sort_unstable_by_key(|(key, _)| *key);
                object_metadata(&children)
            };
            let own_scope = matches!(
                context,
                SchemaTraversalContext::Schema | SchemaTraversalContext::SchemaArray
            ) && object_has_unsafe_reference_scope_keyword(object);
            SchemaValueMetadata {
                canonical,
                contains_unsafe_reference_scope_keyword: own_scope || child_scope,
            }
        }
        Value::Array(items) => {
            let child_context = match context {
                SchemaTraversalContext::Data | SchemaTraversalContext::Ref => {
                    SchemaTraversalContext::Data
                }
                SchemaTraversalContext::Schema | SchemaTraversalContext::SchemaArray => {
                    SchemaTraversalContext::Schema
                }
                SchemaTraversalContext::SchemaMapValues => SchemaTraversalContext::SchemaMapValues,
            };
            let mut digest = DIGEST_OFFSET;
            update_digest(&mut digest, &[4]);
            update_digest_len(&mut digest, items.len());
            let mut byte_len = 2 + items.len().saturating_sub(1);
            let mut child_scope = false;
            for item in items {
                let child = index_value(item, child_context, values);
                child_scope |= child.contains_unsafe_reference_scope_keyword;
                update_digest(&mut digest, &child.canonical.digest.to_be_bytes());
                byte_len += child.canonical.byte_len;
            }
            SchemaValueMetadata {
                canonical: CanonicalJsonMetadata { digest, byte_len },
                contains_unsafe_reference_scope_keyword: child_scope,
            }
        }
        scalar => SchemaValueMetadata {
            canonical: scalar_metadata(scalar),
            contains_unsafe_reference_scope_keyword: false,
        },
    };
    values.insert(value_address(value), metadata);
    metadata
}

fn object_metadata(entries: &[(&str, CanonicalJsonMetadata)]) -> CanonicalJsonMetadata {
    let mut digest = DIGEST_OFFSET;
    update_digest(&mut digest, &[5]);
    update_digest_len(&mut digest, entries.len());
    let mut byte_len = 2 + entries.len().saturating_sub(1);
    for (key, child) in entries {
        update_digest_sized(&mut digest, key.as_bytes());
        update_digest(&mut digest, &child.digest.to_be_bytes());
        byte_len += json_string_len(key) + 1 + child.byte_len;
    }
    CanonicalJsonMetadata { digest, byte_len }
}

fn scalar_metadata(value: &Value) -> CanonicalJsonMetadata {
    let mut digest = DIGEST_OFFSET;
    let byte_len = match value {
        Value::Null => {
            update_digest(&mut digest, &[0]);
            4
        }
        Value::Bool(value) => {
            update_digest(&mut digest, &[1, u8::from(*value)]);
            if *value { 4 } else { 5 }
        }
        Value::Number(value) => {
            let value = value.to_string();
            update_digest(&mut digest, &[2]);
            update_digest_sized(&mut digest, value.as_bytes());
            value.len()
        }
        Value::String(value) => {
            update_digest(&mut digest, &[3]);
            update_digest_sized(&mut digest, value.as_bytes());
            json_string_len(value)
        }
        Value::Array(_) | Value::Object(_) => 0,
    };
    CanonicalJsonMetadata { digest, byte_len }
}

fn update_digest_len(digest: &mut u128, len: usize) {
    update_digest(
        digest,
        &u64::try_from(len).unwrap_or(u64::MAX).to_be_bytes(),
    );
}

fn update_digest_sized(digest: &mut u128, bytes: &[u8]) {
    update_digest_len(digest, bytes.len());
    update_digest(digest, bytes);
}

fn update_digest(digest: &mut u128, bytes: &[u8]) {
    for byte in bytes {
        *digest ^= u128::from(*byte);
        *digest = digest.wrapping_mul(DIGEST_PRIME);
    }
}

fn json_string_len(value: &str) -> usize {
    let mut len = 2;
    for byte in value.bytes() {
        len += match byte {
            b'"' | b'\\' | 0x08 | 0x09 | 0x0a | 0x0c | 0x0d => 2,
            0x00..=0x1f => 6,
            _ => 1,
        };
    }
    len
}

fn object_has_unsafe_reference_scope_keyword(object: &Map<String, Value>) -> bool {
    if let Some(reference) = object.get("$ref")
        && reference
            .as_str()
            .is_none_or(|reference| parse_definition_reference_parts(reference).is_none())
    {
        return true;
    }
    object.keys().any(|key| {
        matches!(
            key.as_str(),
            "$id"
                | "id"
                | "$schema"
                | "$anchor"
                | "$dynamicRef"
                | "$dynamicAnchor"
                | "$recursiveRef"
                | "$recursiveAnchor"
                | "$defs"
                | "definitions"
        )
    })
}

/// Serializes a JSON value after recursively sorting every object's keys.
#[must_use]
#[tracing::instrument(skip_all, fields(entries = value.as_object().map_or(0, serde_json::Map::len)))]
pub fn canonical_json_string(value: &Value) -> String {
    fn sorted(value: &Value) -> bool {
        match value {
            Value::Object(object) => object.keys().is_sorted() && object.values().all(sorted),
            Value::Array(values) => values.iter().all(sorted),
            _ => true,
        }
    }

    if map_is_always_sorted() || sorted(value) {
        return value.to_string();
    }
    let mut ordered = value.clone();
    ordered.sort_all_objects();
    ordered.to_string()
}

/// Escape one JSON Pointer segment per RFC 6901 (`~` → `~0`, `/` → `~1`).
#[must_use]
pub fn escape_json_pointer_segment(segment: &str) -> String {
    let mut escaped = String::with_capacity(segment.len());
    referencing::write_escaped_str(&mut escaped, segment);
    escaped
}

/// Unescape one JSON Pointer segment per RFC 6901 (`~1` → `/`, `~0` → `~`).
#[must_use]
pub fn unescape_json_pointer_segment(segment: &str) -> String {
    referencing::unescape_segment(segment).into_owned()
}

/// Dialect of schemas generated from Helm templates.
pub const GENERATED_SCHEMA_URI: &str = "http://json-schema.org/draft-07/schema#";

/// Definitions containers supported by the schema walker.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum DefinitionsKeyword {
    /// The container used through Draft-07.
    Definitions,
    /// The container used by later drafts.
    Defs,
}

/// Definitions keyword for schemas generated from Helm templates.
pub const GENERATED_DEFINITIONS: DefinitionsKeyword =
    DefinitionsKeyword::for_draft(referencing::Draft::Draft7);

impl DefinitionsKeyword {
    /// Both spellings, including the spelling used in historical output.
    pub const ALL: [Self; 2] = [Self::Definitions, Self::Defs];

    /// Determines the keyword from the document's declared dialect, defaulting
    /// to Draft 2020-12 for standalone schemas without a recognized dialect.
    #[must_use]
    pub fn for_schema(schema: &Value) -> Self {
        Self::for_draft(referencing::Draft::default().detect(schema))
    }

    const fn for_draft(draft: referencing::Draft) -> Self {
        match draft {
            referencing::Draft::Draft4
            | referencing::Draft::Draft6
            | referencing::Draft::Draft7 => Self::Definitions,
            _ => Self::Defs,
        }
    }

    /// The JSON object member.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Definitions => "definitions",
            Self::Defs => "$defs",
        }
    }

    /// Selects the document's existing definitions container, accepting the
    /// other spelling when the dialect's own container is absent.
    #[must_use]
    pub fn existing_in(schema: &Value) -> Option<Self> {
        let preferred = Self::for_schema(schema);
        if schema.get(preferred.as_str()).is_some() {
            Some(preferred)
        } else {
            Self::ALL
                .into_iter()
                .find(|keyword| schema.get(keyword.as_str()).is_some())
        }
    }

    /// The `$ref` value naming root definition `name`.
    #[must_use]
    pub fn reference(self, name: &str) -> String {
        DefinitionReference {
            keyword: self,
            name: name.to_string(),
            suffix: String::new(),
        }
        .to_reference()
    }
}

/// A local reference into a root definitions container.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DefinitionReference {
    /// The container addressed by the reference.
    pub keyword: DefinitionsKeyword,
    /// The definition's name, unescaped.
    pub name: String,
    /// The JSON Pointer below the definition, empty for the definition itself.
    pub suffix: String,
}

impl DefinitionReference {
    /// The `$ref` value with the name escaped as a JSON Pointer token and
    /// the fragment percent-encoded where RFC 3986 requires.
    #[must_use]
    pub fn to_reference(&self) -> String {
        let mut pointer = format!("/{}/", self.keyword.as_str());
        referencing::write_escaped_str(&mut pointer, &self.name);
        pointer.push_str(&self.suffix);
        let mut fragment = fluent_uri::pct_enc::EString::<Fragment>::new();
        fragment.encode_str::<Fragment>(&pointer);
        format!("#{}", fragment.as_str())
    }
}

/// Borrowed view of a parsed local definition reference, avoiding heap
/// allocation on plain unescaped `#/definitions/<name>` and `#/$defs/<name>` pointers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DefinitionReferenceParts<'a> {
    /// The container addressed by the reference.
    pub keyword: DefinitionsKeyword,
    /// The definition's name, unescaped.
    pub name: Cow<'a, str>,
    /// The JSON Pointer below the definition, empty for the definition itself.
    pub suffix: Cow<'a, str>,
}

/// Parses a local definition reference without allocating on plain unescaped
/// `#/definitions/<name>` and `#/$defs/<name>` pointers.
#[must_use]
pub fn parse_definition_reference_parts(reference: &str) -> Option<DefinitionReferenceParts<'_>> {
    // Fast path: plain unescaped `#/definitions/<name>` or `#/$defs/<name>` with no suffix.
    if let Some((keyword, rest)) = reference
        .strip_prefix("#/definitions/")
        .map(|rest| (DefinitionsKeyword::Definitions, rest))
        .or_else(|| {
            reference
                .strip_prefix("#/$defs/")
                .map(|rest| (DefinitionsKeyword::Defs, rest))
        })
        && rest
            .bytes()
            .all(|byte| is_unencoded_fragment_byte(byte) && byte != b'/' && byte != b'~')
    {
        return Some(DefinitionReferenceParts {
            keyword,
            name: Cow::Borrowed(rest),
            suffix: Cow::Borrowed(""),
        });
    }

    let fragment = decoded_local_reference_fragment(reference)?;
    let (container, rest) = fragment.strip_prefix('/')?.split_once('/')?;
    let keyword = DefinitionsKeyword::ALL
        .into_iter()
        .find(|keyword| keyword.as_str() == container)?;
    let (token, suffix) = match rest.split_once('/') {
        Some((token, suffix)) => (token, Cow::Owned(format!("/{suffix}"))),
        None => (rest, Cow::Borrowed("")),
    };
    let name = Cow::Owned(referencing::unescape_segment(token).into_owned());
    Some(DefinitionReferenceParts {
        keyword,
        name,
        suffix,
    })
}

/// The root definition a local JSON Pointer addresses, in either container.
///
/// Returns `None` when the URI reference is invalid, points to another
/// document, or does not point into a definitions container.
#[must_use]
pub fn parse_definition_reference(reference: &str) -> Option<DefinitionReference> {
    let DefinitionReferenceParts {
        keyword,
        name,
        suffix,
    } = parse_definition_reference_parts(reference)?;
    Some(DefinitionReference {
        keyword,
        name: name.into_owned(),
        suffix: suffix.into_owned(),
    })
}

/// The decoded fragment of a same-document reference (`#…`): a JSON Pointer
/// or an anchor name; `None` when the reference points elsewhere or is not a
/// valid URI reference.
#[must_use]
pub fn local_reference_fragment(reference: &str) -> Option<String> {
    decoded_local_reference_fragment(reference).map(Cow::into_owned)
}

fn decoded_local_reference_fragment(reference: &str) -> Option<Cow<'_, str>> {
    // RFC 3986 fragment characters other than `%` decode to themselves.
    if let Some(fragment) = reference.strip_prefix('#')
        && fragment.bytes().all(is_unencoded_fragment_byte)
    {
        return Some(Cow::Borrowed(fragment));
    }
    let parsed = fluent_uri::UriRef::parse(reference).ok()?;
    if parsed.has_scheme()
        || parsed.has_authority()
        || !parsed.path().is_empty()
        || parsed.has_query()
    {
        return None;
    }
    Some(Cow::Owned(
        parsed.fragment()?.decode().to_string().ok()?.into_owned(),
    ))
}

/// Whether `byte` may appear unencoded in an RFC 3986 fragment: an
/// unreserved or sub-delimiter character, `:`, `@`, `/` or `?`.
fn is_unencoded_fragment_byte(byte: u8) -> bool {
    matches!(
        byte,
        b'0'..=b'9'
            | b'A'..=b'Z'
            | b'a'..=b'z'
            | b'-'
            | b'.'
            | b'_'
            | b'~'
            | b'!'
            | b'$'
            | b'&'
            | b'\''
            | b'('
            | b')'
            | b'*'
            | b'+'
            | b','
            | b';'
            | b'='
            | b':'
            | b'@'
            | b'/'
            | b'?'
    )
}

/// Describes how a JSON value is interpreted while traversing a schema.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SchemaTraversalContext {
    /// The value is a schema.
    Schema,
    /// The value is an array whose elements are schemas.
    SchemaArray,
    /// The value is an object whose property values are schemas.
    SchemaMapValues,
    /// Value of a `$ref` keyword: a reference target, not a subschema.
    Ref,
    /// The value is ordinary JSON data rather than a schema.
    Data,
}

/// Returns the traversal context for a JSON Schema keyword's value.
#[must_use]
pub fn schema_child_context_for_keyword(key: &str) -> SchemaTraversalContext {
    match key {
        "properties" | "patternProperties" | "$defs" | "definitions" | "dependencies"
        | "dependentSchemas" => SchemaTraversalContext::SchemaMapValues,
        "allOf" | "anyOf" | "oneOf" | "prefixItems" => SchemaTraversalContext::SchemaArray,
        "additionalItems"
        | "additionalProperties"
        | "contains"
        | "contentSchema"
        | "else"
        | "if"
        | "items"
        | "not"
        | "propertyNames"
        | "then"
        | "unevaluatedItems"
        | "unevaluatedProperties" => SchemaTraversalContext::Schema,
        "$ref" => SchemaTraversalContext::Ref,
        _ => SchemaTraversalContext::Data,
    }
}

/// Reports whether a reference is local and resolves within `root`.
#[must_use]
pub fn ref_points_inside(root: &Value, reference: &str) -> bool {
    let Some(pointer) = reference.strip_prefix('#') else {
        return false;
    };
    pointer.is_empty() || root.pointer(pointer).is_some()
}

/// Whether every internal (`#`-prefixed) `$ref` in `schema` resolves within
/// `schema` itself.
#[must_use]
pub fn schema_refs_point_inside(schema: &Value) -> bool {
    refs_point_inside_value(schema, schema, SchemaTraversalContext::Schema)
}

fn refs_point_inside_value(root: &Value, value: &Value, context: SchemaTraversalContext) -> bool {
    match value {
        Value::String(reference) if context == SchemaTraversalContext::Ref => {
            ref_points_inside(root, reference)
        }
        Value::Array(values) => match context {
            SchemaTraversalContext::Data | SchemaTraversalContext::Ref => true,
            SchemaTraversalContext::Schema | SchemaTraversalContext::SchemaArray => values
                .iter()
                .all(|value| refs_point_inside_value(root, value, SchemaTraversalContext::Schema)),
            SchemaTraversalContext::SchemaMapValues => values.iter().all(|value| {
                refs_point_inside_value(root, value, SchemaTraversalContext::SchemaMapValues)
            }),
        },
        Value::Object(object) => match context {
            SchemaTraversalContext::Data | SchemaTraversalContext::Ref => true,
            SchemaTraversalContext::SchemaMapValues => object
                .values()
                .all(|value| refs_point_inside_value(root, value, SchemaTraversalContext::Schema)),
            SchemaTraversalContext::Schema | SchemaTraversalContext::SchemaArray => {
                object.iter().all(|(key, value)| {
                    refs_point_inside_value(root, value, schema_child_context_for_keyword(key))
                })
            }
        },
        _ => true,
    }
}

/// Rewrites a value while preserving JSON Schema traversal semantics.
///
/// The callback receives each visited value, its semantic context, and its depth below the input.
/// Returning `Some` replaces that value without descending into it.
///
/// # Errors
///
/// Returns the callback's error without visiting the remaining values.
pub fn try_map_schema_context<E>(
    value: &Value,
    context: SchemaTraversalContext,
    mut rewrite: impl FnMut(&Value, SchemaTraversalContext, usize) -> Result<Option<Value>, E>,
) -> Result<Value, E> {
    try_map_schema_context_at(value, context, 0, &mut rewrite)
}

fn try_map_schema_context_at<E>(
    value: &Value,
    context: SchemaTraversalContext,
    depth: usize,
    rewrite: &mut impl FnMut(&Value, SchemaTraversalContext, usize) -> Result<Option<Value>, E>,
) -> Result<Value, E> {
    if let Some(rewritten) = rewrite(value, context, depth)? {
        return Ok(rewritten);
    }

    match value {
        Value::Array(values) => match context {
            SchemaTraversalContext::Data | SchemaTraversalContext::Ref => {
                Ok(Value::Array(values.clone()))
            }
            SchemaTraversalContext::Schema | SchemaTraversalContext::SchemaArray => values
                .iter()
                .map(|value| {
                    try_map_schema_context_at(
                        value,
                        SchemaTraversalContext::Schema,
                        depth + 1,
                        rewrite,
                    )
                })
                .collect(),
            SchemaTraversalContext::SchemaMapValues => values
                .iter()
                .map(|value| {
                    try_map_schema_context_at(
                        value,
                        SchemaTraversalContext::SchemaMapValues,
                        depth + 1,
                        rewrite,
                    )
                })
                .collect(),
        },
        Value::Object(object) => match context {
            SchemaTraversalContext::Data | SchemaTraversalContext::Ref => {
                Ok(Value::Object(object.clone()))
            }
            SchemaTraversalContext::SchemaMapValues => object
                .iter()
                .map(|(key, value)| {
                    try_map_schema_context_at(
                        value,
                        SchemaTraversalContext::Schema,
                        depth + 1,
                        rewrite,
                    )
                    .map(|value| (key.clone(), value))
                })
                .collect(),
            SchemaTraversalContext::Schema | SchemaTraversalContext::SchemaArray => object
                .iter()
                .map(|(key, value)| {
                    try_map_schema_context_at(
                        value,
                        schema_child_context_for_keyword(key),
                        depth + 1,
                        rewrite,
                    )
                    .map(|value| (key.clone(), value))
                })
                .collect(),
        },
        _ => Ok(value.clone()),
    }
}

/// Controls whether schema siblings of `$ref` remain visible to a visitor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReferenceSiblings {
    /// Treat a schema containing `$ref` as a leaf.
    Skip,
    /// Visit lexical schema children without resolving the reference.
    Visit,
}

/// Visits direct child schema positions under `schema`.
///
/// The policy determines whether `$ref` objects are leaves.
/// References themselves are never resolved or followed.
pub fn visit_subschemas<'a>(
    schema: &'a Value,
    reference_siblings: ReferenceSiblings,
    visitor: &mut impl FnMut(&'a Value),
) {
    match reference_siblings {
        ReferenceSiblings::Skip if schema.get("$ref").is_some() => return,
        ReferenceSiblings::Skip | ReferenceSiblings::Visit => {}
    }
    let Value::Object(object) = schema else {
        return;
    };

    for (key, value) in object {
        match schema_child_context_for_keyword(key) {
            SchemaTraversalContext::Schema => match value {
                Value::Array(values) => {
                    for value in values {
                        visit_schema_value(value, visitor);
                    }
                }
                _ => visit_schema_value(value, visitor),
            },
            SchemaTraversalContext::SchemaArray => {
                if let Value::Array(values) = value {
                    for value in values {
                        visit_schema_value(value, visitor);
                    }
                }
            }
            SchemaTraversalContext::SchemaMapValues => {
                if let Value::Object(values) = value {
                    for value in values.values() {
                        visit_schema_value(value, visitor);
                    }
                }
            }
            SchemaTraversalContext::Data | SchemaTraversalContext::Ref => {}
        }
    }
}

/// Mutably visit direct child schema positions under `schema`.
pub fn visit_subschemas_mut(
    schema: &mut Value,
    reference_siblings: ReferenceSiblings,
    visitor: &mut impl FnMut(&mut Value),
) {
    let result = try_visit_subschemas_mut(schema, reference_siblings, &mut |subschema| {
        visitor(subschema);
        Ok::<(), Infallible>(())
    });
    match result {
        Ok(()) => {}
        Err(err) => match err {},
    }
}

/// Mutably visit direct child schema positions under `schema`, with errors.
///
/// This has the same traversal semantics as [`visit_subschemas_mut`], but lets
/// the visitor fail so callers can propagate their own error type.
///
/// # Errors
///
/// Returns the visitor's error without visiting the remaining subschemas.
pub fn try_visit_subschemas_mut<E>(
    schema: &mut Value,
    reference_siblings: ReferenceSiblings,
    visitor: &mut impl FnMut(&mut Value) -> Result<(), E>,
) -> Result<(), E> {
    match reference_siblings {
        ReferenceSiblings::Skip if schema.get("$ref").is_some() => return Ok(()),
        ReferenceSiblings::Skip | ReferenceSiblings::Visit => {}
    }
    let Value::Object(object) = schema else {
        return Ok(());
    };

    for (key, value) in object {
        match schema_child_context_for_keyword(key) {
            SchemaTraversalContext::Schema => match value {
                Value::Array(values) => {
                    for value in values {
                        visit_schema_value_mut(value, visitor)?;
                    }
                }
                _ => visit_schema_value_mut(value, visitor)?,
            },
            SchemaTraversalContext::SchemaArray => {
                if let Value::Array(values) = value {
                    for value in values {
                        visit_schema_value_mut(value, visitor)?;
                    }
                }
            }
            SchemaTraversalContext::SchemaMapValues => {
                if let Value::Object(values) = value {
                    for value in values.values_mut() {
                        visit_schema_value_mut(value, visitor)?;
                    }
                }
            }
            SchemaTraversalContext::Data | SchemaTraversalContext::Ref => {}
        }
    }

    Ok(())
}

/// Whether a JSON value can syntactically be a JSON Schema at a schema position.
#[must_use]
pub(crate) fn is_schema_position(value: &Value) -> bool {
    matches!(value, Value::Object(_) | Value::Bool(_))
}

fn visit_schema_value<'a>(value: &'a Value, visitor: &mut impl FnMut(&'a Value)) {
    if is_schema_position(value) {
        visitor(value);
    }
}

fn visit_schema_value_mut<E>(
    value: &mut Value,
    visitor: &mut impl FnMut(&mut Value) -> Result<(), E>,
) -> Result<(), E> {
    if is_schema_position(value) {
        visitor(value)?;
    }
    Ok(())
}
