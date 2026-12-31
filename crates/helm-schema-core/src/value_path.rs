use std::borrow::Borrow;
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::fmt;
use std::hash::{BuildHasherDefault, Hash, Hasher};
use std::sync::{Arc, LazyLock};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

const MAX_INTERNED_PATHS: usize = 32_768;
const PATH_WY_SEED: u64 = 0x2d35_8dcc_aa6c_78a5;
const PATH_WY_S0: u64 = 0xa076_1d64_78bd_642f;
const PATH_WY_S1: u64 = 0xe703_7ed1_a0b4_28db;
const PATH_WY_S2: u64 = 0x8ebc_6af0_9c88_c6e3;

#[inline]
const fn path_wy_mix(a: u64, b: u64) -> u64 {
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
fn path_hash_bytes(seed: u64, bytes: &[u8]) -> u64 {
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if let (Some(&head), Some(&tail)) = (bytes.first_chunk::<8>(), bytes.last_chunk::<8>()) {
        if bytes.len() == 8 {
            return path_wy_mix(seed ^ u64::from_le_bytes(head), PATH_WY_S1 ^ 8);
        }
        if bytes.len() <= 16 {
            return path_wy_mix(
                seed ^ u64::from_le_bytes(head),
                PATH_WY_S1 ^ u64::from_le_bytes(tail) ^ len,
            );
        }
        let mut acc = seed;
        let (chunks, _) = bytes.as_chunks::<8>();
        for &arr in chunks {
            acc = path_wy_mix(acc ^ u64::from_le_bytes(arr), PATH_WY_S1);
        }
        return path_wy_mix(acc ^ u64::from_le_bytes(tail), PATH_WY_S2 ^ len);
    }
    if let (Some(&head), Some(&tail)) = (bytes.first_chunk::<4>(), bytes.last_chunk::<4>()) {
        let word =
            u64::from(u32::from_le_bytes(head)) | (u64::from(u32::from_le_bytes(tail)) << 32);
        return path_wy_mix(seed ^ word, PATH_WY_S1 ^ len);
    }
    if let (Some(&first), Some(&last)) = (bytes.first(), bytes.last()) {
        let mid = bytes.get(bytes.len() >> 1).copied().unwrap_or(0);
        let word = u64::from(first) | (u64::from(mid) << 8) | (u64::from(last) << 16);
        return path_wy_mix(seed ^ word, PATH_WY_S2 ^ len);
    }
    path_wy_mix(seed, PATH_WY_S0)
}

#[derive(Default)]
struct FastPathHasher(u64);

impl Hasher for FastPathHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        self.0 = path_hash_bytes(self.0 ^ PATH_WY_SEED, bytes);
    }

    #[inline]
    fn write_u8(&mut self, value: u8) {
        self.0 = (self.0 ^ u64::from(value)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
}

/// Key wrapper letting the thread-local intern set borrow `PathData::encoded`
/// without storing a duplicate `String`.
struct InternedPath(Arc<PathData>);

impl Borrow<str> for InternedPath {
    #[inline]
    fn borrow(&self) -> &str {
        self.0.encoded.as_str()
    }
}

impl PartialEq for InternedPath {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.0.encoded == other.0.encoded
    }
}

impl Eq for InternedPath {}

impl Hash for InternedPath {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.encoded.as_str().hash(state);
    }
}

#[derive(Default)]
struct PathInterner {
    entries: HashSet<InternedPath, BuildHasherDefault<FastPathHasher>>,
    scratch: String,
}

impl PathInterner {
    #[inline]
    fn get(&self, encoded: &str) -> Option<Arc<PathData>> {
        self.entries.get(encoded).map(|entry| Arc::clone(&entry.0))
    }

    fn insert(&mut self, data: &Arc<PathData>) {
        if self.entries.len() >= MAX_INTERNED_PATHS {
            self.entries.clear();
        }
        self.entries.insert(InternedPath(Arc::clone(data)));
    }
}

thread_local! {
    static PATH_INTERN: RefCell<PathInterner> = RefCell::default();
}

#[inline]
fn is_canonical_plain_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    if bytes.is_empty() || bytes.first() == Some(&b'.') || bytes.last() == Some(&b'.') {
        return false;
    }
    let mut prev_dot = false;
    for &byte in bytes {
        if byte == b'\\' {
            return false;
        }
        if byte == b'.' {
            if prev_dot {
                return false;
            }
            prev_dot = true;
        } else {
            prev_dot = false;
        }
    }
    true
}

/// A structural path beneath Helm's `.Values` root.
///
/// Segments are the semantic representation. Encoding is explicit because
/// dots and backslashes in literal keys must not become selector boundaries.
#[derive(Clone)]
pub struct ValuesPath {
    data: Arc<PathData>,
}

#[derive(Clone)]
struct PathData {
    segments: Vec<Segment>,
    encoded: String,
    hash: u64,
}

impl PathData {
    fn new(segments: Vec<Segment>) -> Self {
        let encoded = encode_segments(&segments);
        Self::from_parts(segments, encoded)
    }

    fn from_parts(segments: Vec<Segment>, encoded: String) -> Self {
        let hash = path_hash(&segments);
        Self {
            segments,
            encoded,
            hash,
        }
    }
}

fn build_and_intern(segments: Vec<Segment>, encoded: String) -> Arc<PathData> {
    if segments.is_empty() {
        return ValuesPath::default().data;
    }
    let data = Arc::new(PathData::from_parts(segments, encoded));
    let _ = PATH_INTERN.try_with(|cell| {
        if let Ok(mut intern) = cell.try_borrow_mut() {
            intern.insert(&data);
        }
    });
    data
}

impl Default for ValuesPath {
    fn default() -> Self {
        static EMPTY: LazyLock<Arc<PathData>> =
            LazyLock::new(|| Arc::new(PathData::new(Vec::new())));
        Self {
            data: Arc::clone(&EMPTY),
        }
    }
}

impl fmt::Debug for ValuesPath {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ValuesPath")
            .field("segments", &self.data.segments)
            .field("encoded", &self.data.encoded)
            .finish()
    }
}

impl Eq for ValuesPath {}

/// One structural component of a [`ValuesPath`].
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum Segment {
    /// A chart-authored mapping key, including a literal `*` key.
    Literal(String),
    /// Every member reached by a Helm `range`.
    EachMember,
}

impl PartialOrd for Segment {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Segment {
    fn cmp(&self, other: &Self) -> Ordering {
        if let (Self::Literal(left), Self::Literal(right)) = (self, other)
            && left != "*"
            && right != "*"
            && !left.as_bytes().contains(&b'\\')
            && !right.as_bytes().contains(&b'\\')
        {
            return left.cmp(right);
        }
        EncodedSegmentBytes::new(self).cmp(EncodedSegmentBytes::new(other))
    }
}

impl Segment {
    /// Returns the chart-authored key, or `None` for a member wildcard.
    #[must_use]
    pub fn literal(&self) -> Option<&str> {
        match self {
            Self::Literal(value) => Some(value),
            Self::EachMember => None,
        }
    }

    /// Reports whether this segment selects every ranged member.
    #[must_use]
    pub const fn is_each_member(&self) -> bool {
        matches!(self, Self::EachMember)
    }

    /// Encodes this segment for legacy string-based phase boundaries.
    #[must_use]
    pub fn encode_component(&self) -> String {
        match self {
            Self::Literal(value) if value == "*" => r"\*".to_string(),
            Self::Literal(value) => value.replace('\\', r"\\"),
            Self::EachMember => "*".to_string(),
        }
    }

    /// Decodes one component emitted by [`Self::encode_component`].
    #[must_use]
    pub fn from_encoded_component(encoded: &str) -> Self {
        if encoded == "*" {
            return Self::EachMember;
        }
        let mut literal = String::new();
        let mut characters = encoded.chars().peekable();
        while let Some(character) = characters.next() {
            if character == '\\'
                && characters
                    .peek()
                    .is_some_and(|next| matches!(next, '\\' | '*'))
            {
                if let Some(escaped) = characters.next() {
                    literal.push(escaped);
                }
            } else {
                literal.push(character);
            }
        }
        Self::Literal(literal)
    }
}

impl From<String> for Segment {
    fn from(value: String) -> Self {
        Self::Literal(value)
    }
}

impl From<&str> for Segment {
    fn from(value: &str) -> Self {
        Self::Literal(value.to_string())
    }
}

impl From<&Segment> for Segment {
    fn from(value: &Segment) -> Self {
        value.clone()
    }
}

impl ValuesPath {
    /// Parses the legacy escaped-dot path spelling into structural segments.
    #[must_use]
    pub fn parse(path: &str) -> Self {
        if path.is_empty() {
            return Self::default();
        }
        if is_canonical_plain_path(path) {
            if let Some(data) = PATH_INTERN
                .try_with(|cell| cell.try_borrow().ok().and_then(|intern| intern.get(path)))
                .ok()
                .flatten()
            {
                return Self { data };
            }
            let segments = path
                .split('.')
                .map(|part| {
                    if part == "*" {
                        Segment::EachMember
                    } else {
                        Segment::Literal(part.to_owned())
                    }
                })
                .collect();
            return Self {
                data: build_and_intern(segments, path.to_owned()),
            };
        }
        let mut segments = Vec::new();
        let mut segment = String::new();
        let mut escaped_star = false;
        let mut characters = path.chars().peekable();
        while let Some(character) = characters.next() {
            match character {
                '.' => {
                    push_parsed_segment(&mut segments, &mut segment, &mut escaped_star);
                }
                '\\' if segment.is_empty()
                    && characters.peek() == Some(&'e')
                    && characters.clone().nth(1).is_none_or(|next| next == '.') =>
                {
                    segments.push(Segment::Literal(String::new()));
                    characters.next();
                    characters.next();
                }
                '\\' if characters
                    .peek()
                    .is_some_and(|next| matches!(next, '.' | '\\' | '*')) =>
                {
                    if let Some(escaped) = characters.next() {
                        escaped_star |= escaped == '*';
                        segment.push(escaped);
                    }
                }
                _ => segment.push(character),
            }
        }
        push_parsed_segment(&mut segments, &mut segment, &mut escaped_star);
        if segments.is_empty() {
            return Self::default();
        }
        let encoded = encode_segments(&segments);
        Self {
            data: build_and_intern(segments, encoded),
        }
    }

    /// Constructs a path from literal structural segments.
    #[must_use]
    pub fn from_segments<I, S>(segments: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<Segment>,
    {
        let segments: Vec<Segment> = segments.into_iter().map(Into::into).collect();
        if segments.is_empty() {
            return Self::default();
        }
        let mut segments = Some(segments);
        let result = PATH_INTERN
            .try_with(|cell| {
                let mut intern = cell.try_borrow_mut().ok()?;
                let segs_ref = segments.as_ref()?;
                intern.scratch.clear();
                for (index, segment) in segs_ref.iter().enumerate() {
                    if index != 0 {
                        intern.scratch.push('.');
                    }
                    encode_segment(segment, &mut intern.scratch);
                }
                if let Some(data) = intern.get(intern.scratch.as_str()) {
                    return Some(data);
                }
                let encoded = intern.scratch.clone();
                let data = Arc::new(PathData::from_parts(segments.take()?, encoded));
                intern.insert(&data);
                Some(data)
            })
            .ok()
            .flatten();
        if let Some(data) = result {
            return Self { data };
        }
        Self {
            data: Arc::new(PathData::new(segments.unwrap_or_default())),
        }
    }

    /// Iterates structural segments from root to leaf.
    pub fn segments(&self) -> impl DoubleEndedIterator<Item = &Segment> + ExactSizeIterator {
        self.data.segments.iter()
    }

    /// Returns the structural segments from root to leaf as a slice.
    #[must_use]
    pub fn as_slice(&self) -> &[Segment] {
        &self.data.segments
    }

    /// Encodes the path in the stable escaped-dot wire spelling.
    #[must_use]
    pub fn encode(&self) -> String {
        self.data.encoded.clone()
    }

    /// Returns the strict structural parent, if this path is non-root.
    #[must_use]
    pub fn parent(&self) -> Option<Self> {
        let (last, parent) = self.data.segments.split_last()?;
        if parent.is_empty() {
            return Some(Self::default());
        }
        let last_encoded_len = encoded_segment_len(last);
        if let Some(prefix_len) = self.data.encoded.len().checked_sub(last_encoded_len + 1)
            && let Some(parent_encoded) = self.data.encoded.get(..prefix_len)
        {
            if let Some(data) = PATH_INTERN
                .try_with(|cell| {
                    cell.try_borrow()
                        .ok()
                        .and_then(|intern| intern.get(parent_encoded))
                })
                .ok()
                .flatten()
            {
                return Some(Self { data });
            }
            return Some(Self {
                data: build_and_intern(parent.to_vec(), parent_encoded.to_owned()),
            });
        }
        let encoded = encode_segments(parent);
        Some(Self {
            data: build_and_intern(parent.to_vec(), encoded),
        })
    }

    /// Appends one literal segment.
    pub fn push(&mut self, segment: impl Into<String>) {
        self.push_segment(Segment::Literal(segment.into()));
    }

    /// Appends the structural marker for every ranged member.
    pub fn push_each_member(&mut self) {
        self.push_segment(Segment::EachMember);
    }

    fn push_segment(&mut self, segment: Segment) {
        let mut segment = Some(segment);
        let result = PATH_INTERN
            .try_with(|cell| {
                let mut intern = cell.try_borrow_mut().ok()?;
                let seg_ref = segment.as_ref()?;
                intern.scratch.clear();
                intern.scratch.push_str(&self.data.encoded);
                if !self.data.segments.is_empty() {
                    intern.scratch.push('.');
                }
                encode_segment(seg_ref, &mut intern.scratch);
                if let Some(data) = intern.get(intern.scratch.as_str()) {
                    return Some(data);
                }
                let encoded = intern.scratch.clone();
                let mut segments = Vec::with_capacity(self.data.segments.len() + 1);
                segments.extend(self.data.segments.iter().cloned());
                if let Some(seg) = segment.take() {
                    segments.push(seg);
                }
                let data = Arc::new(PathData::from_parts(segments, encoded));
                intern.insert(&data);
                Some(data)
            })
            .ok()
            .flatten();
        if let Some(data) = result {
            self.data = data;
            return;
        }
        let Some(segment) = segment else {
            return;
        };
        let mut encoded = String::with_capacity(
            self.data.encoded.len()
                + encoded_segment_len(&segment)
                + usize::from(!self.data.segments.is_empty()),
        );
        encoded.push_str(&self.data.encoded);
        if !self.data.segments.is_empty() {
            encoded.push('.');
        }
        encode_segment(&segment, &mut encoded);
        let mut segments = Vec::with_capacity(self.data.segments.len() + 1);
        segments.extend(self.data.segments.iter().cloned());
        segments.push(segment);
        self.data = Arc::new(PathData::from_parts(segments, encoded));
    }

    /// Reports whether this path is a strict descendant of `ancestor`.
    #[must_use]
    pub fn is_descendant_of(&self, ancestor: &Self) -> bool {
        self.data.segments.len() > ancestor.data.segments.len()
            && self.data.segments.starts_with(&ancestor.data.segments)
    }

    /// The innermost ranged member this path reads, itself or a field of it.
    #[must_use]
    pub fn ranged_member(&self) -> Option<Self> {
        let last = self
            .data
            .segments
            .iter()
            .rposition(Segment::is_each_member)?;
        Some(Self::from_segments(
            self.data.segments.get(..=last)?.iter().cloned(),
        ))
    }

    /// Returns the collection path for a trailing member segment.
    #[must_use]
    pub fn item_parent(&self) -> Option<Self> {
        (self.data.segments.last() == Some(&Segment::EachMember))
            .then(|| self.parent())
            .flatten()
    }
}

fn push_parsed_segment(segments: &mut Vec<Segment>, segment: &mut String, escaped_star: &mut bool) {
    if segment.is_empty() {
        *escaped_star = false;
        return;
    }
    let segment = std::mem::take(segment);
    if segment == "*" && !*escaped_star {
        segments.push(Segment::EachMember);
    } else {
        segments.push(Segment::Literal(segment));
    }
    *escaped_star = false;
}

fn encode_segments(segments: &[Segment]) -> String {
    let mut encoded = String::new();
    for (index, segment) in segments.iter().enumerate() {
        if index != 0 {
            encoded.push('.');
        }
        encode_segment(segment, &mut encoded);
    }
    encoded
}

fn encoded_segment_len(segment: &Segment) -> usize {
    match segment {
        Segment::EachMember => 1,
        Segment::Literal(value) if value.is_empty() || value == "*" => 2,
        Segment::Literal(value) => {
            value.len()
                + value
                    .bytes()
                    .filter(|&byte| matches!(byte, b'.' | b'\\'))
                    .count()
        }
    }
}

fn encode_segment(segment: &Segment, encoded: &mut String) {
    match segment {
        Segment::EachMember => encoded.push('*'),
        Segment::Literal(value) if value.is_empty() => encoded.push_str(r"\e"),
        Segment::Literal(value) if value == "*" => encoded.push_str(r"\*"),
        Segment::Literal(value)
            if !value
                .as_bytes()
                .iter()
                .any(|&byte| matches!(byte, b'.' | b'\\')) =>
        {
            encoded.push_str(value);
        }
        Segment::Literal(value) => {
            for character in value.chars() {
                if matches!(character, '.' | '\\') {
                    encoded.push('\\');
                }
                encoded.push(character);
            }
        }
    }
}

fn path_hash(segments: &[Segment]) -> u64 {
    let mut hasher = DefaultHasher::new();
    segments.hash(&mut hasher);
    hasher.finish()
}

impl PartialEq for ValuesPath {
    fn eq(&self, other: &Self) -> bool {
        // The escaped spelling uniquely identifies the structural segments.
        Arc::ptr_eq(&self.data, &other.data)
            || (self.data.hash == other.data.hash && self.data.encoded == other.data.encoded)
    }
}

impl PartialOrd for ValuesPath {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ValuesPath {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        if Arc::ptr_eq(&self.data, &other.data) {
            return Ordering::Equal;
        }
        self.data.encoded.cmp(&other.data.encoded)
    }
}

enum EncodedSegmentBytes<'a> {
    EachMember(bool),
    LiteralStar(u8),
    Literal {
        bytes: &'a [u8],
        index: usize,
        escape_pending: bool,
    },
}

impl<'a> EncodedSegmentBytes<'a> {
    fn new(segment: &'a Segment) -> Self {
        match segment {
            Segment::EachMember => Self::EachMember(false),
            Segment::Literal(value) if value == "*" => Self::LiteralStar(0),
            Segment::Literal(value) => Self::Literal {
                bytes: value.as_bytes(),
                index: 0,
                escape_pending: false,
            },
        }
    }
}

impl Iterator for EncodedSegmentBytes<'_> {
    type Item = u8;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::EachMember(emitted) => {
                if *emitted {
                    None
                } else {
                    *emitted = true;
                    Some(b'*')
                }
            }
            Self::LiteralStar(index) => {
                let byte = b"\\*".get(usize::from(*index)).copied();
                *index += u8::from(byte.is_some());
                byte
            }
            Self::Literal {
                bytes,
                index,
                escape_pending,
            } => {
                let byte = *bytes.get(*index)?;
                if *escape_pending {
                    *escape_pending = false;
                    *index += 1;
                    return Some(byte);
                }
                if byte == b'\\' {
                    *escape_pending = true;
                    Some(b'\\')
                } else {
                    *index += 1;
                    Some(byte)
                }
            }
        }
    }
}

impl Hash for ValuesPath {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.data.hash.hash(state);
    }
}

impl Serialize for ValuesPath {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.data.encoded)
    }
}

impl<'de> Deserialize<'de> for ValuesPath {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        String::deserialize(deserializer).map(|path| Self::parse(&path))
    }
}

/// Joins structural `.Values` path segments into the contract path currency.
///
/// Dots and backslashes inside a segment are escaped so literal YAML keys
/// remain distinct from selector boundaries.
#[must_use]
pub fn join_value_path<I, S>(segments: I) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    ValuesPath::from_segments(
        segments
            .into_iter()
            .map(|segment| segment.as_ref().to_string()),
    )
    .encode()
}

/// Joins components previously emitted by [`Segment::encode_component`].
#[must_use]
pub fn join_encoded_value_path<I, S>(segments: I) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    ValuesPath::from_segments(
        segments
            .into_iter()
            .map(|segment| Segment::from_encoded_component(segment.as_ref())),
    )
    .encode()
}

/// Splits the contract `.Values` path currency into structural segments.
#[must_use]
pub fn split_value_path(path: &str) -> Vec<String> {
    Arc::unwrap_or_clone(ValuesPath::parse(path).data)
        .segments
        .into_iter()
        .map(|segment| match segment {
            Segment::Literal(value) => value,
            Segment::EachMember => "*".to_string(),
        })
        .collect()
}

/// Appends one structural segment to an encoded `.Values` path.
#[must_use]
pub fn append_value_path(path: &str, segment: &str) -> String {
    let mut path = ValuesPath::parse(path);
    path.push(segment);
    path.encode()
}

/// Appends one ranged-member segment to an encoded `.Values` path.
#[must_use]
pub fn append_each_member_value_path(path: &str) -> String {
    let mut path = ValuesPath::parse(path);
    path.push_each_member();
    path.encode()
}
