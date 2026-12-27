#![doc = "Shared JSON Schema child traversal utilities."]

use fluent_uri::pct_enc::encoder::Fragment;
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::collections::HashMap;
use std::convert::Infallible;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::OnceLock;

const DIGEST_SEED_LO: u64 = 0x6c62_272e_07bb_0142;
const DIGEST_SEED_HI: u64 = 0x62b8_2175_6295_c58d;
const MIX_A: u64 = 0x9e37_79b9_7f4a_7c15;
const MIX_B: u64 = 0xbf58_476d_1ce4_e5b9;
const MIX_C: u64 = 0x94d0_49bb_1331_11eb;

/// Deterministic 128-bit streaming structural mixer processing 8 bytes per step.
#[derive(Clone, Copy)]
struct Digest128 {
    lo: u64,
    hi: u64,
}

impl Digest128 {
    #[inline]
    const fn new() -> Self {
        Self {
            lo: DIGEST_SEED_LO,
            hi: DIGEST_SEED_HI,
        }
    }

    #[inline]
    const fn finish(self) -> u128 {
        let mut lo = self.lo ^ (self.hi >> 29);
        let mut hi = self.hi ^ (self.lo >> 31);
        lo = lo.wrapping_mul(MIX_B);
        hi = hi.wrapping_mul(MIX_C);
        lo ^= lo >> 31;
        hi ^= hi >> 27;
        ((hi as u128) << 64) | (lo as u128)
    }

    #[inline]
    const fn write_u64(&mut self, value: u64) {
        self.lo = (self.lo ^ value).wrapping_mul(MIX_A);
        self.hi = (self.hi ^ value.rotate_left(27)).wrapping_mul(MIX_B);
    }

    #[inline]
    const fn write_tag(&mut self, tag: u8) {
        self.write_u64(tag as u64);
    }

    #[inline]
    fn write_len(&mut self, len: usize) {
        self.write_u64(u64::try_from(len).unwrap_or(u64::MAX));
    }

    #[inline]
    const fn write_u128(&mut self, value: u128) {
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
        self.write_u64(u64::from_le_bytes([b0, b1, b2, b3, b4, b5, b6, b7]));
        self.write_u64(u64::from_le_bytes([b8, b9, b10, b11, b12, b13, b14, b15]));
    }

    #[inline]
    const fn write_short_tail_const(&mut self, bytes: &[u8]) {
        match bytes {
            [b0, b1, b2, b3] => {
                let half = u32::from_le_bytes([*b0, *b1, *b2, *b3]) as u64;
                self.write_u64(half | (half << 32));
            }
            [b0, b1, b2, b3, b4] => {
                let head = u32::from_le_bytes([*b0, *b1, *b2, *b3]) as u64;
                let tail = u32::from_le_bytes([*b1, *b2, *b3, *b4]) as u64;
                self.write_u64(head | (tail << 32));
            }
            [b0, b1, b2, b3, b4, b5] => {
                let head = u32::from_le_bytes([*b0, *b1, *b2, *b3]) as u64;
                let tail = u32::from_le_bytes([*b2, *b3, *b4, *b5]) as u64;
                self.write_u64(head | (tail << 32));
            }
            [b0, b1, b2, b3, b4, b5, b6] => {
                let head = u32::from_le_bytes([*b0, *b1, *b2, *b3]) as u64;
                let tail = u32::from_le_bytes([*b3, *b4, *b5, *b6]) as u64;
                self.write_u64(head | (tail << 32));
            }
            [b0] => self.write_u64((*b0 as u64) | ((*b0 as u64) << 8) | ((*b0 as u64) << 16)),
            [b0, b1] => self.write_u64((*b0 as u64) | ((*b1 as u64) << 8) | ((*b1 as u64) << 16)),
            [b0, b1, b2] => {
                self.write_u64((*b0 as u64) | ((*b1 as u64) << 8) | ((*b2 as u64) << 16));
            }
            _ => {}
        }
    }

    #[inline]
    fn write_bytes(&mut self, bytes: &[u8]) {
        let (chunks, rem) = bytes.as_chunks::<8>();
        for &chunk in chunks {
            self.write_u64(u64::from_le_bytes(chunk));
        }
        if let (Some(&head), Some(&tail)) = (rem.first_chunk::<4>(), rem.last_chunk::<4>()) {
            let word =
                u64::from(u32::from_le_bytes(head)) | (u64::from(u32::from_le_bytes(tail)) << 32);
            self.write_u64(word);
        } else if let (Some(&first), Some(&last)) = (rem.first(), rem.last()) {
            let mid = rem.get(rem.len() >> 1).copied().unwrap_or(0);
            let word = u64::from(first) | (u64::from(mid) << 8) | (u64::from(last) << 16);
            self.write_u64(word);
        }
    }

    #[inline]
    fn write_sized(&mut self, bytes: &[u8]) {
        self.write_len(bytes.len());
        self.write_bytes(bytes);
    }
}

const fn digest_obj1_key_prefix(key: &[u8]) -> Digest128 {
    let mut digest = Digest128::new();
    digest.write_tag(5);
    digest.write_u64(1);
    digest.write_u64(key.len() as u64);
    digest.write_short_tail_const(key);
    digest
}

const fn digest_type_object_meta(kind: &[u8]) -> SchemaValueMetadata {
    let mut scalar = Digest128::new();
    scalar.write_tag(3);
    scalar.write_u64(kind.len() as u64);
    scalar.write_short_tail_const(kind);
    let mut obj = DIGEST_OBJ1_TYPE_PREFIX;
    obj.write_u128(scalar.finish());
    SchemaValueMetadata {
        canonical: CanonicalJsonMetadata {
            digest: obj.finish(),
            byte_len: 11 + kind.len(),
        },
        contains_unsafe_reference_scope_keyword: false,
    }
}

const DIGEST_OBJ1_REF_PREFIX: Digest128 = digest_obj1_key_prefix(b"$ref");
const DIGEST_OBJ1_TYPE_PREFIX: Digest128 = digest_obj1_key_prefix(b"type");

const META_TYPE_NULL: SchemaValueMetadata = digest_type_object_meta(b"null");
const META_TYPE_BOOLEAN: SchemaValueMetadata = digest_type_object_meta(b"boolean");
const META_TYPE_INTEGER: SchemaValueMetadata = digest_type_object_meta(b"integer");
const META_TYPE_NUMBER: SchemaValueMetadata = digest_type_object_meta(b"number");
const META_TYPE_STRING: SchemaValueMetadata = digest_type_object_meta(b"string");
const META_TYPE_ARRAY: SchemaValueMetadata = digest_type_object_meta(b"array");
const META_TYPE_OBJECT: SchemaValueMetadata = digest_type_object_meta(b"object");

/// Fast non-cryptographic hasher for pointer-address (`usize`) keys inside
/// transient per-document indices.
#[derive(Default)]
struct PtrHasher(u64);

impl Hasher for PtrHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = self.0.wrapping_mul(0x517c_c1b7_2722_0a95) ^ u64::from(byte);
        }
    }

    #[inline]
    fn write_usize(&mut self, value: usize) {
        let mut mixed = u64::try_from(value).unwrap_or(u64::MAX) >> 3;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(MIX_B);
        self.0 = mixed ^ (mixed >> 27);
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
        index_value(
            schema,
            SchemaTraversalContext::Schema,
            true,
            map_is_always_sorted(),
            &mut values,
        );
        Self { values }
    }

    /// Indexes only JSON objects at schema positions while computing exact
    /// post-order canonical metadata and reference-scope safety for them.
    #[must_use]
    pub fn new_schema_objects(schema: &Value) -> Self {
        let mut values = PtrMap::default();
        index_value(
            schema,
            SchemaTraversalContext::Schema,
            false,
            map_is_always_sorted(),
            &mut values,
        );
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
            let mut digest = Digest128::new();
            digest.write_tag(5);
            digest.write_len(count);
            let mut byte_len = 2 + count.saturating_sub(1);
            for (key, value) in object {
                if excluded(key) {
                    continue;
                }
                let child = self.get(value)?.canonical;
                digest.write_sized(key.as_bytes());
                digest.write_u128(child.digest);
                byte_len += json_string_len(key) + 1 + child.byte_len;
            }
            return Some(CanonicalJsonMetadata {
                digest: digest.finish(),
                byte_len,
            });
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

#[inline]
fn index_single_key_schema_object(key: &str, value: &Value) -> Option<SchemaValueMetadata> {
    let Value::String(text) = value else {
        return None;
    };
    if key == "$ref" {
        let mut scalar = Digest128::new();
        scalar.write_tag(3);
        scalar.write_sized(text.as_bytes());
        let mut obj = DIGEST_OBJ1_REF_PREFIX;
        obj.write_u128(scalar.finish());
        return Some(SchemaValueMetadata {
            canonical: CanonicalJsonMetadata {
                digest: obj.finish(),
                byte_len: 9 + json_string_len(text),
            },
            contains_unsafe_reference_scope_keyword: !is_definition_reference(text),
        });
    }
    if key == "type" {
        return Some(match text.as_str() {
            "null" => META_TYPE_NULL,
            "boolean" => META_TYPE_BOOLEAN,
            "integer" => META_TYPE_INTEGER,
            "number" => META_TYPE_NUMBER,
            "string" => META_TYPE_STRING,
            "array" => META_TYPE_ARRAY,
            "object" => META_TYPE_OBJECT,
            other => {
                let mut scalar = Digest128::new();
                scalar.write_tag(3);
                scalar.write_sized(other.as_bytes());
                let mut obj = DIGEST_OBJ1_TYPE_PREFIX;
                obj.write_u128(scalar.finish());
                SchemaValueMetadata {
                    canonical: CanonicalJsonMetadata {
                        digest: obj.finish(),
                        byte_len: 9 + json_string_len(other),
                    },
                    contains_unsafe_reference_scope_keyword: false,
                }
            }
        });
    }
    None
}

fn index_object(
    object: &Map<String, Value>,
    context: SchemaTraversalContext,
    store_all: bool,
    sorted_maps: bool,
    values: &mut PtrMap<SchemaValueMetadata>,
) -> SchemaValueMetadata {
    let is_schema = matches!(
        context,
        SchemaTraversalContext::Schema | SchemaTraversalContext::SchemaArray
    );
    if !store_all
        && is_schema
        && object.len() == 1
        && let Some((key, value)) = object.iter().next()
        && let Some(meta) = index_single_key_schema_object(key.as_str(), value)
    {
        return meta;
    }
    let mut child_scope = false;
    let mut own_scope = false;
    let canonical = if sorted_maps {
        let mut digest = Digest128::new();
        digest.write_tag(5);
        digest.write_len(object.len());
        let mut byte_len = 2 + object.len().saturating_sub(1);
        for (key, value) in object {
            if is_schema && !own_scope {
                own_scope = is_unsafe_scope_entry(key, value);
            }
            let child_context = match context {
                SchemaTraversalContext::SchemaMapValues => SchemaTraversalContext::Schema,
                SchemaTraversalContext::Schema | SchemaTraversalContext::SchemaArray => {
                    schema_child_context_for_keyword(key)
                }
                SchemaTraversalContext::Data | SchemaTraversalContext::Ref => {
                    SchemaTraversalContext::Data
                }
            };
            let child = index_value(value, child_context, store_all, sorted_maps, values);
            child_scope |= child.contains_unsafe_reference_scope_keyword;
            digest.write_sized(key.as_bytes());
            digest.write_u128(child.canonical.digest);
            byte_len += json_string_len(key) + 1 + child.canonical.byte_len;
        }
        CanonicalJsonMetadata {
            digest: digest.finish(),
            byte_len,
        }
    } else {
        let mut children = Vec::with_capacity(object.len());
        for (key, value) in object {
            if is_schema && !own_scope {
                own_scope = is_unsafe_scope_entry(key, value);
            }
            let child_context = match context {
                SchemaTraversalContext::SchemaMapValues => SchemaTraversalContext::Schema,
                SchemaTraversalContext::Schema | SchemaTraversalContext::SchemaArray => {
                    schema_child_context_for_keyword(key)
                }
                SchemaTraversalContext::Data | SchemaTraversalContext::Ref => {
                    SchemaTraversalContext::Data
                }
            };
            let child = index_value(value, child_context, store_all, sorted_maps, values);
            child_scope |= child.contains_unsafe_reference_scope_keyword;
            children.push((key.as_str(), child.canonical));
        }
        children.sort_unstable_by_key(|(key, _)| *key);
        object_metadata(&children)
    };
    SchemaValueMetadata {
        canonical,
        contains_unsafe_reference_scope_keyword: own_scope || child_scope,
    }
}

fn index_value(
    value: &Value,
    context: SchemaTraversalContext,
    store_all: bool,
    sorted_maps: bool,
    values: &mut PtrMap<SchemaValueMetadata>,
) -> SchemaValueMetadata {
    let metadata = match value {
        Value::Object(object) => {
            let metadata = index_object(object, context, store_all, sorted_maps, values);
            let is_schema = matches!(
                context,
                SchemaTraversalContext::Schema | SchemaTraversalContext::SchemaArray
            );
            if store_all || is_schema {
                values.insert(value_address(value), metadata);
            }
            return metadata;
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
            let mut digest = Digest128::new();
            digest.write_tag(4);
            digest.write_len(items.len());
            let mut byte_len = 2 + items.len().saturating_sub(1);
            let mut child_scope = false;
            for item in items {
                let child = index_value(item, child_context, store_all, sorted_maps, values);
                child_scope |= child.contains_unsafe_reference_scope_keyword;
                digest.write_u128(child.canonical.digest);
                byte_len += child.canonical.byte_len;
            }
            SchemaValueMetadata {
                canonical: CanonicalJsonMetadata {
                    digest: digest.finish(),
                    byte_len,
                },
                contains_unsafe_reference_scope_keyword: child_scope,
            }
        }
        scalar => SchemaValueMetadata {
            canonical: scalar_metadata(scalar),
            contains_unsafe_reference_scope_keyword: false,
        },
    };
    if store_all {
        values.insert(value_address(value), metadata);
    }
    metadata
}

fn object_metadata(entries: &[(&str, CanonicalJsonMetadata)]) -> CanonicalJsonMetadata {
    let mut digest = Digest128::new();
    digest.write_tag(5);
    digest.write_len(entries.len());
    let mut byte_len = 2 + entries.len().saturating_sub(1);
    for (key, child) in entries {
        digest.write_sized(key.as_bytes());
        digest.write_u128(child.digest);
        byte_len += json_string_len(key) + 1 + child.byte_len;
    }
    CanonicalJsonMetadata {
        digest: digest.finish(),
        byte_len,
    }
}

fn scalar_metadata(value: &Value) -> CanonicalJsonMetadata {
    let mut digest = Digest128::new();
    let byte_len = match value {
        Value::Null => {
            digest.write_tag(0);
            4
        }
        Value::Bool(value) => {
            digest.write_tag(1);
            digest.write_tag(u8::from(*value));
            if *value { 4 } else { 5 }
        }
        Value::Number(value) => {
            digest.write_tag(2);
            if let Some(n) = value.as_u64() {
                let mut buf = [0u8; 24];
                let bytes = format_u64_stack(n, &mut buf);
                digest.write_sized(bytes);
                bytes.len()
            } else if let Some(n) = value.as_i64() {
                let mut buf = [0u8; 24];
                let bytes = format_i64_stack(n, &mut buf);
                digest.write_sized(bytes);
                bytes.len()
            } else {
                let text = value.to_string();
                digest.write_sized(text.as_bytes());
                text.len()
            }
        }
        Value::String(value) => {
            digest.write_tag(3);
            digest.write_sized(value.as_bytes());
            json_string_len(value)
        }
        Value::Array(_) | Value::Object(_) => 0,
    };
    CanonicalJsonMetadata {
        digest: digest.finish(),
        byte_len,
    }
}

#[inline]
fn format_u64_stack(mut value: u64, buf: &mut [u8; 24]) -> &[u8] {
    let mut pos = buf.len();
    loop {
        pos -= 1;
        if let Some(slot) = buf.get_mut(pos) {
            *slot = b'0' + u8::try_from(value % 10).unwrap_or(0);
        }
        value /= 10;
        if value == 0 {
            break;
        }
    }
    buf.get(pos..).unwrap_or(&[])
}

#[inline]
fn format_i64_stack(value: i64, buf: &mut [u8; 24]) -> &[u8] {
    let neg = value < 0;
    let mut mag = value.unsigned_abs();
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
    buf.get(pos..).unwrap_or(&[])
}

/// Exact compact JSON byte length matching `serde_json::to_string` without allocating.
#[must_use]
pub fn compact_json_byte_len(value: &Value) -> usize {
    match value {
        Value::Null | Value::Bool(true) => 4,
        Value::Bool(false) => 5,
        Value::Number(value) => {
            if let Some(n) = value.as_u64() {
                let mut buf = [0u8; 24];
                format_u64_stack(n, &mut buf).len()
            } else if let Some(n) = value.as_i64() {
                let mut buf = [0u8; 24];
                format_i64_stack(n, &mut buf).len()
            } else {
                value.to_string().len()
            }
        }
        Value::String(value) => json_string_len(value),
        Value::Array(items) => {
            2 + items.len().saturating_sub(1)
                + items.iter().map(compact_json_byte_len).sum::<usize>()
        }
        Value::Object(object) => {
            2 + object.len().saturating_sub(1)
                + object
                    .iter()
                    .map(|(key, val)| json_string_len(key) + 1 + compact_json_byte_len(val))
                    .sum::<usize>()
        }
    }
}

#[inline]
fn json_string_len(value: &str) -> usize {
    let bytes = value.as_bytes();
    if !bytes
        .iter()
        .any(|&byte| byte < 0x20 || byte == b'"' || byte == b'\\')
    {
        return bytes.len() + 2;
    }
    let mut len = 2;
    for &byte in bytes {
        len += match byte {
            b'"' | b'\\' | 0x08 | 0x09 | 0x0a | 0x0c | 0x0d => 2,
            0x00..=0x1f => 6,
            _ => 1,
        };
    }
    len
}

#[inline]
fn is_unsafe_scope_entry(key: &str, value: &Value) -> bool {
    match key.as_bytes().first() {
        Some(&b'$') => {
            if key == "$ref" {
                value
                    .as_str()
                    .is_none_or(|reference| !is_definition_reference(reference))
            } else {
                matches!(
                    key,
                    "$id"
                        | "$schema"
                        | "$anchor"
                        | "$dynamicRef"
                        | "$dynamicAnchor"
                        | "$recursiveRef"
                        | "$recursiveAnchor"
                        | "$defs"
                )
            }
        }
        Some(&b'i') => key == "id",
        Some(&b'd') => key == "definitions",
        _ => false,
    }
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
        let prefix = match self {
            Self::Definitions => "#/definitions/",
            Self::Defs => "#/$defs/",
        };
        let bytes = name.as_bytes();
        if is_all_plain_def_name(bytes) {
            let mut out = String::with_capacity(prefix.len() + name.len());
            out.push_str(prefix);
            out.push_str(name);
            return out;
        }
        if is_all_unencoded_fragment(bytes) {
            let extra = bytes.iter().filter(|&&b| b == b'/' || b == b'~').count();
            let mut out = String::with_capacity(prefix.len() + name.len() + extra);
            out.push_str(prefix);
            let mut start = 0;
            for (index, &byte) in bytes.iter().enumerate() {
                if byte == b'/' || byte == b'~' {
                    if let Some(chunk) = name.get(start..index) {
                        out.push_str(chunk);
                    }
                    out.push_str(if byte == b'/' { "~1" } else { "~0" });
                    start = index + 1;
                }
            }
            if let Some(tail) = name.get(start..) {
                out.push_str(tail);
            }
            return out;
        }
        format_definition_reference_slow(self, name, "")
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
        if is_all_plain_def_name(self.name.as_bytes())
            && self.suffix.bytes().all(is_unencoded_fragment_byte)
        {
            let prefix = match self.keyword {
                DefinitionsKeyword::Definitions => "#/definitions/",
                DefinitionsKeyword::Defs => "#/$defs/",
            };
            let mut out = String::with_capacity(prefix.len() + self.name.len() + self.suffix.len());
            out.push_str(prefix);
            out.push_str(&self.name);
            out.push_str(&self.suffix);
            return out;
        }
        format_definition_reference_slow(self.keyword, &self.name, &self.suffix)
    }
}

#[cold]
fn format_definition_reference_slow(
    keyword: DefinitionsKeyword,
    name: &str,
    suffix: &str,
) -> String {
    let mut pointer = format!("/{}/", keyword.as_str());
    referencing::write_escaped_str(&mut pointer, name);
    pointer.push_str(suffix);
    pointer_reference(&pointer)
}

/// Encodes a JSON Pointer as a same-document URI reference.
#[must_use]
pub fn pointer_reference(pointer: &str) -> String {
    let mut fragment = fluent_uri::pct_enc::EString::<Fragment>::new();
    fragment.encode_str::<Fragment>(pointer);
    format!("#{}", fragment.as_str())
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

const DEFINITIONS_PREFIX_HEAD: [u8; 8] = *b"#/defini";
const DEFINITIONS_PREFIX_TAIL: [u8; 8] = *b"nitions/";
const DEFS_PREFIX_BYTES: [u8; 8] = *b"#/$defs/";

#[inline]
fn strip_definitions_prefix(reference: &str) -> Option<(DefinitionsKeyword, &str)> {
    let bytes = reference.as_bytes();
    let &head = bytes.first_chunk::<8>()?;
    if head == DEFINITIONS_PREFIX_HEAD
        && bytes.get(6..14) == Some(DEFINITIONS_PREFIX_TAIL.as_slice())
        && let Some(rest) = reference.get(14..)
    {
        return Some((DefinitionsKeyword::Definitions, rest));
    }
    if head == DEFS_PREFIX_BYTES
        && let Some(rest) = reference.get(8..)
    {
        return Some((DefinitionsKeyword::Defs, rest));
    }
    None
}

#[inline]
fn is_definition_reference(reference: &str) -> bool {
    if let Some((_, rest)) = strip_definitions_prefix(reference)
        && is_all_unencoded_fragment(rest.as_bytes())
    {
        return true;
    }
    parse_definition_reference_parts_slow(reference).is_some()
}

/// Parses a local definition reference without allocating on plain unescaped
/// `#/definitions/<name>` and `#/$defs/<name>` pointers (with or without a plain suffix).
#[must_use]
#[inline]
pub fn parse_definition_reference_parts(reference: &str) -> Option<DefinitionReferenceParts<'_>> {
    // Fast path: unencoded RFC 3986 `#/definitions/<name>` or `#/$defs/<name>` (with optional suffix).
    if let Some((keyword, rest)) = strip_definitions_prefix(reference) {
        let flags = classify_def_rest(rest.as_bytes());
        if (flags & PLAIN_NAME_BIT) != 0 {
            return Some(DefinitionReferenceParts {
                keyword,
                name: Cow::Borrowed(rest),
                suffix: Cow::Borrowed(""),
            });
        }
        if (flags & FRAGMENT_BIT) != 0 {
            let (token, suffix) = match rest.as_bytes().iter().position(|&b| b == b'/') {
                Some(slash) => rest.split_at_checked(slash).unwrap_or((rest, "")),
                None => (rest, ""),
            };
            let name = if token.as_bytes().contains(&b'~') {
                Cow::Owned(referencing::unescape_segment(token).into_owned())
            } else {
                Cow::Borrowed(token)
            };
            return Some(DefinitionReferenceParts {
                keyword,
                name,
                suffix: Cow::Borrowed(suffix),
            });
        }
    }

    parse_definition_reference_parts_slow(reference)
}

#[cold]
fn parse_definition_reference_parts_slow(reference: &str) -> Option<DefinitionReferenceParts<'_>> {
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

const FRAGMENT_BIT: u8 = 1;
const PLAIN_NAME_BIT: u8 = 2;

const fn fragment_table() -> [u8; 256] {
    const P: u8 = FRAGMENT_BIT | PLAIN_NAME_BIT;
    const F: u8 = FRAGMENT_BIT;
    // RFC 3986 fragment bytes (`F`) and plain unescaped JSON Pointer token bytes (`P`).
    // Row = high nibble (0x00..0xF0), col = low nibble (0x0..0xF).
    // 0x00..0x1F: control chars -> 0
    // 0x20..0x2F: SP ! " # $ % & ' ( ) * + , - . /
    //             0  P 0 0 P 0 P P P P P P P P P F
    // 0x30..0x3F: 0-9 : ; < = > ?
    //             P*10 P P 0 P 0 P
    // 0x40..0x4F: @ A-O -> P*16
    // 0x50..0x5F: P-Z [ \ ] ^ _ -> P*11 0 0 0 0 P
    // 0x60..0x6F: ` a-o -> 0 P*15
    // 0x70..0x7F: p-z { | } ~ DEL -> P*11 0 0 0 F 0
    [
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 0x00..0x0F
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 0x10..0x1F
        0, P, 0, 0, P, 0, P, P, P, P, P, P, P, P, P, F, // 0x20..0x2F
        P, P, P, P, P, P, P, P, P, P, P, P, 0, P, 0, P, // 0x30..0x3F
        P, P, P, P, P, P, P, P, P, P, P, P, P, P, P, P, // 0x40..0x4F
        P, P, P, P, P, P, P, P, P, P, P, 0, 0, 0, 0, P, // 0x50..0x5F
        0, P, P, P, P, P, P, P, P, P, P, P, P, P, P, P, // 0x60..0x6F
        P, P, P, P, P, P, P, P, P, P, P, 0, 0, 0, F, 0, // 0x70..0x7F
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 0x80..0x8F
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 0x90..0x9F
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 0xA0..0xAF
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 0xB0..0xBF
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 0xC0..0xCF
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 0xD0..0xDF
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 0xE0..0xEF
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 0xF0..0xFF
    ]
}

const FRAGMENT_TABLE: [u8; 256] = fragment_table();

/// Whether `byte` may appear unencoded in an RFC 3986 fragment: an
/// unreserved or sub-delimiter character, `:`, `@`, `/` or `?`.
#[inline]
fn is_unencoded_fragment_byte(byte: u8) -> bool {
    FRAGMENT_TABLE.get(usize::from(byte)).copied().unwrap_or(0) & FRAGMENT_BIT != 0
}

#[inline]
fn classify_def_rest(bytes: &[u8]) -> u8 {
    let (chunks, tail) = bytes.as_chunks::<8>();
    let mut acc = PLAIN_NAME_BIT | FRAGMENT_BIT;
    for &[b0, b1, b2, b3, b4, b5, b6, b7] in chunks {
        let f0 = FRAGMENT_TABLE.get(usize::from(b0)).copied().unwrap_or(0);
        let f1 = FRAGMENT_TABLE.get(usize::from(b1)).copied().unwrap_or(0);
        let f2 = FRAGMENT_TABLE.get(usize::from(b2)).copied().unwrap_or(0);
        let f3 = FRAGMENT_TABLE.get(usize::from(b3)).copied().unwrap_or(0);
        let f4 = FRAGMENT_TABLE.get(usize::from(b4)).copied().unwrap_or(0);
        let f5 = FRAGMENT_TABLE.get(usize::from(b5)).copied().unwrap_or(0);
        let f6 = FRAGMENT_TABLE.get(usize::from(b6)).copied().unwrap_or(0);
        let f7 = FRAGMENT_TABLE.get(usize::from(b7)).copied().unwrap_or(0);
        acc &= (f0 & f1) & (f2 & f3) & (f4 & f5) & (f6 & f7);
    }
    for &b in tail {
        acc &= FRAGMENT_TABLE.get(usize::from(b)).copied().unwrap_or(0);
    }
    acc
}

#[inline]
fn is_all_plain_def_name(bytes: &[u8]) -> bool {
    (classify_def_rest(bytes) & PLAIN_NAME_BIT) != 0
}

#[inline]
fn is_all_unencoded_fragment(bytes: &[u8]) -> bool {
    let (chunks, tail) = bytes.as_chunks::<8>();
    let mut acc = FRAGMENT_BIT;
    for &[b0, b1, b2, b3, b4, b5, b6, b7] in chunks {
        let f0 = FRAGMENT_TABLE.get(usize::from(b0)).copied().unwrap_or(0);
        let f1 = FRAGMENT_TABLE.get(usize::from(b1)).copied().unwrap_or(0);
        let f2 = FRAGMENT_TABLE.get(usize::from(b2)).copied().unwrap_or(0);
        let f3 = FRAGMENT_TABLE.get(usize::from(b3)).copied().unwrap_or(0);
        let f4 = FRAGMENT_TABLE.get(usize::from(b4)).copied().unwrap_or(0);
        let f5 = FRAGMENT_TABLE.get(usize::from(b5)).copied().unwrap_or(0);
        let f6 = FRAGMENT_TABLE.get(usize::from(b6)).copied().unwrap_or(0);
        let f7 = FRAGMENT_TABLE.get(usize::from(b7)).copied().unwrap_or(0);
        acc &= (f0 & f1) & (f2 & f3) & (f4 & f5) & (f6 & f7);
    }
    for &b in tail {
        acc &= FRAGMENT_TABLE.get(usize::from(b)).copied().unwrap_or(0);
    }
    acc != 0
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

const KEYWORD_CONTEXT_TABLE: [(&str, SchemaTraversalContext); 64] = {
    use SchemaTraversalContext::{Data, Ref, Schema, SchemaArray, SchemaMapValues};
    const E: (&str, SchemaTraversalContext) = ("", Data);
    [
        E,                                      // 0
        E,                                      // 1
        ("$ref", Ref),                          // 2
        E,                                      // 3
        ("anyOf", SchemaArray),                 // 4
        E,                                      // 5
        ("patternProperties", SchemaMapValues), // 6
        E,                                      // 7
        E,                                      // 8
        E,                                      // 9
        ("else", Schema),                       // 10
        E,                                      // 11
        ("definitions", SchemaMapValues),       // 12
        ("dependencies", SchemaMapValues),      // 13
        E,                                      // 14
        E,                                      // 15
        ("contains", Schema),                   // 16
        ("dependentSchemas", SchemaMapValues),  // 17
        E,                                      // 18
        ("contentSchema", Schema),              // 19
        E,                                      // 20
        E,                                      // 21
        E,                                      // 22
        E,                                      // 23
        ("unevaluatedItems", Schema),           // 24
        ("if", Schema),                         // 25
        ("oneOf", SchemaArray),                 // 26
        E,                                      // 27
        E,                                      // 28
        ("unevaluatedProperties", Schema),      // 29
        E,                                      // 30
        E,                                      // 31
        E,                                      // 32
        E,                                      // 33
        E,                                      // 34
        ("not", Schema),                        // 35
        E,                                      // 36
        E,                                      // 37
        E,                                      // 38
        E,                                      // 39
        E,                                      // 40
        ("properties", SchemaMapValues),        // 41
        ("prefixItems", SchemaArray),           // 42
        E,                                      // 43
        ("propertyNames", Schema),              // 44
        ("items", Schema),                      // 45
        E,                                      // 46
        ("additionalItems", Schema),            // 47
        ("allOf", SchemaArray),                 // 48
        E,                                      // 49
        E,                                      // 50
        E,                                      // 51
        ("additionalProperties", Schema),       // 52
        E,                                      // 53
        ("then", Schema),                       // 54
        E,                                      // 55
        E,                                      // 56
        E,                                      // 57
        E,                                      // 58
        E,                                      // 59
        ("$defs", SchemaMapValues),             // 60
        E,                                      // 61
        E,                                      // 62
        E,                                      // 63
    ]
};

/// Returns the traversal context for a JSON Schema keyword's value.
#[must_use]
#[inline]
pub fn schema_child_context_for_keyword(key: &str) -> SchemaTraversalContext {
    let bytes = key.as_bytes();
    let len = bytes.len();
    if !(2..=21).contains(&len) {
        return SchemaTraversalContext::Data;
    }
    let [b0, b1, ..] = bytes else {
        return SchemaTraversalContext::Data;
    };
    let Some(&last) = bytes.last() else {
        return SchemaTraversalContext::Data;
    };
    let idx = (usize::from(*b0)
        .wrapping_mul(29)
        .wrapping_add(usize::from(*b1).wrapping_mul(10))
        .wrapping_add(usize::from(last).wrapping_mul(25))
        .wrapping_add(len))
        & 63;
    if let Some(&(expected, context)) = KEYWORD_CONTEXT_TABLE.get(idx)
        && expected == key
    {
        context
    } else {
        SchemaTraversalContext::Data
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
    let Value::Object(object) = schema else {
        return;
    };
    if object.is_empty() {
        return;
    }
    if matches!(reference_siblings, ReferenceSiblings::Skip)
        && (!map_is_always_sorted()
            || object
                .keys()
                .next()
                .is_some_and(|first| first.as_str() <= "$ref"))
        && object.contains_key("$ref")
    {
        return;
    }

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
    let Value::Object(object) = schema else {
        return Ok(());
    };
    if object.is_empty() {
        return Ok(());
    }
    if matches!(reference_siblings, ReferenceSiblings::Skip)
        && (!map_is_always_sorted()
            || object
                .keys()
                .next()
                .is_some_and(|first| first.as_str() <= "$ref"))
        && object.contains_key("$ref")
    {
        return Ok(());
    }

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
