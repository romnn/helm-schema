//! A partial YAML scalar-token transducer; missing transitions mean unknown.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::hash::Hash;
use std::rc::Rc;
use std::sync::Arc;

use ahash::AHashMap;

use super::kinds::GoType;
use super::relationship::TextTransform;

use helm_schema_core::{Guard, Predicate, PredicateMemo, ValuePattern, ValuesPath};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum LexicalState {
    PlainStart,
    Plain,
    PlainColon,
    Directive,
    DirectiveInvalid,
    FlowEmptyStart,
    FlowMappingStart,
    /// A word inside the one flow sequence a plain start opened (`[` at the start of a scalar).
    FlowSequenceWord,
    FlowEnd,
    Double,
    Single,
    SingleEnd,
    Closed,
    Separated,
    Comment,
    LineStart,
    LineWord,
    LineInvalid,
    ClosedCollection,
    CollectionInvalid,
    BlockInvalid,
    Escape,
    FoldedDouble,
    Hex1,
    Hex2,
    Hex3,
    Hex4,
    Unicode4,
    Unicode5,
    Unicode5Max,
    Unicode6,
    Unicode7,
    Unicode8,
    Surrogate3,
    Invalid,
    /// A plain scalar's leading `-`, plain only before a safe character in block and flow.
    PlainDash,
    /// Two leading dashes; a third may complete Helm's line-start document separator.
    PlainDashes,
    /// The plain states of a scalar inside a flow collection, where `[` and `]` end it.
    FlowPlainStart,
    FlowPlain,
    FlowPlainColon,
    FlowPlainDash,
    FlowPlainDashes,
    TruncatableStart,
    TruncatableWord,
}

impl LexicalState {
    pub(super) fn step(self, character: char) -> Option<Self> {
        self.step_char(character, false)
    }

    fn step_char(self, character: char, safe_lt: bool) -> Option<Self> {
        if self.is_absorbing() {
            return Some(self);
        }
        if matches!(self, Self::TruncatableStart | Self::TruncatableWord) {
            // Every nonempty byte prefix must leave the same plain-word state.
            let plain = if self == Self::TruncatableStart {
                Self::PlainStart
            } else {
                Self::Plain
            };
            return (character.is_ascii()
                && (self != Self::TruncatableStart || character.is_ascii_alphanumeric())
                && plain.step_char(character, safe_lt) == Some(Self::Plain))
            .then_some(Self::TruncatableWord);
        }
        if helm_schema_syntax::is_yaml_line_break(character) {
            return self.line_break();
        }
        if let Some(block) = self.flow_plain_as_block() {
            let next = block.step_char(character, safe_lt)?;
            return match next.flow_plain() {
                // Any YAML 1.1 flow indicator ends the scalar and changes the enclosing collection.
                Some(_) if matches!(character, '[' | ']' | ',' | '?' | '{' | '}') => None,
                Some(flow) => Some(flow),
                None => Some(next),
            };
        }
        self.step_block(character, safe_lt)
    }

    fn line_break(self) -> Option<Self> {
        Some(match self {
            Self::Double | Self::Escape | Self::FoldedDouble => Self::FoldedDouble,
            Self::FlowEmptyStart | Self::FlowMappingStart | Self::FlowSequenceWord => self,
            Self::Closed | Self::SingleEnd | Self::Separated | Self::Comment | Self::LineStart => {
                Self::LineStart
            }
            Self::LineWord => Self::LineInvalid,
            _ => return None,
        })
    }

    fn step_block(self, character: char, safe_lt: bool) -> Option<Self> {
        use LexicalState::{
            BlockInvalid, Closed, ClosedCollection, CollectionInvalid, Comment, Directive,
            DirectiveInvalid, Double, Escape, FlowEmptyStart, FlowEnd, FlowMappingStart, FlowPlain,
            FlowPlainColon, FlowPlainDash, FlowPlainDashes, FlowPlainStart, FlowSequenceWord,
            FoldedDouble, Hex1, Hex2, Hex3, Hex4, Invalid, LineInvalid, LineStart, LineWord, Plain,
            PlainColon, PlainDash, PlainDashes, PlainStart, Separated, Single, SingleEnd,
            Surrogate3, Unicode4, Unicode5, Unicode5Max, Unicode6, Unicode7, Unicode8,
        };
        // Removing Helm's `<no value>` marker cannot change any transition in this alphabet;
        // a literal `<` is admitted only when the surrounding literal proves no marker can match.
        if (character == '<' && !safe_lt) || !matches!(character, '\t' | ' '..='~') {
            return None;
        }
        Some(match self {
            PlainStart if character == ' ' => PlainStart,
            PlainStart if character == '[' => FlowEmptyStart,
            PlainStart if character == '{' => FlowMappingStart,
            FlowMappingStart if matches!(character, ' ' | '\t') => FlowMappingStart,
            FlowMappingStart if character == '}' => FlowEnd,
            FlowEmptyStart | FlowSequenceWord => return self.flow_sequence_step(character),
            PlainStart if character == '%' => Directive,
            Directive if character == '!' => DirectiveInvalid,
            PlainStart if character == '-' => PlainDash,
            PlainDash if character == '-' => PlainDashes,
            PlainStart | PlainDash | PlainDashes
                if character.is_ascii_alphanumeric()
                    || "_./".contains(character)
                    || (safe_lt && character == '<') =>
            {
                Plain
            }
            Plain | PlainColon if character == ':' => PlainColon,
            PlainColon if matches!(character, ' ' | '\t') => BlockInvalid,
            // Inside a block plain scalar, every printable ASCII byte except `#` (comment after
            // space), `:` (`PlainColon`), `<` (marker unless literal-safe), and `\t` stays plain
            // (receipts: `transfer/helm-receipts/textcap-plain-lexical/`).
            Plain | PlainColon if !matches!(character, '#' | '\t') => Plain,
            // Flow plain states never reach here: they delegate to their block twins above.
            Directive
            | PlainStart
            | PlainDash
            | PlainDashes
            | Plain
            | PlainColon
            | FlowPlainStart
            | FlowPlain
            | FlowPlainColon
            | FlowPlainDash
            | FlowPlainDashes
            | Self::TruncatableStart
            | Self::TruncatableWord => {
                return None;
            }
            Double => match character {
                '"' => Closed,
                '\\' => Escape,
                _ => Double,
            },
            FoldedDouble => match character {
                ' ' | '\t' => FoldedDouble,
                // A line-start document marker may span several frozen terms.
                '-' | '.' => return None,
                _ => return Double.step_char(character, safe_lt),
            },
            Single if character == '\'' => SingleEnd,
            Single => Single,
            SingleEnd if character == '\'' => Single,
            Closed | SingleEnd | Separated => match character {
                ' ' | '\t' => Separated,
                ',' | ':' | '[' | '{' => BlockInvalid,
                ']' | '}' => ClosedCollection,
                '#' => Comment,
                _ => Invalid,
            },
            Comment => Comment,
            // A word at column zero may still become a simple key.
            LineStart if character.is_ascii_alphanumeric() || character == '_' => LineWord,
            LineStart if character == '#' => Comment,
            LineWord if character != ':' => LineWord,
            FlowMappingStart | LineStart | LineWord => return None,
            ClosedCollection => match character {
                ' ' | '\t' => self,
                ']' | '}' | ',' | ':' | '#' => return None,
                _ => CollectionInvalid,
            },
            // A closed flow value on an inline block mapping pair (`k: []://...`, `k: []: 1`)
            // cannot be followed by `:` in YAML 1.1 (`transfer/helm-receipts/textcap-plain-lexical/`).
            FlowEnd => match character {
                ' ' | '\t' => self,
                ':' => BlockInvalid,
                ']' | '}' | ',' | '#' => return None,
                _ => CollectionInvalid,
            },
            Escape => escape(character),
            Hex1 => hexadecimal(character, Double),
            Hex2 => hexadecimal(character, Hex1),
            Hex3 => hexadecimal(character, Hex2),
            Unicode4 if matches!(character, 'd' | 'D') => Surrogate3,
            Hex4 | Unicode4 => hexadecimal(character, Hex3),
            Unicode5 if character == '0' => Unicode4,
            Unicode5 => hexadecimal(character, Hex4),
            Unicode5Max if character == '0' => Hex4,
            Unicode6 if character == '0' => Unicode5,
            Unicode6 if character == '1' => Unicode5Max,
            Unicode7 if character == '0' => Unicode6,
            Unicode8 if character == '0' => Unicode7,
            Surrogate3 if matches!(character, '0'..='7') => Hex2,
            Unicode5Max | Unicode6 | Unicode7 | Unicode8 | Surrogate3 => Invalid,
            BlockInvalid | CollectionInvalid | DirectiveInvalid | Invalid | LineInvalid => self,
        })
    }

    /// A flow sequence opened at a plain start: entries are plain words separated by spaces until
    /// its closing bracket; a collection opener or closer right after a word is not a separator,
    /// so the decoder fails there.
    fn flow_sequence_step(self, character: char) -> Option<Self> {
        let word = |extra: &str| character.is_ascii_alphanumeric() || extra.contains(character);
        Some(match self {
            Self::FlowEmptyStart if character == ' ' => Self::FlowEmptyStart,
            Self::FlowEmptyStart | Self::FlowSequenceWord if character == ']' => Self::FlowEnd,
            Self::FlowEmptyStart if word("_./+") => Self::FlowSequenceWord,
            Self::FlowSequenceWord if word("_./+-") => Self::FlowSequenceWord,
            Self::FlowSequenceWord if character == ' ' => Self::FlowEmptyStart,
            Self::FlowSequenceWord if "[{}".contains(character) => Self::Invalid,
            _ => return None,
        })
    }

    /// The block twin of a flow plain state.
    fn flow_plain_as_block(self) -> Option<Self> {
        match self {
            Self::FlowPlainStart => Some(Self::PlainStart),
            Self::FlowPlain => Some(Self::Plain),
            Self::FlowPlainColon => Some(Self::PlainColon),
            Self::FlowPlainDash => Some(Self::PlainDash),
            Self::FlowPlainDashes => Some(Self::PlainDashes),
            _ => None,
        }
    }

    /// The flow twin of a block plain state.
    pub(super) fn flow_plain(self) -> Option<Self> {
        match self {
            Self::PlainStart => Some(Self::FlowPlainStart),
            Self::Plain => Some(Self::FlowPlain),
            Self::PlainColon => Some(Self::FlowPlainColon),
            Self::PlainDash => Some(Self::FlowPlainDash),
            Self::PlainDashes => Some(Self::FlowPlainDashes),
            _ => None,
        }
    }

    pub(super) fn is_absorbing(self) -> bool {
        matches!(
            self,
            Self::Invalid
                | Self::BlockInvalid
                | Self::CollectionInvalid
                | Self::DirectiveInvalid
                | Self::LineInvalid
        )
    }

    /// State certified for a prefix-preserving edit of a truncatable word.
    pub(super) fn edited_word_end(self, transform: &TextTransform) -> Option<Self> {
        let preserves_word = match transform {
            TextTransform::Truncate(width) => *width > 0,
            TextTransform::TrimPrefix(affix) | TextTransform::TrimSuffix(affix) => {
                // This affix cannot erase the entire word.
                affix
                    .chars()
                    .next()
                    .is_none_or(|first| Self::TruncatableStart.step(first).is_none())
            }
            TextTransform::Upper
            | TextTransform::Lower
            | TextTransform::Replace { from: _, to: _ }
            | TextTransform::Cut(_)
            | TextTransform::RegexReplace {
                pattern: _,
                replacement: _,
            }
            | TextTransform::CodecRoundTrip => false,
        };
        if !preserves_word {
            return None;
        }
        match self {
            Self::PlainStart | Self::Plain => Some(Self::Plain),
            Self::TruncatableStart | Self::TruncatableWord => Some(Self::TruncatableWord),
            _ => None,
        }
    }

    pub(super) fn depends_on_column_zero(self) -> bool {
        matches!(self, Self::LineStart | Self::LineWord | Self::LineInvalid)
    }

    pub(super) fn is_unterminated(self) -> bool {
        match self {
            Self::PlainStart
            | Self::PlainDash
            | Self::PlainDashes
            | Self::PlainColon
            | Self::FlowPlainStart
            | Self::FlowPlainDash
            | Self::FlowPlainDashes
            | Self::FlowPlainColon
            | Self::FlowPlain
            | Self::Directive
            | Self::DirectiveInvalid
            | Self::Plain
            | Self::FlowEnd
            | Self::Closed
            | Self::SingleEnd
            | Self::Separated
            | Self::Comment
            | Self::LineStart
            | Self::LineWord
            | Self::LineInvalid
            | Self::ClosedCollection
            | Self::CollectionInvalid
            | Self::BlockInvalid
            | Self::Invalid
            | Self::TruncatableStart
            | Self::TruncatableWord => false,
            Self::Double
            | Self::FlowEmptyStart
            | Self::FlowMappingStart
            | Self::FlowSequenceWord
            | Self::FoldedDouble
            | Self::Single
            | Self::Escape
            | Self::Hex1
            | Self::Hex2
            | Self::Hex3
            | Self::Hex4
            | Self::Unicode4
            | Self::Unicode5
            | Self::Unicode5Max
            | Self::Unicode6
            | Self::Unicode7
            | Self::Unicode8
            | Self::Surrogate3 => true,
        }
    }
}

fn escape(character: char) -> LexicalState {
    match character {
        'x' => LexicalState::Hex2,
        'u' => LexicalState::Unicode4,
        'U' => LexicalState::Unicode8,
        '0' | 'a' | 'b' | 't' | '\t' | 'n' | 'v' | 'f' | 'r' | 'e' | ' ' | '"' | '\\' | '\''
        | 'N' | '_' | 'L' | 'P' => LexicalState::Double,
        _ => LexicalState::Invalid,
    }
}

fn alphabet() -> impl Iterator<Item = char> {
    ['\t', '\n', '\r']
        .into_iter()
        .chain(' '..='~')
        .chain(['\u{85}', '\u{2028}', '\u{2029}'])
}

fn hexadecimal(character: char, next: LexicalState) -> LexicalState {
    if character.is_ascii_hexdigit() {
        next
    } else {
        LexicalState::Invalid
    }
}

// Reachability derives the finite state set from the transition function.
static STATES: std::sync::LazyLock<Vec<LexicalState>> = std::sync::LazyLock::new(|| {
    let mut states = vec![
        LexicalState::PlainStart,
        LexicalState::FlowPlainStart,
        LexicalState::Double,
        LexicalState::Single,
        // Formatted empty arrays enter at their closing boundary.
        LexicalState::FlowEnd,
    ];
    let mut index = 0;
    while let Some(state) = states.get(index).copied() {
        for character in alphabet() {
            if let Some(next) = state.step(character)
                && !states.contains(&next)
            {
                states.push(next);
            }
        }
        index += 1;
    }
    states.sort();
    states
});

fn lexical_states(start: LexicalState) -> &'static [LexicalState] {
    match start {
        LexicalState::TruncatableStart | LexicalState::TruncatableWord => &[
            LexicalState::TruncatableStart,
            LexicalState::TruncatableWord,
        ],
        _ => &STATES,
    }
}

type Languages = BTreeMap<LexicalState, String>;
pub(super) type States = BTreeMap<LexicalState, Predicate>;
type Cache<K, V> = RefCell<AHashMap<K, Rc<V>>>;
const MAX_CACHE_ENTRIES: usize = 4_096;

// Cached transfers are pure grammar queries; conditions and heap facts compose at the caller.
fn cached<K: Eq + Hash, V>(cache: &Cache<K, V>, key: K, build: impl FnOnce() -> V) -> Rc<V> {
    if let Some(value) = cache.borrow().get(&key).cloned() {
        return value;
    }
    let value = Rc::new(build());
    let mut entries = cache.borrow_mut();
    if entries.len() >= MAX_CACHE_ENTRIES {
        entries.clear();
    }
    entries.insert(key, Rc::clone(&value));
    value
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct LanguageContext {
    start: LexicalState,
    suffixes: Vec<String>,
    transforms: Vec<TextTransform>,
}
thread_local! {
    static LANGUAGES: Cache<LanguageContext, Languages> = RefCell::default();
}

fn languages(start: LexicalState, suffixes: &[&str]) -> Rc<Languages> {
    mapped_languages(start, suffixes, &[])
}

fn mapped_languages(
    start: LexicalState,
    suffixes: &[&str],
    transforms: &[TextTransform],
) -> Rc<Languages> {
    LANGUAGES.with(|cache| {
        cached(
            cache,
            LanguageContext {
                start,
                suffixes: suffixes.iter().map(|text| (*text).to_owned()).collect(),
                transforms: transforms.to_vec(),
            },
            || preimage_languages(start, suffixes, transforms),
        )
    })
}

pub(super) fn compose(
    states: States,
    mut transfer: impl FnMut(LexicalState) -> States,
    memo: &PredicateMemo,
) -> States {
    let mut result = States::new();
    for (state, condition) in states {
        if condition == Predicate::False {
            continue;
        }
        for (end, guard) in transfer(state) {
            if guard == Predicate::False {
                continue;
            }
            let combined = if condition == Predicate::True {
                if guard == Predicate::True {
                    Predicate::True
                } else {
                    memo.normalize(guard)
                }
            } else if guard == Predicate::True {
                memo.normalize(condition.clone())
            } else {
                memo.normalize(Predicate::all(vec![condition.clone(), guard]))
            };
            merge(&mut result, end, combined, memo);
        }
    }
    result
}

/// Whether a literal `<` at `offset` in `text` cannot begin or complete Helm's `<no value>`
/// marker under any preceding or following text.
fn safe_literal_lt(text: &str, offset: usize) -> bool {
    const MARKER: &str = "<no value>";
    let Some(tail) = text.get(offset..) else {
        return false;
    };
    !tail.starts_with(MARKER) && !MARKER.starts_with(tail)
}

pub(super) fn literal(states: States, text: &str, memo: &PredicateMemo) -> States {
    let mut result = BTreeMap::new();
    for (state, condition) in states {
        let next = text
            .char_indices()
            .try_fold(state, |state, (offset, character)| {
                match (state, character) {
                    (LexicalState::PlainStart | LexicalState::FlowPlainStart, '"') => {
                        Some(LexicalState::Double)
                    }
                    _ => state
                        .step_char(character, character == '<' && safe_literal_lt(text, offset)),
                }
            });
        if let Some(state) = next {
            merge(&mut result, state, condition, memo);
        }
    }
    result
}

pub(super) fn input(states: States, path: &ValuesPath, memo: &PredicateMemo) -> States {
    compose(
        states,
        |state| transformed_input(state, path, &[], memo),
        memo,
    )
}

pub(super) fn range_key(
    start: LexicalState,
    path: &ValuesPath,
    transforms: &[TextTransform],
) -> States {
    if !transforms.iter().all(TextTransform::maps_characters) {
        return States::new();
    }
    mapped_languages(start, &[""], transforms)
        .iter()
        .map(|(end, pattern)| {
            (
                *end,
                Predicate::from(Guard::CollectionPattern {
                    path: path.clone(),
                    domain: helm_schema_core::CollectionDomain::ObjectKeys,
                    quantifier: helm_schema_core::CollectionQuantifier::All,
                    pattern: pattern.clone(),
                }),
            )
        })
        .collect()
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct FormatContext {
    state: LexicalState,
    kind: GoType,
    path: ValuesPath,
}

thread_local! {
    static FORMATTED: Cache<FormatContext, States> = RefCell::default();
}

#[tracing::instrument(skip_all)]
pub(super) fn formatted_input(
    states: States,
    path: &ValuesPath,
    kind: GoType,
    memo: &PredicateMemo,
) -> States {
    compose(
        states,
        |state| {
            if state.is_absorbing() {
                return States::from([(state, Predicate::True)]);
            }
            let context = FormatContext {
                state,
                kind,
                path: path.clone(),
            };
            FORMATTED
                .with(|cache| cached(cache, context, || build_formatted(path, state, kind, memo)))
                .as_ref()
                .clone()
        },
        memo,
    )
}

#[tracing::instrument(skip_all)]
fn build_formatted(
    path: &ValuesPath,
    state: LexicalState,
    kind: GoType,
    memo: &PredicateMemo,
) -> States {
    if let Some(collection) = direct_collection_member(path) {
        return each_member_formatted(&collection, state, memo);
    }
    let mut result = input(BTreeMap::from([(state, Predicate::True)]), path, memo);
    merge(
        &mut result,
        state,
        Predicate::Or(vec![
            Predicate::from(Guard::Absent { path: path.clone() }),
            Predicate::from(Guard::TypeIs {
                path: path.clone(),
                schema_type: "null".to_owned(),
            }),
        ]),
        memo,
    );
    for boolean in [false, true] {
        let guard = Predicate::from(Guard::Eq {
            path: path.clone(),
            value: helm_schema_core::GuardValue::Bool(boolean),
        });
        for (end, guard) in literal(BTreeMap::from([(state, guard)]), &boolean.to_string(), memo) {
            merge(&mut result, end, guard, memo);
        }
    }
    if let Some(end) = scalar_boundary(state) {
        merge(
            &mut result,
            end,
            Predicate::from(Guard::TypeIs {
                path: path.clone(),
                schema_type: "number".to_owned(),
            }),
            memo,
        );
    }
    for (domain, depth) in [
        (Domain::Map, 3),
        (Domain::SingletonMap, 0),
        (Domain::OrderedArray, 1),
    ] {
        let needed = match kind {
            GoType::Unknown => true,
            GoType::Map => domain != Domain::OrderedArray,
            GoType::Slice => domain == Domain::OrderedArray,
            GoType::Nil
            | GoType::Bool
            | GoType::String
            | GoType::Int
            | GoType::Int64
            | GoType::Uint64
            | GoType::Float64 => false,
        };
        if !needed {
            continue;
        }
        for (end, pattern) in patterns(state, domain, depth, &[""]).iter() {
            let mut guards = vec![Predicate::from(Guard::MatchesValue {
                path: path.clone(),
                pattern: Arc::clone(pattern),
            })];
            if domain == Domain::SingletonMap {
                guards.push(Predicate::from(Guard::AtMostOneMember {
                    path: path.clone(),
                }));
            }
            merge(&mut result, *end, Predicate::all(guards), memo);
        }
    }
    result
}

// Scalar words preserve these boundaries; escape tails remain unknown.
fn scalar_boundary(state: LexicalState) -> Option<LexicalState> {
    match state {
        LexicalState::PlainStart
        | LexicalState::PlainDash
        | LexicalState::Plain
        | LexicalState::PlainColon => Some(LexicalState::Plain),
        LexicalState::FlowPlainStart
        | LexicalState::FlowPlainDash
        | LexicalState::FlowPlain
        | LexicalState::FlowPlainColon => Some(LexicalState::FlowPlain),
        // Numbers print as one word, which a flow entry continues or starts (`-1` included).
        LexicalState::FlowEmptyStart | LexicalState::FlowSequenceWord => {
            Some(LexicalState::FlowSequenceWord)
        }
        LexicalState::Double | LexicalState::FoldedDouble => Some(LexicalState::Double),
        LexicalState::Single => Some(LexicalState::Single),
        LexicalState::SingleEnd | LexicalState::Closed | LexicalState::Separated => {
            Some(LexicalState::Invalid)
        }
        LexicalState::ClosedCollection | LexicalState::FlowEnd => {
            Some(LexicalState::CollectionInvalid)
        }
        LexicalState::Comment
        | LexicalState::Invalid
        | LexicalState::LineInvalid
        | LexicalState::BlockInvalid
        | LexicalState::CollectionInvalid
        | LexicalState::DirectiveInvalid => Some(state),
        // A negative number after two dashes may spell Helm's document separator.
        LexicalState::PlainDashes
        | LexicalState::FlowPlainDashes
        | LexicalState::LineStart
        | LexicalState::LineWord
        | LexicalState::FlowMappingStart
        | LexicalState::Escape
        | LexicalState::Directive
        | LexicalState::Hex1
        | LexicalState::Hex2
        | LexicalState::Hex3
        | LexicalState::Hex4
        | LexicalState::Unicode4
        | LexicalState::Unicode5
        | LexicalState::Unicode5Max
        | LexicalState::Unicode6
        | LexicalState::Unicode7
        | LexicalState::Unicode8
        | LexicalState::Surrogate3
        | LexicalState::TruncatableStart
        | LexicalState::TruncatableWord => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Domain {
    Member,
    OrderedMember,
    Array,
    OrderedArray,
    Map,
    SingletonMap,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct CollectionContext {
    state: LexicalState,
    domain: Domain,
    depth: usize,
    suffixes: Vec<String>,
}

type Patterns = BTreeMap<LexicalState, ValuePattern>;
type SharedPatterns = BTreeMap<LexicalState, Arc<ValuePattern>>;
thread_local! {
    static COLLECTIONS: Cache<CollectionContext, SharedPatterns> = RefCell::default();
}

fn patterns(
    state: LexicalState,
    domain: Domain,
    depth: usize,
    suffixes: &[&str],
) -> Rc<SharedPatterns> {
    let context = CollectionContext {
        state,
        domain,
        depth,
        suffixes: suffixes.iter().map(|text| (*text).to_owned()).collect(),
    };
    COLLECTIONS.with(|cache| {
        cached(cache, context, || {
            let built = match domain {
                Domain::Member | Domain::OrderedMember => members(state, domain, depth, suffixes),
                Domain::Array | Domain::OrderedArray | Domain::Map | Domain::SingletonMap => {
                    collection(state, domain, depth, suffixes)
                }
            };
            built
                .into_iter()
                .map(|(end, pattern)| (end, Arc::new(pattern)))
                .collect()
        })
    })
}

fn after(state: LexicalState, suffixes: &[&str]) -> Option<LexicalState> {
    let end = suffixes
        .first()?
        .chars()
        .try_fold(state, LexicalState::step)?;
    suffixes
        .iter()
        .all(|suffix| suffix.chars().try_fold(state, LexicalState::step) == Some(end))
        .then_some(end)
}

fn members(state: LexicalState, domain: Domain, depth: usize, suffixes: &[&str]) -> Patterns {
    let mut result: BTreeMap<_, Vec<_>> = languages(state, suffixes)
        .iter()
        .map(|(end, pattern)| {
            (
                *end,
                vec![ValuePattern::String {
                    pattern: pattern.clone(),
                }],
            )
        })
        .collect();
    if domain == Domain::Member
        && let Some(end) = scalar_boundary(state).and_then(|state| after(state, suffixes))
    {
        result.entry(end).or_default().push(ValuePattern::Scalar);
    }
    if depth > 0 {
        let nested = if domain == Domain::OrderedMember {
            &[Domain::OrderedArray, Domain::Map][..]
        } else {
            &[Domain::Array, Domain::Map][..]
        };
        for domain in nested {
            for (end, pattern) in patterns(state, *domain, depth - 1, suffixes).iter() {
                result
                    .entry(*end)
                    .or_default()
                    .push(pattern.as_ref().clone());
            }
        }
    }
    result
        .into_iter()
        .map(|(end, arms)| (end, ValuePattern::AnyOf(arms)))
        .collect()
}

#[tracing::instrument(skip_all)]
fn collection(start: LexicalState, domain: Domain, depth: usize, suffixes: &[&str]) -> Patterns {
    let mapping = match domain {
        Domain::Map | Domain::SingletonMap => true,
        Domain::Array | Domain::OrderedArray => false,
        Domain::Member | Domain::OrderedMember => return Patterns::new(),
    };
    let mut result = Patterns::new();
    if !mapping
        && start == LexicalState::PlainStart
        && let Some(end) = after(LexicalState::FlowEnd, suffixes)
    {
        // A printed array opens a flow sequence whose space-separated words read as entries:
        // words of this alphabet close it only at the final bracket, whatever their number.
        result.insert(
            end,
            ValuePattern::Array {
                prefix: Vec::new(),
                items: Some(Box::new(ValuePattern::String {
                    pattern: "^[A-Za-z0-9_./+-]*$".to_owned(),
                })),
            },
        );
    }
    let Some(state) = (if mapping { "map[" } else { "[" })
        .chars()
        .try_fold(start, LexicalState::step)
    else {
        return Patterns::new();
    };
    let shape = |member| {
        if mapping {
            object_pattern(ValuePattern::Any, member)
        } else {
            ValuePattern::Array {
                prefix: Vec::new(),
                items: Some(Box::new(member)),
            }
        }
    };
    if state.is_absorbing() {
        return BTreeMap::from([(state, shape(ValuePattern::Any))]);
    }
    let closing: Vec<_> = suffixes.iter().map(|suffix| format!("]{suffix}")).collect();
    let last: Vec<_> = closing.iter().map(String::as_str).collect();
    if !mapping && let Some(end) = after(state, &last) {
        result.entry(end).or_insert(ValuePattern::Array {
            prefix: Vec::new(),
            items: None,
        });
    }
    if !matches!(
        state,
        LexicalState::Single
            | LexicalState::Double
            | LexicalState::Plain
            | LexicalState::FlowEmptyStart
    ) {
        return result;
    }
    let Some(member_start) = (if mapping {
        state.step(':')
    } else {
        Some(state)
    }) else {
        return result;
    };
    // Singleton maps have no inter-member separator; other lengths need both boundaries.
    let mut boundaries = last.clone();
    if domain != Domain::SingletonMap {
        boundaries.push(" ");
    }
    let member_domain = if domain == Domain::OrderedArray {
        Domain::OrderedMember
    } else {
        Domain::Member
    };
    let member_depth = if domain == Domain::OrderedArray {
        0
    } else {
        depth
    };
    let members = patterns(member_start, member_domain, member_depth, &boundaries);
    let keys = mapping.then(|| languages(state, &[":"]));
    result.extend(collection_patterns(state, &members, keys.as_deref()));
    if domain == Domain::OrderedArray {
        return ordered_array(state, depth, &last, result);
    }
    result
}

// Ordered prefixes retain delimiter completion even without a homogeneous closure.
fn ordered_array(state: LexicalState, depth: usize, last: &[&str], result: Patterns) -> Patterns {
    let middle = patterns(state, Domain::OrderedMember, depth, &[" "]);
    let last = patterns(state, Domain::OrderedMember, depth, last);
    let mut prefix = Vec::new();
    let mut arms: BTreeMap<_, Vec<_>> = result
        .into_iter()
        .map(|(end, pattern)| (end, vec![pattern]))
        .collect();
    for _ in 0..4 {
        for (end, pattern) in last.iter() {
            let mut members = prefix.clone();
            members.push(pattern.as_ref().clone());
            arms.entry(*end).or_default().push(ValuePattern::Array {
                prefix: members,
                items: None,
            });
        }
        for (end, pattern) in middle.iter().filter(|(end, _)| end.is_absorbing()) {
            let mut members = prefix.clone();
            members.extend([pattern.as_ref().clone(), ValuePattern::Any]);
            arms.entry(*end).or_default().push(ValuePattern::Array {
                prefix: members,
                items: Some(Box::new(ValuePattern::Any)),
            });
        }
        match middle.get(&state) {
            Some(pattern) => prefix.push(pattern.as_ref().clone()),
            None => break,
        }
    }
    arms.into_iter()
        .map(|(end, patterns)| (end, ValuePattern::AnyOf(patterns)))
        .collect()
}

pub(super) fn merge(
    states: &mut States,
    state: LexicalState,
    condition: Predicate,
    memo: &PredicateMemo,
) {
    if condition == Predicate::False {
        return;
    }
    states
        .entry(state)
        .and_modify(|old| {
            if *old == Predicate::True || *old == condition {
                return;
            }
            if condition == Predicate::True {
                *old = Predicate::True;
                return;
            }
            *old = memo.normalize(Predicate::Or(vec![old.clone(), condition.clone()]));
        })
        .or_insert(condition);
}

static BASE_TRANSITIONS: std::sync::LazyLock<Option<Vec<helm_schema_core::RegularTransition>>> =
    std::sync::LazyLock::new(|| build_transitions(&STATES, &[]));

static TRUNCATABLE_TRANSITIONS: std::sync::LazyLock<
    Option<Vec<helm_schema_core::RegularTransition>>,
> = std::sync::LazyLock::new(|| {
    build_transitions(
        &[
            LexicalState::TruncatableStart,
            LexicalState::TruncatableWord,
        ],
        &[],
    )
});

fn build_transitions(
    states: &[LexicalState],
    transforms: &[TextTransform],
) -> Option<Vec<helm_schema_core::RegularTransition>> {
    let mut transitions = Vec::new();
    for (from, state) in states.iter().enumerate() {
        let mut targets = BTreeMap::<LexicalState, Vec<char>>::new();
        for character in alphabet() {
            let next = if transforms.is_empty() {
                state.step(character)
            } else {
                mapped_character(character, transforms)
                    .and_then(|text| text.chars().try_fold(*state, LexicalState::step))
            };
            if let Some(next) = next {
                targets.entry(next).or_default().push(character);
            }
        }
        for (next, characters) in targets {
            let to = states.binary_search(&next).ok()?;
            transitions.push(helm_schema_core::RegularTransition {
                from,
                to,
                pattern: helm_schema_core::regex_character_class(characters)?,
            });
        }
    }
    Some(transitions)
}

#[cfg(test)]
fn preimage_language(
    start: LexicalState,
    target: LexicalState,
    suffixes: &[&str],
    transforms: &[TextTransform],
) -> Option<String> {
    preimage_languages(start, suffixes, transforms).remove(&target)
}

// Eliminate the finite lexical states once to derive exact preimages of every reachable boundary state.
fn preimage_languages(
    start: LexicalState,
    suffixes: &[&str],
    transforms: &[TextTransform],
) -> Languages {
    if suffixes.is_empty() {
        return Languages::new();
    }
    let states = lexical_states(start);
    let Some(start_index) = states.iter().position(|state| *state == start) else {
        return Languages::new();
    };
    let dynamic_transitions;
    let transitions: &[helm_schema_core::RegularTransition] = if transforms.is_empty() {
        let cached = match start {
            LexicalState::TruncatableStart | LexicalState::TruncatableWord => {
                TRUNCATABLE_TRANSITIONS.as_deref()
            }
            _ => BASE_TRANSITIONS.as_deref(),
        };
        let Some(cached) = cached else {
            return Languages::new();
        };
        cached
    } else {
        let Some(built) = build_transitions(states, transforms) else {
            return Languages::new();
        };
        dynamic_transitions = built;
        &dynamic_transitions
    };
    let mut accepting_by_end: BTreeMap<LexicalState, Vec<usize>> = BTreeMap::new();
    for (index, state) in states.iter().enumerate() {
        if let Some(end) = after(*state, suffixes) {
            accepting_by_end.entry(end).or_default().push(index);
        }
    }
    if accepting_by_end.is_empty() {
        return Languages::new();
    }
    let mut end_states = Vec::with_capacity(accepting_by_end.len());
    let mut target_exits = Vec::with_capacity(accepting_by_end.len());
    for (end, accepting) in accepting_by_end {
        end_states.push(end);
        target_exits.push(accepting);
    }
    helm_schema_core::RegularLanguage::eliminate_targets(
        transitions,
        states.len(),
        start_index,
        &target_exits,
    )
    .into_iter()
    .zip(end_states)
    .filter_map(|(body, end)| Some((end, portable_lexical_pattern(&body?))))
    .collect()
}

fn portable_lexical_pattern(body: &str) -> String {
    let pattern = format!("^(?:{body})$");
    if helm_schema_core::re2_to_ecma_pattern(&pattern).is_some() {
        return pattern;
    }
    // The HIR shares common prefixes between alternatives from state elimination.
    let Ok(factored) = regex_syntax::Parser::new().parse(body) else {
        return pattern;
    };
    let factored = format!("^(?:{factored})$");
    if helm_schema_core::re2_to_ecma_pattern(&factored).is_some() {
        factored
    } else {
        pattern
    }
}

pub(super) fn serialized_input(
    states: States,
    value: &super::FrozenValue,
    memo: &PredicateMemo,
) -> States {
    let mut result = BTreeMap::new();
    let Some(path) = value.identity() else {
        return result;
    };
    let typed = |condition: &Predicate, schema_type: &str| {
        Predicate::all(vec![
            condition.clone(),
            Predicate::from(Guard::TypeIs {
                path: path.clone(),
                schema_type: schema_type.to_owned(),
            }),
        ])
    };
    for (state, condition) in states {
        // Boolean and null spellings agree across the pinned JSON/YAML serializers.
        for (schema_type, spelling) in [("boolean", "true"), ("null", "null")] {
            let guard = typed(&condition, schema_type);
            for (end, guard) in literal(BTreeMap::from([(state, guard)]), spelling, memo) {
                merge(&mut result, end, guard, memo);
            }
        }
        // A serialized number may be negative, so it crosses the same word boundary as a
        // directly formatted one.
        if let Some(end) = scalar_boundary(state) {
            merge(&mut result, end, typed(&condition, "number"), memo);
        }
    }
    result
}

// These edits are character homomorphisms on the admitted alphabet. Unsupported edits
// withdraw the preimage; they never reuse the untransformed input language.
pub(super) fn mapped_character(character: char, transforms: &[TextTransform]) -> Option<String> {
    let mut text = character.to_string();
    for transform in transforms {
        if !transform.maps_characters() {
            return None;
        }
        text = transform.apply(&text, 4096)?;
    }
    Some(text)
}

/// The end state of a whole string drawn from a full-match language, printed after character
/// edits. It is certified only when every word reaches the same end; any other edit certifies
/// nothing (a whole-text edit that keeps every word was already elided where it ran).
pub(super) fn domain(start: LexicalState, pattern: &str, transforms: &[TextTransform]) -> States {
    if start.is_absorbing() {
        return States::from([(start, Predicate::True)]);
    }
    if !transforms.iter().all(TextTransform::maps_characters) {
        return States::new();
    }
    let ends = helm_schema_core::pattern_end_states(
        pattern,
        start,
        |state, character| {
            mapped_character(character, transforms)?
                .chars()
                .try_fold(*state, LexicalState::step)
        },
        4096,
    );
    let Some(ends) = ends else {
        return States::new();
    };
    match Vec::from_iter(ends).as_slice() {
        [Some(end)] => States::from([(*end, Predicate::True)]),
        _ => States::new(),
    }
}

fn direct_collection_member(path: &ValuesPath) -> Option<ValuesPath> {
    let parent = path.item_parent()?;
    if parent.as_slice().is_empty()
        || parent
            .as_slice()
            .iter()
            .any(helm_schema_core::Segment::is_each_member)
    {
        return None;
    }
    Some(parent)
}

/// Lifts Sprig `quote` over a direct collection member `collection.*` to universal collection
/// guards on `collection`, avoiding unlowerable wildcard predicates on downstream placements.
pub(super) fn quoted_collection_member(
    path: &ValuesPath,
    state: LexicalState,
    memo: &PredicateMemo,
) -> Option<States> {
    let collection = direct_collection_member(path)?;
    let mut result = States::new();
    if state.is_absorbing() {
        result.insert(state, Predicate::True);
        return Some(result);
    }
    merge(
        &mut result,
        state,
        all_members_guard(&collection, ValuePattern::Null),
        memo,
    );
    if matches!(
        state,
        LexicalState::PlainStart | LexicalState::FlowPlainStart
    ) {
        merge(
            &mut result,
            LexicalState::Closed,
            all_members_guard(&collection, ValuePattern::Not(Box::new(ValuePattern::Null))),
            memo,
        );
    }
    Some(result)
}

fn all_members_guard(collection: &ValuesPath, member: ValuePattern) -> Predicate {
    Predicate::from(Guard::MatchesValue {
        path: collection.clone(),
        pattern: Arc::new(ValuePattern::AnyOf(vec![
            ValuePattern::Array {
                prefix: Vec::new(),
                items: Some(Box::new(member.clone())),
            },
            ValuePattern::Object {
                keys: Box::new(ValuePattern::Any),
                values: Box::new(member),
            },
        ])),
    })
}

/// Lifts a non-absorbing per-member lexical transfer of `collection.*` to a collection-level
/// universal `ValuePattern` guard on `collection`. Absorbing failure states require existential
/// quantification and are intentionally omitted here.
fn each_member_formatted(
    collection: &ValuesPath,
    state: LexicalState,
    memo: &PredicateMemo,
) -> States {
    let mut arms = BTreeMap::<LexicalState, Vec<ValuePattern>>::new();
    for (end, pattern) in languages(state, &[""]).iter() {
        if !end.is_absorbing() {
            arms.entry(*end).or_default().push(ValuePattern::String {
                pattern: pattern.clone(),
            });
        }
    }
    let bool_end = |boolean: bool| {
        let mut states = literal(
            BTreeMap::from([(state, Predicate::True)]),
            &boolean.to_string(),
            memo,
        );
        (states.len() == 1)
            .then(|| states.pop_first().map(|(end, _)| end))
            .flatten()
    };
    let scalar_end = scalar_boundary(state).filter(|end| {
        !end.is_absorbing() && bool_end(false) == Some(*end) && bool_end(true) == Some(*end)
    });
    if scalar_end == Some(state) {
        arms.entry(state).or_default().push(ValuePattern::Scalar);
    } else {
        arms.entry(state).or_default().push(ValuePattern::Null);
        if let Some(end) = scalar_end {
            arms.entry(end).or_default().push(ValuePattern::AllOf(vec![
                ValuePattern::Scalar,
                ValuePattern::Not(Box::new(ValuePattern::Null)),
            ]));
        }
    }
    let mut result = States::new();
    for (end, mut patterns) in arms {
        let member = if patterns.len() == 1 {
            let Some(single) = patterns.pop() else {
                continue;
            };
            single
        } else {
            ValuePattern::AnyOf(patterns)
        };
        merge(
            &mut result,
            end,
            all_members_guard(collection, member),
            memo,
        );
    }
    result
}

pub(super) fn transformed_input(
    start: LexicalState,
    path: &ValuesPath,
    transforms: &[TextTransform],
    memo: &PredicateMemo,
) -> States {
    if start.is_absorbing() {
        return States::from([(start, Predicate::True)]);
    }
    if mapped_character('a', transforms).is_none() {
        return BTreeMap::new();
    }
    let patterns = mapped_languages(start, &[""], transforms);
    if let Some(collection) = direct_collection_member(path) {
        let mut result = BTreeMap::new();
        for (end, pattern) in patterns.iter() {
            if !end.is_absorbing() {
                merge(
                    &mut result,
                    *end,
                    all_members_guard(
                        &collection,
                        ValuePattern::String {
                            pattern: pattern.clone(),
                        },
                    ),
                    memo,
                );
            }
        }
        return result;
    }
    let mut result = BTreeMap::new();
    for (end, pattern) in patterns.iter() {
        merge(
            &mut result,
            *end,
            Predicate::from(Guard::MatchesPattern {
                path: path.clone(),
                pattern: pattern.clone(),
                templated: false,
            }),
            memo,
        );
    }
    result
}

fn collection_patterns(
    state: LexicalState,
    members: &SharedPatterns,
    keys: Option<&Languages>,
) -> BTreeMap<LexicalState, ValuePattern> {
    let Some(good) = members.get(&state) else {
        return BTreeMap::new();
    };
    let key_boundary = state.step(':');
    let key_good = keys
        .and_then(|keys| key_boundary.and_then(|boundary| keys.get(&boundary)))
        .map(|pattern| ValuePattern::String {
            pattern: pattern.clone(),
        });
    let all = |values, key| {
        if keys.is_some() {
            object_pattern(key, values)
        } else {
            ValuePattern::Array {
                prefix: Vec::new(),
                items: Some(Box::new(values)),
            }
        }
    };
    let good_collection = all(
        good.as_ref().clone(),
        key_good
            .clone()
            .unwrap_or_else(|| ValuePattern::AnyOf(Vec::new())),
    );
    let mut result = BTreeMap::from([(state, good_collection.clone())]);
    for end in STATES.iter().copied().filter(|end| end.is_absorbing()) {
        let bad = members
            .get(&end)
            .map(|pattern| pattern.as_ref().clone())
            .unwrap_or_else(|| ValuePattern::AnyOf(Vec::new()));
        let allowed = ValuePattern::AnyOf(vec![good.as_ref().clone(), bad]);
        let allowed_key = match keys {
            Some(keys) => ValuePattern::AnyOf(
                [
                    key_boundary.and_then(|boundary| keys.get(&boundary)),
                    keys.get(&end),
                ]
                .into_iter()
                .flatten()
                .map(|pattern| ValuePattern::String {
                    pattern: pattern.clone(),
                })
                .collect(),
            ),
            None => ValuePattern::Any,
        };
        result.insert(
            end,
            ValuePattern::AllOf(vec![
                all(allowed, allowed_key),
                ValuePattern::Not(Box::new(good_collection.clone())),
            ]),
        );
    }
    result
}

fn object_pattern(keys: ValuePattern, values: ValuePattern) -> ValuePattern {
    ValuePattern::Object {
        keys: Box::new(keys),
        values: Box::new(values),
    }
}

pub(super) fn mapped_text(text: &str, transforms: &[TextTransform]) -> Option<String> {
    let mut output = String::new();
    for character in text.chars() {
        let mapped = mapped_character(character, transforms)?;
        if output.len().saturating_add(mapped.len()) > 4096 {
            return None;
        }
        output.push_str(&mapped);
    }
    Some(output)
}

#[cfg(test)]
#[path = "../tests/runtime_quoted_preimages.rs"]
mod tests;
