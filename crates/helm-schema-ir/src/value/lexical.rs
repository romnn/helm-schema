//! String-language preimages of executed text transforms.
//!
//! A pattern over a transform's output becomes a pattern over its source: the source strings whose
//! transformed text satisfies it. Every preimage is a sound subset of the true one; `exact` marks a
//! complete preimage, whose complement within strings is the preimage of the complement.

use std::collections::BTreeSet;

use helm_schema_core::{Guard, GuardValue, Predicate, ValuePattern, ValuesPath};
use regex_syntax::hir::{Class, ClassUnicode, Hir, HirKind, Look};

use super::relationship::TextTransform;

/// A source-side pattern and whether it is the complete preimage.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Lexical {
    pub(super) pattern: ValuePattern,
    pub(super) exact: bool,
}

impl Lexical {
    fn exact(pattern: ValuePattern) -> Self {
        Self {
            pattern,
            exact: true,
        }
    }

    fn subset(pattern: ValuePattern) -> Self {
        Self {
            pattern,
            exact: false,
        }
    }
}

/// Every Go string.
pub(super) fn any_string() -> ValuePattern {
    ValuePattern::String {
        pattern: String::new(),
    }
}

/// Strings matching `pattern` somewhere.
fn searched(pattern: String) -> ValuePattern {
    ValuePattern::String { pattern }
}

/// Lifts `output`, a pattern over the transform's text, to the transform's string source.
///
/// The source is a Go string: every transform here has a string parameter, so other kinds abort
/// before the transform runs and never reach its output.
pub(super) fn text_preimage(transform: &TextTransform, output: &ValuePattern) -> Option<Lexical> {
    let output = on_text(output)?;
    let unchanged = |region: ValuePattern| {
        ValuePattern::AllOf(vec![
            any_string(),
            ValuePattern::Not(Box::new(region)),
            output.clone(),
        ])
    };
    if let Some(compact) = optional_affix_preimage(transform, &output) {
        return Some(Lexical::exact(compact));
    }
    match transform {
        TextTransform::TrimPrefix(prefix) => {
            let stripped = searched(format!("^{}", regex::escape(prefix)));
            Some(Lexical::exact(ValuePattern::AnyOf(vec![
                ValuePattern::AllOf(vec![
                    stripped.clone(),
                    shifted(&output, &Shift::Affix { prefix, suffix: "" })?,
                ]),
                unchanged(stripped),
            ])))
        }
        TextTransform::TrimSuffix(suffix) => {
            let stripped = searched(format!("{}$", regex::escape(suffix)));
            Some(Lexical::exact(ValuePattern::AnyOf(vec![
                ValuePattern::AllOf(vec![
                    stripped.clone(),
                    shifted(&output, &Shift::Affix { prefix: "", suffix })?,
                ]),
                unchanged(stripped),
            ])))
        }
        TextTransform::Replace { from, to } if from == to => {
            Some(Lexical::exact(ValuePattern::AllOf(vec![
                any_string(),
                output,
            ])))
        }
        // `strings.ReplaceAll` is the identity exactly on strings without an occurrence.
        TextTransform::Replace { from, to: _ } if !from.is_empty() => {
            Some(Lexical::subset(unchanged(searched(regex::escape(from)))))
        }
        // Of an empty text, a match is empty too.
        TextTransform::RegexFind(_) => Some(Lexical::subset(ValuePattern::AllOf(vec![
            any_string(),
            searched("^$".to_owned()),
            output,
        ]))),
        TextTransform::Cut(token) => Some(cut_preimage(token, r"[\s\S]*$", None, &output)),
        TextTransform::RegexReplace {
            pattern,
            replacement,
        } => {
            if replacement.is_empty()
                && let Some(token) = erased_line_tail(pattern)
            {
                // Go erases from the first token after the LAST newline (`"a#b\nc#d"` keeps
                // `"a#b\nc"`), while the cut shape takes the first token overall. The two agree on
                // single-line sources only, so multi-line ones with an erased tail stay undecided.
                let single_line = searched(r"^[^\n]*$".to_owned());
                return Some(Lexical {
                    exact: false,
                    ..cut_preimage(&token, r"[^\n]*$", Some(single_line), &output)
                });
            }
            let pattern = helm_schema_core::re2_to_ecma_pattern(pattern)?;
            Some(Lexical::subset(unchanged(searched(pattern))))
        }
        TextTransform::Replace { from: _, to: _ }
        | TextTransform::Truncate(_)
        | TextTransform::TrimAll(_)
        | TextTransform::PathBase
        | TextTransform::PathDir
        | TextTransform::Upper
        | TextTransform::Lower
        | TextTransform::CodecRoundTrip => None,
    }
}

/// The preimage of a finite anchored language under trimming an affix none of its words carries:
/// each word either was the source or had the affix removed, so the affix is optional.
fn optional_affix_preimage(
    transform: &TextTransform,
    output: &ValuePattern,
) -> Option<ValuePattern> {
    let ValuePattern::String { pattern } = output else {
        return None;
    };
    let words = finite_words(output)?;
    let Searched {
        start: true,
        body,
        end: true,
    } = searched_parts(pattern)?
    else {
        return None;
    };
    let pattern = match transform {
        TextTransform::TrimSuffix(suffix)
            if !suffix.is_empty() && words.iter().all(|word| !word.ends_with(suffix.as_str())) =>
        {
            format!(
                "^(?:{body})(?:{})?$",
                helm_schema_core::escape_regex_literal(suffix)
            )
        }
        TextTransform::TrimPrefix(prefix)
            if !prefix.is_empty()
                && words.iter().all(|word| !word.starts_with(prefix.as_str())) =>
        {
            format!(
                "^(?:{})?(?:{body})$",
                helm_schema_core::escape_regex_literal(prefix)
            )
        }
        _ => return None,
    };
    Some(searched(pattern))
}

/// Lifts a pattern through Go's `%v` printing of the operand: the identity on strings.
pub(super) fn printed_preimage(output: &ValuePattern) -> Option<Lexical> {
    Some(Lexical::subset(ValuePattern::AllOf(vec![
        any_string(),
        on_text(output)?,
    ])))
}

/// Finite JSON numbers proved outside a `%v`-printed output language.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum NumberDisjoint {
    /// No finite numbers are proved disjoint from the language.
    #[default]
    None,
    /// Every non-zero finite number is proved disjoint; numeric `0` may still match.
    NonZero,
    /// Every finite number (including `0`) is proved disjoint.
    All,
}

/// Non-string JSON operands whose Go `%v` spellings are proved to satisfy `unmatched`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct PrintedDisjoint {
    pub(super) null: bool,
    pub(super) bool_true: bool,
    pub(super) bool_false: bool,
    pub(super) array: bool,
    pub(super) object: bool,
    pub(super) number: NumberDisjoint,
}

impl PrintedDisjoint {
    /// Appends predicates for every non-string input kind proved unmatched.
    pub(super) fn push_predicates(self, path: &ValuesPath, out: &mut Vec<Predicate>) {
        if self.null {
            out.push(super::kinds::input_nil_predicate(path));
        }
        match (self.bool_true, self.bool_false) {
            (true, true) => out.push(Predicate::from(Guard::TypeIs {
                path: path.clone(),
                schema_type: "boolean".to_owned(),
            })),
            (true, false) => out.push(Predicate::from(Guard::Eq {
                path: path.clone(),
                value: GuardValue::Bool(true),
            })),
            (false, true) => out.push(Predicate::from(Guard::Eq {
                path: path.clone(),
                value: GuardValue::Bool(false),
            })),
            (false, false) => {}
        }
        if self.array {
            out.push(Predicate::from(Guard::TypeIs {
                path: path.clone(),
                schema_type: "array".to_owned(),
            }));
        }
        if self.object {
            out.push(Predicate::from(Guard::TypeIs {
                path: path.clone(),
                schema_type: "object".to_owned(),
            }));
        }
        match self.number {
            NumberDisjoint::None => {}
            NumberDisjoint::All => out.push(Predicate::from(Guard::TypeIs {
                path: path.clone(),
                schema_type: "number".to_owned(),
            })),
            NumberDisjoint::NonZero => out.push(Predicate::And(vec![
                Predicate::from(Guard::TypeIs {
                    path: path.clone(),
                    schema_type: "number".to_owned(),
                }),
                Predicate::from(Guard::NotEq {
                    path: path.clone(),
                    value: GuardValue::Int(0),
                }),
            ])),
        }
    }

    /// Whether a non-string JSON constant belongs to a kind proved unmatched.
    pub(super) fn matches_constant(self, constant: &serde_json::Value) -> bool {
        match constant {
            serde_json::Value::Null => self.null,
            serde_json::Value::Bool(true) => self.bool_true,
            serde_json::Value::Bool(false) => self.bool_false,
            serde_json::Value::Number(number) => match self.number {
                NumberDisjoint::None => false,
                NumberDisjoint::All => true,
                NumberDisjoint::NonZero => number.as_f64().is_some_and(|value| value != 0.0),
            },
            serde_json::Value::Array(_) => self.array,
            serde_json::Value::Object(_) => self.object,
            serde_json::Value::String(_) => false,
        }
    }
}

/// Proves non-string JSON kinds whose Go `%v` spellings always satisfy `unmatched`.
pub(super) fn printed_disjoint(
    unmatched: &ValuePattern,
    nil_spelling: Option<&str>,
) -> PrintedDisjoint {
    let string_unmatched =
        |text: &str| unmatched.matches(&serde_json::Value::String(text.to_owned())) == Some(true);
    let mut number = unmatched_covers_number(unmatched);
    if number == NumberDisjoint::NonZero && string_unmatched("0") && string_unmatched("-0") {
        number = NumberDisjoint::All;
    }
    PrintedDisjoint {
        null: nil_spelling.is_some_and(string_unmatched),
        bool_true: string_unmatched("true"),
        bool_false: string_unmatched("false"),
        array: unmatched_covers_container(unmatched, ContainerKind::Array),
        object: unmatched_covers_container(unmatched, ContainerKind::Object),
        number,
    }
}

#[derive(Clone, Copy)]
enum ContainerKind {
    Array,
    Object,
}

fn unmatched_covers_container(pattern: &ValuePattern, kind: ContainerKind) -> bool {
    match pattern {
        ValuePattern::Any => true,
        ValuePattern::String { pattern } => pattern.is_empty(),
        ValuePattern::Not(inner) => pattern_disjoint_container(inner, kind),
        ValuePattern::AllOf(parts) => parts
            .iter()
            .all(|part| unmatched_covers_container(part, kind)),
        ValuePattern::AnyOf(parts) => parts
            .iter()
            .any(|part| unmatched_covers_container(part, kind)),
        ValuePattern::Null
        | ValuePattern::Scalar
        | ValuePattern::IntegerRange { .. }
        | ValuePattern::TemplateActionFree
        | ValuePattern::Contained
        | ValuePattern::JsonStringsOnOneLine
        | ValuePattern::YamlFlowStable
        | ValuePattern::StringMap
        | ValuePattern::Array {
            prefix: _,
            items: _,
        }
        | ValuePattern::Object { keys: _, values: _ }
        | ValuePattern::Field { key: _, value: _ }
        | ValuePattern::StringEnum(_)
        | ValuePattern::Literal(_)
        | ValuePattern::Contains(_) => false,
    }
}

fn pattern_disjoint_container(pattern: &ValuePattern, kind: ContainerKind) -> bool {
    match pattern {
        ValuePattern::String { pattern } => regex_disjoint_container(pattern, kind),
        ValuePattern::StringEnum(values) => values.iter().all(|value| match kind {
            ContainerKind::Array => !(value.starts_with('[') && value.ends_with(']')),
            ContainerKind::Object => !(value.starts_with("map[") && value.ends_with(']')),
        }),
        ValuePattern::AnyOf(parts) => parts
            .iter()
            .all(|part| pattern_disjoint_container(part, kind)),
        ValuePattern::AllOf(parts) => parts
            .iter()
            .any(|part| pattern_disjoint_container(part, kind)),
        ValuePattern::Null
        | ValuePattern::Scalar
        | ValuePattern::IntegerRange { .. }
        | ValuePattern::StringMap
        | ValuePattern::Array {
            prefix: _,
            items: _,
        }
        | ValuePattern::Object { keys: _, values: _ }
        | ValuePattern::Field { key: _, value: _ }
        | ValuePattern::Contains(_) => true,
        ValuePattern::Any
        | ValuePattern::Not(_)
        | ValuePattern::TemplateActionFree
        | ValuePattern::Contained
        | ValuePattern::JsonStringsOnOneLine
        | ValuePattern::YamlFlowStable
        | ValuePattern::Literal(_) => false,
    }
}

fn unmatched_covers_number(pattern: &ValuePattern) -> NumberDisjoint {
    match pattern {
        ValuePattern::Any => NumberDisjoint::All,
        ValuePattern::String { pattern } if pattern.is_empty() => NumberDisjoint::All,
        ValuePattern::Not(inner) => pattern_disjoint_number(inner),
        ValuePattern::AllOf(parts) => parts
            .iter()
            .map(unmatched_covers_number)
            .fold(NumberDisjoint::All, Ord::min),
        ValuePattern::AnyOf(parts) => parts
            .iter()
            .map(unmatched_covers_number)
            .fold(NumberDisjoint::None, Ord::max),
        ValuePattern::String { pattern: _ }
        | ValuePattern::Null
        | ValuePattern::Scalar
        | ValuePattern::IntegerRange { .. }
        | ValuePattern::TemplateActionFree
        | ValuePattern::Contained
        | ValuePattern::JsonStringsOnOneLine
        | ValuePattern::YamlFlowStable
        | ValuePattern::StringMap
        | ValuePattern::Array {
            prefix: _,
            items: _,
        }
        | ValuePattern::Object { keys: _, values: _ }
        | ValuePattern::Field { key: _, value: _ }
        | ValuePattern::StringEnum(_)
        | ValuePattern::Contains(_)
        | ValuePattern::Literal(_) => NumberDisjoint::None,
    }
}

fn pattern_disjoint_number(pattern: &ValuePattern) -> NumberDisjoint {
    match pattern {
        ValuePattern::String { pattern } => regex_disjoint_number(pattern),
        ValuePattern::StringEnum(values) => {
            let mut zero_match = false;
            for value in values {
                if let Ok(number) = value.parse::<f64>()
                    && number.is_finite()
                {
                    if number != 0.0 {
                        return NumberDisjoint::None;
                    }
                    zero_match = true;
                }
            }
            if zero_match {
                NumberDisjoint::NonZero
            } else {
                NumberDisjoint::All
            }
        }
        ValuePattern::AnyOf(parts) => parts
            .iter()
            .map(pattern_disjoint_number)
            .fold(NumberDisjoint::All, Ord::min),
        ValuePattern::AllOf(parts) => parts
            .iter()
            .map(pattern_disjoint_number)
            .fold(NumberDisjoint::None, Ord::max),
        ValuePattern::Null
        | ValuePattern::Scalar
        | ValuePattern::IntegerRange { .. }
        | ValuePattern::StringMap
        | ValuePattern::Array {
            prefix: _,
            items: _,
        }
        | ValuePattern::Object { keys: _, values: _ }
        | ValuePattern::Field { key: _, value: _ }
        | ValuePattern::Contains(_) => NumberDisjoint::All,
        ValuePattern::Any
        | ValuePattern::Not(_)
        | ValuePattern::TemplateActionFree
        | ValuePattern::Contained
        | ValuePattern::JsonStringsOnOneLine
        | ValuePattern::YamlFlowStable
        | ValuePattern::Literal(_) => NumberDisjoint::None,
    }
}

struct AnchoredHir {
    start: bool,
    end: bool,
    hir: Hir,
}

impl AnchoredHir {
    fn parse(pattern: &str) -> Option<Self> {
        let hir = regex_syntax::Parser::new().parse(pattern).ok()?;
        let (start, end, middle) = match hir.kind() {
            HirKind::Concat(parts) => {
                let start = parts
                    .first()
                    .is_some_and(|part| matches!(part.kind(), HirKind::Look(Look::Start)));
                let end = parts.len() > usize::from(start)
                    && parts
                        .last()
                        .is_some_and(|part| matches!(part.kind(), HirKind::Look(Look::End)));
                let middle = parts
                    .get(usize::from(start)..parts.len() - usize::from(end))
                    .unwrap_or_default();
                if middle.iter().any(contains_look) {
                    return None;
                }
                (start, end, middle)
            }
            _ if !contains_look(&hir) => (false, false, std::slice::from_ref(&hir)),
            _ => return None,
        };
        let hir = Hir::concat(middle.to_vec());
        Some(Self { start, end, hir })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct RegexDisjoint {
    array: bool,
    object: bool,
    number: NumberDisjoint,
}

fn regex_disjoint(pattern: &str) -> RegexDisjoint {
    const CACHE_LIMIT: usize = 512;
    thread_local! {
        static CACHE: std::cell::RefCell<ahash::AHashMap<String, RegexDisjoint>> =
            std::cell::RefCell::new(ahash::AHashMap::new());
    }
    if let Some(cached) = CACHE.with(|cache| cache.borrow().get(pattern).copied()) {
        return cached;
    }
    let computed = compute_regex_disjoint(pattern);
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.len() >= CACHE_LIMIT {
            cache.clear();
        }
        cache.insert(pattern.to_owned(), computed);
    });
    computed
}

fn compute_regex_disjoint(pattern: &str) -> RegexDisjoint {
    let Some(anchored) = AnchoredHir::parse(pattern) else {
        return RegexDisjoint::default();
    };
    let nullable = hir_is_nullable(&anchored.hir);
    RegexDisjoint {
        array: anchored_disjoint_container(&anchored, nullable, ContainerKind::Array),
        object: anchored_disjoint_container(&anchored, nullable, ContainerKind::Object),
        number: anchored_disjoint_number(&anchored, nullable),
    }
}

/// Every Go `%v` slice spells `[...]` and every map spells `map[...]`, both non-empty and ending
/// in `]`.
fn regex_disjoint_container(pattern: &str, kind: ContainerKind) -> bool {
    let disjoint = regex_disjoint(pattern);
    match kind {
        ContainerKind::Array => disjoint.array,
        ContainerKind::Object => disjoint.object,
    }
}

fn anchored_disjoint_container(
    anchored: &AnchoredHir,
    nullable: bool,
    kind: ContainerKind,
) -> bool {
    let AnchoredHir { start, end, hir } = anchored;
    let first = match kind {
        ContainerKind::Array => |character: char| character == '[',
        ContainerKind::Object => |character: char| character == 'm',
    };
    if *start && (*end || !nullable) && !hir_may_start_with(hir, first) {
        return true;
    }
    *end && (*start || !nullable) && !hir_may_end_with(hir, |character| character == ']')
}

/// Every finite JSON number printed with Go `%v` starts with `'-'` or a digit, ends with a digit,
/// and uses only characters from `0-9`, `.`, `-`, `+`, `e`, `E`.
fn regex_disjoint_number(pattern: &str) -> NumberDisjoint {
    regex_disjoint(pattern).number
}

fn anchored_disjoint_number(anchored: &AnchoredHir, nullable: bool) -> NumberDisjoint {
    const WORD_LIMIT: usize = 16;
    let AnchoredHir { start, end, hir } = anchored;
    if *start
        && (*end || !nullable)
        && !hir_may_start_with(hir, |character| {
            character == '-' || character.is_ascii_digit()
        })
    {
        return NumberDisjoint::All;
    }
    if *end
        && (*start || !nullable)
        && !hir_may_end_with(hir, |character| character.is_ascii_digit())
    {
        return NumberDisjoint::All;
    }
    if hir_restricted_empty(hir, is_number_char) {
        return NumberDisjoint::All;
    }
    if *start
        && *end
        && let Some(words) = hir_restricted_words(hir, is_number_char, WORD_LIMIT)
        && words
            .iter()
            .all(|word| matches!(word.as_str(), "" | "0" | "+0" | "-0"))
    {
        return if !words.contains("0") && !words.contains("-0") {
            NumberDisjoint::All
        } else {
            NumberDisjoint::NonZero
        };
    }
    NumberDisjoint::None
}

fn is_number_char(character: char) -> bool {
    matches!(character, '0'..='9' | '.' | '-' | '+' | 'e' | 'E')
}

/// Checks whether a Unicode character class contains any ASCII character satisfying `predicate`.
fn ascii_class_contains(class: &ClassUnicode, predicate: fn(char) -> bool) -> bool {
    class.iter().any(|range| {
        let start = u32::from(range.start());
        let end = u32::from(range.end()).min(0x7F);
        start <= end && (start..=end).any(|code| char::from_u32(code).is_some_and(predicate))
    })
}

fn hir_is_nullable(hir: &Hir) -> bool {
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) => true,
        HirKind::Literal(literal) => literal.0.is_empty(),
        HirKind::Class(_) => false,
        HirKind::Capture(capture) => hir_is_nullable(&capture.sub),
        HirKind::Concat(parts) => parts.iter().all(hir_is_nullable),
        HirKind::Alternation(parts) => parts.iter().any(hir_is_nullable),
        HirKind::Repetition(repetition) => repetition.min == 0 || hir_is_nullable(&repetition.sub),
    }
}

/// Whether any non-empty match of `hir` may start with an ASCII character satisfying `predicate`.
fn hir_may_start_with(hir: &Hir, predicate: fn(char) -> bool) -> bool {
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) => false,
        HirKind::Literal(literal) => std::str::from_utf8(&literal.0)
            .map_or(true, |text| text.chars().next().is_some_and(predicate)),
        HirKind::Class(Class::Unicode(class)) => ascii_class_contains(class, predicate),
        HirKind::Class(Class::Bytes(_)) => true,
        HirKind::Capture(capture) => hir_may_start_with(&capture.sub, predicate),
        HirKind::Concat(parts) => {
            for part in parts {
                if hir_may_start_with(part, predicate) {
                    return true;
                }
                if !hir_is_nullable(part) {
                    return false;
                }
            }
            false
        }
        HirKind::Alternation(parts) => parts.iter().any(|part| hir_may_start_with(part, predicate)),
        HirKind::Repetition(repetition) => {
            repetition.max != Some(0) && hir_may_start_with(&repetition.sub, predicate)
        }
    }
}

/// Whether any non-empty match of `hir` may end with an ASCII character satisfying `predicate`.
fn hir_may_end_with(hir: &Hir, predicate: fn(char) -> bool) -> bool {
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) => false,
        HirKind::Literal(literal) => std::str::from_utf8(&literal.0)
            .map_or(true, |text| text.chars().next_back().is_some_and(predicate)),
        HirKind::Class(Class::Unicode(class)) => ascii_class_contains(class, predicate),
        HirKind::Class(Class::Bytes(_)) => true,
        HirKind::Capture(capture) => hir_may_end_with(&capture.sub, predicate),
        HirKind::Concat(parts) => {
            for part in parts.iter().rev() {
                if hir_may_end_with(part, predicate) {
                    return true;
                }
                if !hir_is_nullable(part) {
                    return false;
                }
            }
            false
        }
        HirKind::Alternation(parts) => parts.iter().any(|part| hir_may_end_with(part, predicate)),
        HirKind::Repetition(repetition) => {
            repetition.max != Some(0) && hir_may_end_with(&repetition.sub, predicate)
        }
    }
}

/// Returns `true` only when provably no string over the ASCII `alphabet` matches `hir`.
fn hir_restricted_empty(hir: &Hir, alphabet: fn(char) -> bool) -> bool {
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) | HirKind::Class(Class::Bytes(_)) => false,
        HirKind::Literal(literal) => {
            std::str::from_utf8(&literal.0).is_ok_and(|text| !text.chars().all(alphabet))
        }
        HirKind::Class(Class::Unicode(class)) => !ascii_class_contains(class, alphabet),
        HirKind::Capture(capture) => hir_restricted_empty(&capture.sub, alphabet),
        HirKind::Concat(parts) => parts
            .iter()
            .any(|part| hir_restricted_empty(part, alphabet)),
        HirKind::Alternation(parts) => parts
            .iter()
            .all(|part| hir_restricted_empty(part, alphabet)),
        HirKind::Repetition(repetition) => {
            repetition.min > 0 && hir_restricted_empty(&repetition.sub, alphabet)
        }
    }
}

/// Enumerates `L(hir) ∩ alphabet*` when finite and at most `limit` words.
fn hir_restricted_words(
    hir: &Hir,
    alphabet: fn(char) -> bool,
    limit: usize,
) -> Option<BTreeSet<String>> {
    if hir_restricted_empty(hir, alphabet) {
        return Some(BTreeSet::new());
    }
    Some(match hir.kind() {
        HirKind::Empty => BTreeSet::from([String::new()]),
        HirKind::Literal(literal) => {
            let text = std::str::from_utf8(&literal.0).ok()?;
            if text.chars().all(alphabet) {
                BTreeSet::from([text.to_owned()])
            } else {
                BTreeSet::new()
            }
        }
        HirKind::Capture(capture) => hir_restricted_words(&capture.sub, alphabet, limit)?,
        HirKind::Alternation(parts) => {
            let mut words = BTreeSet::new();
            for part in parts {
                words.extend(hir_restricted_words(part, alphabet, limit)?);
                (words.len() <= limit).then_some(())?;
            }
            words
        }
        HirKind::Concat(parts) => {
            let mut words = BTreeSet::from([String::new()]);
            for part in parts {
                let tails = hir_restricted_words(part, alphabet, limit)?;
                let mut next = BTreeSet::new();
                for word in &words {
                    for tail in &tails {
                        next.insert(format!("{word}{tail}"));
                        (next.len() <= limit).then_some(())?;
                    }
                }
                words = next;
            }
            words
        }
        HirKind::Repetition(repetition) if repetition.max == Some(0) => {
            BTreeSet::from([String::new()])
        }
        HirKind::Repetition(repetition) => {
            let sub = hir_restricted_words(&repetition.sub, alphabet, limit)?;
            if sub.is_empty() {
                if repetition.min == 0 {
                    BTreeSet::from([String::new()])
                } else {
                    BTreeSet::new()
                }
            } else if sub.len() == 1 && sub.contains("") {
                BTreeSet::from([String::new()])
            } else if repetition.max.is_some_and(|max| max <= 1) {
                let mut words = sub;
                if repetition.min == 0 {
                    words.insert(String::new());
                }
                words
            } else {
                return None;
            }
        }
        HirKind::Class(Class::Unicode(class)) => {
            let mut words = BTreeSet::new();
            for range in class.iter() {
                let start = u32::from(range.start());
                let end = u32::from(range.end()).min(0x7F);
                for code in start..=end {
                    if let Some(character) = char::from_u32(code).filter(|&ch| alphabet(ch)) {
                        words.insert(character.to_string());
                        (words.len() <= limit).then_some(())?;
                    }
                }
            }
            words
        }
        HirKind::Class(Class::Bytes(_)) | HirKind::Look(_) => return None,
    })
}

/// Enumerates non-nil, non-string operands whose Go `%v` spelling is in `words`.
/// Nonzero canonical integers below 10^6 in magnitude print the same from values files and
/// `--set`.
/// JSON Schema equates both signs of numeric zero even though Go prints them differently.
/// Ambiguous numeric, map and slice spellings leave the preimage inexact.
pub(super) fn printed_scalars(words: &BTreeSet<String>) -> Option<Vec<GuardValue>> {
    let mut scalars = Vec::new();
    for word in words {
        match word.as_str() {
            "true" => scalars.push(GuardValue::Bool(true)),
            "false" => scalars.push(GuardValue::Bool(false)),
            _ if word.starts_with('[') || word.starts_with("map[") => return None,
            _ => {
                let digits = word.strip_prefix('-').unwrap_or(word);
                let canonical = !digits.is_empty()
                    && digits.len() <= 6
                    && digits.bytes().all(|byte| byte.is_ascii_digit())
                    && !(digits.len() > 1 && digits.starts_with('0'))
                    && digits != "0";
                if canonical {
                    scalars.push(GuardValue::Int(word.parse().ok()?));
                } else if word.parse::<f64>().is_ok()
                    || matches!(word.as_str(), "NaN" | "+Inf" | "-Inf")
                {
                    return None;
                }
            }
        }
    }
    Some(scalars)
}

/// The finite set of strings a pattern admits, when it is finite and small.
pub(super) fn finite_words(pattern: &ValuePattern) -> Option<BTreeSet<String>> {
    const LIMIT: usize = 64;
    match pattern {
        ValuePattern::String { pattern } => {
            let hir = regex_syntax::Parser::new().parse(pattern).ok()?;
            let HirKind::Concat(parts) = hir.kind() else {
                return None;
            };
            let [start, middle @ .., end] = parts.as_slice() else {
                return None;
            };
            if !matches!(start.kind(), HirKind::Look(Look::Start))
                || !matches!(end.kind(), HirKind::Look(Look::End))
            {
                return None;
            }
            let mut words = BTreeSet::from([String::new()]);
            for part in middle {
                let tails = hir_words(part, LIMIT)?;
                let mut next = BTreeSet::new();
                for word in &words {
                    for tail in &tails {
                        next.insert(format!("{word}{tail}"));
                    }
                }
                (next.len() <= LIMIT).then_some(())?;
                words = next;
            }
            Some(words)
        }
        ValuePattern::AnyOf(patterns) => {
            let mut words = BTreeSet::new();
            for pattern in patterns {
                words.extend(finite_words(pattern)?);
            }
            (words.len() <= LIMIT).then_some(words)
        }
        ValuePattern::AllOf(patterns) => {
            let finite = patterns.iter().find_map(finite_words)?;
            let mut words = BTreeSet::new();
            for word in finite {
                let text = serde_json::Value::String(word.clone());
                if pattern.matches(&text)? {
                    words.insert(word);
                }
            }
            Some(words)
        }
        _ => None,
    }
}

/// The words of an anchor-free regex fragment, when finite and small.
fn hir_words(hir: &Hir, limit: usize) -> Option<BTreeSet<String>> {
    Some(match hir.kind() {
        HirKind::Empty => BTreeSet::from([String::new()]),
        HirKind::Literal(literal) => {
            BTreeSet::from([std::str::from_utf8(&literal.0).ok()?.to_owned()])
        }
        HirKind::Capture(capture) => hir_words(&capture.sub, limit)?,
        HirKind::Alternation(parts) => {
            let mut words = BTreeSet::new();
            for part in parts {
                words.extend(hir_words(part, limit)?);
            }
            (words.len() <= limit).then_some(words)?
        }
        HirKind::Concat(parts) => {
            let mut words = BTreeSet::from([String::new()]);
            for part in parts {
                let tails = hir_words(part, limit)?;
                let mut next = BTreeSet::new();
                for word in &words {
                    for tail in &tails {
                        next.insert(format!("{word}{tail}"));
                    }
                }
                (next.len() <= limit).then_some(())?;
                words = next;
            }
            words
        }
        HirKind::Repetition(repetition) if repetition.max.is_some_and(|max| max <= 1) => {
            let mut words = hir_words(&repetition.sub, limit)?;
            if repetition.min == 0 {
                words.insert(String::new());
            }
            words
        }
        HirKind::Class(Class::Unicode(class)) => {
            let mut words = BTreeSet::new();
            for range in class.iter() {
                for character in range.start()..=range.end() {
                    words.insert(character.to_string());
                    (words.len() <= limit).then_some(())?;
                }
            }
            words
        }
        HirKind::Class(Class::Bytes(_)) | HirKind::Look(_) | HirKind::Repetition(_) => {
            return None;
        }
    })
}

/// The canonical Go `strconv.Quote` spelling's content, for words without escapes.
pub(super) fn unquoted(word: &str) -> Option<&str> {
    let inner = word.strip_prefix('"')?.strip_suffix('"')?;
    // `strconv.Quote` keeps exactly printable ASCII other than `"` and `\` unescaped; it escapes
    // controls and many non-ASCII characters (U+00A0 among them).
    inner
        .bytes()
        .all(|byte| (b' '..=b'~').contains(&byte) && byte != b'"' && byte != b'\\')
        .then_some(inner)
}

/// A pattern admitting exactly `words`.
pub(super) fn word_language(words: &BTreeSet<String>) -> ValuePattern {
    ValuePattern::AnyOf(
        words
            .iter()
            .map(|word| ValuePattern::String {
                pattern: format!("^{}$", helm_schema_core::escape_regex_literal(word)),
            })
            .collect(),
    )
}

/// The token of a regex that matches exactly `TOKEN` followed by non-newline text to the end.
fn erased_line_tail(pattern: &str) -> Option<String> {
    let hir = regex_syntax::Parser::new().parse(pattern).ok()?;
    let HirKind::Concat(parts) = hir.kind() else {
        return None;
    };
    let [literal, tail, end] = parts.as_slice() else {
        return None;
    };
    let HirKind::Literal(literal) = literal.kind() else {
        return None;
    };
    let token = std::str::from_utf8(&literal.0).ok()?.to_owned();
    let HirKind::Repetition(repetition) = tail.kind() else {
        return None;
    };
    let erases = repetition.min == 0
        && repetition.max.is_none()
        && repetition.greedy
        && *repetition.sub == Hir::dot(regex_syntax::hir::Dot::AnyCharExceptLF);
    (erases && matches!(end.kind(), HirKind::Look(Look::End)) && !token.is_empty()).then_some(token)
}

/// Erasing from the first `token` occurrence through a `tail` that runs to the end.
///
/// A source without the cut is unchanged. With it, a one-character token leaves exactly the text
/// before the token's first occurrence, so every output pattern whose language avoids that
/// character shifts onto that prefix. `cut_domain`, when present, further restricts the sources
/// the cut arm covers.
fn cut_preimage(
    token: &str,
    tail: &str,
    cut_domain: Option<ValuePattern>,
    output: &ValuePattern,
) -> Lexical {
    let cut = searched(format!("{}{tail}", regex::escape(token)));
    let unchanged = ValuePattern::AllOf(vec![
        any_string(),
        ValuePattern::Not(Box::new(cut.clone())),
        output.clone(),
    ]);
    let mut characters = token.chars();
    let (Some(separator), None) = (characters.next(), characters.next()) else {
        return Lexical::subset(unchanged);
    };
    if !separator.is_ascii() {
        return Lexical::subset(unchanged);
    }
    let Some(prefixed) = shifted(output, &Shift::Cut { separator, tail }) else {
        return Lexical::subset(unchanged);
    };
    let cut_arm = match cut_domain {
        Some(domain) => vec![domain, cut, prefixed],
        None => vec![cut, prefixed],
    };
    Lexical::exact(ValuePattern::AnyOf(vec![
        unchanged,
        ValuePattern::AllOf(cut_arm),
    ]))
}

/// How the transformed text `y` sits inside its source `x`.
enum Shift<'a> {
    /// `x = prefix + y + suffix`.
    Affix { prefix: &'a str, suffix: &'a str },
    /// `x = y + separator + rest`, where `y` holds no separator and `rest` matches `tail`.
    Cut { separator: char, tail: &'a str },
}

/// Rewrites patterns over `y` into patterns over `x` within the shift's region.
fn shifted(output: &ValuePattern, shift: &Shift<'_>) -> Option<ValuePattern> {
    Some(match output {
        ValuePattern::Any => ValuePattern::Any,
        ValuePattern::String { pattern } => {
            let Searched { start, body, end } = searched_parts(pattern)?;
            let open = |anchored: bool, free: &str| if anchored { "" } else { free }.to_owned();
            match shift {
                Shift::Affix { prefix, suffix } => searched(format!(
                    "^{}{}(?:{body}){}{}$",
                    regex::escape(prefix),
                    open(start, r"[\s\S]*"),
                    open(end, r"[\s\S]*"),
                    regex::escape(suffix),
                )),
                Shift::Cut { separator, tail } => {
                    if language_may_contain(body, *separator) {
                        return None;
                    }
                    let free = format!("[^{}]*", class_escape(*separator));
                    let close = if end {
                        format!("{}{tail}", regex::escape(&separator.to_string()))
                    } else {
                        String::new()
                    };
                    searched(format!("^{}(?:{body}){close}", open(start, &free)))
                }
            }
        }
        ValuePattern::Not(pattern) => ValuePattern::Not(Box::new(shifted(pattern, shift)?)),
        ValuePattern::AllOf(patterns) => ValuePattern::AllOf(
            patterns
                .iter()
                .map(|pattern| shifted(pattern, shift))
                .collect::<Option<_>>()?,
        ),
        ValuePattern::AnyOf(patterns) => ValuePattern::AnyOf(
            patterns
                .iter()
                .map(|pattern| shifted(pattern, shift))
                .collect::<Option<_>>()?,
        ),
        ValuePattern::Null
        | ValuePattern::Scalar
        | ValuePattern::IntegerRange { .. }
        | ValuePattern::TemplateActionFree
        | ValuePattern::Contained
        | ValuePattern::JsonStringsOnOneLine
        | ValuePattern::YamlFlowStable
        | ValuePattern::StringMap
        | ValuePattern::StringEnum(_)
        | ValuePattern::Array {
            prefix: _,
            items: _,
        }
        | ValuePattern::Object { keys: _, values: _ }
        | ValuePattern::Field { key: _, value: _ }
        | ValuePattern::Contains(_)
        | ValuePattern::Literal(_) => return None,
    })
}

/// Restricts a pattern to string subjects: non-string structure never matches a string.
fn on_text(pattern: &ValuePattern) -> Option<ValuePattern> {
    Some(match pattern {
        ValuePattern::Any => ValuePattern::Any,
        ValuePattern::String { pattern } => searched(pattern.clone()),
        ValuePattern::Null
        | ValuePattern::Scalar
        | ValuePattern::IntegerRange { .. }
        | ValuePattern::StringMap
        | ValuePattern::Array {
            prefix: _,
            items: _,
        }
        | ValuePattern::Object { keys: _, values: _ }
        | ValuePattern::Field { key: _, value: _ }
        | ValuePattern::Contains(_)
        | ValuePattern::Literal(
            helm_schema_core::ValueLiteral::Scalar(
                GuardValue::Null | GuardValue::Bool(_) | GuardValue::Int(_) | GuardValue::Float(_),
            )
            | helm_schema_core::ValueLiteral::Array(_)
            | helm_schema_core::ValueLiteral::Object(_),
        ) => ValuePattern::AnyOf(Vec::new()),
        ValuePattern::Not(pattern) => ValuePattern::Not(Box::new(on_text(pattern)?)),
        ValuePattern::AllOf(patterns) => {
            let parts = patterns.iter().map(on_text).collect::<Option<Vec<_>>>()?;
            if parts
                .iter()
                .any(|part| matches!(part, ValuePattern::AnyOf(items) if items.is_empty()))
            {
                ValuePattern::AnyOf(Vec::new())
            } else {
                ValuePattern::AllOf(parts)
            }
        }
        ValuePattern::AnyOf(patterns) => {
            let mut parts: Vec<_> = patterns
                .iter()
                .map(on_text)
                .collect::<Option<Vec<_>>>()?
                .into_iter()
                .filter(|part| !matches!(part, ValuePattern::AnyOf(items) if items.is_empty()))
                .collect();
            if parts.len() == 1
                && let Some(single) = parts.pop()
            {
                single
            } else {
                ValuePattern::AnyOf(parts)
            }
        }
        ValuePattern::TemplateActionFree
        | ValuePattern::Contained
        | ValuePattern::JsonStringsOnOneLine
        | ValuePattern::YamlFlowStable
        | ValuePattern::StringEnum(_)
        | ValuePattern::Literal(helm_schema_core::ValueLiteral::Scalar(GuardValue::String(_))) => {
            return None;
        }
    })
}

/// A searched regex as an anchor-free body between optional start and end anchors.
struct Searched<'a> {
    start: bool,
    body: &'a str,
    end: bool,
}

fn searched_parts(pattern: &str) -> Option<Searched<'_>> {
    let hir = regex_syntax::Parser::new().parse(pattern).ok()?;
    let parts = match hir.kind() {
        HirKind::Concat(parts) => parts.as_slice(),
        _ if !contains_look(&hir) => {
            return Some(Searched {
                start: false,
                body: pattern,
                end: false,
            });
        }
        _ => return None,
    };
    let start = parts
        .first()
        .is_some_and(|part| matches!(part.kind(), HirKind::Look(Look::Start)));
    let end = parts.len() > usize::from(start)
        && parts
            .last()
            .is_some_and(|part| matches!(part.kind(), HirKind::Look(Look::End)));
    let middle = parts
        .get(usize::from(start)..parts.len() - usize::from(end))
        .unwrap_or_default();
    if middle.iter().any(contains_look) {
        return None;
    }
    let body = if start {
        pattern.strip_prefix('^')?
    } else {
        pattern
    };
    let body = if end { body.strip_suffix('$')? } else { body };
    Some(Searched { start, body, end })
}

fn contains_look(hir: &Hir) -> bool {
    match hir.kind() {
        HirKind::Look(_) => true,
        HirKind::Empty | HirKind::Literal(_) | HirKind::Class(_) => false,
        HirKind::Repetition(repetition) => contains_look(&repetition.sub),
        HirKind::Capture(capture) => contains_look(&capture.sub),
        HirKind::Concat(parts) | HirKind::Alternation(parts) => parts.iter().any(contains_look),
    }
}

/// Whether any string the regex matches could contain `character`; unparsable means maybe.
fn language_may_contain(pattern: &str, character: char) -> bool {
    fn contains(hir: &Hir, character: char) -> bool {
        match hir.kind() {
            HirKind::Empty | HirKind::Look(_) => false,
            HirKind::Literal(literal) => {
                std::str::from_utf8(&literal.0).map_or(true, |text| text.contains(character))
            }
            HirKind::Class(Class::Unicode(class)) => class
                .iter()
                .any(|range| range.start() <= character && character <= range.end()),
            HirKind::Class(Class::Bytes(class)) => u8::try_from(character).map_or(true, |byte| {
                class
                    .iter()
                    .any(|range| range.start() <= byte && byte <= range.end())
            }),
            HirKind::Repetition(repetition) => contains(&repetition.sub, character),
            HirKind::Capture(capture) => contains(&capture.sub, character),
            HirKind::Concat(parts) | HirKind::Alternation(parts) => {
                parts.iter().any(|part| contains(part, character))
            }
        }
    }
    regex_syntax::Parser::new()
        .parse(pattern)
        .map_or(true, |hir| contains(&hir, character))
}

/// A character escaped for use inside a negated class.
fn class_escape(character: char) -> String {
    match character {
        '\n' => r"\n".to_owned(),
        '\r' => r"\r".to_owned(),
        '\t' => r"\t".to_owned(),
        '\x0C' => r"\f".to_owned(),
        '\x0B' => r"\v".to_owned(),
        _ if character.is_ascii_alphanumeric() => character.to_string(),
        _ if character.is_ascii() && !character.is_ascii_control() => format!("\\{character}"),
        _ if character.is_ascii() => format!("\\x{:02X}", u32::from(character)),
        _ => format!("\\u{{{:04X}}}", u32::from(character)),
    }
}

#[cfg(test)]
#[path = "../tests/lexical_preimages.rs"]
mod tests;
