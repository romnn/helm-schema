//! Borrowed input relationships over frozen values, captures and heap members.
//!
//! Work is shared by every branch and member of a request.
//! Exhaustion preserves unknown coverage and never certifies a truncated result.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use ahash::AHashSet;
use helm_schema_core::{Guard, GuardValue, Predicate, PredicateMemo, ValuesPath};

use crate::losses::{Lost, LostPart};

use super::{
    Coverage, Datum, Field, FrozenValue, HeapVersion, InputBacking, Leaf, ObjectData, Remainder,
    Value, ValueNode, guard::RuntimeGuard, scalar_value::ScalarContent,
};
use crate::losses::lost;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DecodeFormat {
    Yaml,
    Json,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Decoder {
    YamlMap,
    YamlSequence,
    JsonMap,
    JsonSequence,
    JsonValue,
}

impl Decoder {
    fn format(self) -> DecodeFormat {
        match self {
            Self::YamlMap | Self::YamlSequence => DecodeFormat::Yaml,
            Self::JsonMap | Self::JsonSequence | Self::JsonValue => DecodeFormat::Json,
        }
    }

    pub(super) fn schema_type(self) -> Option<&'static str> {
        match self {
            Self::YamlMap | Self::JsonMap => Some("object"),
            Self::YamlSequence | Self::JsonSequence => Some("array"),
            Self::JsonValue => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum TextTransform {
    Truncate(i64),
    TrimPrefix(String),
    TrimSuffix(String),
    TrimAll(String),
    PathBase,
    PathDir,
    Upper,
    Lower,
    Replace {
        from: String,
        to: String,
    },
    /// The text before the first occurrence of a separator (`(split SEP text)._0`).
    Cut(String),
    /// The first match of a pattern in a text, or nothing (`regexFind PATTERN text`).
    RegexFind(String),
    /// `regexReplaceAll PATTERN text REPLACEMENT`, with `$` expansion in the replacement.
    RegexReplace {
        pattern: String,
        replacement: String,
    },
    /// A string round-tripped through `toYaml | fromYaml` or `toJson | fromJson`.
    ///
    /// Go's codecs replace invalid UTF-8 bytes (`>= 0x80`) with U+FFFD and YAML 1.1 normalizes
    /// U+0085 (NEL) to `\n`, so byte-for-byte equality is not claimed, while ASCII delimiters
    /// (`{`, `{{`) and emptiness are preserved identically.
    CodecRoundTrip,
}

impl TextTransform {
    /// Whether the edit maps each character independently of its neighbours, so it applies to a
    /// text part by part.
    pub(super) fn maps_characters(&self) -> bool {
        match self {
            Self::Upper | Self::Lower => true,
            Self::Replace { from, to: _ } => from.chars().count() == 1,
            Self::Truncate(_)
            | Self::TrimPrefix(_)
            | Self::TrimSuffix(_)
            | Self::TrimAll(_)
            | Self::PathBase
            | Self::PathDir
            | Self::Cut(_)
            | Self::RegexFind(_)
            | Self::RegexReplace {
                pattern: _,
                replacement: _,
            }
            | Self::CodecRoundTrip => false,
        }
    }

    pub(super) fn preimage(&self) -> Option<helm_schema_core::TextPreimage> {
        if !self.maps_characters() {
            return None;
        }
        let mut relation = helm_schema_core::TextPreimage::default();
        for byte in 0..=127 {
            let text = char::from(byte).to_string();
            let output = self.apply(&text, 4096)?;
            if text != output {
                relation.characters.insert(byte, output);
            }
        }
        Some(relation)
    }

    pub(super) fn apply(&self, text: &str, limit: usize) -> Option<String> {
        let output = match self {
            Self::Upper if text.is_ascii() && text.len() <= limit => text.to_uppercase(),
            Self::Lower if text.is_ascii() && text.len() <= limit => text.to_lowercase(),
            // Unbounded or non-ASCII case mapping and Go's regexp classes and expansion are not executed here.
            Self::Upper
            | Self::Lower
            | Self::RegexFind(_)
            | Self::RegexReplace {
                pattern: _,
                replacement: _,
            }
            | Self::CodecRoundTrip => return None,
            Self::Truncate(length) => {
                let width = usize::try_from(length.unsigned_abs()).ok()?;
                if *length < 0 {
                    text.get(text.len().saturating_sub(width)..)?
                } else {
                    text.get(..width.min(text.len()))?
                }
                .to_owned()
            }
            Self::TrimPrefix(prefix) => text.strip_prefix(prefix).unwrap_or(text).to_owned(),
            Self::TrimSuffix(suffix) => text.strip_suffix(suffix).unwrap_or(text).to_owned(),
            Self::TrimAll(cutset) => text
                .trim_matches(|character| cutset.contains(character))
                .to_owned(),
            Self::PathBase => posix_path_base(text),
            Self::PathDir => posix_path_dir(text),
            Self::Replace { from, to } => super::text::bounded_replace(text, from, to, limit)?,
            Self::Cut(separator) if separator.is_empty() => return None,
            Self::Cut(separator) => text.split(separator.as_str()).next()?.to_owned(),
        };
        (output.len() <= limit).then_some(output)
    }
}

/// Go `path.Base` semantics over slash-separated paths (Sprig `base`).
fn posix_path_base(path: &str) -> String {
    if path.is_empty() {
        return ".".to_owned();
    }
    let stripped = path.trim_end_matches('/');
    if stripped.is_empty() {
        return "/".to_owned();
    }
    stripped
        .rsplit_once('/')
        .map_or(stripped, |(_, base)| base)
        .to_owned()
}

/// Go `path.Dir` semantics over slash-separated paths (Sprig `dir`).
fn posix_path_dir(path: &str) -> String {
    let dir = path
        .rfind('/')
        .and_then(|index| path.get(..=index))
        .unwrap_or("");
    posix_path_clean(dir)
}

/// Go `path.Clean` semantics over slash-separated paths.
fn posix_path_clean(path: &str) -> String {
    if path.is_empty() {
        return ".".to_owned();
    }
    let rooted = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            if let Some(last) = parts.last()
                && *last != ".."
            {
                parts.pop();
            } else if !rooted {
                parts.push("..");
            }
        } else {
            parts.push(segment);
        }
    }
    if rooted {
        format!("/{}", parts.join("/"))
    } else if parts.is_empty() {
        ".".to_owned()
    } else {
        parts.join("/")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TextFormat {
    Value,
    String,
}

/// One executed operation, retained on its result's canonical origin.
/// An `Rc<HeapVersion>` wrapper compared by pointer identity for `ValueOperation`.
#[derive(Clone, Debug)]
pub(super) struct HeapHandle(pub(super) Rc<super::HeapVersion>);

impl PartialEq for HeapHandle {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for HeapHandle {}

impl std::hash::Hash for HeapHandle {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::ptr::hash(Rc::as_ptr(&self.0), state);
    }
}

/// An `Rc<Layers>` wrapper compared by pointer identity for `ValueOperation`.
#[derive(Clone, Debug)]
pub(super) struct LayersHandle(pub(super) Rc<super::layers::Layers>);

impl PartialEq for LayersHandle {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for LayersHandle {}

/// A selection from the collection frozen at the read. The two bindings of a merged
/// entry share the same decisions about which layer supplied it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Item {
    Index(usize),
    Any,
    MergedKey(Rc<super::merged::MergedMember>),
    MergedValue(Rc<super::merged::MergedMember>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LengthTests {
    pub(super) nonempty: Rc<super::FrozenTest>,
    /// For a nonempty split, whether it has at least two pieces.
    pub(super) multiple: Option<Rc<super::FrozenTest>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ValueOperation {
    Capability {
        decision: Rc<super::FrozenTest>,
    },
    Length(LengthTests),
    /// The names of a map's members, in no particular order.
    Keys,
    IntProgression {
        nonempty: Rc<super::FrozenTest>,
    },
    Decode(Decoder),
    DecodedMember(Decoder),
    DecodeCapture {
        decoder: Decoder,
        sealed: super::SnapshotId,
    },
    Format(TextFormat),
    Text(TextTransform),
    /// Any contiguous part of the source, possibly empty.
    Substring,
    /// The arbitrary string bound while checking a recursive call.
    StringParameter(super::SnapshotId),
    /// A string map whose entries are pieces of the source.
    SplitMap {
        separator: String,
    },
    SplitLiteral {
        separator: String,
    },
    Join {
        separator: String,
    },
    SplitSegment(helm_schema_core::SplitSegmentUse),
    Trim,
    Numeric(super::ScalarType),
    DecodedNumber,
    Descriptor {
        kind_only: bool,
    },
    Member(String),
    Item(Item),
    Copy,
    Pick(BTreeSet<String>),
    SequenceParts(SequencePartsPreservation),
    /// Contents of an anonymous value produced by merging `derivation.source` (frozen before
    /// the merge); sound as long as the merged value's reachable subtree is unchanged since
    /// `post_heap`.
    MergedParts {
        post_heap: HeapHandle,
    },
    /// Contents of a widened map-field join whose branches contained explicit values in
    /// `derivation.source.value` and/or layered remainders in `layers`; sound as long as no
    /// unknown write has occurred and every layer's reachable subtree is unchanged since its
    /// branch heap.
    JoinedParts {
        join_id: super::SnapshotId,
        unknown_writes: u64,
        input_path: Option<ValuesPath>,
        layers: Vec<(HeapHandle, LayersHandle)>,
    },
    /// A summary of several values, and what holds of the strings it covers.
    Summarized(Rc<super::string_contents::StringContents>),
}

impl ValueOperation {
    /// The loss a consumer that does not follow this derivation reports for its inputs.
    fn lost(&self) -> &'static Lost {
        match self {
            Self::Capability { decision: _ } => lost!(flat Capability),
            Self::Length(_) => lost!(flat Length),
            Self::Keys => lost!(flat Keys),
            Self::IntProgression { nonempty: _ } => lost!(flat Arithmetic),
            Self::Decode(_)
            | Self::DecodedMember(_)
            | Self::DecodeCapture {
                decoder: _,
                sealed: _,
            } => lost!(flat Decode),
            Self::Format(_) => lost!(flat Printf),
            Self::StringParameter(_) => lost!(HelperRecursion, CallDepth),
            Self::Text(_) | Self::Substring | Self::Trim => lost!(flat TextEdit),
            Self::SplitMap { separator: _ }
            | Self::SplitLiteral { separator: _ }
            | Self::SplitSegment(_) => {
                lost!(flat Split)
            }
            Self::Join { separator: _ } => lost!(flat Join),
            Self::Numeric(_) | Self::DecodedNumber => lost!(flat NumericCast),
            Self::Descriptor { kind_only: _ } => lost!(flat Descriptor),
            Self::Member(_) => lost!(flat FieldAccess),
            Self::Item(_) => lost!(flat Index),
            Self::Copy => lost!(flat DeepCopy),
            Self::Pick(_) => lost!(flat PickOmit),
            Self::MergedParts { post_heap: _ } => lost!(flat Merge),
            Self::JoinedParts {
                join_id: _,
                unknown_writes: _,
                input_path: _,
                layers: _,
            } => lost!(flat HeapJoin),
            Self::SequenceParts(_) => lost!(flat Concat),
            Self::Summarized(_) => lost!(flat LoopSummary),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum SequencePartsPreservation {
    #[default]
    SubsetOrTransformed,
    AllSlices,
    SliceAndItem,
}

#[derive(Clone, Debug)]
pub(super) struct Derivation {
    pub(super) source: FrozenValue,
    pub(super) operation: ValueOperation,
}

pub(super) struct IntProgression<'a> {
    pub(super) operands: &'a Value,
    nonempty: &'a Rc<super::FrozenTest>,
}

impl IntProgression<'_> {
    pub(super) fn is_proven_empty(&self) -> bool {
        self.nonempty.constant_outcome() == Some(false)
    }
}

impl Derivation {
    /// The text of which this value is one contiguous piece.
    pub(super) fn substring_source(&self) -> Option<&FrozenValue> {
        match &self.operation {
            ValueOperation::Substring | ValueOperation::SplitSegment(_) => Some(&self.source),
            ValueOperation::Item(_) => {
                let list = self.source.value.operation_preimage()?;
                matches!(
                    list.operation,
                    ValueOperation::SplitMap { separator: _ }
                        | ValueOperation::SplitLiteral { separator: _ }
                )
                .then_some(&list.source)
            }
            _ => None,
        }
    }

    pub(super) fn int_progression(&self) -> Option<IntProgression<'_>> {
        let ValueOperation::IntProgression { nonempty } = &self.operation else {
            return None;
        };
        Some(IntProgression {
            operands: &self.source.value,
            nonempty,
        })
    }

    pub(super) fn descriptor(&self, kind_only: bool) -> Option<&'static str> {
        self.int_progression()
            .map(|_| if kind_only { "slice" } else { "[]int" })
    }

    pub(super) fn nilness(&self) -> Option<bool> {
        self.int_progression().map(|_| false)
    }

    pub(super) fn truth_decision(&self) -> Option<&Rc<super::FrozenTest>> {
        match &self.operation {
            ValueOperation::Capability { decision } => Some(decision),
            ValueOperation::Length(tests) => Some(&tests.nonempty),
            _ => self
                .int_progression()
                .map(|progression| progression.nonempty),
        }
    }
}

impl PartialEq for Derivation {
    fn eq(&self, other: &Self) -> bool {
        self.operation == other.operation
            && Rc::ptr_eq(&self.source.heap, &other.source.heap)
            && self.source.value == other.source.value
    }
}
impl Eq for Derivation {}

impl Value {
    /// Borrows the executed operation even when its dependency is carried only by guards.
    pub(super) fn operation_preimage(&self) -> Option<&Derivation> {
        match self.node.as_ref() {
            ValueNode::Leaf(Leaf { datum: _, origin }) => origin.derivation.as_deref(),
            ValueNode::Select {
                decision: _,
                yes: _,
                no: _,
            } => None,
        }
    }

    pub(super) fn trim_source(&self) -> Option<&FrozenValue> {
        let edit = self.operation_preimage()?;
        (edit.operation == ValueOperation::Trim).then_some(&edit.source)
    }

    pub(super) fn derived(self, source: FrozenValue, operation: ValueOperation) -> Self {
        let inputs = source.inputs();
        self.derived_with_inputs(source, operation, inputs)
    }

    pub(super) fn derived_with_inputs(
        mut self,
        source: FrozenValue,
        operation: ValueOperation,
        inputs: BTreeSet<ValuesPath>,
    ) -> Self {
        if inputs.is_empty() && self.constant().is_some() {
            return self;
        }
        match Rc::make_mut(&mut self.node) {
            ValueNode::Leaf(Leaf { datum: _, origin }) => {
                if !inputs.is_empty() {
                    origin.lost.get_or_insert(operation.lost());
                }
                origin.influences.extend(inputs);
                origin.derivation = Some(Rc::new(Derivation { source, operation }));
            }
            ValueNode::Select {
                decision: _,
                yes,
                no,
            } => {
                *yes = yes.clone().derived_with_inputs(
                    source.clone(),
                    operation.clone(),
                    inputs.clone(),
                );
                *no = no.clone().derived_with_inputs(source, operation, inputs);
            }
        }
        self
    }
}

/// A borrowed step in the source preimage, ordered from output toward input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Preimage<'a> {
    Operation(&'a Derivation),
    Text(super::text::TextOperation<'a>),
    TemplateSource(&'a FrozenValue),
    Merged(Rc<super::merged::MergedMember>),
}

/// A serializer can print a whole input region or an assembled sequence.
#[derive(Clone, Debug)]
pub(crate) enum Source<'a> {
    Input(Cow<'a, ValuesPath>),
    Sequence(&'a FrozenValue),
}

impl PartialEq for Source<'_> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Input(a), Self::Input(b)) => a == b,
            (Self::Sequence(a), Self::Sequence(b)) => std::ptr::eq(*a, *b),
            _ => false,
        }
    }
}

impl Eq for Source<'_> {}

impl Source<'_> {
    pub(crate) fn path(&self) -> Option<&ValuesPath> {
        match self {
            Self::Input(path) => Some(path),
            Self::Sequence(_) => None,
        }
    }
}

/// A surviving input region at a relative output path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Relationship<'a> {
    pub(crate) condition: Predicate,
    pub(crate) source: Source<'a>,
    pub(crate) output_path: Vec<String>,
    pub(crate) omitted_members: BTreeSet<String>,
    /// A source occurrence within composed text; its enclosing placement is not yet proved.
    pub(crate) capture: Option<&'a FrozenValue>,
    pub(super) preimage: Vec<Preimage<'a>>,
}

/// Unknown coverage includes unproved relationships and exhausted requests.
///
/// `lost` names the losses behind `unknown` for reporting; equality ignores it.
#[derive(Clone, Debug)]
pub(crate) struct Relationships<'a> {
    pub(crate) known: Vec<Relationship<'a>>,
    pub(crate) unknown: Predicate,
    pub(crate) lost: Vec<LostPart<'a>>,
}

impl PartialEq for Relationships<'_> {
    fn eq(&self, other: &Self) -> bool {
        let Self {
            known,
            unknown,
            lost: _,
        } = self;
        *known == other.known && *unknown == other.unknown
    }
}
impl Eq for Relationships<'_> {}

impl<'a> Relationships<'a> {
    /// Wholly unknown coverage, lost at `lost`.
    fn lost(lost: &'static Lost) -> Self {
        Self {
            known: Vec::new(),
            unknown: Predicate::True,
            lost: crate::losses::parts(lost, None),
        }
    }

    /// No relationship and no unknown coverage.
    fn none() -> Self {
        Self {
            known: Vec::new(),
            unknown: Predicate::False,
            lost: Vec::new(),
        }
    }

    /// Widens to wholly unknown coverage, lost at `lost`.
    fn lose(&mut self, lost: &'static Lost) {
        self.unknown = Predicate::True;
        crate::losses::join_parts(&mut self.lost, crate::losses::parts(lost, None));
    }

    /// Re-encoding a printed sequence uses its bytes as a string.
    /// Its entries no longer occupy the outer serializer's item slots.
    fn consume_text(&mut self) {
        let before = self.known.len();
        self.known
            .retain(|arm| matches!(arm.source, Source::Input(_)));
        if self.known.len() != before {
            self.lose(lost!(flat Concat));
        }
    }

    /// Adds `more`'s losses to this view's.
    fn join_lost(&mut self, more: Vec<LostPart<'a>>) {
        crate::losses::join_parts(&mut self.lost, more);
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct SelectedDecision {
    id: u64,
    taken: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct NodeKey {
    heap: *const HeapVersion,
    value: *const ValueNode,
    members: Vec<String>,
    decisions: Vec<SelectedDecision>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RawFormatInput {
    pub(crate) condition: Predicate,
    pub(crate) path: ValuesPath,
}

struct RawFormatArm<'value> {
    condition: Predicate,
    value: &'value Value,
}

/// Whether a map still is what the decoder of an unreadable text returned: no field was written,
/// and no member was taken out of it that a later write could have changed.
fn is_unread_text(id: &super::ObjectId, heap: &HeapVersion) -> bool {
    let unwritten = heap.borrowed_object(id).is_some_and(|object| {
        matches!(
            &object.data,
            ObjectData::Map {
                fields,
                remainder: Remainder::Decoded {
                    decoder: Decoder::YamlMap,
                    source: _,
                },
            } if fields.is_empty()
        )
    });
    unwritten
        && heap.arena.upgrade().is_some_and(|arena| {
            arena.aggregate_summary.get().is_none()
                && arena
                    .copy_children
                    .borrow()
                    .range((id.clone(), String::new(), 0)..)
                    .take_while(|((parent, _, _), _)| parent == id)
                    .all(|(_, child)| !heap.has_allocated_object(child))
        })
}

/// Queries share a work budget across captures, branches, heap fields and claims.
/// No heap or derivation is copied into an independent provenance store.
pub(crate) struct RelationshipQuery<'a, 'inputs> {
    inputs: &'inputs BTreeMap<ValuesPath, InputBacking>,
    remaining: usize,
    limit: usize,
    predicates: &'inputs PredicateMemo,
    decisions: BTreeMap<u64, bool>,
    omission_depth: usize,
    /// Complete answers with the work their computation took; a hit charges that work.
    nodes: BTreeMap<NodeKey, (Relationships<'a>, usize)>,
    members: BTreeMap<MemberKey, (MemberPresence, usize)>,
}

/// Steps a search for the inputs of one map may take before the map counts as reading some.
const MAX_CONSTANT_MAP_WORK: usize = 256;

impl<'a, 'inputs> RelationshipQuery<'a, 'inputs> {
    pub(super) fn new(
        inputs: &'inputs BTreeMap<ValuesPath, InputBacking>,
        predicates: &'inputs PredicateMemo,
        limit: usize,
    ) -> Self {
        let limit = limit.min(1024);
        Self {
            inputs,
            remaining: limit,
            limit,
            predicates,
            decisions: BTreeMap::new(),
            omission_depth: 0,
            nodes: BTreeMap::new(),
            members: BTreeMap::new(),
        }
    }

    pub(crate) fn serialized_payload_contained(
        &self,
        value: &FrozenValue,
        budget: usize,
    ) -> Predicate {
        let mut remaining = budget;
        super::text_actions::serialized_payload_contained(
            value,
            self.inputs,
            self.predicates,
            &mut remaining,
        )
    }

    fn has_direct_input_path(&self, root: &Value) -> bool {
        let mut pending = vec![root];
        let mut seen = AHashSet::new();
        while let Some(value) = pending.pop() {
            if !seen.insert(Rc::as_ptr(&value.node)) {
                continue;
            }
            match value.node.as_ref() {
                ValueNode::Select {
                    decision: _,
                    yes,
                    no,
                } => {
                    pending.push(no);
                    pending.push(yes);
                }
                ValueNode::Leaf(Leaf { datum, origin }) => {
                    if self.direct_input_path(datum, origin).is_some() {
                        return true;
                    }
                }
            }
        }
        false
    }

    pub(crate) fn raw_format_inputs(&mut self, frozen: &FrozenValue) -> Vec<RawFormatInput> {
        let FrozenValue { value, heap } = frozen;
        if !self.has_direct_input_path(value) {
            return Vec::new();
        }
        let mut pending = vec![RawFormatArm {
            condition: Predicate::True,
            value,
        }];
        let mut inputs = Vec::new();
        let mut proofs = BTreeMap::new();
        let mut remaining = super::MAX_SCALAR_DISPATCH_STATES;
        while let Some(RawFormatArm { condition, value }) = pending.pop() {
            if condition == Predicate::False {
                continue;
            }
            match value.node.as_ref() {
                ValueNode::Select { decision, yes, no } => {
                    let Some([when_true, when_false]) = decision.certified_guards() else {
                        continue;
                    };
                    for (value, guard) in [(no, when_false), (yes, when_true)] {
                        pending.push(RawFormatArm {
                            condition: self
                                .predicates
                                .normalize(Predicate::all(vec![condition.clone(), guard.clone()])),
                            value,
                        });
                    }
                }
                ValueNode::Leaf(Leaf { datum, origin }) => {
                    if remaining == 0 {
                        return Vec::new();
                    }
                    remaining -= 1;
                    let path = self.direct_input_path(datum, origin);
                    if let Some(path) = path {
                        let guard = proofs
                            .entry(path.clone())
                            .or_insert_with(|| self.original_unchanged_guard(&path, heap))
                            .clone();
                        if let Some(guard) = guard {
                            let condition = if guard == Predicate::True {
                                condition
                            } else {
                                self.predicates
                                    .normalize(Predicate::all(vec![condition, guard]))
                            };
                            if condition != Predicate::False {
                                inputs.push(RawFormatInput { condition, path });
                            }
                        }
                    }
                }
            }
        }
        inputs
    }

    pub(super) fn fallback_source_path(
        &self,
        value: &Value,
        heap: &HeapVersion,
    ) -> Option<helm_schema_core::ValuesPath> {
        if let Some(path) = fallback_input_path(value) {
            return Some(path.clone());
        }
        let ValueNode::Leaf(Leaf {
            datum:
                Datum::Map {
                    target: Some(object),
                    view: _,
                },
            origin: _,
        }) = value.node.as_ref()
        else {
            return None;
        };
        if !matches!(heap.borrowed_object(object), Some(super::ObjectVersion {
            multiplicity: super::Multiplicity::Singleton,
            data: super::ObjectData::Map { fields, remainder: super::Remainder::Input },
            revision: _, strings: _ }) if fields.is_empty())
        {
            return None;
        }
        self.inputs
            .iter()
            .find_map(|(path, backing)| (backing.object == *object).then(|| path.clone()))
    }

    pub(super) fn direct_input_path(
        &self,
        datum: &Datum,
        origin: &super::Origin,
    ) -> Option<helm_schema_core::ValuesPath> {
        match datum {
            Datum::Scalar {
                go_type: _,
                content: Some(ScalarContent::Identity(path)),
            } => Some(path.clone()),
            Datum::Map {
                view: _,
                target: Some(object),
            } => self
                .inputs
                .iter()
                .find_map(|(path, backing)| (backing.object == *object).then(|| path.clone())),
            Datum::Scalar {
                go_type: _,
                content: None,
            }
            | Datum::Map {
                view: _,
                target: None,
            }
            | Datum::Unknown(super::UnknownValue {
                types: _,
                aliases: _,
            }) => origin.identity.clone(),
            Datum::Text(_)
            | Datum::Scalar {
                go_type: _,
                content:
                    Some(
                        ScalarContent::Literal(_)
                        | ScalarContent::RangeKey(_)
                        | ScalarContent::StringDomain {
                            pattern: _,
                            min_bytes: _,
                            max_bytes: _,
                        },
                    ),
            }
            | Datum::Sequence(_)
            | Datum::Strings(_)
            | Datum::Slot {
                backing: _,
                index: _,
            } => None,
        }
    }

    /// The exact condition under which the input tree at `path` is still unmodified in `heap`.
    pub(super) fn original_unchanged_guard(
        &mut self,
        path: &ValuesPath,
        heap: &HeapVersion,
    ) -> Option<Predicate> {
        let root = ValuesPath::default();
        self.inputs
            .get(&root)
            .and_then(|backing| heap.borrowed_object(&backing.object))?;
        let mut guards = Vec::new();
        let mut prefix = root;
        for segment in path.segments() {
            if !self.charge(1) {
                return None;
            }
            let key = segment.literal()?;
            if let Some(object) = self
                .inputs
                .get(&prefix)
                .and_then(|backing| heap.borrowed_object(&backing.object))
            {
                if object.multiplicity != super::Multiplicity::Singleton {
                    return None;
                }
                let ObjectData::Map { fields, remainder } = &object.data else {
                    return None;
                };
                if fields.contains_key(key) {
                    return None;
                }
                let guard = remainder_input_guard(remainder)?;
                push_unique_guard(&mut guards, guard);
            }
            prefix.push(key.to_owned());
        }
        let (omission_guard, omitted) = self.omissions_guarded(path, heap)?;
        if !omitted.is_empty() {
            return None;
        }
        push_unique_guard(&mut guards, omission_guard);
        let combined = Predicate::all(guards);
        combined.node_work(1024).is_some().then_some(combined)
    }

    /// Pulls a consumer's domain back across the slots selected at their recorded reads.
    pub(super) fn selected_requirements(
        &mut self,
        mut derivation: &'a Derivation,
        mut requirement: helm_schema_core::FailValueRequirement,
    ) -> Vec<(ValuesPath, Predicate, super::ConsumptionDomain)> {
        use helm_schema_core::FailValueRequirement;

        loop {
            requirement = match &derivation.operation {
                ValueOperation::Item(Item::Index(index)) => {
                    if index.checked_add(1).is_none_or(|slots| !self.charge(slots)) {
                        return Vec::new();
                    }
                    FailValueRequirement::AtIndex {
                        index: *index,
                        requirement: Box::new(requirement),
                    }
                }
                ValueOperation::Member(key) if self.charge(1) => FailValueRequirement::AtField {
                    key: key.clone(),
                    requirement: Box::new(requirement),
                },
                _ => return Vec::new(),
            };
            let Some(parent) = derivation.source.value.operation_preimage() else {
                break;
            };
            if !matches!(
                &parent.operation,
                ValueOperation::Member(_) | ValueOperation::Item(Item::Index(_))
            ) {
                break;
            }
            if !Rc::ptr_eq(&derivation.source.heap, &parent.source.heap) {
                return Vec::new();
            }
            derivation = parent;
        }
        let mut alternatives = Vec::new();
        for arm in self.value(&derivation.source, &[]).known {
            if !arm.output_path.is_empty()
                || !arm.omitted_members.is_empty()
                || arm.capture.is_some()
            {
                continue;
            }
            let source_kind = match &derivation.operation {
                ValueOperation::Item(_) => "array",
                ValueOperation::Member(_) => "object",
                _ => continue,
            };
            let preserves_slots = arm.preimage.iter().all(|step| match step {
                Preimage::Operation(op) => match &op.operation {
                    ValueOperation::Decode(format)
                    | ValueOperation::DecodeCapture {
                        decoder: format,
                        sealed: _,
                    } => format.schema_type().is_none_or(|kind| kind == source_kind),
                    ValueOperation::Copy => true,
                    _ => false,
                },
                Preimage::Text(text) => matches!(
                    text.term,
                    super::text::TextTerm::Json { .. } | super::text::TextTerm::Yaml { .. }
                ),
                Preimage::TemplateSource(_) | Preimage::Merged(_) => false,
            });
            if !preserves_slots || !structural_preimage(&arm.preimage) {
                continue;
            }
            let Source::Input(path) = arm.source else {
                continue;
            };
            let source = path.into_owned();
            if matches!(
                &requirement,
                FailValueRequirement::AtIndex { index: _, requirement }
                    if matches!(requirement.as_ref(),
                        FailValueRequirement::MemberHost { handled_kinds, complete_domain: true }
                            if handled_kinds.iter().all(|kind| kind == "null"))
            ) {
                // An integer key cannot index a values map. Indexing a string yields a byte,
                // and an array decoder's error slot is text. Neither can host a map consumer.
                alternatives.push((
                    source.clone(),
                    arm.condition.clone(),
                    super::ConsumptionDomain::Known {
                        preimage: FailValueRequirement::SchemaTypeEvenNull("array".to_owned()),
                        requires_presence: true,
                    },
                ));
            }
            alternatives.push((
                source,
                arm.condition,
                super::ConsumptionDomain::Known {
                    preimage: requirement.clone(),
                    requires_presence: false,
                },
            ));
        }
        alternatives
    }

    /// Runs one placement's query under its own allowance.
    ///
    /// The answer depends only on the query and the allowance: memo hits charge the work their
    /// computation took, so earlier placements neither starve nor subsidize later ones.
    pub(crate) fn with_allowance<T>(
        &mut self,
        allowance: usize,
        consume: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let saved = self.remaining;
        self.remaining = allowance.min(self.limit);
        let result = consume(self);
        self.remaining = saved;
        result
    }

    pub(super) fn built_list(
        &mut self,
        value: &FrozenValue,
        visit: impl FnMut(&ValuesPath, bool),
    ) -> Option<Predicate> {
        value.value.built_list(&mut self.remaining, visit)
    }

    pub(super) fn work(&self) -> usize {
        self.limit - self.remaining
    }
    fn charge(&mut self, cost: usize) -> bool {
        if let Some(rest) = self.remaining.checked_sub(cost) {
            self.remaining = rest;
            true
        } else {
            self.remaining = 0;
            false
        }
    }

    /// The bound that stops a step at `depth`; within the depth bound it charges `cost`.
    fn step_loss(&mut self, depth: usize, cost: usize) -> Option<&'static Lost> {
        if depth >= 128 {
            return Some(lost!(PlacementDepth, Depth));
        }
        (!self.charge(cost)).then_some(lost!(PlacementBudget, PlacementWork))
    }

    /// An empty member path requests the whole payload, including explicit surviving fields.
    #[tracing::instrument(skip_all, level = "debug", name = "input_relationship")]
    pub(crate) fn value(
        &mut self,
        frozen: &'a FrozenValue,
        members: &[String],
    ) -> Relationships<'a> {
        self.node(&frozen.value, &frozen.heap, members, 0)
    }

    /// Queries each exact (and overflowed certified-partial) output alternative as its own placement.
    pub(crate) fn placed_payload(
        &mut self,
        frozen: &'a FrozenValue,
        allowance: usize,
    ) -> Vec<Relationship<'a>> {
        if !matches!(frozen.value.node.as_ref(), ValueNode::Select { .. })
            || super::text::shared_projection(&frozen.value).is_some()
        {
            let view = self.with_allowance(allowance, |query| query.value(frozen, &[]));
            crate::losses::record_parts(&view.lost, || frozen.inputs());
            return view.known;
        }
        let mut budgets = [super::MAX_SCALAR_DISPATCH_STATES, 256];
        self.placed_payload_inner(
            &frozen.value,
            frozen,
            Predicate::True,
            allowance,
            &mut budgets,
            0,
        )
    }

    fn placed_payload_inner(
        &mut self,
        root: &'a Value,
        frozen: &'a FrozenValue,
        initial: Predicate,
        allowance: usize,
        budgets: &mut [usize; 2],
        common_depth: usize,
    ) -> Vec<Relationship<'a>> {
        let mut pending = vec![(initial, root)];
        let mut known = Vec::new();
        while let Some((condition, value)) = pending.pop() {
            let [primary_visits, common_visits] = budgets;
            let remaining_slot = if common_depth == 0 {
                primary_visits
            } else {
                common_visits
            };
            let Some(remaining) = remaining_slot.checked_sub(1) else {
                pending.push((condition, value));
                break;
            };
            *remaining_slot = remaining;
            if let ValueNode::Select { decision, yes, no } = value.node.as_ref()
                && super::text::shared_projection(value).is_none()
            {
                if Rc::ptr_eq(&yes.node, &no.node) {
                    pending.push((condition, yes));
                    continue;
                }
                if let Some([when_true, when_false]) = decision.certified_guards() {
                    let remainder = if decision.coverage == Coverage::Exact {
                        Predicate::False
                    } else {
                        self.predicates.normalize(Predicate::all(vec![
                            condition.clone(),
                            when_true.negated(),
                            when_false.negated(),
                        ]))
                    };
                    if remainder == Predicate::False {
                        for (branch, guard) in [(no, when_false), (yes, when_true)] {
                            let condition = self
                                .predicates
                                .normalize(Predicate::all(vec![condition.clone(), guard.clone()]));
                            if condition != Predicate::False {
                                pending.push((condition, branch));
                            }
                        }
                        continue;
                    }
                }
            }
            let (view, exhausted) = self.with_allowance(allowance, |query| {
                let view = query.node(value, &frozen.heap, &[], 0);
                let exhausted = query.remaining == 0;
                (view, exhausted)
            });
            if exhausted
                && let ValueNode::Select { decision, yes, no } = value.node.as_ref()
                && let Some([when_true, when_false]) = decision.certified_guards()
            {
                self.collect_common_branch_relationships(
                    (yes, no),
                    (when_true, when_false),
                    frozen,
                    &condition,
                    allowance,
                    budgets,
                    common_depth,
                    &mut known,
                );
                for (branch, guard) in [(no, when_false), (yes, when_true)] {
                    let condition = self
                        .predicates
                        .normalize(Predicate::all(vec![condition.clone(), guard.clone()]));
                    if condition != Predicate::False {
                        pending.push((condition, branch));
                    }
                }
                continue;
            }
            crate::losses::record_parts(&view.lost, || frozen.inputs());
            if condition == Predicate::True {
                known.extend(view.known);
                continue;
            }
            for mut arm in view.known {
                arm.condition = self
                    .predicates
                    .normalize(Predicate::all(vec![condition.clone(), arm.condition]));
                if arm.condition != Predicate::False {
                    known.push(arm);
                }
            }
        }
        if !pending.is_empty() && common_depth == 0 {
            crate::losses::record_with(lost!(PlacementAlternatives, Alternatives), || {
                frozen.inputs()
            });
            let _bound = tracing::debug_span!(
                target: "helm_schema_ir::counters",
                "placed_payload_visit_bound",
                pending = pending.len(),
            )
            .entered();
        }
        known
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "shares placed_payload_inner's branch pair, guards, budgets, and output collector without a single-use wrapper"
    )]
    fn collect_common_branch_relationships(
        &mut self,
        branches: (&'a Value, &'a Value),
        guards: (&Predicate, &Predicate),
        frozen: &'a FrozenValue,
        condition: &Predicate,
        allowance: usize,
        budgets: &mut [usize; 2],
        common_depth: usize,
        known: &mut Vec<Relationship<'a>>,
    ) {
        let (yes, no) = branches;
        let (when_true, when_false) = guards;
        let remainder = self.predicates.normalize(Predicate::all(vec![
            condition.clone(),
            when_true.negated(),
            when_false.negated(),
        ]));
        if remainder == Predicate::False {
            return;
        }
        crate::losses::record_with(lost!(UncertifiedChoice), || frozen.inputs());
        let [_, common_visits] = *budgets;
        if common_depth >= 4
            || common_visits == 0
            || has_no_known_relationship(yes, &mut 64)
            || has_no_known_relationship(no, &mut 64)
        {
            return;
        }
        let yes_common = self.placed_payload_inner(
            yes,
            frozen,
            remainder.clone(),
            allowance,
            budgets,
            common_depth + 1,
        );
        let [_, common_visits] = *budgets;
        if yes_common.is_empty() || common_visits == 0 {
            return;
        }
        let no_common = self.placed_payload_inner(
            no,
            frozen,
            remainder.clone(),
            allowance,
            budgets,
            common_depth + 1,
        );
        for left in &yes_common {
            for right in &no_common {
                known.extend(self.shared_relationship(left, right, &remainder));
            }
        }
    }

    /// The relationship both alternatives of a choice have while neither is known to be taken.
    /// Members only one of them omits may be missing, so neither one's demand on them is shared.
    fn shared_relationship(
        &self,
        left: &Relationship<'a>,
        right: &Relationship<'a>,
        remainder: &Predicate,
    ) -> Option<Relationship<'a>> {
        let Relationship {
            condition: left_condition,
            source,
            output_path,
            omitted_members,
            capture,
            preimage,
        } = left;
        let Relationship {
            condition: right_condition,
            source: right_source,
            output_path: right_output_path,
            omitted_members: right_omitted_members,
            capture: right_capture,
            preimage: right_preimage,
        } = right;
        if source != right_source
            || output_path != right_output_path
            || preimage != right_preimage
            || !same_capture(*capture, *right_capture)
        {
            return None;
        }
        let condition = self.predicates.normalize(Predicate::all(vec![
            remainder.clone(),
            left_condition.clone(),
            right_condition.clone(),
        ]));
        (condition != Predicate::False).then(|| Relationship {
            condition,
            source: source.clone(),
            output_path: output_path.clone(),
            omitted_members: omitted_members | right_omitted_members,
            capture: *capture,
            preimage: preimage.clone(),
        })
    }

    fn node(
        &mut self,
        value: &'a Value,
        heap: &'a Rc<HeapVersion>,
        members: &[String],
        depth: usize,
    ) -> Relationships<'a> {
        let key_cost = self.decisions.len()
            + members
                .iter()
                .map(|key| 1 + key.len().div_ceil(64))
                .sum::<usize>()
            + 1;
        if let Some(lost) = self.step_loss(depth, key_cost) {
            return Relationships::lost(lost);
        }
        let key = self.node_key(value, heap, members);
        if let Some((view, work)) = self.nodes.get(&key) {
            let (view, work) = (view.clone(), *work);
            if !self.charge(work) {
                return Relationships::lost(lost!(PlacementBudget, PlacementWork));
            }
            return view;
        }
        let before = self.remaining;
        let mut view = self.node_inner(value, heap, members, depth);
        let complete = self.remaining != 0;
        if self.charge(Self::copy_work(&view)) {
            if complete {
                self.nodes
                    .insert(key, (view.clone(), before - self.remaining));
            }
        } else {
            view.lose(lost!(PlacementBudget, PlacementWork));
        }
        view
    }

    fn path_work(path: &ValuesPath) -> usize {
        path.segments().fold(1_usize, |work, segment| {
            work.saturating_add(1 + segment.literal().map_or(0, |key| key.len().div_ceil(64)))
        })
    }

    fn copy_work(view: &Relationships<'_>) -> usize {
        view.known.iter().fold(1_usize, |work, arm| {
            work.saturating_add(
                1 + arm.preimage.len() + arm.output_path.len() + arm.omitted_members.len(),
            )
        })
    }

    fn node_inner(
        &mut self,
        value: &'a Value,
        heap: &'a Rc<HeapVersion>,
        members: &[String],
        depth: usize,
    ) -> Relationships<'a> {
        if let Some(lost) = self.step_loss(depth, 1) {
            return Relationships::lost(lost);
        }
        match value.node.as_ref() {
            ValueNode::Select {
                decision: _,
                yes,
                no,
            } if Rc::ptr_eq(&yes.node, &no.node) => self.node(yes, heap, members, depth + 1),
            ValueNode::Select { decision, yes, no } => {
                if let Some(text) = super::text::shared_projection(value) {
                    return self.text_relationships(text, members, depth);
                }
                self.choice(
                    decision,
                    |query| query.node(yes, heap, members, depth + 1),
                    |query| query.node(no, heap, members, depth + 1),
                )
            }
            // A map no input reaches, such as a table of presets, relates to none. An inventory
            // that runs out names the root, so a map too large to search takes the long way.
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Map {
                        view: _,
                        target: Some(_),
                    },
                origin: _,
            }) if FrozenValue::at(Rc::clone(heap), value.clone())
                .collect_inputs_with_budget(
                    true,
                    &mut super::work::WorkBudget::new(MAX_CONSTANT_MAP_WORK),
                )
                .is_empty() =>
            {
                Relationships::none()
            }
            ValueNode::Leaf(Leaf { datum, origin }) => {
                self.leaf(datum, origin, heap, members, depth)
            }
        }
    }

    fn leaf(
        &mut self,
        datum: &'a Datum,
        origin: &'a super::Origin,
        heap: &'a Rc<HeapVersion>,
        members: &[String],
        depth: usize,
    ) -> Relationships<'a> {
        if let Datum::Map {
            target: Some(id),
            view: _,
        } = datum
        {
            if members.is_empty()
                && let Some(derivation) = &origin.derivation
                && let ValueOperation::DecodeCapture { decoder: _, sealed } = derivation.operation
                && self.capture_tree_unchanged(id, heap, sealed)
            {
                return self.derivation(derivation, datum, heap, members, depth);
            }
            match heap.borrowed_object(id).map(|object| &object.data) {
                Some(ObjectData::Map {
                    fields: _,
                    remainder:
                        Remainder::Closed
                        | Remainder::Open
                        | Remainder::Decoded {
                            decoder: _,
                            source: _,
                        }
                        | Remainder::Input,
                }) => {}
                Some(ObjectData::Map {
                    fields,
                    remainder: Remainder::Layered(layers),
                }) => {
                    if let Some(view) = self
                        .leaf_layered_map(id, datum, origin, fields, layers, heap, members, depth)
                    {
                        return view;
                    }
                }
                _ => return Relationships::lost(lost!(UnknownObject)),
            }
        }
        self.leaf_body(datum, origin, heap, members, depth)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "helper split out of RelationshipQuery::leaf carries the leaf call frame"
    )]
    fn leaf_layered_map(
        &mut self,
        id: &'a super::ObjectId,
        datum: &'a Datum,
        origin: &'a super::Origin,
        fields: &'a super::ObjectFields,
        layers: &'a super::layers::Layers,
        heap: &'a Rc<HeapVersion>,
        members: &[String],
        depth: usize,
    ) -> Option<Relationships<'a>> {
        if let Some(source) = layers.shallow_source() {
            return Some(self.shallow_map(source, fields, heap, members, depth));
        }
        if let Some(source) = layers.deep_source() {
            return Some(self.deep_map(id, source, fields, heap, members, depth));
        }
        if let Some(guard) = layers.plain_input_guard() {
            if guard != Predicate::True {
                if !layers.has_merges()
                    && let super::layers::Base::Select {
                        decision,
                        yes,
                        no: _,
                        unknown_inputs: _,
                    } = &layers.base
                {
                    let yes_input = yes.is_plain_input();
                    return Some(self.choice(
                        decision,
                        |query| {
                            if yes_input {
                                query.leaf_body(datum, origin, heap, members, depth)
                            } else {
                                Relationships::lost(lost!(LayeredMap))
                            }
                        },
                        |query| {
                            if yes_input {
                                Relationships::lost(lost!(LayeredMap))
                            } else {
                                query.leaf_body(datum, origin, heap, members, depth)
                            }
                        },
                    ));
                }
                if layers.has_merges() {
                    let mut view = self.leaf_body(datum, origin, heap, members, depth);
                    if members.is_empty() && fields.is_empty() {
                        self.selected_members(heap, id, &mut view);
                    }
                    return Some(view);
                }
                return Some(Relationships::lost(lost!(LayeredMap)));
            }
            return None;
        }
        if let Some(path) = layers.decoded_input()
            && !layers.has_merges()
            && heap.decoded_copy_unchanged(id, || self.charge(1))
        {
            if origin.derivation.is_none()
                || matches!(
                    origin.derivation.as_deref().map(|d| &d.operation),
                    Some(ValueOperation::DecodeCapture { .. })
                )
            {
                return Some(self.decoded_input(path, fields, heap, members, depth));
            }
            return None;
        }
        let mut view = Relationships::lost(lost!(LayeredMap));
        if let Some((key, rest)) = members.split_first() {
            if let Some(field) = fields.get(key) {
                return Some(self.field(field, None, heap, rest, depth + 1));
            }
        } else {
            if layers.has_merges() && fields.is_empty() {
                self.selected_members(heap, id, &mut view);
            }
            self.overlay(&mut view, fields, None, heap, depth + 1);
        }
        Some(view)
    }

    fn decoded_input(
        &mut self,
        path: &'a ValuesPath,
        fields: &'a super::ObjectFields,
        heap: &'a Rc<HeapVersion>,
        members: &[String],
        depth: usize,
    ) -> Relationships<'a> {
        if let Some((key, rest)) = members.split_first() {
            if let Some(field) = fields.get(key) {
                return self.field(field, None, heap, rest, depth + 1);
            }
            let mut source = Cow::Borrowed(path);
            for segment in members {
                if !self.charge(1) || !self.charge(Self::path_work(&source)) {
                    return Relationships::lost(lost!(PlacementBudget, PlacementWork));
                }
                source.to_mut().push(segment.clone());
            }
            return Relationships {
                known: vec![Relationship {
                    condition: Predicate::True,
                    source: Source::Input(source),
                    output_path: Vec::new(),
                    omitted_members: BTreeSet::new(),
                    preimage: Vec::new(),
                    capture: None,
                }],
                unknown: Predicate::False,
                lost: Vec::new(),
            };
        }
        let condition = if fields.is_empty() {
            Predicate::True
        } else {
            Predicate::from(helm_schema_core::Guard::TypeIs {
                path: path.clone(),
                schema_type: "object".to_owned(),
            })
        };
        let mut view = Relationships {
            known: vec![Relationship {
                condition: condition.clone(),
                source: Source::Input(Cow::Borrowed(path)),
                output_path: Vec::new(),
                omitted_members: BTreeSet::new(),
                preimage: Vec::new(),
                capture: None,
            }],
            unknown: condition.negated(),
            lost: Vec::new(),
        };
        self.overlay(&mut view, fields, None, heap, depth + 1);
        view
    }

    fn selected_members(
        &mut self,
        heap: &Rc<HeapVersion>,
        id: &super::ObjectId,
        view: &mut Relationships<'a>,
    ) {
        let Some(merged) = self.merged_member(heap, id) else {
            return;
        };
        for source in merged.sources() {
            view.known.push(Relationship {
                source: Source::Input(Cow::Owned(source.clone())),
                condition: Predicate::True,
                output_path: Vec::new(),
                omitted_members: BTreeSet::new(),
                capture: None,
                preimage: vec![Preimage::Merged(Rc::clone(&merged))],
            });
        }
    }

    pub(super) fn merged_member(
        &mut self,
        heap: &Rc<HeapVersion>,
        id: &super::ObjectId,
    ) -> Option<Rc<super::merged::MergedMember>> {
        let member = super::State::selected_payload_member(heap, id)?;
        // The walk and the pristine checks share this query's remaining work.
        let budget = std::cell::Cell::new(self.remaining);
        let charge = || {
            let rest = budget.get().checked_sub(1);
            budget.set(rest.unwrap_or(0));
            rest.is_some()
        };
        let predicates = self.predicates;
        let merged = Rc::new(super::merged::MergedMember::new(
            member,
            |predicate| predicates.normalize(predicate),
            charge,
            |source| heap.input_children_pristine(source, charge),
        ));
        self.remaining = budget.get();
        (self.remaining > 0).then_some(merged)
    }

    fn leaf_body(
        &mut self,
        datum: &'a Datum,
        origin: &'a super::Origin,
        heap: &'a Rc<HeapVersion>,
        members: &[String],
        depth: usize,
    ) -> Relationships<'a> {
        if let Datum::Unknown(super::UnknownValue {
            types,
            aliases: super::Reach::Bounded(reach),
        }) = datum
            && !matches!(types, super::TypeCoverage::Scalar(_))
            && let Some(loss) = self.bounded_reach_loss(reach, heap)
        {
            return Relationships::lost(loss);
        }
        if let Datum::Text(text) = datum {
            return self.text_relationships(
                super::text::TextOperation { term: text.term() },
                members,
                depth,
            );
        }
        if let Datum::Map {
            target: Some(id),
            view: _,
        } = datum
            && let Some(object) = heap.borrowed_object(id)
            && let ObjectData::Map { fields, remainder } = &object.data
            && let Some((key, rest)) = members.split_first()
        {
            if let Some(field) = fields.get(key) {
                let own = remainder.own_member(heap.input_paths.get(id), key);
                return self.field(field, own.as_ref(), heap, rest, depth + 1);
            }
            if *remainder == Remainder::Closed && !fields.contains_key(key) {
                return Relationships::none();
            }
        }
        if let Some(path) = &origin.identity
            && let Some((key, rest)) = members.split_first()
            && let Some(object) = self
                .inputs
                .get(path)
                .and_then(|backing| heap.borrowed_object(&backing.object))
            && let ObjectData::Map { fields, remainder } = &object.data
            && let Some(field) = fields.get(key)
        {
            let own = remainder.own_member(Some(path), key);
            return self.field(field, own.as_ref(), heap, rest, depth + 1);
        }
        if let Some(derivation) = &origin.derivation
            && !matches!(derivation.operation, ValueOperation::DecodeCapture { .. })
        {
            return self.derivation(derivation, datum, heap, members, depth);
        }
        self.input(datum, origin, heap, members, depth)
    }

    /// The text that `value` was decoded from, if no map of it changed since.
    pub(super) fn decoded_text(&mut self, value: &'a FrozenValue) -> Option<&'a FrozenValue> {
        let FrozenValue { heap, value } = value;
        let mut decoded: Option<&FrozenValue> = None;
        let mut pending = vec![value];
        while let Some(value) = pending.pop() {
            if !self.charge(1) {
                return None;
            }
            let (id, derivation) = match value.node.as_ref() {
                ValueNode::Select {
                    decision: _,
                    yes,
                    no,
                } => {
                    pending.extend([yes, no]);
                    continue;
                }
                ValueNode::Leaf(Leaf {
                    datum:
                        Datum::Map {
                            target: Some(id),
                            view: _,
                        },
                    origin,
                }) => (id, origin.derivation.as_deref()?),
                ValueNode::Leaf(_) => return None,
            };
            let unchanged = match derivation.operation {
                ValueOperation::DecodeCapture {
                    decoder: Decoder::YamlMap,
                    sealed,
                } => self.capture_tree_unchanged(id, heap, sealed),
                ValueOperation::Decode(Decoder::YamlMap) => is_unread_text(id, heap),
                _ => false,
            };
            let one_text = decoded
                .replace(&derivation.source)
                .is_none_or(|text| Rc::ptr_eq(&text.value.node, &derivation.source.value.node));
            if !unchanged || !one_text {
                return None;
            }
        }
        decoded
    }

    fn capture_tree_unchanged(
        &mut self,
        root: &super::ObjectId,
        heap: &HeapVersion,
        sealed: super::SnapshotId,
    ) -> bool {
        let copy_children = heap.arena.upgrade();
        let mut seen = BTreeSet::new();
        let mut pending = vec![root.clone()];
        let mut values = Vec::new();
        while let Some(id) = pending.pop() {
            if !seen.insert(id.clone()) {
                continue;
            }
            if seen.len() > 128 || !self.charge(1) {
                return false;
            }
            let Some(super::ObjectVersion {
                revision,
                multiplicity,
                data,
                strings: _,
            }) = heap.borrowed_object(&id)
            else {
                return false;
            };
            if *multiplicity != super::Multiplicity::Singleton || revision.ordinal > sealed.ordinal
            {
                return false;
            }
            if let Some(arena) = &copy_children {
                if arena.aggregate_summary.get().is_some() {
                    return false;
                }
                let children = arena.copy_children.borrow();
                for ((parent, _, _), child) in children.range((id.clone(), String::new(), 0)..) {
                    if parent != &id {
                        break;
                    }
                    if heap.has_allocated_object(child) {
                        pending.push(child.clone());
                    }
                }
            }
            match data {
                ObjectData::Map { fields, remainder } => {
                    match remainder {
                        Remainder::Closed
                        | Remainder::Open
                        | Remainder::Decoded {
                            decoder: _,
                            source: _,
                        } => {}
                        Remainder::Layered(layers) if !layers.has_merges() => {}
                        Remainder::Input
                        | Remainder::Unknown { inputs: _ }
                        | Remainder::Layered(_) => return false,
                    }
                    let mut field_stack: Vec<&super::Field> = fields.values().collect();
                    while let Some(field) = field_stack.pop() {
                        match field {
                            super::Field::Present(value) => values.push(value),
                            super::Field::Select {
                                decision: _,
                                yes,
                                no,
                            } => {
                                field_stack.push(yes);
                                field_stack.push(no);
                            }
                            super::Field::Absent | super::Field::Unknown => {}
                        }
                    }
                }
                ObjectData::Strings(slots) => values.extend(slots.iter()),
                ObjectData::Opaque { reachable: _ }
                | ObjectData::Widened {
                    inputs: _,
                    reachable: _,
                } => return false,
            }
            if !self.drain_value_objects(&mut values, &mut pending) {
                return false;
            }
        }
        true
    }

    fn drain_value_objects(
        &mut self,
        values: &mut Vec<&Value>,
        pending: &mut Vec<super::ObjectId>,
    ) -> bool {
        while let Some(value) = values.pop() {
            if !self.charge(1) {
                return false;
            }
            match value.node.as_ref() {
                ValueNode::Select {
                    decision: _,
                    yes,
                    no,
                } => {
                    values.push(yes);
                    values.push(no);
                }
                ValueNode::Leaf(Leaf { datum, origin: _ }) => match datum {
                    Datum::Map {
                        target: Some(child),
                        view: _,
                    }
                    | Datum::Slot {
                        backing: child,
                        index: _,
                    } => pending.push(child.clone()),
                    Datum::Strings(slice) => pending.push(slice.backing.clone()),
                    Datum::Sequence(sequence) => {
                        let Some(items) = sequence.items() else {
                            return false;
                        };
                        values.extend(items.iter());
                    }
                    Datum::Scalar {
                        go_type: _,
                        content: _,
                    }
                    | Datum::Text(_)
                    | Datum::Map {
                        target: None,
                        view: _,
                    }
                    | Datum::Unknown(_) => {}
                },
            }
        }
        true
    }

    fn bounded_reach_loss(
        &mut self,
        reach: &super::ReachSet,
        heap: &HeapVersion,
    ) -> Option<&'static Lost> {
        for object in &reach.objects {
            if !self.charge(1) {
                return Some(lost!(PlacementBudget, PlacementWork));
            }
            if matches!(
                heap.borrowed_object(object).map(|object| &object.data),
                Some(ObjectData::Widened {
                    inputs: _,
                    reachable: _,
                })
            ) {
                return Some(lost!(WidenedObject));
            }
        }
        if reach.inputs.is_empty()
            || heap
                .arena
                .upgrade()
                .is_some_and(|arena| !arena.widened_input.get())
        {
            return None;
        }
        for prefix in &reach.inputs {
            if !self.charge(1) {
                return Some(lost!(PlacementBudget, PlacementWork));
            }
            let mut ancestor = ValuesPath::default();
            for segment in prefix.segments() {
                if !self.charge(1) {
                    return Some(lost!(PlacementBudget, PlacementWork));
                }
                if self
                    .inputs
                    .get(&ancestor)
                    .and_then(|backing| heap.borrowed_object(&backing.object))
                    .is_some_and(|object| {
                        matches!(
                            object.data,
                            ObjectData::Widened {
                                inputs: _,
                                reachable: _,
                            }
                        )
                    })
                {
                    return Some(lost!(WidenedObject));
                }
                let Some(key) = segment.literal() else {
                    break;
                };
                ancestor.push(key);
            }
            if let Some(backing) = self.inputs.get(prefix) {
                if !self.charge(1) {
                    return Some(lost!(PlacementBudget, PlacementWork));
                }
                if matches!(
                    heap.borrowed_object(&backing.object)
                        .map(|object| &object.data),
                    Some(ObjectData::Widened {
                        inputs: _,
                        reachable: _,
                    })
                ) {
                    return Some(lost!(WidenedObject));
                }
            }
            let mut first_child = prefix.clone();
            first_child.push("\0");
            for (_, backing) in self
                .inputs
                .range(first_child..)
                .take_while(|(candidate, _)| candidate.is_descendant_of(prefix))
            {
                if !self.charge(1) {
                    return Some(lost!(PlacementBudget, PlacementWork));
                }
                if matches!(
                    heap.borrowed_object(&backing.object)
                        .map(|object| &object.data),
                    Some(ObjectData::Widened {
                        inputs: _,
                        reachable: _,
                    })
                ) {
                    return Some(lost!(WidenedObject));
                }
            }
        }
        None
    }

    fn shallow_map(
        &mut self,
        source: &'a FrozenValue,
        fields: &'a super::ObjectFields,
        heap: &'a Rc<HeapVersion>,
        members: &[String],
        depth: usize,
    ) -> Relationships<'a> {
        if let Some((key, rest)) = members.split_first()
            && let Some(field) = fields.get(key)
        {
            return self.field(field, None, heap, rest, depth + 1);
        }
        let mut view = self.node(&source.value, &source.heap, members, depth + 1);
        if members.is_empty() && !self.overlay(&mut view, fields, None, heap, depth + 1) {
            return Relationships::lost(lost!(PlacementBudget, PlacementWork));
        }
        self.refresh_aliases(&mut view, |query, arm| {
            query.omissions_at_guarded(
                arm.source.path()?,
                heap,
                members.is_empty() && arm.output_path.is_empty(),
            )
        });
        view
    }

    fn deep_map(
        &mut self,
        id: &super::ObjectId,
        source: &'a FrozenValue,
        fields: &'a super::ObjectFields,
        heap: &'a Rc<HeapVersion>,
        members: &[String],
        depth: usize,
    ) -> Relationships<'a> {
        if let Some((key, rest)) = members.split_first()
            && let Some(field) = fields.get(key)
        {
            return self.field(field, None, heap, rest, depth + 1);
        }
        let mut exhausted = false;
        if !heap.deep_copy_children_unchanged(id, || {
            exhausted = !self.charge(1);
            !exhausted
        }) {
            return Relationships::lost(if exhausted {
                lost!(PlacementBudget, PlacementWork)
            } else {
                lost!(LayeredMap)
            });
        }
        let mut view = self.node(&source.value, &source.heap, members, depth + 1);
        if members.is_empty() && !self.overlay(&mut view, fields, None, heap, depth + 1) {
            return Relationships::lost(lost!(PlacementBudget, PlacementWork));
        }
        view
    }

    fn derivation(
        &mut self,
        derivation: &'a Derivation,
        datum: &'a Datum,
        heap: &'a Rc<HeapVersion>,
        members: &[String],
        depth: usize,
    ) -> Relationships<'a> {
        if matches!(
            derivation.operation,
            ValueOperation::SplitLiteral { separator: _ }
        ) || !members.is_empty()
            && matches!(derivation.operation, ValueOperation::SplitSegment(_))
        {
            return Relationships::lost(lost!(SplitText));
        }
        if let ValueOperation::Pick(_) = &derivation.operation {
            return self.pick(datum, heap, members, depth);
        }
        if matches!(
            derivation.operation,
            ValueOperation::SequenceParts(_)
                | ValueOperation::IntProgression { nonempty: _ }
                | ValueOperation::MergedParts { post_heap: _ }
                | ValueOperation::JoinedParts {
                    join_id: _,
                    unknown_writes: _,
                    input_path: _,
                    layers: _,
                }
                | ValueOperation::Substring
                | ValueOperation::StringParameter(_)
                | ValueOperation::SplitMap { separator: _ }
                | ValueOperation::Join { separator: _ }
                | ValueOperation::DecodedMember(_)
                | ValueOperation::Summarized(_)
                | ValueOperation::Item(_)
        ) {
            return Relationships::lost(derivation.operation.lost());
        }
        let mut requested = members.to_vec();
        if let ValueOperation::Member(key) = &derivation.operation {
            requested.insert(0, key.clone());
        }
        let mut view = self.node(
            &derivation.source.value,
            &derivation.source.heap,
            &requested,
            depth + 1,
        );
        if matches!(derivation.operation, ValueOperation::Member(_))
            || derivation.operation == ValueOperation::Copy && matches!(datum, Datum::Unknown(_))
        {
            self.refresh_aliases(&mut view, |query, arm| {
                query.omissions_guarded(arm.source.path()?, heap)
            });
        }
        if !self.charge(Self::copy_work(&view)) {
            return Relationships::lost(lost!(PlacementBudget, PlacementWork));
        }
        if derivation.operation != ValueOperation::Copy {
            view.consume_text();
        }
        for arm in &mut view.known {
            arm.preimage.insert(0, Preimage::Operation(derivation));
        }
        if members.is_empty()
            && !matches!(derivation.operation, ValueOperation::DecodeCapture { .. })
            && let Datum::Map {
                target: Some(id),
                view: _,
            } = datum
            && let Some(object) = heap.borrowed_object(id)
            && let ObjectData::Map {
                fields,
                remainder: _,
            } = &object.data
        {
            self.overlay(&mut view, fields, None, heap, depth + 1);
        }
        view
    }

    fn refresh_aliases(
        &mut self,
        view: &mut Relationships<'a>,
        omissions: impl Fn(&mut Self, &Relationship<'a>) -> Option<(Predicate, BTreeSet<String>)>,
    ) {
        let mut lost = Vec::new();
        view.known.retain_mut(|arm| {
            let Some((region_guard, omitted)) = omissions(self, arm) else {
                lost.push(lost!(AliasOmission));
                return false;
            };
            if region_guard != Predicate::True {
                arm.condition = self.predicates.normalize(Predicate::all(vec![
                    arm.condition.clone(),
                    region_guard.clone(),
                ]));
                view.unknown = self.predicates.normalize(Predicate::Or(vec![
                    view.unknown.clone(),
                    region_guard.negated(),
                ]));
                crate::losses::join_parts(
                    &mut view.lost,
                    crate::losses::parts(lost!(AliasOmission), None),
                );
                if arm.condition == Predicate::False {
                    return false;
                }
            }
            arm.omitted_members.extend(omitted);
            if !arm.omitted_members.is_empty() {
                let Some(path) = arm.source.path() else {
                    lost.push(lost!(AliasOmission));
                    return false;
                };
                let mapping = Predicate::from(helm_schema_core::Guard::TypeIs {
                    path: path.clone(),
                    schema_type: "object".to_owned(),
                });
                arm.condition = self
                    .predicates
                    .normalize(Predicate::all(vec![arm.condition.clone(), mapping.clone()]));
                view.unknown = self
                    .predicates
                    .normalize(Predicate::Or(vec![view.unknown.clone(), mapping.negated()]));
            }
            true
        });
        for lost in lost {
            view.lose(lost);
        }
    }

    fn pick(
        &mut self,
        datum: &'a Datum,
        heap: &'a Rc<HeapVersion>,
        members: &[String],
        depth: usize,
    ) -> Relationships<'a> {
        let Datum::Map {
            target: Some(id),
            view: _,
        } = datum
        else {
            return Relationships::lost(lost!(UnknownObject));
        };
        let Some(object) = heap.borrowed_object(id) else {
            return Relationships::lost(lost!(UnknownObject));
        };
        let ObjectData::Map {
            fields,
            remainder: _,
        } = &object.data
        else {
            return Relationships::lost(lost!(UnknownObject));
        };
        if let Some((key, rest)) = members.split_first() {
            return fields.get(key).map_or_else(Relationships::none, |field| {
                self.field(field, None, heap, rest, depth + 1)
            });
        }
        let mut view = Relationships::none();
        self.overlay(&mut view, fields, None, heap, depth + 1);
        view
    }

    fn input_path(
        &mut self,
        datum: &'a Datum,
        origin: &'a super::Origin,
    ) -> Option<Cow<'a, ValuesPath>> {
        origin
            .identity
            .as_ref()
            .or(match datum {
                Datum::Scalar {
                    content: Some(super::scalar_value::ScalarContent::Identity(path)),
                    go_type: _,
                } => Some(path),
                _ => None,
            })
            .map(Cow::Borrowed)
            .or_else(|| {
                let Datum::Map {
                    target: Some(id),
                    view: _,
                } = datum
                else {
                    return None;
                };
                for path in &origin.influences {
                    if !self.charge(1) {
                        return None;
                    }
                    if self
                        .inputs
                        .get(path)
                        .is_some_and(|backing| &backing.object == id)
                    {
                        return Some(Cow::Borrowed(path));
                    }
                }
                None
            })
    }

    fn input(
        &mut self,
        datum: &'a Datum,
        origin: &'a super::Origin,
        heap: &'a Rc<HeapVersion>,
        members: &[String],
        depth: usize,
    ) -> Relationships<'a> {
        let path = self.input_path(datum, origin);
        if self.remaining == 0 {
            return Relationships::lost(lost!(PlacementBudget, PlacementWork));
        }
        let mut view = Relationships::none();
        // A non-map input keeps its scalar value across writes to the backing region.
        // Arrays may still contain mutable members.
        let scalar_copy = members.is_empty()
            && matches!(
                datum,
                Datum::Unknown(super::UnknownValue {
                    types: super::TypeCoverage::InputNonMap,
                    aliases: _,
                })
            );
        if let Some(path) = &path {
            let Some(source) = self.input_member(path.clone(), members) else {
                return Relationships::lost(lost!(PlacementBudget, PlacementWork));
            };
            view = self.input_region(source, scalar_copy, heap);
            if self.remaining == 0 {
                return view;
            }
        }
        if members.is_empty()
            && let Datum::Map {
                target: Some(id),
                view: _,
            } = datum
            && let Some(object) = heap.borrowed_object(id)
            && let ObjectData::Map { fields, remainder } = &object.data
        {
            if path.is_none() && *remainder != Remainder::Closed {
                view.lose(lost!(OpenMap));
            }
            let own = (*remainder == Remainder::Input)
                .then(|| heap.input_paths.get(id))
                .flatten();
            self.overlay(&mut view, fields, own, heap, depth + 1);
            return view;
        }
        if path.is_none()
            && !matches!(
                datum,
                Datum::Scalar {
                    content: Some(super::scalar_value::ScalarContent::Literal(_)),
                    go_type: _
                } | Datum::Map {
                    target: None,
                    view: _
                }
            )
        {
            // The leaf's influences reach this placement without lineage.
            view.unknown = Predicate::True;
            let lost = origin.lost.unwrap_or(lost!(UnlabeledInfluence));
            view.join_lost(crate::losses::read_parts(
                lost,
                Some(&origin.influences),
                origin.read.as_ref(),
            ));
        }
        view
    }

    fn input_member(
        &mut self,
        mut path: Cow<'a, ValuesPath>,
        members: &[String],
    ) -> Option<Cow<'a, ValuesPath>> {
        for key in members {
            if !self.charge(1) || !self.charge(Self::path_work(&path)) {
                return None;
            }
            path.to_mut().push(key.clone());
        }
        Some(path)
    }

    /// The input at `source` without the members written or removed since.
    fn input_region(
        &mut self,
        source: Cow<'a, ValuesPath>,
        scalar_copy: bool,
        heap: &'a Rc<HeapVersion>,
    ) -> Relationships<'a> {
        let mut view = Relationships::none();
        let omitted = if scalar_copy {
            self.scalar_or_unmutated_array_condition(&source, heap)
                .map(|condition| (condition, BTreeSet::new()))
        } else {
            self.omissions_guarded(&source, heap)
        };
        let Some((region_guard, omitted_members)) = omitted else {
            view.lose(lost!(AliasOmission));
            return view;
        };
        if !self.charge(1) {
            return Relationships::lost(lost!(PlacementBudget, PlacementWork));
        }
        if region_guard != Predicate::True {
            view.join_lost(crate::losses::parts(lost!(AliasOmission), None));
        }
        let condition = if omitted_members.is_empty() {
            region_guard
        } else {
            let mapping = Predicate::from(helm_schema_core::Guard::TypeIs {
                path: source.as_ref().clone(),
                schema_type: "object".to_owned(),
            });
            self.predicates
                .normalize(Predicate::all(vec![region_guard, mapping]))
        };
        view.unknown = condition.negated();
        if condition != Predicate::False {
            view.known.push(Relationship {
                condition,
                source: Source::Input(source),
                output_path: Vec::new(),
                omitted_members,
                preimage: Vec::new(),
                capture: None,
            });
        }
        view
    }

    /// Puts the written `fields` over `view`; `own` is the input whose unwritten members they cover.
    fn overlay(
        &mut self,
        view: &mut Relationships<'a>,
        fields: &'a super::ObjectFields,
        own: Option<&ValuesPath>,
        heap: &'a Rc<HeapVersion>,
        depth: usize,
    ) -> bool {
        for (key, field) in fields {
            if !self.charge(1 + key.len().div_ceil(64) + Self::copy_work(view)) {
                view.lose(lost!(PlacementBudget, PlacementWork));
                return false;
            }
            view.known
                .retain(|arm| arm.output_path.first() != Some(key));
            for arm in &mut view.known {
                if arm.output_path.is_empty() {
                    arm.omitted_members.insert(key.clone());
                }
            }
            let own = Remainder::Input.own_member(own, key);
            let mut member = self.field(field, own.as_ref(), heap, &[], depth + 1);
            for arm in &mut member.known {
                arm.output_path.insert(0, key.clone());
            }
            view.known.extend(member.known);
            if member.unknown != Predicate::False {
                view.join_lost(member.lost);
            }
            view.unknown = self
                .predicates
                .normalize(Predicate::Or(vec![view.unknown.clone(), member.unknown]));
        }
        true
    }

    /// `own` is the input member the field still holds where no write to it is known.
    fn field(
        &mut self,
        field: &'a Field,
        own: Option<&ValuesPath>,
        heap: &'a Rc<HeapVersion>,
        members: &[String],
        depth: usize,
    ) -> Relationships<'a> {
        if let Some(lost) = self.step_loss(depth, 1) {
            return Relationships::lost(lost);
        }
        match field {
            Field::Absent => Relationships::none(),
            Field::Unknown => {
                let Some(own) = own else {
                    return Relationships::lost(lost!(UnknownField));
                };
                self.input_member(Cow::Owned(own.clone()), members)
                    .map_or_else(
                        || Relationships::lost(lost!(PlacementBudget, PlacementWork)),
                        |source| self.input_region(source, false, heap),
                    )
            }
            Field::Present(value) => self.node(value, heap, members, depth + 1),
            Field::Select { decision, yes, no } => self.choice(
                decision,
                |query| query.field(yes, own, heap, members, depth + 1),
                |query| query.field(no, own, heap, members, depth + 1),
            ),
        }
    }

    fn choice(
        &mut self,
        decision: &super::FrozenTest,
        yes: impl FnOnce(&mut Self) -> Relationships<'a>,
        no: impl FnOnce(&mut Self) -> Relationships<'a>,
    ) -> Relationships<'a> {
        if let Some(taken) = self.decisions.get(&decision.id) {
            return if *taken { yes(self) } else { no(self) };
        }
        if !self.charge(3) {
            return Relationships::lost(lost!(PlacementBudget, PlacementWork));
        }
        self.decisions.insert(decision.id, true);
        let yes = yes(self);
        self.decisions.insert(decision.id, false);
        let no = no(self);
        self.decisions.remove(&decision.id);
        let Some([when_true, when_false]) = decision.certified_guards() else {
            let mut view = self.common(&yes, &no, Predicate::True);
            view.join_lost(crate::losses::parts(lost!(UncertifiedChoice), None));
            view.join_lost(yes.lost);
            view.join_lost(no.lost);
            return view;
        };
        let remainder = if decision.coverage == Coverage::Exact {
            Predicate::False
        } else {
            self.predicates.normalize(Predicate::all(vec![
                when_true.negated(),
                when_false.negated(),
            ]))
        };
        let mut view = if remainder == Predicate::False {
            Relationships::none()
        } else {
            let mut view = self.common(&yes, &no, remainder);
            view.join_lost(crate::losses::parts(lost!(UncertifiedChoice), None));
            view
        };
        for (branch, guard) in [(yes, when_true), (no, when_false)] {
            if *guard == Predicate::False {
                continue;
            }
            for mut arm in branch.known {
                if !self.charge(1) {
                    view.lose(lost!(PlacementBudget, PlacementWork));
                    return view;
                }
                arm.condition = self
                    .predicates
                    .normalize(Predicate::all(vec![guard.clone(), arm.condition]));
                if arm.condition != Predicate::False {
                    if let Some(existing) = view.known.iter_mut().find(|existing| {
                        existing.source == arm.source
                            && existing.output_path == arm.output_path
                            && existing.omitted_members == arm.omitted_members
                            && existing.preimage == arm.preimage
                            && same_capture(existing.capture, arm.capture)
                    }) {
                        existing.condition = self.predicates.normalize(Predicate::Or(vec![
                            existing.condition.clone(),
                            arm.condition,
                        ]));
                    } else {
                        view.known.push(arm);
                    }
                }
            }
            if branch.unknown != Predicate::False {
                view.join_lost(branch.lost);
            }
            view.unknown = self.predicates.normalize(Predicate::Or(vec![
                view.unknown,
                Predicate::all(vec![guard.clone(), branch.unknown]),
            ]));
        }
        view
    }

    fn common(
        &mut self,
        yes: &Relationships<'a>,
        no: &Relationships<'a>,
        remainder: Predicate,
    ) -> Relationships<'a> {
        let mut view = Relationships {
            known: Vec::new(),
            unknown: remainder,
            lost: Vec::new(),
        };
        for left in &yes.known {
            for right in &no.known {
                if !self.charge(1 + left.preimage.len() + right.preimage.len()) {
                    return view;
                }
                view.known
                    .extend(self.shared_relationship(left, right, &view.unknown));
            }
        }
        view
    }

    fn text_relationships(
        &mut self,
        text: super::text::TextOperation<'a>,
        members: &[String],
        depth: usize,
    ) -> Relationships<'a> {
        let mut view = self.text(text.term, members, depth + 1);
        if !self.charge(Self::copy_work(&view)) {
            return Relationships::lost(lost!(PlacementBudget, PlacementWork));
        }
        for arm in &mut view.known {
            let repeated_capture = arm.capture.is_none()
                && matches!(
                    (text.term, arm.preimage.first()),
                    (super::text::TextTerm::Capture { graph: _, strip_marker: outer }, Some(Preimage::Text(inner)))
                        if matches!(inner.term, super::text::TextTerm::Capture { graph: _, strip_marker: inner } if outer == inner)
                );
            if !repeated_capture {
                arm.preimage.insert(0, Preimage::Text(text));
            }
        }
        view
    }

    /// Without an action, tpl returns its source up to marker removal.
    /// The caller still has to prove containment of the serialized input.
    fn unchanged_template_source(&mut self, source: &FrozenValue) -> Option<Predicate> {
        let clean = super::text_actions::action_free(
            source,
            self.inputs,
            self.predicates,
            &mut self.remaining,
        );
        (clean != Predicate::False && !clean.contains_approximation()).then_some(clean)
    }

    fn text(
        &mut self,
        term: &'a super::text::TextTerm,
        members: &[String],
        depth: usize,
    ) -> Relationships<'a> {
        use super::text::TextTerm;
        if let Some(lost) = self.step_loss(depth, 1) {
            return Relationships::lost(lost);
        }
        match term {
            TextTerm::Resolved { term, literal: _ } => self.text(term, members, depth + 1),
            TextTerm::Yaml {
                value,
                pretty: false,
            } if members.is_empty()
                && (value.value.joined_parts().is_some()
                    || matches!(
                        value.value.node.as_ref(),
                        ValueNode::Leaf(Leaf {
                            datum: Datum::Sequence(_),
                            origin: _
                        })
                    )) =>
            {
                Relationships {
                    known: vec![Relationship {
                        condition: Predicate::True,
                        source: Source::Sequence(value),
                        output_path: Vec::new(),
                        omitted_members: BTreeSet::new(),
                        preimage: Vec::new(),
                        capture: None,
                    }],
                    ..Relationships::none()
                }
            }
            TextTerm::Indent {
                value,
                width: _,
                newline: _,
            } => self.node(&value.value, &value.heap, members, depth + 1),
            TextTerm::Yaml { value, pretty: _ }
            | TextTerm::Json {
                value,
                pretty: _,
                escape_html: _,
                literal: _,
            }
            | TextTerm::Encoded { value, alphabet: _ }
            | TextTerm::Quote { value } => {
                let mut view = self.node(&value.value, &value.heap, members, depth + 1);
                view.consume_text();
                view
            }
            TextTerm::Capture {
                graph,
                strip_marker: _,
            } => self.buffer(graph, members, depth + 1),
            TextTerm::Tpl { source, result } => {
                let mut view = self.node(&result.value, &result.heap, members, depth + 1);
                let Some(action_free) = self.unchanged_template_source(source) else {
                    return view;
                };
                let program = self.node(&source.value, &source.heap, &[], depth + 1);
                if !self.charge(Self::copy_work(&program)) {
                    view.lose(lost!(PlacementBudget, PlacementWork));
                    return view;
                }
                for mut arm in program.known {
                    arm.condition = self
                        .predicates
                        .normalize(Predicate::all(vec![arm.condition, action_free.clone()]));
                    if arm.condition != Predicate::False {
                        arm.preimage.insert(0, Preimage::TemplateSource(source));
                        view.known.push(arm);
                    }
                }
                view
            }
        }
    }

    fn buffer(
        &mut self,
        buffer: &'a super::TextBuffer,
        members: &[String],
        depth: usize,
    ) -> Relationships<'a> {
        self.capture_parts(buffer, members, depth, true)
    }

    fn capture_parts(
        &mut self,
        buffer: &'a super::TextBuffer,
        members: &[String],
        depth: usize,
        whole: bool,
    ) -> Relationships<'a> {
        if depth >= 128 {
            return Relationships::lost(lost!(PlacementDepth, Depth));
        }
        let mut significant = 0_usize;
        let mut literal = false;
        for part in &buffer.parts {
            if !self.charge(1) {
                return Relationships::lost(lost!(PlacementBudget, PlacementWork));
            }
            match part.content() {
                super::TextPart::Bytes(bytes) => literal |= !bytes.trim().is_empty(),
                super::TextPart::Frozen(_)
                | super::TextPart::Select {
                    decision: _,
                    yes: _,
                    no: _,
                }
                | super::TextPart::Unknown(_)
                | super::TextPart::Repeat(_) => significant += 1,
            }
        }
        let whole = whole && significant == 1 && !literal;
        if !whole && !members.is_empty() {
            return Relationships::lost(lost!(ComposedText));
        }
        let mut view = if whole {
            Relationships::none()
        } else {
            Relationships::lost(lost!(ComposedText))
        };
        for part in &buffer.parts {
            if !self.charge(1) {
                view.lose(lost!(PlacementBudget, PlacementWork));
                return view;
            }
            let mut payload = match part.content() {
                super::TextPart::Bytes(_) => continue,
                super::TextPart::Frozen(value) => {
                    let mut payload = self.node(&value.value, &value.heap, members, depth + 1);
                    if !whole {
                        for arm in &mut payload.known {
                            arm.capture = arm.capture.or(Some(value));
                        }
                    }
                    payload
                }
                super::TextPart::Select {
                    decision: _,
                    yes,
                    no,
                } if Rc::ptr_eq(yes, no) => self.capture_parts(yes, members, depth + 1, whole),
                super::TextPart::Select { decision, yes, no } => self.choice(
                    decision,
                    |query| query.capture_parts(yes, members, depth + 1, whole),
                    |query| query.capture_parts(no, members, depth + 1, whole),
                ),
                super::TextPart::Unknown(inputs) => Relationships {
                    known: Vec::new(),
                    unknown: Predicate::True,
                    lost: crate::losses::parts(lost!(UnknownText), Some(inputs)),
                },
                super::TextPart::Repeat(repeat) => Relationships {
                    known: Vec::new(),
                    unknown: Predicate::True,
                    lost: crate::losses::parts(lost!(RepeatedText), Some(&repeat.inputs)),
                },
            };
            if !self.charge(Self::copy_work(&payload)) {
                view.lose(lost!(PlacementBudget, PlacementWork));
                return view;
            }
            if payload.unknown != Predicate::False {
                view.join_lost(std::mem::take(&mut payload.lost));
            }
            view.known.append(&mut payload.known);
            view.unknown = self
                .predicates
                .normalize(Predicate::Or(vec![view.unknown, payload.unknown]));
        }
        view
    }

    pub(super) fn unchanged(
        &mut self,
        path: &helm_schema_core::ValuesPath,
        heap: &super::HeapVersion,
    ) -> bool {
        self.omissions(path, heap)
            .is_some_and(|omitted| omitted.is_empty())
    }

    pub(super) fn omissions(
        &mut self,
        path: &helm_schema_core::ValuesPath,
        heap: &super::HeapVersion,
    ) -> Option<BTreeSet<String>> {
        let (guard, omitted) = self.omissions_at_guarded(path, heap, false)?;
        (guard == Predicate::True).then_some(omitted)
    }

    pub(super) fn omissions_guarded(
        &mut self,
        path: &helm_schema_core::ValuesPath,
        heap: &super::HeapVersion,
    ) -> Option<(Predicate, BTreeSet<String>)> {
        self.omissions_at_guarded(path, heap, false)
    }

    fn omissions_at_guarded(
        &mut self,
        path: &ValuesPath,
        heap: &HeapVersion,
        frozen_slots: bool,
    ) -> Option<(Predicate, BTreeSet<String>)> {
        if self.omission_depth >= 128 {
            return None;
        }
        self.omission_depth += 1;
        let result = self.omissions_inner_guarded(path, heap, frozen_slots);
        self.omission_depth -= 1;
        result
    }

    /// A non-map input is an immutable scalar unless it is an array whose nested maps may have
    /// been mutated through a widened ancestor or backing region.
    fn scalar_or_unmutated_array_condition(
        &mut self,
        path: &ValuesPath,
        heap: &HeapVersion,
    ) -> Option<Predicate> {
        if heap
            .arena
            .upgrade()
            .is_some_and(|arena| !arena.widened_input.get() && !arena.layered.get())
        {
            return Some(Predicate::True);
        }
        if !self.charge(Self::path_work(path)) {
            return None;
        }
        let mut prefix = ValuesPath::default();
        for segment in path.segments() {
            if !self.array_prefix_unmutated(&prefix, heap)? {
                return Some(
                    Predicate::from(helm_schema_core::Guard::TypeIs {
                        path: path.clone(),
                        schema_type: "array".to_owned(),
                    })
                    .negated(),
                );
            }
            match segment {
                helm_schema_core::Segment::Literal(key) => prefix.push(key.clone()),
                helm_schema_core::Segment::EachMember => prefix.push_each_member(),
            }
        }
        if !self.array_prefix_unmutated(path, heap)? {
            return Some(
                Predicate::from(helm_schema_core::Guard::TypeIs {
                    path: path.clone(),
                    schema_type: "array".to_owned(),
                })
                .negated(),
            );
        }
        Some(Predicate::True)
    }

    fn array_prefix_unmutated(
        &mut self,
        candidate: &ValuesPath,
        heap: &HeapVersion,
    ) -> Option<bool> {
        self.remaining = self.remaining.checked_sub(1)?;
        let Some(object) = self
            .inputs
            .get(candidate)
            .and_then(|backing| heap.borrowed_object(&backing.object))
        else {
            return Some(true);
        };
        Some(match &object.data {
            ObjectData::Map {
                fields: _,
                remainder: Remainder::Input,
            } => true,
            ObjectData::Map {
                fields: _,
                remainder: Remainder::Layered(layers),
            } => layers.unknown_inputs().is_none(),
            ObjectData::Map {
                fields: _,
                remainder: _,
            }
            | ObjectData::Strings(_)
            | ObjectData::Opaque { reachable: _ }
            | ObjectData::Widened {
                inputs: _,
                reachable: _,
            } => false,
        })
    }

    fn input_region_guard(&mut self, path: &ValuesPath, heap: &HeapVersion) -> Option<Predicate> {
        if !self.charge(Self::path_work(path)) {
            return None;
        }
        let mut guards = Vec::new();
        let mut prefix = helm_schema_core::ValuesPath::default();
        for segment in path.segments() {
            self.remaining = self.remaining.checked_sub(1)?;
            if let Some(object) = self
                .inputs
                .get(&prefix)
                .and_then(|backing| heap.borrowed_object(&backing.object))
            {
                let ObjectData::Map { fields, remainder } = &object.data else {
                    return None;
                };
                let guard = match segment {
                    helm_schema_core::Segment::Literal(key) => {
                        remainder_key_input_guard(fields, remainder, key)?
                    }
                    helm_schema_core::Segment::EachMember => remainder_input_guard(remainder)?,
                };
                push_unique_guard(&mut guards, guard);
            }
            match segment {
                helm_schema_core::Segment::Literal(key) => prefix.push(key.clone()),
                helm_schema_core::Segment::EachMember => {
                    // A wildcard cannot bind overwritten or removed original collection members.
                    if let Some(object) = self
                        .inputs
                        .get(&prefix)
                        .and_then(|backing| heap.borrowed_object(&backing.object))
                    {
                        let guard = pristine_input_backing_guard(object)?;
                        push_unique_guard(&mut guards, guard);
                    }
                    prefix.push_each_member();
                }
            }
        }
        let combined = Predicate::all(guards);
        combined.node_work(1024).is_some().then_some(combined)
    }

    fn omissions_inner_guarded(
        &mut self,
        path: &helm_schema_core::ValuesPath,
        heap: &super::HeapVersion,
        frozen_slots: bool,
    ) -> Option<(Predicate, BTreeSet<String>)> {
        let mut guards = Vec::new();
        push_unique_guard(&mut guards, self.input_region_guard(path, heap)?);
        let mut omitted = BTreeSet::new();
        if let Some(object) = self
            .inputs
            .get(path)
            .and_then(|backing| heap.borrowed_object(&backing.object))
        {
            let super::ObjectVersion {
                revision: _,
                multiplicity: _,
                data,
                strings: _,
            } = object;
            let ObjectData::Map { fields, remainder } = data else {
                return None;
            };
            push_unique_guard(&mut guards, remainder_input_guard(remainder)?);
            // A shallow copy holds the old slots, while nested objects stay shared.
            if !frozen_slots {
                for (key, field) in fields.iter() {
                    self.remaining = self.remaining.checked_sub(1)?;
                    let slot = super::json_query::Slot {
                        key,
                        own: remainder.own_member(Some(path), key),
                    };
                    if key.contains("<no value>") || !self.serializable_field(field, &slot, heap) {
                        return None;
                    }
                    self.remaining = self.remaining.checked_sub(key.len().div_ceil(64))?;
                    omitted.insert(key.clone());
                }
            }
        }
        let mut first_child = path.clone();
        first_child.push("\0");
        for (candidate, backing) in self
            .inputs
            .range(first_child..)
            .take_while(|(candidate, _)| candidate.is_descendant_of(path))
        {
            self.remaining = self.remaining.checked_sub(1)?;
            let Some(object) = heap.borrowed_object(&backing.object) else {
                continue;
            };
            if let Some(guard) = pristine_input_backing_guard(object) {
                push_unique_guard(&mut guards, guard);
                continue;
            }
            let super::ObjectVersion {
                revision: _,
                multiplicity: _,
                data,
                strings: _,
            } = object;
            let ObjectData::Map { fields, remainder } = data else {
                return None;
            };
            push_unique_guard(&mut guards, remainder_input_guard(remainder)?);
            for (key, field) in fields.iter() {
                self.remaining = self.remaining.checked_sub(1)?;
                let slot = super::json_query::Slot {
                    key,
                    own: remainder.own_member(Some(candidate), key),
                };
                if key.contains("<no value>") || !self.serializable_field(field, &slot, heap) {
                    return None;
                }
            }
            let helm_schema_core::Segment::Literal(key) =
                candidate.segments().nth(path.segments().len())?
            else {
                return None;
            };
            self.remaining = self.remaining.checked_sub(key.len().div_ceil(64))?;
            omitted.insert(key.clone());
        }
        let combined = Predicate::all(guards);
        combined
            .node_work(1024)
            .is_some()
            .then_some((combined, omitted))
    }

    fn serializable_field(
        &mut self,
        field: &super::Field,
        slot: &super::json_query::Slot<'_>,
        heap: &HeapVersion,
    ) -> bool {
        super::json_query::field(
            field,
            slot,
            &super::json_query::HeapRef::Borrowed(heap),
            0,
            &mut BTreeSet::new(),
            &mut Serializable { query: self },
        )
    }

    pub(super) fn serializable_value(&mut self, value: &Value, heap: &HeapVersion) -> bool {
        super::json_query::value(
            value,
            &super::json_query::HeapRef::Borrowed(heap),
            0,
            &mut BTreeSet::new(),
            &mut Serializable { query: self },
        )
    }
}

struct Serializable<'query, 'values, 'inputs> {
    query: &'query mut RelationshipQuery<'values, 'inputs>,
}

impl super::json_query::Fact for Serializable<'_, '_, '_> {
    type Output = bool;
    fn covered(
        &mut self,
        source: &FrozenValue,
        _shallow: bool,
        excluded: &BTreeSet<String>,
        depth: usize,
        active: &mut BTreeSet<super::ObjectId>,
    ) -> bool {
        super::json_query::value_excluding(
            &source.value,
            &super::json_query::HeapRef::Shared(&source.heap),
            depth + 1,
            active,
            excluded,
            self,
        )
    }
    fn covered_input(
        &mut self,
        _path: &ValuesPath,
        decoded: bool,
        _heap: &HeapVersion,
        _target: Option<&super::ObjectId>,
        _excluded: &BTreeSet<String>,
        _own_fields: &BTreeSet<String>,
    ) -> bool {
        !decoded
    }
    fn remembered(&self, _heap: &HeapVersion, _object: &super::ObjectId) -> Option<bool> {
        None
    }
    fn remember(
        &mut self,
        _heap: &super::json_query::HeapRef<'_>,
        _object: &super::ObjectId,
        _output: &bool,
    ) {
    }
    fn charge(&mut self, _depth: usize) -> bool {
        self.query.charge(1)
    }
    fn unknown(&self) -> bool {
        false
    }
    fn key(&self, _key: &str) -> bool {
        true
    }
    fn join(&self, values: Vec<bool>) -> bool {
        values.into_iter().all(|value| value)
    }
    fn select(&self, _decision: &super::FrozenTest, yes: bool, no: bool) -> bool {
        yes && no
    }
    fn decisive(&self, value: &bool) -> bool {
        !value
    }
    fn examine(
        &mut self,
        value: &Value,
        heap: &super::json_query::HeapRef<'_>,
        _depth: usize,
        _excluded: &BTreeSet<String>,
        _active: &mut BTreeSet<super::ObjectId>,
    ) -> Option<bool> {
        let heap = heap.as_ref();
        let ValueNode::Leaf(Leaf { datum, origin }) = value.node.as_ref() else {
            return None;
        };
        if origin
            .identity
            .as_ref()
            .is_some_and(|path| self.query.unchanged(path, heap))
        {
            return Some(true);
        }
        match datum {
            Datum::Text(_)
            | Datum::Map {
                target: None,
                view: _,
            } => Some(true),
            Datum::Scalar {
                go_type,
                content: _,
            }
            | Datum::Unknown(super::UnknownValue {
                types: super::TypeCoverage::Scalar(go_type),
                aliases: _,
            }) => Some(match go_type {
                super::ScalarType::Invalid => false,
                super::ScalarType::Float64 => value.constant().is_some(),
                super::ScalarType::Nil
                | super::ScalarType::Bool
                | super::ScalarType::String
                | super::ScalarType::Int
                | super::ScalarType::Int64
                | super::ScalarType::Uint8
                | super::ScalarType::Uint64 => true,
            }),
            Datum::Sequence(sequence)
                if sequence
                    .storage
                    .as_ref()
                    .is_some_and(|storage| storage.is_bytes()) =>
            {
                Some(true)
            }
            Datum::Slot {
                backing: _,
                index: _,
            }
            | Datum::Unknown(_) => {
                let mut query = super::output::JsonQuery {
                    preserve_nil_collections: true,
                    remaining: Some(&mut self.query.remaining),
                    outcome: &|_| None,
                    choice: None,
                    leaf: None,
                };
                Some(
                    super::output::json(value, heap, &mut BTreeSet::new(), 0, &mut query).is_some(),
                )
            }
            Datum::Map {
                target: Some(_),
                view: _,
            }
            | Datum::Sequence(_)
            | Datum::Strings(_) => None,
        }
    }
}

/// Whether `value` is guaranteed to produce no `known` input relationship (so a partial
/// choice over `(value, other)` has empty `common` relationships).
fn has_no_known_relationship(value: &Value, budget: &mut usize) -> bool {
    let Some(remaining) = budget.checked_sub(1) else {
        return false;
    };
    *budget = remaining;
    match value.node.as_ref() {
        ValueNode::Select {
            decision: _,
            yes,
            no,
        } => has_no_known_relationship(yes, budget) && has_no_known_relationship(no, budget),
        ValueNode::Leaf(Leaf { datum, origin }) => {
            if origin.identity.is_some() || origin.derivation.is_some() {
                return false;
            }
            match datum {
                Datum::Unknown(_)
                | Datum::Map {
                    view: _,
                    target: None,
                } => true,
                Datum::Scalar {
                    go_type: _,
                    content,
                } => !matches!(
                    content,
                    Some(super::scalar_value::ScalarContent::Identity(_))
                ),
                Datum::Map {
                    view: _,
                    target: Some(_),
                }
                | Datum::Text(_)
                | Datum::Sequence(_)
                | Datum::Strings(_)
                | Datum::Slot {
                    backing: _,
                    index: _,
                } => false,
            }
        }
    }
}

fn remainder_input_guard(remainder: &Remainder) -> Option<Predicate> {
    match remainder {
        Remainder::Input => Some(Predicate::True),
        Remainder::Layered(layers) => layers.plain_input_guard(),
        Remainder::Closed
        | Remainder::Open
        | Remainder::Decoded {
            decoder: _,
            source: _,
        }
        | Remainder::Unknown { inputs: _ } => None,
    }
}

fn remainder_key_input_guard(
    fields: &super::ObjectFields,
    remainder: &Remainder,
    key: &str,
) -> Option<Predicate> {
    match remainder {
        Remainder::Input => Some(Predicate::True),
        Remainder::Layered(layers) => {
            if fields.contains_key(key) && layers.has_merges() {
                layers.plain_input_guard()
            } else {
                layers.key_untouched_guard(key)
            }
        }
        Remainder::Closed
        | Remainder::Open
        | Remainder::Decoded {
            decoder: _,
            source: _,
        }
        | Remainder::Unknown { inputs: _ } => None,
    }
}

fn push_unique_guard(guards: &mut Vec<Predicate>, guard: Predicate) {
    if guard != Predicate::True && !guards.contains(&guard) {
        guards.push(guard);
    }
}

impl HeapVersion {
    /// Whether every materialized child still has its original input contents at this read.
    pub(super) fn input_children_pristine(
        &self,
        parent: &ValuesPath,
        mut charge: impl FnMut() -> bool,
    ) -> bool {
        let Some(arena) = self.arena.upgrade() else {
            return false;
        };
        if arena.aggregate_summary.get().is_some() {
            return false;
        }
        let mut first = parent.clone();
        first.push("\0");
        arena
            .input_objects
            .borrow()
            .range(first..)
            .take_while(|(path, _)| path.is_descendant_of(parent))
            .all(|(_, backing)| {
                charge()
                    && self.borrowed_object(&backing.object).is_none_or(|object| {
                        pristine_input_backing_guard(object) == Some(Predicate::True)
                    })
            })
    }
}

fn pristine_input_backing_guard(object: &super::ObjectVersion) -> Option<Predicate> {
    let super::ObjectVersion {
        revision: _,
        multiplicity: _,
        data: ObjectData::Map { fields, remainder },
        strings: _,
    } = object
    else {
        return None;
    };
    fields
        .is_empty()
        .then(|| remainder_input_guard(remainder))
        .flatten()
}

/// Serialization followed by its matching decoder preserves structured input coverage.
pub(super) fn structural_preimage(preimage: &[Preimage<'_>]) -> bool {
    let mut decode = None;
    for step in preimage {
        match step {
            Preimage::TemplateSource(_) | Preimage::Merged(_) => return false,
            Preimage::Operation(derivation) => match &derivation.operation {
                ValueOperation::Decode(format)
                | ValueOperation::DecodeCapture {
                    decoder: format,
                    sealed: _,
                } if decode.is_none() => decode = Some(*format),
                ValueOperation::Copy => {}
                ValueOperation::Decode(_)
                | ValueOperation::DecodeCapture {
                    decoder: _,
                    sealed: _,
                }
                | ValueOperation::Capability { decision: _ }
                | ValueOperation::Length(_)
                | ValueOperation::Keys
                | ValueOperation::Trim
                | ValueOperation::Text(_)
                | ValueOperation::IntProgression { nonempty: _ }
                | ValueOperation::Substring
                | ValueOperation::StringParameter(_)
                | ValueOperation::SplitMap { separator: _ }
                | ValueOperation::SplitLiteral { separator: _ }
                | ValueOperation::Join { separator: _ }
                | ValueOperation::DecodedMember(_)
                | ValueOperation::SplitSegment(_)
                | ValueOperation::Pick(_)
                | ValueOperation::SequenceParts(_)
                | ValueOperation::MergedParts { post_heap: _ }
                | ValueOperation::JoinedParts {
                    join_id: _,
                    unknown_writes: _,
                    input_path: _,
                    layers: _,
                }
                | ValueOperation::Summarized(_)
                | ValueOperation::Format(TextFormat::Value | TextFormat::String)
                | ValueOperation::Numeric(_)
                | ValueOperation::DecodedNumber
                | ValueOperation::Descriptor { kind_only: _ }
                | ValueOperation::Item(_)
                | ValueOperation::Member(_) => return false,
            },
            Preimage::Text(text) => match text.term {
                super::text::TextTerm::Yaml {
                    value: _,
                    pretty: _,
                } if decode.map(Decoder::format) == Some(DecodeFormat::Yaml) => decode = None,
                super::text::TextTerm::Json {
                    value: _,
                    pretty: _,
                    escape_html: _,
                    literal: _,
                } if decode.map(Decoder::format) == Some(DecodeFormat::Json) => decode = None,
                super::text::TextTerm::Capture {
                    graph: _,
                    strip_marker: _,
                }
                | super::text::TextTerm::Indent {
                    value: _,
                    width: _,
                    newline: _,
                }
                | super::text::TextTerm::Resolved {
                    term: _,
                    literal: _,
                } => {}
                _ => return false,
            },
        }
    }
    decode.is_none()
}

impl super::DocumentExecution {
    #[cfg(test)]
    pub(crate) fn member_relationships<'a>(
        &self,
        value: &'a FrozenValue,
        members: &[String],
        remaining: &mut usize,
    ) -> MemberView<'a> {
        let Some(exit) = self.exits.first() else {
            return MemberView {
                relationships: Relationships::lost(lost!(UnknownObject)),
                presence: MemberPresence::unknown(),
            };
        };
        let inputs = exit.state.heap.arena.input_objects.borrow();
        let mut query =
            RelationshipQuery::new(&inputs, &exit.state.heap.arena.predicate_memo, *remaining);
        let view = query.member(value, members);
        *remaining = remaining.saturating_sub(query.work());
        view
    }

    pub(crate) fn with_relationship_query<'values, T>(
        &self,
        budget: usize,
        consume: impl FnOnce(RelationshipQuery<'values, '_>) -> T,
    ) -> Option<T> {
        let exit = self.exits.first()?;
        let inputs = exit.state.heap.arena.input_objects.borrow();
        Some(consume(RelationshipQuery::new(
            &inputs,
            &exit.state.heap.arena.predicate_memo,
            budget,
        )))
    }

    /// Queries whole payloads or relative members at the value's frozen execution snapshot.
    /// A single budget covers all returned claims; unknown coverage must remain open.
    pub(crate) fn relationships<'a>(
        &self,
        value: &'a FrozenValue,
        members: &[String],
        budget: usize,
    ) -> Relationships<'a> {
        let Some(exit) = self.exits.first() else {
            return Relationships::lost(lost!(UnknownObject));
        };
        let inputs = exit.state.heap.arena.input_objects.borrow();
        RelationshipQuery::new(&inputs, &exit.state.heap.arena.predicate_memo, budget)
            .value(value, members)
    }
}

fn same_capture(left: Option<&FrozenValue>, right: Option<&FrozenValue>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => std::ptr::eq(left, right),
        (None, None) => true,
        (Some(_), None) | (None, Some(_)) => false,
    }
}

/// Membership is separate from whether a present member has an input origin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MemberPresence {
    pub(crate) present: Predicate,
    pub(crate) absent: Predicate,
    pub(crate) unknown: Predicate,
}
impl MemberPresence {
    fn unknown() -> Self {
        Self {
            present: Predicate::False,
            absent: Predicate::False,
            unknown: Predicate::True,
        }
    }
    fn constant(present: bool) -> Self {
        Self {
            present: if present {
                Predicate::True
            } else {
                Predicate::False
            },
            absent: if present {
                Predicate::False
            } else {
                Predicate::True
            },
            unknown: Predicate::False,
        }
    }
}

#[cfg(test)]
pub(crate) struct MemberView<'a> {
    pub(crate) relationships: Relationships<'a>,
    pub(crate) presence: MemberPresence,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct MemberKey {
    node: NodeKey,
    marker: bool,
    text_only: bool,
}

impl<'a> RelationshipQuery<'a, '_> {
    #[cfg(test)]
    pub(crate) fn member(&mut self, value: &'a FrozenValue, members: &[String]) -> MemberView<'a> {
        let relationships = self.value(value, members);
        let presence = self.presence_node(&value.value, &value.heap, members, false, false, 0);
        MemberView {
            relationships,
            presence,
        }
    }

    pub(crate) fn member_presence(
        &mut self,
        value: &'a FrozenValue,
        members: &[String],
    ) -> MemberPresence {
        self.presence_node(&value.value, &value.heap, members, false, false, 0)
    }

    fn node_key(&self, value: &Value, heap: &HeapVersion, members: &[String]) -> NodeKey {
        NodeKey {
            heap: std::ptr::from_ref(heap),
            value: Rc::as_ptr(&value.node),
            members: members.to_vec(),
            decisions: self
                .decisions
                .iter()
                .map(|(id, taken)| SelectedDecision {
                    id: *id,
                    taken: *taken,
                })
                .collect(),
        }
    }

    fn presence_node(
        &mut self,
        value: &'a Value,
        heap: &'a HeapVersion,
        members: &[String],
        marker: bool,
        text_only: bool,
        depth: usize,
    ) -> MemberPresence {
        if members.is_empty() {
            return MemberPresence::constant(true);
        }
        if depth >= 128 || !self.charge(1 + members.len() + self.decisions.len()) {
            return MemberPresence::unknown();
        }
        let key = MemberKey {
            node: self.node_key(value, heap, members),
            marker,
            text_only,
        };
        if let Some((cached, work)) = self.members.get(&key) {
            let (cached, work) = (cached.clone(), *work);
            if !self.charge(work) {
                return MemberPresence::unknown();
            }
            return cached;
        }
        let before = self.remaining;
        let result = match value.node.as_ref() {
            ValueNode::Select {
                decision: _,
                yes: _,
                no: _,
            } if let Some(text) = super::text::shared_projection(value) => {
                self.presence_text(text.term, members, depth + 1)
            }

            ValueNode::Select { decision, yes, no } => self.presence_choice(
                decision,
                |query| query.presence_node(yes, heap, members, marker, text_only, depth + 1),
                |query| query.presence_node(no, heap, members, marker, text_only, depth + 1),
            ),
            ValueNode::Leaf(Leaf {
                datum: Datum::Text(text),
                origin: _,
            }) => self.presence_text(text.term(), members, depth + 1),
            ValueNode::Leaf(Leaf {
                datum: _,
                origin: _,
            }) if text_only => MemberPresence::unknown(),
            ValueNode::Leaf(Leaf { datum, origin }) => {
                self.presence_leaf(datum, origin, heap, members, marker, depth + 1)
            }
        };
        if self.remaining != 0 {
            self.members
                .insert(key, (result.clone(), before - self.remaining));
        }
        result
    }

    fn presence_leaf(
        &mut self,
        datum: &'a Datum,
        origin: &'a super::Origin,
        heap: &'a HeapVersion,
        members: &[String],
        marker: bool,
        depth: usize,
    ) -> MemberPresence {
        let Some((key, rest)) = members.split_first() else {
            return MemberPresence::constant(true);
        };
        if let Datum::Map {
            target: Some(id),
            view: _,
        } = datum
        {
            let Some(object) = heap.borrowed_object(id) else {
                return MemberPresence::unknown();
            };
            let ObjectData::Map { fields, remainder } = &object.data else {
                return MemberPresence::unknown();
            };
            if marker
                && (fields
                    .keys()
                    .any(|key| !helm_schema_core::ValuePattern::is_contained_key(key))
                    || !rest.is_empty() && *remainder != Remainder::Closed)
            {
                return MemberPresence::unknown();
            }
            if let Some(field) = fields.get(key) {
                return self.presence_field(field, heap, rest, marker, depth + 1);
            }
            if *remainder == Remainder::Closed {
                return MemberPresence::constant(false);
            }
        }
        if let Some(derivation) = &origin.derivation {
            return operation_member_presence(&derivation.operation);
        }
        if let Some(path) = self.input_path(datum, origin) {
            let mut path = path.into_owned();
            let root = path.clone();
            let mut guards = Vec::new();
            for key in members {
                if !self.charge(1 + Self::path_work(&path)) {
                    return MemberPresence::unknown();
                }
                guards.push(Predicate::from(helm_schema_core::Guard::HasKey {
                    path: path.clone(),
                    key: key.clone(),
                }));
                path.push(key.clone());
            }
            let present = self.predicates.normalize(Predicate::all(guards));
            let absence = present.negated();
            let guard = if marker {
                Predicate::from(helm_schema_core::Guard::MatchesValue {
                    path: root,
                    pattern: helm_schema_core::ValuePattern::Contained.into(),
                })
            } else {
                Predicate::True
            };
            return self.presence_under(
                MemberPresence {
                    present,
                    absent: absence,
                    unknown: Predicate::False,
                },
                &guard,
            );
        }
        match datum {
            Datum::Scalar {
                go_type: _,
                content: _,
            }
            | Datum::Map {
                target: None,
                view: _,
            }
            | Datum::Sequence(_)
            | Datum::Strings(_) => MemberPresence::constant(false),
            Datum::Map {
                target: Some(_),
                view: _,
            }
            | Datum::Text(_)
            | Datum::Unknown(_)
            | Datum::Slot {
                backing: _,
                index: _,
            } => MemberPresence::unknown(),
        }
    }

    fn presence_field(
        &mut self,
        field: &'a Field,
        heap: &'a HeapVersion,
        members: &[String],
        marker: bool,
        depth: usize,
    ) -> MemberPresence {
        if depth >= 128 || !self.charge(1) {
            return MemberPresence::unknown();
        }
        match field {
            Field::Absent => MemberPresence::constant(false),
            Field::Unknown => MemberPresence::unknown(),
            Field::Present(value) => {
                self.presence_node(value, heap, members, marker, false, depth + 1)
            }
            Field::Select { decision, yes, no } => self.presence_choice(
                decision,
                |query| query.presence_field(yes, heap, members, marker, depth + 1),
                |query| query.presence_field(no, heap, members, marker, depth + 1),
            ),
        }
    }

    fn presence_text(
        &mut self,
        term: &'a super::text::TextTerm,
        members: &[String],
        depth: usize,
    ) -> MemberPresence {
        use super::text::TextTerm;
        if depth >= 128 || !self.charge(1) {
            return MemberPresence::unknown();
        }
        match term {
            TextTerm::Resolved { term, literal: _ } => self.presence_text(term, members, depth + 1),
            TextTerm::Yaml { value, pretty: _ } => {
                self.presence_node(&value.value, &value.heap, members, true, false, depth + 1)
            }
            TextTerm::Json {
                value,
                escape_html: _,
                pretty: _,
                literal: _,
            } => self.presence_node(&value.value, &value.heap, members, true, false, depth + 1),
            TextTerm::Indent {
                value,
                width: _,
                newline: _,
            } => self.presence_node(&value.value, &value.heap, members, false, true, depth + 1),
            TextTerm::Capture {
                graph,
                strip_marker: _,
            } => {
                let mut payload = None;
                for part in &graph.parts {
                    if !self.charge(1) {
                        return MemberPresence::unknown();
                    }
                    match part.content() {
                        super::TextPart::Bytes(bytes) if bytes.trim().is_empty() => {}
                        super::TextPart::Frozen(value) if payload.is_none() => {
                            payload = Some(value);
                        }
                        _ => return MemberPresence::unknown(),
                    }
                }
                payload.map_or_else(MemberPresence::unknown, |value| {
                    self.presence_node(&value.value, &value.heap, members, false, true, depth + 1)
                })
            }
            TextTerm::Quote { value: _ }
            | TextTerm::Encoded {
                value: _,
                alphabet: _,
            } => MemberPresence::constant(false),
            TextTerm::Tpl {
                source: _,
                result: _,
            } => MemberPresence::unknown(),
        }
    }

    fn presence_under(&self, presence: MemberPresence, guard: &Predicate) -> MemberPresence {
        let MemberPresence {
            present,
            absent,
            unknown,
        } = presence;
        MemberPresence {
            present: self
                .predicates
                .normalize(Predicate::all(vec![guard.clone(), present])),
            absent: self
                .predicates
                .normalize(Predicate::all(vec![guard.clone(), absent])),
            unknown: self
                .predicates
                .normalize(Predicate::Or(vec![guard.negated(), unknown])),
        }
    }

    fn presence_choice(
        &mut self,
        decision: &super::FrozenTest,
        yes: impl FnOnce(&mut Self) -> MemberPresence,
        no: impl FnOnce(&mut Self) -> MemberPresence,
    ) -> MemberPresence {
        if let Some(taken) = self.decisions.get(&decision.id) {
            return if *taken { yes(self) } else { no(self) };
        }
        if !self.charge(3) {
            return MemberPresence::unknown();
        }
        self.decisions.insert(decision.id, true);
        let yes = yes(self);
        self.decisions.insert(decision.id, false);
        let no = no(self);
        self.decisions.remove(&decision.id);
        let (present, absent) = if decision.coverage == super::Coverage::Exact
            && !decision.when_true.contains_approximation()
            && !decision.when_false.contains_approximation()
        {
            let yes = self.presence_under(yes, &decision.when_true);
            let no = self.presence_under(no, &decision.when_false);
            (
                self.predicates
                    .normalize(Predicate::Or(vec![yes.present, no.present])),
                self.predicates
                    .normalize(Predicate::Or(vec![yes.absent, no.absent])),
            )
        } else {
            (
                self.predicates
                    .normalize(Predicate::all(vec![yes.present, no.present])),
                self.predicates
                    .normalize(Predicate::all(vec![yes.absent, no.absent])),
            )
        };
        let unknown = self
            .predicates
            .normalize(Predicate::Or(vec![present.clone(), absent.clone()]).negated());
        MemberPresence {
            present,
            absent,
            unknown,
        }
    }
}

// Parameter validation accepts nil maps by an exact nil/present selection.
// Retain its raw source only when both selector predicates prove that same partition.
fn fallback_input_path(value: &Value) -> Option<&helm_schema_core::ValuesPath> {
    if let Some(path) = value.identity() {
        return Some(path);
    }
    let ValueNode::Select { decision, yes, no } = value.node.as_ref() else {
        return None;
    };
    let nil_map = |value: &Value| {
        matches!(
            value.node.as_ref(),
            ValueNode::Leaf(Leaf {
                datum: Datum::Map { target: None, view: _ },
                origin,
            }) if origin.identity.is_none() && origin.influences.is_empty()
        )
    };
    let (path, nil_when_true) = if nil_map(yes) {
        (no.identity()?, true)
    } else if nil_map(no) {
        (yes.identity()?, false)
    } else {
        return None;
    };
    let nil = Predicate::Or(vec![
        Predicate::from(Guard::Eq {
            path: path.clone(),
            value: GuardValue::Null,
        }),
        Predicate::from(Guard::Absent { path: path.clone() }),
    ])
    .normalize_boolean();
    let (when_nil, when_present) = if nil_when_true {
        (&decision.when_true, &decision.when_false)
    } else {
        (&decision.when_false, &decision.when_true)
    };
    (decision.coverage == Coverage::Exact && when_nil == &nil && when_present == &nil.negated())
        .then_some(path)
}

fn operation_member_presence(operation: &ValueOperation) -> MemberPresence {
    match operation {
        ValueOperation::Format(TextFormat::Value | TextFormat::String)
        | ValueOperation::Capability { decision: _ }
        | ValueOperation::Length(_)
        | ValueOperation::Text(_)
        | ValueOperation::SplitSegment(_)
        | ValueOperation::Numeric(_)
        | ValueOperation::DecodedNumber
        | ValueOperation::Descriptor { kind_only: _ } => MemberPresence::constant(false),
        ValueOperation::Trim
        | ValueOperation::Keys
        | ValueOperation::Item(_)
        | ValueOperation::Member(_)
        | ValueOperation::Copy
        | ValueOperation::Pick(_)
        | ValueOperation::Decode(_)
        | ValueOperation::DecodeCapture {
            decoder: _,
            sealed: _,
        }
        | ValueOperation::IntProgression { nonempty: _ }
        | ValueOperation::Substring
        | ValueOperation::StringParameter(_)
        | ValueOperation::SplitMap { separator: _ }
        | ValueOperation::SplitLiteral { separator: _ }
        | ValueOperation::Join { separator: _ }
        | ValueOperation::DecodedMember(_)
        | ValueOperation::SequenceParts(_)
        | ValueOperation::MergedParts { post_heap: _ }
        | ValueOperation::JoinedParts {
            join_id: _,
            unknown_writes: _,
            input_path: _,
            layers: _,
        }
        | ValueOperation::Summarized(_) => MemberPresence::unknown(),
    }
}
/// A value's membership in a pattern, lifted to its inputs.
///
/// `matched` implies membership and `unmatched` implies non-membership; `exact` marks results that
/// are complements, so every input is decided.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LexicalPreimage {
    pub(super) matched: Predicate,
    pub(super) unmatched: Predicate,
    pub(super) exact: bool,
}

impl LexicalPreimage {
    fn undecided() -> Self {
        Self {
            matched: Predicate::False,
            unmatched: Predicate::False,
            exact: false,
        }
    }
}

/// The patterns one value must be tested against, as lifted so far.
#[derive(Clone)]
struct LexicalQuery {
    matched: helm_schema_core::ValuePattern,
    unmatched: helm_schema_core::ValuePattern,
    /// Non-string operands that match, carried from a printing step to its operand (nil as Null).
    scalars: Vec<GuardValue>,
    /// Non-string operands proved outside the pattern, carried from a printing step to its operand.
    disjoint: super::lexical::PrintedDisjoint,
    complementary: bool,
}

/// One step's lifted patterns and non-string preimages for a derivation's operand.
struct LexicalLift {
    matched: Option<super::lexical::Lexical>,
    unmatched: Option<super::lexical::Lexical>,
    scalars: Vec<GuardValue>,
    disjoint: super::lexical::PrintedDisjoint,
}

fn input_lexical_preimage(path: &ValuesPath, query: &LexicalQuery) -> LexicalPreimage {
    let mut alternatives = Vec::new();
    for scalar in &query.scalars {
        alternatives.push(match scalar {
            GuardValue::Null => super::kinds::input_nil_predicate(path),
            scalar => Predicate::from(Guard::Eq {
                path: path.clone(),
                value: scalar.clone(),
            }),
        });
    }
    alternatives.push(pattern_predicate(path, &query.matched));
    let matched = Predicate::Or(alternatives).normalize_boolean();
    let unmatched = if query.complementary {
        matched.clone().negated()
    } else {
        let mut unmatched = vec![pattern_predicate(path, &query.unmatched)];
        query.disjoint.push_predicates(path, &mut unmatched);
        Predicate::Or(unmatched).normalize_boolean()
    };
    LexicalPreimage {
        matched,
        unmatched,
        exact: query.complementary,
    }
}

fn range_key_preimage(path: &ValuesPath, query: &LexicalQuery) -> Option<LexicalPreimage> {
    let helm_schema_core::ValuePattern::String { pattern } = &query.matched else {
        return None;
    };
    if !query.complementary {
        return None;
    }
    let matched = Predicate::from(Guard::RangeKeyMatches {
        path: path.clone(),
        pattern: pattern.clone(),
    });
    Some(LexicalPreimage {
        unmatched: matched.clone().negated(),
        matched,
        exact: true,
    })
}

impl<'a> RelationshipQuery<'a, '_> {
    /// Lifts membership in `pattern` through selections, executed text transforms and printing.
    pub(super) fn lexical_preimage(
        &mut self,
        frozen: &'a FrozenValue,
        pattern: &helm_schema_core::ValuePattern,
        ambient: &RuntimeGuard,
    ) -> Option<LexicalPreimage> {
        let query = LexicalQuery {
            matched: pattern.clone(),
            unmatched: helm_schema_core::ValuePattern::Not(Box::new(pattern.clone())),
            scalars: Vec::new(),
            disjoint: super::lexical::PrintedDisjoint::default(),
            complementary: true,
        };
        let preimage = self.lexical_value(&frozen.value, &query, ambient, 0);
        (self.remaining > 0).then_some(preimage)
    }

    fn lexical_value(
        &mut self,
        value: &'a Value,
        query: &LexicalQuery,
        ambient: &RuntimeGuard,
        depth: usize,
    ) -> LexicalPreimage {
        if depth >= 128 || !self.charge(1) {
            return LexicalPreimage::undecided();
        }
        let (datum, origin) = match value.node.as_ref() {
            ValueNode::Select { decision, yes, no } => {
                return self.lexical_choice(decision, ambient, &mut |this, taken| {
                    this.lexical_value(if taken { yes } else { no }, query, ambient, depth + 1)
                });
            }
            ValueNode::Leaf(Leaf { datum, origin }) => (datum, origin),
        };
        if let Some(constant) = constant_json(datum) {
            return constant_preimage(&constant, query);
        }
        if let Some(preimage) = self.lexical_known_kind(datum, query, ambient, depth) {
            return preimage;
        }
        if let Datum::Scalar {
            go_type: _,
            content: Some(ScalarContent::StringDomain { pattern, .. }),
        } = datum
        {
            let preimage = lexical_domain(pattern, query);
            if preimage.exact
                || preimage.matched != Predicate::False
                || preimage.unmatched != Predicate::False
            {
                return preimage;
            }
        }
        if let Datum::Scalar {
            go_type: _,
            content: Some(ScalarContent::RangeKey(path)),
        } = datum
            && let Some(preimage) = range_key_preimage(path, query)
        {
            return preimage;
        }
        if let Some(path) = self.direct_input_path(datum, origin) {
            return input_lexical_preimage(&path, query);
        }
        if let Datum::Text(text) = datum {
            return self.lexical_text(text.term(), query, ambient, depth);
        }
        let Some(derivation) = origin.derivation.as_deref() else {
            return LexicalPreimage::undecided();
        };
        self.lexical_derived_value(derivation, query, ambient, depth)
    }

    fn lexical_known_kind(
        &mut self,
        datum: &'a Datum,
        query: &LexicalQuery,
        ambient: &RuntimeGuard,
        depth: usize,
    ) -> Option<LexicalPreimage> {
        if !query.complementary {
            return None;
        }
        if matches!(
            &query.matched,
            helm_schema_core::ValuePattern::String { pattern } if pattern.is_empty()
        ) && matches!(
            datum,
            Datum::Scalar {
                go_type: super::ScalarType::String,
                content: _,
            } | Datum::Text(_)
        ) {
            return Some(LexicalPreimage {
                matched: Predicate::True,
                unmatched: Predicate::False,
                exact: true,
            });
        }
        let helm_schema_core::ValuePattern::Array {
            prefix,
            items: Some(item_pattern),
        } = &query.matched
        else {
            return None;
        };
        if !prefix.is_empty() {
            return None;
        }
        match datum {
            Datum::Strings(slice) if slice.length == 0 => Some(LexicalPreimage {
                matched: Predicate::True,
                unmatched: Predicate::False,
                exact: true,
            }),
            Datum::Strings(_)
                if matches!(
                    item_pattern.as_ref(),
                    helm_schema_core::ValuePattern::String { pattern } if pattern.is_empty()
                ) =>
            {
                Some(LexicalPreimage {
                    matched: Predicate::True,
                    unmatched: Predicate::False,
                    exact: true,
                })
            }
            Datum::Sequence(sequence) if sequence.length == 0 => Some(LexicalPreimage {
                matched: Predicate::True,
                unmatched: Predicate::False,
                exact: true,
            }),
            Datum::Sequence(sequence) => {
                let items = sequence.items()?;
                let item_query = LexicalQuery {
                    matched: item_pattern.as_ref().clone(),
                    unmatched: helm_schema_core::ValuePattern::Not(Box::new(
                        item_pattern.as_ref().clone(),
                    )),
                    scalars: Vec::new(),
                    disjoint: super::lexical::PrintedDisjoint::default(),
                    complementary: true,
                };
                Some(self.lexical_sequence_items(items, &item_query, ambient, depth))
            }
            _ => None,
        }
    }

    fn lexical_derived_value(
        &mut self,
        derivation: &'a Derivation,
        query: &LexicalQuery,
        ambient: &RuntimeGuard,
        depth: usize,
    ) -> LexicalPreimage {
        let (matched, unmatched) = match &derivation.operation {
            ValueOperation::Text(transform) => (
                super::lexical::text_preimage(transform, &query.matched),
                super::lexical::text_preimage(transform, &query.unmatched),
            ),
            ValueOperation::Format(TextFormat::Value) => {
                return self.lexical_printed(
                    query,
                    &derivation.source,
                    Some("<nil>"),
                    ambient,
                    depth,
                );
            }
            // `%s` spells other kinds with a diagnostic, so only the string identity lifts.
            ValueOperation::Format(TextFormat::String) => (
                super::lexical::printed_preimage(&query.matched),
                super::lexical::printed_preimage(&query.unmatched),
            ),
            ValueOperation::SequenceParts(preservation) => {
                return self.lexical_sequence_parts(
                    derivation,
                    *preservation,
                    query,
                    ambient,
                    depth,
                );
            }
            ValueOperation::Capability { decision: _ }
            | ValueOperation::Length(_)
            | ValueOperation::Keys
            | ValueOperation::Decode(_)
            | ValueOperation::DecodeCapture {
                decoder: _,
                sealed: _,
            }
            | ValueOperation::Trim
            | ValueOperation::IntProgression { nonempty: _ }
            | ValueOperation::Substring
            | ValueOperation::StringParameter(_)
            | ValueOperation::SplitMap { separator: _ }
            | ValueOperation::SplitLiteral { separator: _ }
            | ValueOperation::Join { separator: _ }
            | ValueOperation::DecodedMember(_)
            | ValueOperation::SplitSegment(_)
            | ValueOperation::Numeric(_)
            | ValueOperation::DecodedNumber
            | ValueOperation::Descriptor { kind_only: _ }
            | ValueOperation::Member(_)
            | ValueOperation::Item(_)
            | ValueOperation::Copy
            | ValueOperation::Pick(_)
            | ValueOperation::MergedParts { post_heap: _ }
            | ValueOperation::JoinedParts {
                join_id: _,
                unknown_writes: _,
                input_path: _,
                layers: _,
            }
            | ValueOperation::Summarized(_) => return LexicalPreimage::undecided(),
        };
        // A text transform's operand is a string: no other kind reaches its output.
        self.lexical_source(
            query,
            LexicalLift {
                matched,
                unmatched,
                scalars: Vec::new(),
                disjoint: super::lexical::PrintedDisjoint::default(),
            },
            &derivation.source,
            ambient,
            depth,
        )
    }

    /// Lifts a uniform array-item pattern over concrete sequence elements.
    fn lexical_sequence_items(
        &mut self,
        items: &'a [Value],
        item_query: &LexicalQuery,
        ambient: &RuntimeGuard,
        depth: usize,
    ) -> LexicalPreimage {
        let mut matched = Vec::with_capacity(items.len());
        let mut unmatched = Vec::with_capacity(items.len());
        let mut exact = true;
        for item in items {
            let part = self.lexical_value(item, item_query, ambient, depth + 1);
            matched.push(part.matched);
            unmatched.push(part.unmatched);
            exact &= part.exact;
        }
        LexicalPreimage {
            matched: self.predicates.normalize(Predicate::all(matched)),
            unmatched: self.predicates.normalize(Predicate::Or(unmatched)),
            exact,
        }
    }

    /// Lifts a uniform array-item pattern across item-preserving sequence edits (`concat`,
    /// `reverse`, `append`, `prepend`, `push`). Operations that drop or stringify elements stay
    /// undecided.
    fn lexical_sequence_parts(
        &mut self,
        derivation: &'a Derivation,
        preservation: SequencePartsPreservation,
        query: &LexicalQuery,
        ambient: &RuntimeGuard,
        depth: usize,
    ) -> LexicalPreimage {
        if !query.complementary {
            return LexicalPreimage::undecided();
        }
        let helm_schema_core::ValuePattern::Array {
            prefix,
            items: Some(item_pattern),
        } = &query.matched
        else {
            return LexicalPreimage::undecided();
        };
        if !prefix.is_empty() {
            return LexicalPreimage::undecided();
        }
        let ValueNode::Leaf(Leaf {
            datum: Datum::Sequence(sequence),
            origin: _,
        }) = derivation.source.value.node.as_ref()
        else {
            return LexicalPreimage::undecided();
        };
        let Some(parts) = sequence.items() else {
            return LexicalPreimage::undecided();
        };
        match preservation {
            SequencePartsPreservation::SubsetOrTransformed => LexicalPreimage::undecided(),
            SequencePartsPreservation::AllSlices => {
                let mut matched = Vec::with_capacity(parts.len());
                let mut unmatched = Vec::with_capacity(parts.len());
                let mut exact = true;
                for part in parts {
                    let result = self.lexical_value(part, query, ambient, depth + 1);
                    matched.push(result.matched);
                    unmatched.push(result.unmatched);
                    exact &= result.exact;
                }
                LexicalPreimage {
                    matched: self.predicates.normalize(Predicate::all(matched)),
                    unmatched: self.predicates.normalize(Predicate::Or(unmatched)),
                    exact,
                }
            }
            SequencePartsPreservation::SliceAndItem => {
                let Some((slice_part, item_parts)) = parts.split_first() else {
                    return LexicalPreimage::undecided();
                };
                let slice_result = self.lexical_value(slice_part, query, ambient, depth + 1);
                let item_query = LexicalQuery {
                    matched: item_pattern.as_ref().clone(),
                    unmatched: helm_schema_core::ValuePattern::Not(Box::new(
                        item_pattern.as_ref().clone(),
                    )),
                    scalars: Vec::new(),
                    disjoint: super::lexical::PrintedDisjoint::default(),
                    complementary: true,
                };
                let items_result =
                    self.lexical_sequence_items(item_parts, &item_query, ambient, depth);
                LexicalPreimage {
                    matched: self.predicates.normalize(Predicate::all(vec![
                        slice_result.matched,
                        items_result.matched,
                    ])),
                    unmatched: self.predicates.normalize(Predicate::Or(vec![
                        slice_result.unmatched,
                        items_result.unmatched,
                    ])),
                    exact: slice_result.exact && items_result.exact,
                }
            }
        }
    }

    /// An exact choice selects its arms' answers; certified subsets add what holds on either
    /// arm; an unresolved choice keeps only what both arms agree on.
    fn lexical_choice(
        &mut self,
        decision: &Rc<super::FrozenTest>,
        ambient: &RuntimeGuard,
        arm: &mut dyn FnMut(&mut Self, bool) -> LexicalPreimage,
    ) -> LexicalPreimage {
        if let Some(taken) = self
            .decisions
            .get(&decision.id)
            .copied()
            .or_else(|| ambient.implies_test(decision))
        {
            return arm(self, taken);
        }
        self.decisions.insert(decision.id, true);
        let on_true = arm(self, true);
        self.decisions.insert(decision.id, false);
        let on_false = arm(self, false);
        self.decisions.remove(&decision.id);

        let both =
            |left: &Predicate, right: &Predicate| Predicate::all(vec![left.clone(), right.clone()]);
        let mut matched = vec![both(&on_true.matched, &on_false.matched)];
        let mut unmatched = vec![both(&on_true.unmatched, &on_false.unmatched)];
        let exact = if let Some([when_true, when_false]) = decision.certified_guards() {
            matched.push(both(when_true, &on_true.matched));
            matched.push(both(when_false, &on_false.matched));
            unmatched.push(both(when_true, &on_true.unmatched));
            unmatched.push(both(when_false, &on_false.unmatched));
            decision.coverage == Coverage::Exact && on_true.exact && on_false.exact
        } else {
            false
        };
        LexicalPreimage {
            matched: self.predicates.normalize(Predicate::Or(matched)),
            unmatched: self.predicates.normalize(Predicate::Or(unmatched)),
            exact,
        }
    }

    /// Follows printed helper output: literal text, one printed value, or an executed branch
    /// between such outputs.
    fn lexical_text(
        &mut self,
        term: &'a super::text::TextTerm,
        query: &LexicalQuery,
        ambient: &RuntimeGuard,
        depth: usize,
    ) -> LexicalPreimage {
        let graph = match term {
            super::text::TextTerm::Capture {
                graph,
                strip_marker: false,
            } => graph,
            super::text::TextTerm::Quote { value } => {
                return self.lexical_quote(query, value, ambient, depth);
            }
            super::text::TextTerm::Resolved { term, literal: _ } => {
                return self.lexical_text(term, query, ambient, depth);
            }
            super::text::TextTerm::Indent {
                value,
                width: 0,
                newline: false,
            } => {
                return self.lexical_value(&value.value, query, ambient, depth + 1);
            }
            super::text::TextTerm::Capture {
                graph: _,
                strip_marker: true,
            }
            | super::text::TextTerm::Encoded {
                value: _,
                alphabet: _,
            }
            | super::text::TextTerm::Yaml {
                value: _,
                pretty: _,
            }
            | super::text::TextTerm::Json {
                value: _,
                pretty: _,
                escape_html: _,
                literal: _,
            }
            | super::text::TextTerm::Tpl {
                source: _,
                result: _,
            }
            | super::text::TextTerm::Indent {
                value: _,
                width: _,
                newline: _,
            } => return LexicalPreimage::undecided(),
        };
        self.lexical_output(graph, query, ambient, depth)
    }

    fn lexical_output(
        &mut self,
        graph: &'a super::TextBuffer,
        query: &LexicalQuery,
        ambient: &RuntimeGuard,
        depth: usize,
    ) -> LexicalPreimage {
        if depth >= 128 || !self.charge(1) {
            return LexicalPreimage::undecided();
        }
        let mut prefix = String::new();
        let mut suffix = String::new();
        let mut significant = None;
        for part in &graph.parts {
            match part.content() {
                super::TextPart::Bytes(bytes) if significant.is_none() => prefix.push_str(bytes),
                super::TextPart::Bytes(bytes) => suffix.push_str(bytes),
                part @ (super::TextPart::Frozen(_)
                | super::TextPart::Select {
                    decision: _,
                    yes: _,
                    no: _,
                }) if significant.is_none() => significant = Some(part),
                super::TextPart::Frozen(_)
                | super::TextPart::Select {
                    decision: _,
                    yes: _,
                    no: _,
                }
                | super::TextPart::Unknown(_)
                | super::TextPart::Repeat(_) => return LexicalPreimage::undecided(),
            }
        }
        let residual;
        let query = if significant.is_none() || prefix.is_empty() && suffix.is_empty() {
            query
        } else {
            let Some(query) = residual_query(query, &prefix, &suffix) else {
                return LexicalPreimage::undecided();
            };
            // No word has the fixed text around it, so nothing the part prints matches.
            if query.complementary
                && super::lexical::finite_words(&query.matched)
                    .is_some_and(|words| words.is_empty())
            {
                return LexicalPreimage {
                    matched: Predicate::False,
                    unmatched: Predicate::True,
                    exact: true,
                };
            }
            residual = query;
            &residual
        };
        match significant {
            None => constant_preimage(&serde_json::Value::String(prefix), query),
            // A template action prints nil as `<no value>`; Helm erases that only in the final
            // file.
            Some(super::TextPart::Frozen(value)) => {
                self.lexical_printed(query, value, Some("<no value>"), ambient, depth)
            }
            Some(super::TextPart::Select { decision, yes, no }) => {
                self.lexical_choice(decision, ambient, &mut |this, taken| {
                    this.lexical_output(if taken { yes } else { no }, query, ambient, depth + 1)
                })
            }
            Some(
                super::TextPart::Bytes(_)
                | super::TextPart::Unknown(_)
                | super::TextPart::Repeat(_),
            ) => LexicalPreimage::undecided(),
        }
    }

    /// Lifts through Go's `%v` printing: the identity on strings, and for a finite output
    /// language also the non-string operands spelled inside it.
    fn lexical_printed(
        &mut self,
        query: &LexicalQuery,
        source: &'a FrozenValue,
        nil_spelling: Option<&str>,
        ambient: &RuntimeGuard,
        depth: usize,
    ) -> LexicalPreimage {
        let (matched, unmatched) = (
            super::lexical::printed_preimage(&query.matched),
            super::lexical::printed_preimage(&query.unmatched),
        );
        let scalars = query.complementary.then(|| {
            let mut words = super::lexical::finite_words(&query.matched)?;
            let nil = nil_spelling.is_some_and(|spelling| words.remove(spelling));
            let mut scalars = super::lexical::printed_scalars(&words)?;
            if nil {
                scalars.push(GuardValue::Null);
            }
            Some(scalars)
        });
        let Some(Some(scalars)) = scalars else {
            let disjoint = super::lexical::printed_disjoint(&query.unmatched, nil_spelling);
            return self.lexical_source(
                query,
                LexicalLift {
                    matched,
                    unmatched,
                    scalars: Vec::new(),
                    disjoint,
                },
                source,
                ambient,
                depth,
            );
        };
        let (Some(matched), Some(unmatched)) = (matched, unmatched) else {
            return LexicalPreimage::undecided();
        };
        let exact = |lexical: super::lexical::Lexical| super::lexical::Lexical {
            exact: true,
            ..lexical
        };
        self.lexical_source(
            query,
            LexicalLift {
                matched: Some(exact(matched)),
                unmatched: Some(exact(unmatched)),
                scalars,
                disjoint: super::lexical::PrintedDisjoint::default(),
            },
            source,
            ambient,
            depth,
        )
    }

    /// Lifts through Sprig `quote`: nil quotes to the empty string and anything else to the
    /// Go-quoted `%v` spelling, so a finite language of quoted words lifts exactly.
    fn lexical_quote(
        &mut self,
        query: &LexicalQuery,
        source: &'a FrozenValue,
        ambient: &RuntimeGuard,
        depth: usize,
    ) -> LexicalPreimage {
        let Some(mut words) = super::lexical::finite_words(&query.matched) else {
            return LexicalPreimage::undecided();
        };
        let nil = words.remove("");
        let mut printed = std::collections::BTreeSet::new();
        for word in &words {
            let Some(content) = super::lexical::unquoted(word) else {
                // A word with escapes or without quotes: only unrepresented spellings remain.
                if word.starts_with('"') {
                    return LexicalPreimage::undecided();
                }
                continue;
            };
            printed.insert(content.to_owned());
        }
        let matched = super::lexical::word_language(&printed);
        // Only a complete language gives the nonmatching spellings by complement.
        let unmatched = if query.complementary {
            helm_schema_core::ValuePattern::Not(Box::new(matched.clone()))
        } else {
            helm_schema_core::ValuePattern::AnyOf(Vec::new())
        };
        let printed_query = LexicalQuery {
            matched,
            unmatched,
            scalars: Vec::new(),
            disjoint: super::lexical::PrintedDisjoint::default(),
            complementary: query.complementary,
        };
        // Sprig `quote` drops nil (it quotes to the empty string), so no quoted word spells it.
        let mut lifted = self.lexical_printed(&printed_query, source, None, ambient, depth);
        if nil {
            let Some(nil_matched) = self.lexical_nil(source, ambient, depth) else {
                lifted.unmatched = Predicate::False;
                lifted.exact = false;
                return lifted;
            };
            lifted.matched = Predicate::Or(vec![lifted.matched, nil_matched.clone()]);
            lifted.unmatched = Predicate::all(vec![lifted.unmatched, nil_matched.negated()]);
        }
        lifted
    }

    /// The inputs on which a value is nil, decided only for a direct input.
    fn lexical_nil(
        &mut self,
        source: &'a FrozenValue,
        ambient: &RuntimeGuard,
        depth: usize,
    ) -> Option<Predicate> {
        let query = LexicalQuery {
            matched: helm_schema_core::ValuePattern::AnyOf(Vec::new()),
            unmatched: helm_schema_core::ValuePattern::Any,
            scalars: vec![GuardValue::Null],
            disjoint: super::lexical::PrintedDisjoint::default(),
            complementary: true,
        };
        let nil = self.lexical_value(&source.value, &query, ambient, depth + 1);
        nil.exact.then_some(nil.matched)
    }

    fn lexical_source(
        &mut self,
        query: &LexicalQuery,
        lift: LexicalLift,
        source: &'a FrozenValue,
        ambient: &RuntimeGuard,
        depth: usize,
    ) -> LexicalPreimage {
        let LexicalLift {
            matched,
            unmatched,
            scalars,
            disjoint,
        } = lift;
        let nothing = || super::lexical::Lexical {
            pattern: helm_schema_core::ValuePattern::AnyOf(Vec::new()),
            exact: false,
        };
        let matched = matched.unwrap_or_else(nothing);
        let unmatched = unmatched.unwrap_or_else(nothing);
        let lifted = LexicalQuery {
            complementary: query.complementary && matched.exact && unmatched.exact,
            matched: matched.pattern,
            unmatched: unmatched.pattern,
            scalars,
            disjoint,
        };
        self.lexical_value(&source.value, &lifted, ambient, depth + 1)
    }
}

/// The JSON spelling of an immutable scalar operand.
fn constant_json(datum: &Datum) -> Option<serde_json::Value> {
    let constant = match datum {
        Datum::Scalar {
            go_type: _,
            content: Some(ScalarContent::Literal(value)),
        } => value,
        Datum::Text(text) => return text.exact_text().map(serde_json::Value::String),
        Datum::Scalar {
            go_type: _,
            content: _,
        }
        | Datum::Map { view: _, target: _ }
        | Datum::Sequence(_)
        | Datum::Strings(_)
        | Datum::Slot {
            backing: _,
            index: _,
        }
        | Datum::Unknown(_) => return None,
    };
    Some(match constant {
        GuardValue::Null => serde_json::Value::Null,
        GuardValue::Bool(value) => serde_json::Value::Bool(*value),
        GuardValue::Int(value) => serde_json::Value::from(*value),
        GuardValue::Float(value) => serde_json::Value::from(value.parse::<f64>().ok()?),
        GuardValue::String(value) => serde_json::Value::String(value.clone()),
    })
}

/// The guard for an input's membership in a value pattern, in its canonical atom when one exists:
/// a string language is `MatchesPattern`, and the strings outside one are `NotMatchesPattern`.
fn pattern_predicate(path: &ValuesPath, pattern: &helm_schema_core::ValuePattern) -> Predicate {
    use helm_schema_core::ValuePattern;
    fn string(part: &ValuePattern) -> Option<&str> {
        match part {
            ValuePattern::String { pattern } => Some(pattern.as_str()),
            _ => None,
        }
    }
    let mut parts = Vec::new();
    let mut pending = vec![pattern];
    while let Some(part) = pending.pop() {
        match part {
            ValuePattern::AllOf(inner) => pending.extend(inner.iter().rev()),
            other => parts.push(other),
        }
    }
    // Every Go string matches the empty pattern; it only restricts kinds.
    let strings = parts.iter().filter(|part| string(part).is_some()).count();
    let languages = parts
        .iter()
        .filter(|part| string(part).is_some_and(|pattern| !pattern.is_empty()))
        .count();
    let complements = parts
        .iter()
        .filter_map(|part| match part {
            ValuePattern::Not(inner) => string(inner).filter(|pattern| !pattern.is_empty()),
            _ => None,
        })
        .collect::<Vec<_>>();
    if parts
        .iter()
        .any(|part| matches!(part, ValuePattern::AnyOf(patterns) if patterns.is_empty()))
    {
        return Predicate::False;
    }
    let canonical = match (parts.as_slice(), languages, complements.as_slice()) {
        _ if strings + complements.len() != parts.len() => None,
        (_, 1, []) => parts
            .iter()
            .find_map(|part| string(part).filter(|pattern| !pattern.is_empty()))
            .map(|pattern| {
                // A one-word language is string equality.
                let language = ValuePattern::String {
                    pattern: pattern.to_owned(),
                };
                match super::lexical::finite_words(&language)
                    .map(|words| words.into_iter().collect::<Vec<_>>())
                    .as_deref()
                {
                    Some([word]) => Guard::Eq {
                        path: path.clone(),
                        value: GuardValue::String(word.clone()),
                    },
                    _ => Guard::MatchesPattern {
                        path: path.clone(),
                        pattern: pattern.to_owned(),
                        templated: false,
                    },
                }
            }),
        (_, 0, [pattern]) if strings > 0 => Some(Guard::NotMatchesPattern {
            path: path.clone(),
            pattern: (*pattern).to_owned(),
        }),
        _ => None,
    };
    Predicate::from(canonical.unwrap_or_else(|| Guard::MatchesValue {
        path: path.clone(),
        pattern: pattern.clone().into(),
    }))
}

/// The query on the one varying part of `prefix`, part, `suffix`: the words between the fixed
/// text. Concatenation with fixed text is injective, so the complement lifts to the complement.
fn residual_query(query: &LexicalQuery, prefix: &str, suffix: &str) -> Option<LexicalQuery> {
    let words = super::lexical::finite_words(&query.matched)?;
    let residual = words
        .iter()
        .filter_map(|word| word.strip_prefix(prefix)?.strip_suffix(suffix))
        .map(str::to_owned)
        .collect();
    let matched = super::lexical::word_language(&residual);
    // Only a complete language gives the nonmatching words by complement.
    let unmatched = if query.complementary {
        helm_schema_core::ValuePattern::Not(Box::new(matched.clone()))
    } else {
        helm_schema_core::ValuePattern::AnyOf(Vec::new())
    };
    Some(LexicalQuery {
        matched,
        unmatched,
        // The concatenation is a string, so no printed non-string operand spells it.
        scalars: Vec::new(),
        disjoint: super::lexical::PrintedDisjoint::default(),
        complementary: query.complementary,
    })
}

/// A constant's membership, decided exactly.
fn constant_preimage(constant: &serde_json::Value, query: &LexicalQuery) -> LexicalPreimage {
    let (Some(matched), Some(unmatched)) = (
        query.matched.matches(constant),
        query.unmatched.matches(constant),
    ) else {
        return LexicalPreimage::undecided();
    };
    let printed = printed_scalar(constant, &query.scalars);
    let disjoint = query.disjoint.matches_constant(constant);
    let truth = |holds| {
        if holds {
            Predicate::True
        } else {
            Predicate::False
        }
    };
    LexicalPreimage {
        matched: truth(matched || printed),
        unmatched: truth(unmatched || disjoint || (query.complementary && !matched && !printed)),
        exact: query.complementary,
    }
}

/// Whether a non-string constant is one of the printed scalars.
fn printed_scalar(constant: &serde_json::Value, scalars: &[GuardValue]) -> bool {
    scalars.iter().any(|scalar| match (scalar, constant) {
        (GuardValue::Null, serde_json::Value::Null) => true,
        (GuardValue::Bool(left), serde_json::Value::Bool(right)) => left == right,
        (GuardValue::Int(left), serde_json::Value::Number(right)) => {
            i32::try_from(*left).is_ok_and(|left| right.as_f64() == Some(f64::from(left)))
        }
        _ => false,
    })
}

/// An infinite domain decides a finite complete language only when it holds none of its words.
fn infinite_domain_preimage(pattern: &str, query: &LexicalQuery) -> LexicalPreimage {
    let domain = helm_schema_core::ValuePattern::String {
        pattern: format!("^(?:{pattern})$"),
    };
    let disjoint = query.complementary
        && super::lexical::finite_words(&query.matched).is_some_and(|words| {
            words
                .into_iter()
                .all(|word| domain.matches(&serde_json::Value::String(word)) == Some(false))
        });
    if disjoint {
        LexicalPreimage {
            matched: Predicate::False,
            unmatched: Predicate::True,
            exact: true,
        }
    } else {
        LexicalPreimage::undecided()
    }
}

/// A string of a finite domain matches when every word does and fails when none does.
fn lexical_domain(pattern: &str, query: &LexicalQuery) -> LexicalPreimage {
    let domain = helm_schema_core::ValuePattern::String {
        pattern: pattern.to_owned(),
    };
    let Some(words) = super::lexical::finite_words(&domain) else {
        return infinite_domain_preimage(pattern, query);
    };
    let mut verdicts = Vec::with_capacity(words.len());
    for word in words {
        let word = serde_json::Value::String(word);
        let (Some(matched), Some(unmatched)) =
            (query.matched.matches(&word), query.unmatched.matches(&word))
        else {
            return LexicalPreimage::undecided();
        };
        verdicts.push((matched, unmatched));
    }
    let truth = |holds: bool| {
        if holds {
            Predicate::True
        } else {
            Predicate::False
        }
    };
    let all_matched = verdicts.iter().all(|(matched, _)| *matched);
    let all_unmatched = verdicts.iter().all(|(_, unmatched)| *unmatched);
    LexicalPreimage {
        matched: truth(all_matched),
        unmatched: truth(all_unmatched),
        exact: query.complementary && (all_matched || all_unmatched),
    }
}
