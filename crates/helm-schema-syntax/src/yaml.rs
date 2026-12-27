//! YAML concrete syntax trees of rendered skeletons, parsed by the
//! tree-sitter YAML grammar.
//!
//! The grammar resolves plain scalars with the YAML 1.2 core schema, while
//! Helm reads YAML 1.1: `y`, `yes` and `on` are booleans and `010` is octal
//! there. The tree therefore supplies structure and scalar style only; a
//! plain scalar's type or value never comes from the grammar's scalar kinds.
//!
//! [`arm_layout`] builds one arm's skeleton (its rendered text, with a
//! placeholder for each hole whose shape is proved) and maps the skeleton's
//! YAML nodes back to the pieces that produced them. Error-free parsing is
//! necessary but not sufficient: every permitted substitution of a
//! placeholder must leave the structure in place, or the arm is uncertain.

use crate::Span;
use crate::rendered::{HoleShape, LayoutUncertainty, RenderedArm, RenderedBody, RenderedPiece};
use helm_schema_goyaml::{
    ErrorKind, EventKind, Mark, Reader, ScalarStyle as ScalarStyleEvent, Syntax, TokenKind,
    forbidden_character,
};

/// Upper bound on one arm's skeleton, in bytes. It is well above the largest
/// template of the chart corpus (a 1.4 MB CRD); a larger skeleton is
/// [`LayoutUncertainty::Overflow`] and is never parsed.
pub const MAX_SKELETON_BYTES: usize = 4 << 20;

thread_local! {
    /// A `Parser` is far more expensive to build than to reuse.
    static YAML_PARSER: std::cell::RefCell<YamlParser> =
        std::cell::RefCell::new(YamlParser::default());
}

struct ParsedYaml {
    text: String,
    tree: tree_sitter::Tree,
    end: tree_sitter::Point,
}

struct SharedPrefix<'a> {
    previous: &'a ParsedYaml,
    length: usize,
}

struct YamlParser {
    parser: Option<tree_sitter::Parser>,
    previous: Vec<ParsedYaml>,
    bytes: usize,
}

impl Default for YamlParser {
    fn default() -> Self {
        let language = tree_sitter::Language::new(tree_sitter_yaml::LANGUAGE);
        let mut parser = tree_sitter::Parser::new();
        Self {
            parser: parser.set_language(&language).ok().map(|()| parser),
            previous: Vec::new(),
            bytes: 0,
        }
    }
}

impl YamlParser {
    fn parse(&mut self, text: &str) -> Option<tree_sitter::Tree> {
        if let Some(previous) = self.previous.iter().find(|previous| previous.text == text) {
            return Some(previous.tree.clone());
        }
        let previous = self
            .previous
            .iter()
            .filter_map(|previous| {
                let mut length = common_prefix(text.as_bytes(), previous.text.as_bytes());
                while !text.is_char_boundary(length) {
                    length -= 1;
                }
                (length > 0).then_some(SharedPrefix { previous, length })
            })
            .max_by_key(|prefix| prefix.length);
        let end = |text: &str| tree_sitter::Point {
            row: text.matches('\n').count(),
            column: text
                .rsplit_once('\n')
                .map_or(text.len(), |(_, tail)| tail.len()),
        };
        let new_end = end(text);
        let edited = previous.map(|SharedPrefix { previous, length }| {
            let mut tree = previous.tree.clone();
            tree.edit(&tree_sitter::InputEdit {
                start_byte: length,
                old_end_byte: previous.text.len(),
                new_end_byte: text.len(),
                start_position: end(text.get(..length).unwrap_or_default()),
                old_end_position: previous.end,
                new_end_position: new_end,
            });
            tree
        });
        let tree = self.parser.as_mut()?.parse(text, edited.as_ref())?;
        if text.len() <= MAX_SKELETON_BYTES {
            while self.previous.len() >= 8
                || self.bytes.saturating_add(text.len()) > 8 * 1024 * 1024
            {
                let Some(first) = self.previous.first() else {
                    break;
                };
                self.bytes -= first.text.len();
                self.previous.remove(0);
            }
            self.bytes += text.len();
            self.previous.push(ParsedYaml {
                text: text.to_owned(),
                tree: tree.clone(),
                end: new_end,
            });
        }
        Some(tree)
    }
}

fn common_prefix(left: &[u8], right: &[u8]) -> usize {
    let (left_blocks, _) = left.as_chunks::<64>();
    let (right_blocks, _) = right.as_chunks::<64>();
    let blocks = left_blocks
        .iter()
        .zip(right_blocks)
        .take_while(|(left, right)| left == right)
        .count()
        * 64;
    blocks
        + left
            .get(blocks..)
            .unwrap_or_default()
            .iter()
            .zip(right.get(blocks..).unwrap_or_default())
            .take_while(|(left, right)| left == right)
            .count()
}

/// Parse `text` as a YAML stream. `None` when the grammar cannot be loaded
/// or the parse is cancelled; a malformed stream still yields a tree whose
/// error and missing nodes mark the malformed parts.
#[must_use]
#[tracing::instrument(skip_all)]
pub fn parse_yaml(text: &str) -> Option<tree_sitter::Tree> {
    YAML_PARSER.with_borrow_mut(|parser| parser.parse(text))
}

/// The text one arm renders, with provenance for every generated byte.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Skeleton {
    /// The rendered text, with a placeholder token for each hole.
    pub text: String,
    /// Which piece produced each byte range of `text`, in order.
    pub segments: Vec<SkeletonSegment>,
}

impl std::hash::Hash for Skeleton {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.text.hash(state);
        state.write_usize(self.segments.len());
        let mut acc = 0u64;
        for segment in &self.segments {
            let start = u64::try_from(segment.range.start).unwrap_or(u64::MAX);
            let end = u64::try_from(segment.range.end).unwrap_or(u64::MAX);
            let piece = u64::try_from(segment.piece).unwrap_or(u64::MAX);
            let packed = start
                ^ end.rotate_left(21)
                ^ piece.rotate_left(42)
                ^ u64::from(segment.placeholder);
            acc = acc.wrapping_mul(0x9e37_79b9_7f4a_7c15).wrapping_add(packed);
        }
        state.write_u64(acc);
    }
}

/// One piece's bytes in a [`Skeleton`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SkeletonSegment {
    /// The byte range in [`Skeleton::text`].
    pub range: Span,
    /// The arm-local index of the piece in [`RenderedArm::pieces`].
    pub piece: usize,
    /// The bytes are a synthetic placeholder for a hole, never output text.
    pub placeholder: bool,
}

/// The layout of one arm.
#[derive(Clone, Debug, PartialEq)]
pub enum ArmLayout {
    /// The skeleton's YAML structure holds for every permitted hole output.
    Known(YamlOwnership),
    /// Nothing is claimed about the arm's YAML placement.
    Uncertain(LayoutUncertainty),
}

/// The YAML nodes of an arm's skeleton and the pieces each one owns.
#[derive(Clone, Debug, PartialEq)]
pub struct YamlOwnership {
    /// The skeleton the node spans index.
    pub skeleton: Skeleton,
    /// Structural nodes in document order; parents precede children.
    pub nodes: Vec<YamlNode>,
    /// The block scalars among `nodes`, with their decoded headers.
    pub blocks: Vec<BlockScalarOwnership>,
    /// The plain keys over a collection that a hole's output can turn into the merge key `<<`,
    /// as indices into `nodes`. Helm then merges the collection into the enclosing mapping, so
    /// the layout holds only where the caller proves that no such output is rendered.
    pub computed_keys: Vec<usize>,
}

impl YamlOwnership {
    /// Returns the semantic value child index of a `Pair` or `FlowPair` at `pair_index`,
    /// skipping its key and any attached `Comment` nodes.
    #[must_use]
    pub fn pair_value(&self, pair_index: usize) -> Option<usize> {
        let pair = self.nodes.get(pair_index)?;
        if !matches!(pair.kind, YamlNodeKind::Pair | YamlNodeKind::FlowPair) {
            return None;
        }
        self.nodes
            .iter()
            .enumerate()
            .skip(pair_index + 1)
            .take_while(|(_, child)| child.span.start <= pair.span.end)
            .find_map(|(index, child)| {
                (child.parent == Some(pair_index)
                    && !child.key
                    && child.kind != YamlNodeKind::Comment)
                    .then_some(index)
            })
    }
}

/// One structural YAML node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct YamlNode {
    /// The enclosing structural node.
    pub parent: Option<usize>,
    /// What the node is.
    pub kind: YamlNodeKind,
    /// The node is the key of its mapping entry.
    pub key: bool,
    /// The node's bytes in the skeleton.
    pub span: Span,
    /// The arm-local piece indices `[first, last]` whose bytes the node
    /// covers; `None` for a node of no bytes.
    pub pieces: Option<(usize, usize)>,
}

/// The structural node kinds ownership is expressed in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum YamlNodeKind {
    /// A YAML document.
    Document,
    /// An explicit `...` document-end token.
    DocumentEnd,
    /// A block mapping.
    Mapping,
    /// A block mapping entry.
    Pair,
    /// A block sequence.
    Sequence,
    /// A block sequence item.
    Item,
    /// A flow mapping `{…}`.
    FlowMapping,
    /// A flow mapping entry.
    FlowPair,
    /// A flow sequence `[…]`.
    FlowSequence,
    /// A flow scalar of the given style.
    Scalar(ScalarStyle),
    /// A `|` or `>` block scalar.
    BlockScalar {
        /// The content column resolved from the header and leading lines.
        indent: usize,
    },
    /// A `#` comment.
    Comment,
}

impl YamlNodeKind {
    fn is_collection(self) -> bool {
        matches!(
            self,
            Self::Mapping | Self::Sequence | Self::FlowMapping | Self::FlowSequence
        )
    }
}

/// The style of a flow scalar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScalarStyle {
    /// Unquoted.
    Plain,
    /// `'…'`.
    SingleQuoted,
    /// `"…"`.
    DoubleQuoted,
}

/// A block scalar and its header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockScalarOwnership {
    /// The block scalar's index in [`YamlOwnership::nodes`].
    pub node: usize,
    /// The decoded `|`/`>` header.
    pub header: BlockHeader,
}

/// A block scalar header, decoded as YAML defines it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockHeader {
    /// `|` keeps line breaks; `>` folds them.
    pub folded: bool,
    /// What happens to the final line breaks.
    pub chomping: Chomping,
    /// The explicit indentation indicator (`|2`), if any.
    pub indentation: Option<u8>,
}

/// Block scalar chomping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chomping {
    /// Default: keep one final line break.
    Clip,
    /// `-`: drop the final line breaks.
    Strip,
    /// `+`: keep every final line break.
    Keep,
}

/// The layout `arm` proves. A hole becomes a placeholder only when its
/// shape proves it stays inside one scalar token; any other hole makes the
/// arm uncertain.
#[must_use]
pub fn arm_layout(body: &RenderedBody<'_>, arm: &RenderedArm) -> ArmLayout {
    match layout(body, arm) {
        Ok(owned) => ArmLayout::Known(owned),
        Err(uncertainty) => ArmLayout::Uncertain(uncertainty),
    }
}

/// The skeleton of `arm`: literals verbatim and a placeholder token `h<i>`
/// for the arm's `i`-th piece when it is a hole.
///
/// # Errors
///
/// [`LayoutUncertainty::Provenance`] when a piece does not resolve in the
/// body's source, and [`LayoutUncertainty::Overflow`] beyond
/// [`MAX_SKELETON_BYTES`].
pub fn arm_skeleton(
    body: &RenderedBody<'_>,
    arm: &RenderedArm,
) -> Result<Skeleton, LayoutUncertainty> {
    build_skeleton(body, arm, false)
}

fn layout(body: &RenderedBody<'_>, arm: &RenderedArm) -> Result<YamlOwnership, LayoutUncertainty> {
    let skeleton = build_skeleton(body, arm, false)?;
    let mut may_be_empty = false;
    for piece in &arm.pieces {
        match body.pieces.get(piece.0) {
            Some(RenderedPiece::Hole {
                shape: HoleShape::Unknown,
                ..
            }) => return Err(LayoutUncertainty::RawHole),
            Some(RenderedPiece::Hole {
                shape: HoleShape::ScalarText { nonempty: false },
                ..
            }) => may_be_empty = true,
            _ => {}
        }
    }
    let owned = skeleton_ownership(skeleton)?;
    if !owned.computed_keys.is_empty() {
        return Err(LayoutUncertainty::MergeKey);
    }
    if may_be_empty {
        // An empty output is a permitted substitution too. It must keep every
        // node and its place; only a placeholder-only mapping value or block
        // item may vanish, leaving its entry with a null value.
        let empty = skeleton_ownership(build_skeleton(body, arm, true)?)
            .map_err(|_| LayoutUncertainty::Substitution)?;
        if structure(&owned) != structure(&empty) {
            return Err(LayoutUncertainty::Substitution);
        }
    }
    Ok(owned)
}

/// Concatenate the arm's pieces: literals verbatim, holes as a placeholder
/// token (or nothing, for the empty substitution).
fn build_skeleton(
    body: &RenderedBody<'_>,
    arm: &RenderedArm,
    empty: bool,
) -> Result<Skeleton, LayoutUncertainty> {
    let mut text = String::new();
    let mut segments = Vec::new();
    for (index, piece) in arm.pieces.iter().enumerate() {
        let start = text.len();
        let placeholder = match body.pieces.get(piece.0) {
            Some(RenderedPiece::Text { span, .. }) => {
                let literal = body
                    .source
                    .get(span.start..span.end)
                    .ok_or(LayoutUncertainty::Provenance)?;
                if start + literal.len() > MAX_SKELETON_BYTES {
                    return Err(LayoutUncertainty::Overflow);
                }
                text.push_str(literal);
                false
            }
            Some(RenderedPiece::Hole { .. }) => {
                if !empty {
                    let number = index.to_string();
                    if start + 1 + number.len() > MAX_SKELETON_BYTES {
                        return Err(LayoutUncertainty::Overflow);
                    }
                    text.push('h');
                    text.push_str(&number);
                }
                true
            }
            None => return Err(LayoutUncertainty::Provenance),
        };
        segments.push(SkeletonSegment {
            range: Span::new(start, text.len()),
            piece: index,
            placeholder,
        });
    }
    Ok(Skeleton { text, segments })
}

/// Failure while recovering YAML ownership, with the place go-yaml reports when known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OwnershipError {
    /// Why ownership could not be recovered.
    pub uncertainty: LayoutUncertainty,
    /// Displayed 1-based line number from go-yaml, when the reader reported one.
    pub line: Option<usize>,
    /// The byte offset of the token the reader could not accept, when known.
    pub offset: Option<usize>,
}

/// Parses a skeleton and maps its structural nodes to pieces.
///
/// Ownership describes these bytes only; callers must prove that substitutions preserve it.
///
/// # Errors
///
/// Returns layout uncertainty for parse errors or unsupported YAML ownership.
pub fn skeleton_ownership(skeleton: Skeleton) -> Result<YamlOwnership, LayoutUncertainty> {
    ownership(skeleton, false)
}

/// Owns only the first document decoded from one Helm `SplitManifests` chunk.
///
/// # Errors
///
/// Returns layout uncertainty when that document has parse errors or unsupported ownership.
pub fn first_document_ownership(skeleton: Skeleton) -> Result<YamlOwnership, LayoutUncertainty> {
    ownership(skeleton, true)
}

/// Owns only the first document decoded from one Helm `SplitManifests` chunk, preserving
/// go-yaml's 1-based diagnostic line when parsing fails.
///
/// # Errors
///
/// Returns [`OwnershipError`] with the layout uncertainty and go-yaml's error line when known.
pub fn first_document_ownership_with_error_line(
    skeleton: Skeleton,
) -> Result<YamlOwnership, OwnershipError> {
    ownership_with_error(skeleton, true)
}

/// Returns the first implicit block opener delivered before the input runs out.
/// The caller may supply a proved line break after the literal prefix.
#[must_use]
pub fn yaml_block_start(text: &str, line_break: bool) -> Option<(YamlNodeKind, usize)> {
    let mut reader = Reader::syntax_only();
    let mut first = None;
    for character in text.chars().chain(line_break.then_some('\n')) {
        reader
            .step_syntax(character, &mut |syntax| {
                if let Syntax::Token(token) = syntax
                    && first.is_none()
                    && token.kind != TokenKind::StreamStart
                {
                    first = Some(
                        match token.kind {
                            TokenKind::BlockMappingStart => Some(YamlNodeKind::Mapping),
                            TokenKind::BlockSequenceStart => Some(YamlNodeKind::Sequence),
                            _ => None,
                        }
                        .map(|kind| (kind, token.start.column)),
                    );
                }
                Ok(())
            })
            .ok()?;
        if let Some(first) = first {
            return first;
        }
    }
    None
}

const MAX_OWNERSHIP_SCRATCH_CAP: usize = 16_384;

#[derive(Default)]
struct OwnershipScratch {
    tokens: Vec<SlimToken>,
    events: Vec<SlimEvent>,
    drafts: Vec<Draft>,
    child_counts: Vec<usize>,
    offsets: Vec<usize>,
    cursor: Vec<usize>,
    flat_children: Vec<usize>,
    stack: Vec<(usize, Option<usize>)>,
}

thread_local! {
    static OWNERSHIP_SCRATCH: std::cell::RefCell<OwnershipScratch> =
        std::cell::RefCell::default();
}

struct OwnershipScratchGuard(OwnershipScratch);

impl OwnershipScratchGuard {
    fn take() -> Self {
        let scratch = OWNERSHIP_SCRATCH
            .try_with(|cell| {
                cell.try_borrow_mut()
                    .map(|mut scratch| std::mem::take(&mut *scratch))
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        Self(scratch)
    }
}

fn reset_vec<T>(vec: &mut Vec<T>) {
    vec.clear();
    if vec.capacity() > MAX_OWNERSHIP_SCRATCH_CAP {
        *vec = Vec::new();
    }
}

impl Drop for OwnershipScratchGuard {
    fn drop(&mut self) {
        let mut scratch = std::mem::take(&mut self.0);
        reset_vec(&mut scratch.tokens);
        reset_vec(&mut scratch.events);
        reset_vec(&mut scratch.drafts);
        reset_vec(&mut scratch.child_counts);
        reset_vec(&mut scratch.offsets);
        reset_vec(&mut scratch.cursor);
        reset_vec(&mut scratch.flat_children);
        reset_vec(&mut scratch.stack);
        let _ = OWNERSHIP_SCRATCH.try_with(|cell| {
            if let Ok(mut slot) = cell.try_borrow_mut() {
                *slot = scratch;
            }
        });
    }
}

/// Reads a skeleton with Helm's pinned go-yaml reader and maps its nodes to pieces.
///
/// `first_only` reads what Helm reads of one `SplitManifests` chunk: the first document.
/// Otherwise each later document is read by a fresh reader from the previous document's end.
fn ownership(skeleton: Skeleton, first_only: bool) -> Result<YamlOwnership, LayoutUncertainty> {
    ownership_with_error(skeleton, first_only).map_err(|err| err.uncertainty)
}

/// Reads a skeleton with Helm's pinned go-yaml reader and maps its nodes to pieces, preserving
/// go-yaml's 1-based error line on parse failure.
#[tracing::instrument(skip_all)]
fn ownership_with_error(
    skeleton: Skeleton,
    first_only: bool,
) -> Result<YamlOwnership, OwnershipError> {
    let unplaced = |uncertainty| OwnershipError {
        uncertainty,
        line: None,
        offset: None,
    };
    // Reader marks count characters; ASCII text needs no table to turn them into bytes.
    let offsets: Vec<usize> = if skeleton.text.is_ascii() {
        Vec::new()
    } else {
        skeleton
            .text
            .char_indices()
            .map(|(offset, _)| offset)
            .chain(std::iter::once(skeleton.text.len()))
            .collect()
    };
    let byte = |index: usize| {
        if offsets.is_empty() {
            index.min(skeleton.text.len())
        } else {
            offsets
                .get(index)
                .or(offsets.last())
                .copied()
                .unwrap_or_default()
        }
    };
    let has_comments = skeleton.text.as_bytes().contains(&b'#');
    let mut guard = OwnershipScratchGuard::take();
    let scratch = &mut guard.0;
    let mut tree = Tree {
        drafts: std::mem::take(&mut scratch.drafts),
    };
    tree.drafts.clear();
    let mut base = 0;
    loop {
        let rest = skeleton.text.get(byte(base)..).unwrap_or_default();
        scratch.tokens.clear();
        scratch.events.clear();
        read_first_document(rest, has_comments, &mut scratch.tokens, &mut scratch.events).map_err(
            |err| OwnershipError {
                uncertainty: LayoutUncertainty::Parse,
                line: (err.line() > 0).then_some(err.line()),
                offset: if err.kind() == ErrorKind::Reader {
                    // go-yaml reads ahead and names no position for a forbidden character.
                    forbidden_character(rest).map(|at| byte(base) + at)
                } else {
                    err.index().map(|index| byte(base + index))
                },
            },
        )?;
        let at = |mark: Mark| byte(base + mark.index);
        let Some(end) = tree.document(
            (&scratch.tokens, &scratch.events),
            &at,
            &skeleton.text,
            has_comments,
        )?
        else {
            break;
        };
        if first_only || end.index == 0 {
            break;
        }
        base += end.index;
    }
    let mut nodes = Vec::with_capacity(tree.drafts.len());
    let mut blocks = Vec::new();
    let flatten_result = tree.flatten(&skeleton, &mut nodes, &mut blocks, scratch);
    scratch.drafts = tree.drafts;
    flatten_result.map_err(unplaced)?;
    let computed_keys = computed_merge_keys(&nodes, &skeleton)?;
    Ok(YamlOwnership {
        skeleton,
        nodes,
        blocks,
        computed_keys,
    })
}

/// Whether Helm refuses one split manifest chunk of exactly these bytes.
///
/// Helm 4.2.3 decodes each chunk `SplitManifests` yields into `SimpleHead` through
/// sigs.k8s.io/yaml and the pinned go-yaml reader, and any failure aborts the render with
/// `YAML parse error on <template>` (`pkg/release/v1/util/manifest_sorter.go:150-153`).
#[must_use]
pub fn manifest_chunk_rejected(chunk: &str) -> bool {
    helm_schema_goyaml::unmarshal_json(chunk.as_bytes(), helm_schema_goyaml::Target::Head).is_err()
}

/// The pinned manifest-head rejection verdict, or `None` when distinct YAML keys can become
/// the same JSON key and Go's map iteration order may choose a different head value.
#[must_use]
pub fn manifest_chunk_rejection(chunk: &str) -> Option<bool> {
    let Ok(value) = helm_schema_goyaml::unmarshal(chunk.as_bytes()) else {
        return Some(true);
    };
    if helm_schema_goyaml::has_json_key_collisions(&value) {
        return None;
    }
    Some(helm_schema_goyaml::to_json(&value, helm_schema_goyaml::Target::Head).is_err())
}

/// The value sigs.k8s.io/yaml decodes from exactly these bytes, or `None` when the pinned
/// reader refuses them or the value has no JSON form.
#[must_use]
pub fn decoded_yaml_value(text: &str) -> Option<serde_json::Value> {
    helm_schema_goyaml::unmarshal_json(text.as_bytes(), helm_schema_goyaml::Target::Generic).ok()
}

#[derive(Clone, Copy)]
enum SlimTokenKind {
    BlockMappingStart,
    FlowMappingStart,
    BlockSequenceStart,
    FlowSequenceStart,
    BlockEntry,
    Other,
}

#[derive(Clone, Copy)]
struct SlimToken {
    kind: SlimTokenKind,
    start: Mark,
    end: Mark,
}

#[derive(Clone, Copy)]
enum SlimEventKind {
    Stream,
    DocumentStart,
    DocumentEnd {
        implicit: bool,
    },
    Alias,
    Scalar {
        style: ScalarStyleEvent,
        tagged: bool,
    },
    MappingStart {
        tagged: bool,
    },
    SequenceStart {
        tagged: bool,
    },
    CollectionEnd,
}

#[derive(Clone, Copy)]
struct SlimEvent {
    kind: SlimEventKind,
    start: Mark,
    end: Mark,
}

/// The tokens and events of the first document of `text`, as the pinned reader delivers them.
fn read_first_document(
    text: &str,
    collect_other_tokens: bool,
    tokens: &mut Vec<SlimToken>,
    events: &mut Vec<SlimEvent>,
) -> Result<(), helm_schema_goyaml::Error> {
    let mut reader = Reader::syntax_only();
    let mut observe = |syntax: Syntax<'_>| {
        match syntax {
            Syntax::Token(token) => {
                let kind = match token.kind {
                    TokenKind::BlockMappingStart => SlimTokenKind::BlockMappingStart,
                    TokenKind::FlowMappingStart => SlimTokenKind::FlowMappingStart,
                    TokenKind::BlockSequenceStart => SlimTokenKind::BlockSequenceStart,
                    TokenKind::FlowSequenceStart => SlimTokenKind::FlowSequenceStart,
                    TokenKind::BlockEntry => SlimTokenKind::BlockEntry,
                    TokenKind::StreamStart
                    | TokenKind::StreamEnd
                    | TokenKind::VersionDirective(..)
                    | TokenKind::TagDirective(..)
                    | TokenKind::DocumentStart
                    | TokenKind::DocumentEnd
                    | TokenKind::BlockEnd
                    | TokenKind::FlowSequenceEnd
                    | TokenKind::FlowMappingEnd
                    | TokenKind::FlowEntry
                    | TokenKind::Key
                    | TokenKind::Value
                    | TokenKind::Alias(_)
                    | TokenKind::Anchor(_)
                    | TokenKind::Tag(..)
                    | TokenKind::Scalar { .. } => {
                        if !collect_other_tokens {
                            return Ok(());
                        }
                        SlimTokenKind::Other
                    }
                };
                tokens.push(SlimToken {
                    kind,
                    start: token.start,
                    end: token.end,
                });
            }
            Syntax::Event(event) => {
                let kind = match &event.kind {
                    EventKind::StreamStart | EventKind::StreamEnd => SlimEventKind::Stream,
                    EventKind::DocumentStart { .. } => SlimEventKind::DocumentStart,
                    EventKind::DocumentEnd { implicit } => SlimEventKind::DocumentEnd {
                        implicit: *implicit,
                    },
                    EventKind::Alias(_) => SlimEventKind::Alias,
                    EventKind::Scalar {
                        anchor, tag, style, ..
                    } => SlimEventKind::Scalar {
                        style: *style,
                        tagged: !anchor.is_empty() || !tag.is_empty(),
                    },
                    EventKind::MappingStart { anchor, tag, .. } => SlimEventKind::MappingStart {
                        tagged: !anchor.is_empty() || !tag.is_empty(),
                    },
                    EventKind::SequenceStart { anchor, tag, .. } => SlimEventKind::SequenceStart {
                        tagged: !anchor.is_empty() || !tag.is_empty(),
                    },
                    EventKind::MappingEnd | EventKind::SequenceEnd => SlimEventKind::CollectionEnd,
                };
                events.push(SlimEvent {
                    kind,
                    start: event.start,
                    end: event.end,
                });
            }
        }
        Ok(())
    };
    reader.push_str_syntax(text, &mut observe)?;
    reader.finish_syntax(&mut observe)
}

fn push(
    drafts: &mut Vec<Draft>,
    parent: Option<usize>,
    kind: YamlNodeKind,
    key: bool,
    start: usize,
) -> usize {
    drafts.push(Draft {
        parent,
        kind,
        key,
        start,
        end: start,
    });
    drafts.len() - 1
}

/// A node before document order and piece coverage are fixed.
struct Draft {
    parent: Option<usize>,
    kind: YamlNodeKind,
    key: bool,
    start: usize,
    end: usize,
}

/// An open node whose children the reader is still delivering.
enum Frame {
    Document(usize),
    /// A mapping and its open entry, with whether the entry's value has started.
    Mapping {
        node: usize,
        flow: bool,
        entry: Option<(usize, bool)>,
    },
    /// A sequence and, in block style, its open item.
    Sequence {
        node: usize,
        flow: bool,
        item: Option<usize>,
    },
}

#[derive(Default)]
struct Tree {
    drafts: Vec<Draft>,
}

/// Where one read's tokens put collection openers, block entries and trivia.
struct TokenIndex {
    /// Collection openers sorted stably by start offset: `(start, mapping, flow, consumed)`.
    openers: Vec<(usize, bool, bool, bool)>,
    /// Block entry `-` indicators in token order.
    entries: std::vec::IntoIter<(usize, usize)>,
    /// Every token's extent.
    spans: Vec<(usize, usize)>,
}

impl TokenIndex {
    fn new(tokens: &[SlimToken], at: &impl Fn(Mark) -> usize, collect_spans: bool) -> Self {
        let mut openers = Vec::new();
        let mut sorted = true;
        let mut last_start = 0_usize;
        let mut entries = Vec::new();
        let mut spans = if collect_spans {
            Vec::with_capacity(tokens.len())
        } else {
            Vec::new()
        };
        for &SlimToken { kind, start, end } in tokens {
            let span = (at(start), at(end));
            if collect_spans {
                spans.push(span);
            }
            let opener = match kind {
                SlimTokenKind::BlockMappingStart => (true, false),
                SlimTokenKind::FlowMappingStart => (true, true),
                SlimTokenKind::BlockSequenceStart => (false, false),
                SlimTokenKind::FlowSequenceStart => (false, true),
                SlimTokenKind::BlockEntry => {
                    entries.push(span);
                    continue;
                }
                SlimTokenKind::Other => continue,
            };
            if span.0 < last_start {
                sorted = false;
            }
            last_start = span.0;
            openers.push((span.0, opener.0, opener.1, false));
        }
        if !sorted {
            openers.sort_by_key(|&(start, _, _, _)| start);
        }
        Self {
            openers,
            entries: entries.into_iter(),
            spans,
        }
    }

    /// Consumes the opener of a mapping or sequence starting at `start`; `Some(true)` when it
    /// is a flow bracket.
    fn flow(&mut self, start: usize, mapping: bool) -> Option<bool> {
        let first = self
            .openers
            .partition_point(|&(opener_start, _, _, _)| opener_start < start);
        for (opener_start, kind, flow, consumed) in
            self.openers.get_mut(first..).unwrap_or_default()
        {
            if *opener_start != start {
                break;
            }
            if !*consumed && *kind == mapping {
                *consumed = true;
                return Some(*flow);
            }
        }
        None
    }
}

/// Anchors, tags and aliases are interpretations the layout does not resolve.
fn untagged(tagged: bool) -> Result<(), LayoutUncertainty> {
    if tagged {
        Err(LayoutUncertainty::TagOrAlias)
    } else {
        Ok(())
    }
}

impl Tree {
    /// Adds the first document of one read; returns its end mark, or `None` for a stream
    /// without a document.
    fn document(
        &mut self,
        (tokens, events): (&[SlimToken], &[SlimEvent]),
        at: &impl Fn(Mark) -> usize,
        text: &str,
        has_comments: bool,
    ) -> Result<Option<Mark>, OwnershipError> {
        let mut index = TokenIndex::new(tokens, at, has_comments);
        let mut stack: Vec<Frame> = Vec::new();
        let mut document = None;
        for &SlimEvent { kind, start, end } in events {
            let (start, end_offset) = (at(start), at(end));
            let refused = |uncertainty| OwnershipError {
                uncertainty,
                line: None,
                offset: Some(start),
            };
            match kind {
                SlimEventKind::Stream => {}
                SlimEventKind::DocumentStart => {
                    let node = self.push(None, YamlNodeKind::Document, false, start);
                    document = Some(node);
                    stack.push(Frame::Document(node));
                }
                SlimEventKind::DocumentEnd { implicit } => {
                    let Some(node) = document else {
                        return Err(refused(LayoutUncertainty::Parse));
                    };
                    if !implicit {
                        let marker = self.push(Some(node), YamlNodeKind::DocumentEnd, false, start);
                        self.extend(marker, end_offset);
                    }
                    self.extend(node, end_offset);
                    if has_comments {
                        self.comments(node, &mut index.spans, text);
                    }
                    return Ok(Some(end));
                }
                SlimEventKind::Alias => return Err(refused(LayoutUncertainty::TagOrAlias)),
                SlimEventKind::Scalar { style, tagged } => {
                    untagged(tagged).map_err(refused)?;
                    self.scalar(&mut stack, &mut index, style, (start, end_offset), text)
                        .map_err(refused)?;
                }
                SlimEventKind::MappingStart { tagged } => {
                    untagged(tagged).map_err(refused)?;
                    self.open_collection(&mut stack, &mut index, true, start)
                        .map_err(refused)?;
                }
                SlimEventKind::SequenceStart { tagged } => {
                    untagged(tagged).map_err(refused)?;
                    self.open_collection(&mut stack, &mut index, false, start)
                        .map_err(refused)?;
                }
                SlimEventKind::CollectionEnd => {
                    self.close_collection(&mut stack, end_offset, text)
                        .map_err(refused)?;
                }
            }
        }
        Ok(None)
    }

    /// Adds a scalar of `style` spanning `(start, end)` in the slot it fills.
    fn scalar(
        &mut self,
        stack: &mut [Frame],
        index: &mut TokenIndex,
        style: ScalarStyleEvent,
        (start, end): (usize, usize),
        text: &str,
    ) -> Result<(), LayoutUncertainty> {
        let (parent, key) = self.open_slot(stack, &mut index.entries, start)?;
        // An empty node is implicit null: no bytes and no node, only an extent.
        if start < end {
            let kind = match style {
                ScalarStyleEvent::Plain => YamlNodeKind::Scalar(ScalarStyle::Plain),
                ScalarStyleEvent::SingleQuoted => YamlNodeKind::Scalar(ScalarStyle::SingleQuoted),
                ScalarStyleEvent::DoubleQuoted => YamlNodeKind::Scalar(ScalarStyle::DoubleQuoted),
                ScalarStyleEvent::Literal { indent } | ScalarStyleEvent::Folded { indent } => {
                    YamlNodeKind::BlockScalar { indent }
                }
            };
            let node = self.push(Some(parent), kind, key, start);
            // A block scalar's token runs through its final line breaks; the node spans its
            // header and content lines only.
            let end = if matches!(kind, YamlNodeKind::BlockScalar { indent: _ }) {
                start
                    + text
                        .get(start..end)
                        .unwrap_or_default()
                        .trim_end_matches([' ', '\t', '\r', '\n'])
                        .len()
            } else {
                end
            };
            self.extend(node, end);
        }
        self.close_slot(stack, end);
        Ok(())
    }

    /// Opens a mapping or sequence starting at `start` in the slot it fills.
    fn open_collection(
        &mut self,
        stack: &mut Vec<Frame>,
        index: &mut TokenIndex,
        mapping: bool,
        start: usize,
    ) -> Result<(), LayoutUncertainty> {
        let in_flow = stack.iter().any(|frame| match frame {
            Frame::Mapping { flow, .. } | Frame::Sequence { flow, .. } => *flow,
            Frame::Document(_) => false,
        });
        // Only a flow sequence's single-pair entry opens a mapping without a token.
        let flow = index.flow(start, mapping).unwrap_or(in_flow);
        let (parent, key) = self.open_slot(stack, &mut index.entries, start)?;
        let kind = match (mapping, flow) {
            (true, false) => YamlNodeKind::Mapping,
            (true, true) => YamlNodeKind::FlowMapping,
            (false, false) => YamlNodeKind::Sequence,
            (false, true) => YamlNodeKind::FlowSequence,
        };
        let node = self.push(Some(parent), kind, key, start);
        stack.push(if mapping {
            Frame::Mapping {
                node,
                flow,
                entry: None,
            }
        } else {
            Frame::Sequence {
                node,
                flow,
                item: None,
            }
        });
        Ok(())
    }

    /// Closes the innermost collection at its end event `end`.
    fn close_collection(
        &mut self,
        stack: &mut Vec<Frame>,
        end: usize,
        text: &str,
    ) -> Result<(), LayoutUncertainty> {
        let (node, flow) = match stack.pop() {
            Some(Frame::Mapping { node, flow, .. } | Frame::Sequence { node, flow, .. }) => {
                (node, flow)
            }
            Some(Frame::Document(_)) | None => return Err(LayoutUncertainty::Parse),
        };
        // A flow collection ends at its bracket. A block one ends at its last child, unless
        // the stream end closes it: then its `BLOCK-END` token sits at the end of input
        // (`scannerc.go:1029`) and the trailing trivia is its.
        if flow || end == text.len() {
            self.extend(node, end);
        }
        let end = self.drafts.get(node).map_or(end, |draft| draft.end);
        self.close_slot(stack, end);
        Ok(())
    }

    fn push(
        &mut self,
        parent: Option<usize>,
        kind: YamlNodeKind,
        key: bool,
        start: usize,
    ) -> usize {
        push(&mut self.drafts, parent, kind, key, start)
    }

    /// Extends a node and its ancestors to `end`.
    fn extend(&mut self, mut node: usize, end: usize) {
        while let Some(draft) = self.drafts.get_mut(node) {
            draft.end = draft.end.max(end);
            let Some(parent) = draft.parent else {
                return;
            };
            node = parent;
        }
    }

    /// The parent and key role of a node starting at `start`, opening its mapping entry
    /// or block sequence item.
    fn open_slot(
        &mut self,
        stack: &mut [Frame],
        entries: &mut impl Iterator<Item = (usize, usize)>,
        start: usize,
    ) -> Result<(usize, bool), LayoutUncertainty> {
        match stack.last_mut() {
            None => Err(LayoutUncertainty::Parse),
            Some(
                Frame::Document(node)
                | Frame::Sequence {
                    node, flow: true, ..
                },
            ) => Ok((*node, false)),
            Some(Frame::Mapping {
                entry: Some((pair, value)),
                ..
            }) => {
                *value = true;
                Ok((*pair, false))
            }
            Some(Frame::Mapping {
                node,
                flow,
                entry: entry @ None,
            }) => {
                let kind = if *flow {
                    YamlNodeKind::FlowPair
                } else {
                    YamlNodeKind::Pair
                };
                let pair = push(&mut self.drafts, Some(*node), kind, false, start);
                *entry = Some((pair, false));
                Ok((pair, true))
            }
            Some(Frame::Sequence {
                node,
                flow: false,
                item,
            }) => {
                // Each block item owns the next `-` indicator, in token order.
                let (dash, dash_end) = entries.next().ok_or(LayoutUncertainty::Parse)?;
                let index = push(
                    &mut self.drafts,
                    Some(*node),
                    YamlNodeKind::Item,
                    false,
                    dash,
                );
                *item = Some(index);
                self.extend(index, dash_end);
                Ok((index, false))
            }
        }
    }

    /// Completes the slot a node ending at `end` filled: an entry after its value, an item
    /// after its node.
    fn close_slot(&mut self, stack: &mut [Frame], end: usize) {
        let open = match stack.last_mut() {
            None | Some(Frame::Document(_)) => None,
            Some(Frame::Mapping { entry, .. }) => match *entry {
                Some((pair, true)) => {
                    *entry = None;
                    Some(pair)
                }
                Some((pair, false)) => Some(pair),
                None => None,
            },
            Some(Frame::Sequence { item, .. }) => item.take(),
        };
        if let Some(open) = open {
            self.extend(open, end);
        }
    }

    /// Adds a node for each comment between the document's tokens.
    ///
    /// Outside its tokens a document holds only blanks, line breaks and comments
    /// (`scannerc.go:1443`), so a `#` there starts a comment that runs to the line break.
    fn comments(&mut self, document: usize, spans: &mut [(usize, usize)], text: &str) {
        let Some(Draft { start, end, .. }) = self.drafts.get(document) else {
            return;
        };
        let (start, end) = (*start, *end);
        if !text
            .get(start..end)
            .unwrap_or_default()
            .as_bytes()
            .contains(&b'#')
        {
            return;
        }
        spans.sort_unstable();
        let mut gaps = Vec::new();
        let mut cursor = start;
        for &(token_start, token_end) in spans.iter() {
            if token_start > cursor {
                gaps.push((cursor, token_start.min(end)));
            }
            cursor = cursor.max(token_end);
        }
        if cursor < end {
            gaps.push((cursor, end));
        }
        let mut comments = Vec::new();
        for (gap_start, gap_end) in gaps {
            let gap = text.get(gap_start..gap_end).unwrap_or_default();
            let mut offset = 0;
            while let Some(found) = gap.get(offset..).and_then(|rest| rest.find('#')) {
                let comment_start = offset + found;
                let length = gap
                    .get(comment_start..)
                    .unwrap_or_default()
                    .find(helm_schema_goyaml::is_yaml_line_break)
                    .unwrap_or(gap.len() - comment_start);
                comments.push((
                    gap_start + comment_start,
                    gap_start + comment_start + length,
                ));
                offset = comment_start + length;
            }
        }
        if comments.is_empty() {
            return;
        }
        // Containers were created at their starts, parents first, so one sweep keeps the
        // chain of those containing the current comment.
        let containers: Vec<usize> = (document + 1..self.drafts.len())
            .filter(|index| {
                self.drafts.get(*index).is_some_and(|draft| {
                    !matches!(
                        draft.kind,
                        YamlNodeKind::Scalar(_)
                            | YamlNodeKind::BlockScalar { indent: _ }
                            | YamlNodeKind::Comment
                            | YamlNodeKind::DocumentEnd
                            | YamlNodeKind::Document
                    )
                })
            })
            .collect();
        let mut next = containers.iter().peekable();
        let mut open: Vec<(usize, usize)> = Vec::new();
        for (from, to) in comments {
            while let Some(&&index) = next.peek() {
                let Some(draft) = self.drafts.get(index) else {
                    break;
                };
                if draft.start > from {
                    break;
                }
                open.retain(|(_, end)| *end > draft.start);
                open.push((index, draft.end));
                next.next();
            }
            open.retain(|(_, end)| *end > from);
            let parent = open.last().map_or(document, |(index, _)| *index);
            let node = self.push(Some(parent), YamlNodeKind::Comment, false, from);
            if let Some(draft) = self.drafts.get_mut(node) {
                draft.end = to;
            }
        }
    }

    /// Emits nodes in document order, parents before children.
    fn flatten(
        &self,
        skeleton: &Skeleton,
        nodes: &mut Vec<YamlNode>,
        blocks: &mut Vec<BlockScalarOwnership>,
        scratch: &mut OwnershipScratch,
    ) -> Result<(), LayoutUncertainty> {
        let count = self.drafts.len();
        scratch.child_counts.clear();
        scratch.child_counts.resize(count, 0);
        let mut roots = Vec::new();
        for (index, draft) in self.drafts.iter().enumerate() {
            match draft
                .parent
                .and_then(|parent| scratch.child_counts.get_mut(parent))
            {
                Some(slot) => *slot += 1,
                None => roots.push(index),
            }
        }
        scratch.offsets.clear();
        scratch.offsets.reserve(count + 1);
        let mut total = 0_usize;
        for &child_count in &scratch.child_counts {
            scratch.offsets.push(total);
            total += child_count;
        }
        scratch.offsets.push(total);
        scratch.cursor.clear();
        scratch
            .cursor
            .extend_from_slice(scratch.offsets.get(..count).unwrap_or_default());
        scratch.flat_children.clear();
        scratch.flat_children.resize(total, 0);
        for (index, draft) in self.drafts.iter().enumerate() {
            if let Some(parent) = draft.parent
                && let Some(pos) = scratch.cursor.get_mut(parent)
                && let Some(slot) = scratch.flat_children.get_mut(*pos)
            {
                *slot = index;
                *pos += 1;
            }
        }
        for parent in 0..count {
            let (Some(&start), Some(&end)) =
                (scratch.offsets.get(parent), scratch.offsets.get(parent + 1))
            else {
                continue;
            };
            if end - start > 1
                && let Some(siblings) = scratch.flat_children.get_mut(start..end)
                && !siblings.is_sorted_by_key(|&index| self.drafts.get(index).map(|d| d.start))
            {
                siblings.sort_by_key(|&index| self.drafts.get(index).map(|draft| draft.start));
            }
        }
        scratch.stack.clear();
        scratch
            .stack
            .extend(roots.into_iter().rev().map(|root| (root, None)));
        let mut seg_hint = 0_usize;
        while let Some((index, parent)) = scratch.stack.pop() {
            let Some(Draft {
                parent: _,
                kind,
                key,
                start,
                end,
            }) = self.drafts.get(index)
            else {
                continue;
            };
            let span = Span::new(*start, *end);
            let position = nodes.len();
            nodes.push(YamlNode {
                parent,
                kind: *kind,
                key: *key,
                span,
                pieces: covered_pieces_hinted(skeleton, span, &mut seg_hint),
            });
            if matches!(*kind, YamlNodeKind::BlockScalar { indent: _ }) {
                let text = skeleton.text.get(span.start..span.end).unwrap_or_default();
                blocks.push(BlockScalarOwnership {
                    node: position,
                    header: block_header(text).ok_or(LayoutUncertainty::Parse)?,
                });
            }
            if let (Some(&start), Some(&end)) =
                (scratch.offsets.get(index), scratch.offsets.get(index + 1))
                && let Some(siblings) = scratch.flat_children.get(start..end)
            {
                scratch
                    .stack
                    .extend(siblings.iter().rev().map(|child| (*child, Some(position))));
            }
        }
        Ok(())
    }
}

/// The first and last arm-local pieces whose bytes intersect `span`, using a
/// monotonic segment cursor hint to skip binary searches on document-ordered nodes.
fn covered_pieces_hinted(
    skeleton: &Skeleton,
    span: Span,
    hint: &mut usize,
) -> Option<(usize, usize)> {
    let segments = &skeleton.segments;
    if span.start < span.end
        && let Some(seg) = segments.get(*hint)
    {
        if seg.range.start <= span.start && span.start < seg.range.end {
            let prev_ok = *hint == 0
                || segments
                    .get(*hint - 1)
                    .is_some_and(|prev| prev.range.end <= span.start);
            if prev_ok && span.end <= seg.range.end {
                let next_ok = segments
                    .get(*hint + 1)
                    .is_none_or(|next| next.range.start >= span.end);
                if next_ok {
                    return Some((seg.piece, seg.piece));
                }
            }
        } else if seg.range.end <= span.start {
            let mut probe = *hint + 1;
            let limit = (probe + 8).min(segments.len());
            while probe < limit
                && segments
                    .get(probe)
                    .is_some_and(|candidate| candidate.range.end <= span.start)
            {
                probe += 1;
            }
            if let Some(candidate) = segments.get(probe)
                && candidate.range.end > span.start
            {
                *hint = probe;
                if candidate.range.start < span.end
                    && span.end <= candidate.range.end
                    && segments
                        .get(probe + 1)
                        .is_none_or(|next| next.range.start >= span.end)
                {
                    return Some((candidate.piece, candidate.piece));
                }
            }
        }
    }
    let first = segments.partition_point(|segment| segment.range.end <= span.start);
    let end = first
        + segments
            .get(first..)
            .unwrap_or_default()
            .partition_point(|segment| segment.range.start < span.end);
    let covered = segments.get(first..end)?;
    if !covered.is_empty() {
        *hint = first;
    }
    Some((covered.first()?.piece, covered.last()?.piece))
}

/// Decode a block scalar header: `|` or `>`, then at most one chomping
/// indicator and one indentation digit in either order, as YAML 1.2 §8.1.1
/// defines it. The header ends at the first blank, comment or line break.
fn block_header(text: &str) -> Option<BlockHeader> {
    let mut chars = text.chars();
    let folded = match chars.next()? {
        '|' => false,
        '>' => true,
        _ => return None,
    };
    let mut chomping = None;
    let mut indentation = None;
    for c in chars {
        match c {
            '-' | '+' if chomping.is_none() => {
                chomping = Some(if c == '-' {
                    Chomping::Strip
                } else {
                    Chomping::Keep
                });
            }
            '1'..='9' if indentation.is_none() => indentation = c.to_digit(10)?.try_into().ok(),
            ' ' | '\t' | '\r' | '\n' | '#' => break,
            _ => return None,
        }
    }
    Some(BlockHeader {
        folded,
        chomping: chomping.unwrap_or(Chomping::Clip),
        indentation,
    })
}

/// The plain mapping keys over a collection that a hole's output can turn into the merge key `<<`.
/// Helm then merges the collection's entries into the enclosing mapping; over a scalar or null it
/// refuses the document, so such a key cannot change a rendered layout. A key whose literal bytes
/// already spell `<<` leaves the layout uncertain.
fn computed_merge_keys(
    nodes: &[YamlNode],
    skeleton: &Skeleton,
) -> Result<Vec<usize>, OwnershipError> {
    let mut computed = Vec::new();
    for (index, key) in nodes.iter().enumerate() {
        if !key.key || key.kind != YamlNodeKind::Scalar(ScalarStyle::Plain) {
            continue;
        }
        let spelling = merge_key_spelling(skeleton, key.span);
        if spelling == MergeKeySpelling::Never
            || !nodes
                .iter()
                .any(|value| value.parent == key.parent && !value.key && value.kind.is_collection())
        {
            continue;
        }
        if spelling == MergeKeySpelling::Literal {
            return Err(OwnershipError {
                uncertainty: LayoutUncertainty::MergeKey,
                line: None,
                offset: Some(key.span.start),
            });
        }
        computed.push(index);
    }
    Ok(computed)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MergeKeySpelling {
    /// The literal bytes are `<<`.
    Literal,
    /// The literal bytes are at most one `<`, and a hole can print the rest.
    Computed,
    Never,
}

/// How the key at `span` can spell `<<`.
fn merge_key_spelling(skeleton: &Skeleton, span: Span) -> MergeKeySpelling {
    let first = skeleton
        .segments
        .partition_point(|segment| segment.range.end <= span.start);
    let mut literal = 0_usize;
    let mut computed = false;
    for segment in skeleton
        .segments
        .get(first..)
        .unwrap_or_default()
        .iter()
        .take_while(|segment| segment.range.start < span.end)
    {
        if segment.placeholder {
            computed = true;
            continue;
        }
        let start = segment.range.start.max(span.start);
        let end = segment.range.end.min(span.end);
        let text = skeleton.text.get(start..end).unwrap_or_default();
        if text.bytes().any(|byte| byte != b'<') {
            return MergeKeySpelling::Never;
        }
        literal += text.len();
    }
    match (literal, computed) {
        (2, _) => MergeKeySpelling::Literal,
        (0 | 1, true) => MergeKeySpelling::Computed,
        _ => MergeKeySpelling::Never,
    }
}

/// The structure a substitution must preserve: every node's kind, key role
/// and parent, except a placeholder-only scalar that is a mapping value or
/// a block sequence item (an empty output leaves its entry with a null
/// value). A flow sequence element or a key made of placeholder bytes only
/// is kept, so its disappearance changes the structure.
fn structure(owned: &YamlOwnership) -> Vec<(YamlNodeKind, bool, Option<usize>)> {
    let skeleton = &owned.skeleton;
    let may_vanish = |node: &YamlNode| {
        let parent = node
            .parent
            .and_then(|parent| owned.nodes.get(parent))
            .map(|parent| parent.kind);
        if !matches!(node.kind, YamlNodeKind::Scalar(_))
            || node.key
            || !matches!(
                parent,
                Some(YamlNodeKind::Pair | YamlNodeKind::FlowPair | YamlNodeKind::Item)
            )
        {
            return false;
        }
        let first = skeleton
            .segments
            .partition_point(|segment| segment.range.end <= node.span.start);
        skeleton
            .segments
            .get(first..)
            .unwrap_or_default()
            .iter()
            .take_while(|segment| segment.range.start < node.span.end)
            .all(|segment| segment.placeholder)
    };
    // Kept nodes renumbered, so a vanished leaf shifts no parent reference.
    let mut kept_index = Vec::with_capacity(owned.nodes.len());
    let mut kept = Vec::new();
    for node in &owned.nodes {
        if may_vanish(node) {
            kept_index.push(None);
            continue;
        }
        kept_index.push(Some(kept.len()));
        let parent = node
            .parent
            .and_then(|parent| kept_index.get(parent).copied().flatten());
        kept.push((node.kind, node.key, parent));
    }
    kept
}

#[cfg(test)]
#[path = "tests/yaml.rs"]
mod tests;
