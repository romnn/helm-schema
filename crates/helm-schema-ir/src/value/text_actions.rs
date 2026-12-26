//! Bounded text queries over canonical values and their frozen transforms.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use helm_schema_core::{Guard, Predicate, PredicateMemo, ValuePattern};

use super::relationship::{TextFormat, TextTransform, ValueOperation};
use super::scalar_value::{ScalarContent, TruthCondition};
use super::text::TextTerm;
use super::text_prefix::Prefix;
use super::{Coverage, Datum, FrozenValue, Leaf, State, TextBuffer, TextPart, Value, ValueNode};

const MAX_QUERY_DEPTH: usize = 96;
const MAX_MEMO_DEPTH: usize = 64;

#[derive(Clone)]
struct TextShape {
    opener: TruthCondition,
    brace: TruthCondition,
    starts: TruthCondition,
    ends: TruthCondition,
    empty: TruthCondition,
    prefix: Option<Prefix>,
}

impl TextShape {
    fn literal(text: &str) -> Self {
        Self {
            opener: truth(text.contains("{{")),
            brace: truth(text.contains('{')),
            starts: truth(text.starts_with('{')),
            ends: truth(text.ends_with('{')),
            empty: truth(text.is_empty()),
            prefix: None,
        }
    }

    fn unknown() -> Self {
        Self {
            opener: TruthCondition::Unknown,
            brace: TruthCondition::Unknown,
            starts: TruthCondition::Unknown,
            ends: TruthCondition::Unknown,
            empty: TruthCondition::Unknown,
            prefix: None,
        }
    }
}

fn add_false_subset(
    current: TruthCondition,
    extra_false: Predicate,
    memo: &PredicateMemo,
) -> TruthCondition {
    if current.predicate().is_some() || extra_false == Predicate::False {
        return current;
    }
    TruthCondition::from_subsets_with_memo(
        current.when_true(),
        Predicate::Or(vec![current.when_false_with_memo(memo), extra_false]),
        false,
        memo,
    )
}

fn truth(value: bool) -> TruthCondition {
    TruthCondition::Exact(if value {
        Predicate::True
    } else {
        Predicate::False
    })
}

pub(super) fn contains(value: &Value, needle: &str, state: &State) -> Value {
    contains_with(value, needle, state, true).unwrap_or_else(Value::unknown)
}

/// `contains`; with `undecided` unset, `None` when no structural fact decides any input.
pub(super) fn contains_with(
    value: &Value,
    needle: &str,
    state: &State,
    undecided: bool,
) -> Option<Value> {
    let inputs = state.heap.arena.input_objects.borrow();
    let mut query = Query::new(&inputs, &state.heap.arena.predicate_memo, 2048, false);
    let frozen = state.heap.freeze(value);
    let condition = if needle == "{{" {
        query.string_input(&frozen, 0).opener
    } else {
        query.substring(&frozen, needle, 0)
    };
    if condition == TruthCondition::Unknown && !undecided {
        return None;
    }
    let decision = condition_test(&condition, state);
    Some(Value::select(
        decision,
        Value::literal(helm_schema_core::GuardValue::Bool(true)),
        Value::literal(helm_schema_core::GuardValue::Bool(false)),
    ))
}

pub(super) fn truth_test(value: &Value, state: &State) -> Option<Rc<super::FrozenTest>> {
    let condition = string_emptiness(value, state);
    if condition == TruthCondition::Unknown {
        return None;
    }
    Some(condition_test(
        &condition.negated_with_memo(&state.heap.arena.predicate_memo),
        state,
    ))
}

pub(super) fn string_emptiness(value: &Value, state: &State) -> TruthCondition {
    let inputs = state.heap.arena.input_objects.borrow();
    let mut query = Query::new(&inputs, &state.heap.arena.predicate_memo, 2048, false);
    let frozen = FrozenValue::at(Rc::clone(&state.heap.version), value.clone());
    query.string(&frozen, 0).empty
}

/// A sufficient input predicate proving that no string serialized from `value` in `state` can
/// contain a Go template opener `{{`, or `None` when none can be proved within budget.
pub(super) fn action_free_contents(value: &Value, state: &State) -> Option<Predicate> {
    let inputs = state.heap.arena.input_objects.borrow();
    let mut query = Query::new(&inputs, &state.heap.arena.predicate_memo, 2048, false);
    let frozen = FrozenValue::at(Rc::clone(&state.heap.version), value.clone());
    let clean = state.heap.arena.predicate_memo.normalize(
        query
            .json_with_mode(&frozen, 0, &mut BTreeSet::new(), true)
            .when_false_with_memo(&state.heap.arena.predicate_memo),
    );
    (clean != Predicate::False && clean.node_work(512).is_some()).then_some(clean)
}

/// A sufficient input predicate proving that no string serialized from `value` in `state` can
/// contain a YAML escape or tag trigger (`\` or `!`), or `None` when none can be proved within
/// budget.
pub(super) fn yaml_escape_free_contents(value: &Value, state: &State) -> Option<Predicate> {
    let inputs = state.heap.arena.input_objects.borrow();
    let mut query = Query::new(&inputs, &state.heap.arena.predicate_memo, 2048, false);
    let frozen = FrozenValue::at(Rc::clone(&state.heap.version), value.clone());
    let clean = state.heap.arena.predicate_memo.normalize(
        query
            .yaml_escape_contents_with_mode(&frozen, 0, &mut BTreeSet::new(), true)
            .when_false_with_memo(&state.heap.arena.predicate_memo),
    );
    (clean != Predicate::False && clean.node_work(512).is_some()).then_some(clean)
}

/// Concrete (wildcard-free) paths guarded by `ValuePattern::TemplateActionFree` inside `predicate`.
pub(super) fn template_action_free_paths(
    predicate: &Predicate,
) -> BTreeSet<helm_schema_core::ValuesPath> {
    fn collect(predicate: &Predicate, paths: &mut BTreeSet<helm_schema_core::ValuesPath>) {
        match predicate.kind() {
            helm_schema_core::PredicateKind::Guard(Guard::MatchesValue { path, pattern })
                if **pattern == ValuePattern::TemplateActionFree
                    && !path
                        .segments()
                        .any(helm_schema_core::Segment::is_each_member) =>
            {
                paths.insert(path.clone());
            }
            helm_schema_core::PredicateKind::Not(inner) => collect(inner, paths),
            helm_schema_core::PredicateKind::And(items)
            | helm_schema_core::PredicateKind::Or(items) => {
                for item in items {
                    collect(item, paths);
                }
            }
            helm_schema_core::PredicateKind::Approximate {
                marker: _,
                paths: _,
                role: _,
                sound_subset,
            } => {
                if let Some(subset) = sound_subset {
                    collect(subset, paths);
                }
            }
            helm_schema_core::PredicateKind::True
            | helm_schema_core::PredicateKind::False
            | helm_schema_core::PredicateKind::Guard(_) => {}
        }
    }
    let mut paths = BTreeSet::new();
    collect(predicate, &mut paths);
    paths
}

pub(super) fn paths_overlap(
    left: &helm_schema_core::ValuesPath,
    right: &helm_schema_core::ValuesPath,
) -> bool {
    left == right || left.is_descendant_of(right) || right.is_descendant_of(left)
}

/// A sufficient input predicate proving that every element of `value` in `state` is either an
/// unmodified element of `collection` or template-action-free, without assuming `collection`
/// itself is template-action-free.
pub(super) fn action_free_modulo_collection(
    value: &Value,
    state: &State,
    collection: &helm_schema_core::ValuesPath,
) -> Option<Predicate> {
    let inputs = state.heap.arena.input_objects.borrow();
    let mut query = Query::new(&inputs, &state.heap.arena.predicate_memo, 2048, false);
    let mut seen = ahash::AHashMap::new();
    let target = ModuloTarget {
        heap: &state.heap.version,
        collection,
    };
    let clean = query.modulo_collection(value, target, 0, &mut seen)?;
    let normalized = state.heap.arena.predicate_memo.normalize(clean);
    (normalized != Predicate::False
        && normalized.node_work(512).is_some()
        && !normalized
            .value_paths()
            .iter()
            .any(|path| paths_overlap(path, collection)))
    .then_some(normalized)
}

fn condition_test(condition: &TruthCondition, state: &State) -> Rc<super::FrozenTest> {
    let when_true = condition.when_true();
    let when_false = condition.when_false_with_memo(&state.heap.arena.predicate_memo);
    let coverage = if condition.predicate().is_some() {
        Coverage::Exact
    } else if *condition == TruthCondition::Unknown
        || when_true.contains_approximation()
        || when_false.contains_approximation()
    {
        Coverage::Partial
    } else {
        Coverage::CertifiedPartial
    };
    state.heap.arena.decision(when_true, when_false, coverage)
}

pub(super) fn action_free(
    value: &FrozenValue,
    inputs: &std::collections::BTreeMap<helm_schema_core::ValuesPath, super::InputBacking>,
    memo: &helm_schema_core::PredicateMemo,
    remaining: &mut usize,
) -> Predicate {
    let mut query = Query::new(inputs, memo, (*remaining).min(16_384), false);
    let initial = query.remaining;
    let condition = query.string(value, 0).opener;
    *remaining = remaining.saturating_sub(initial - query.remaining);
    condition.when_false_with_memo(memo)
}

/// A sufficient input predicate proving that `toYaml` writes `value` as itself inside the
/// block its call site opens ([`ValuePattern::Contained`]).
pub(super) fn serialized_contained(
    value: &FrozenValue,
    inputs: &std::collections::BTreeMap<helm_schema_core::ValuesPath, super::InputBacking>,
    memo: &helm_schema_core::PredicateMemo,
    remaining: &mut usize,
) -> Predicate {
    let mut query = Query::new(inputs, memo, (*remaining).min(16_384), false);
    let initial = query.remaining;
    let condition =
        query.contents_with_mode(value, ContentsMode::Contained, 0, &mut BTreeSet::new());
    *remaining = remaining.saturating_sub(initial - query.remaining);
    memo.normalize(condition.when_false_with_memo(memo))
}

/// A sufficient input predicate proving that the whole serialized payload rendered by `value`
/// stays contained.
pub(super) fn serialized_payload_contained(
    value: &FrozenValue,
    inputs: &std::collections::BTreeMap<helm_schema_core::ValuesPath, super::InputBacking>,
    memo: &helm_schema_core::PredicateMemo,
    remaining: &mut usize,
) -> Predicate {
    let mut query = Query::new(inputs, memo, (*remaining).min(16_384), false);
    let initial = query.remaining;
    let condition = query.payload_contained(
        PayloadContainment::Serialized { allow_raw: false },
        value,
        0,
    );
    *remaining = remaining.saturating_sub(initial - query.remaining);
    memo.normalize(condition.when_false_with_memo(memo))
}

/// The edited prefix of a text that continues after `value`: the edits see an unfinished text,
/// so an affix that may reach into the continuation is not applied.
pub(super) fn leading_prefix(
    value: &FrozenValue,
    transforms: &[TextTransform],
    remaining: &mut usize,
) -> String {
    let inputs = BTreeMap::default();
    let memo = PredicateMemo::default();
    let mut query = Query::new(&inputs, &memo, *remaining, true);
    let prefix = query.string(value, 0).prefix;
    *remaining = query.remaining;
    edited_leading(prefix, transforms)
}

/// [`leading_prefix`] of literal text.
pub(super) fn leading_literal_prefix(text: &str, transforms: &[TextTransform]) -> String {
    edited_leading(Prefix::literal(text), transforms)
}

fn edited_leading(prefix: Option<Prefix>, transforms: &[TextTransform]) -> String {
    let mut prefix = prefix.map(|prefix| prefix.concatenate(None));
    for transform in transforms {
        prefix = prefix.map(|prefix| prefix.edited(transform));
    }
    prefix.map_or_else(String::new, |prefix| prefix.text)
}

pub(super) fn prefix(
    value: &FrozenValue,
    transforms: &[TextTransform],
    remaining: &mut usize,
) -> String {
    let inputs = BTreeMap::default();
    let memo = PredicateMemo::default();
    let mut query = Query::new(&inputs, &memo, *remaining, true);
    let mut prefix = query.string(value, 0).prefix;
    for transform in transforms {
        prefix = prefix.map(|prefix| prefix.edited(transform));
    }
    *remaining = query.remaining;
    prefix.map_or_else(String::new, |prefix| prefix.text)
}

type StringShapeMemo = ahash::AHashMap<
    (*const ValueNode, *const super::HeapVersion, bool),
    (Rc<ValueNode>, Rc<super::HeapVersion>, TextShape),
>;

type ModuloMemo = ahash::AHashMap<
    (*const ValueNode, *const super::HeapVersion),
    (Rc<ValueNode>, Rc<super::HeapVersion>, Option<Predicate>),
>;

#[derive(Clone, Copy)]
struct ModuloTarget<'a> {
    heap: &'a Rc<super::HeapVersion>,
    collection: &'a helm_schema_core::ValuesPath,
}

type YamlEscapeMemo = ahash::AHashMap<
    (*const ValueNode, *const super::HeapVersion),
    (Rc<ValueNode>, Rc<super::HeapVersion>, TruthCondition),
>;

type DecodedContentsMemo = ahash::AHashMap<
    (
        ContentsMode,
        super::relationship::Decoder,
        *const ValueNode,
        *const super::HeapVersion,
    ),
    (Rc<ValueNode>, Rc<super::HeapVersion>, TruthCondition),
>;

#[derive(Clone, Copy)]
enum PayloadContainment {
    Serialized { allow_raw: bool },
    Decoded(super::relationship::Decoder),
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ScalarTextCheck {
    Marker,
    Contained,
    DecodedScalar { allow_bang: bool },
}

impl ScalarTextCheck {
    const fn allow_null_unformatted(self, strict_string: bool) -> bool {
        match self {
            Self::Contained => strict_string,
            Self::Marker | Self::DecodedScalar { allow_bang: _ } => false,
        }
    }

    fn literal_has_hazard(self, text: &str) -> bool {
        match self {
            Self::Marker => text.contains(HELM_MARKER_PATTERN),
            Self::Contained => !ValuePattern::is_contained_string(text),
            Self::DecodedScalar { allow_bang } => {
                text.contains('\n')
                    || text
                        .chars()
                        .any(|ch| is_decoded_scalar_hazard_char(ch, allow_bang))
            }
        }
    }

    fn domain_excludes(self, pattern: &str) -> bool {
        match self {
            Self::Marker => excludes_marker(pattern),
            Self::Contained => excludes_uncontained(pattern),
            Self::DecodedScalar { allow_bang } => {
                excludes_decoded_scalar_hazard(pattern, allow_bang)
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ContentsMode {
    Action {
        bytes_as_text: bool,
    },
    YamlEscape {
        strict_flow_stable: bool,
        bytes_as_text: bool,
    },
    Marker,
    Contained,
}

type ContentObjectMemo = ahash::AHashMap<
    (
        *const super::HeapVersion,
        *const super::HeapVersion,
        ContentsMode,
        super::ObjectId,
    ),
    (
        Rc<super::HeapVersion>,
        Rc<super::HeapVersion>,
        TruthCondition,
    ),
>;

type CoveredContentKey = (
    *const ValueNode,
    *const super::HeapVersion,
    *const super::HeapVersion,
    bool,
    ContentsMode,
    Box<[String]>,
);

type CoveredContentEntry = (
    Rc<ValueNode>,
    Rc<super::HeapVersion>,
    Rc<super::HeapVersion>,
    TruthCondition,
);

type UnchangedPathMemo = ahash::AHashMap<
    (*const super::HeapVersion, helm_schema_core::ValuesPath),
    (Rc<super::HeapVersion>, bool),
>;

type BufferShapeMemo = ahash::AHashMap<(*const TextBuffer, bool), (Rc<TextBuffer>, TextShape)>;
type RepeatShapeMemo =
    ahash::AHashMap<(*const super::RepeatedOutput, bool), (Rc<super::RepeatedOutput>, TextShape)>;
type YamlBufferMemo = ahash::AHashMap<*const TextBuffer, (Rc<TextBuffer>, TruthCondition)>;
type YamlRepeatMemo =
    ahash::AHashMap<*const super::RepeatedOutput, (Rc<super::RepeatedOutput>, TruthCondition)>;
type ScalarCheckMemo = ahash::AHashMap<
    (
        *const ValueNode,
        *const super::HeapVersion,
        ScalarTextCheck,
        bool,
    ),
    (Rc<ValueNode>, Rc<super::HeapVersion>, TruthCondition),
>;
type ScalarBufferMemo =
    ahash::AHashMap<(*const TextBuffer, ScalarTextCheck), (Rc<TextBuffer>, TruthCondition)>;
type ContentValueMemo = ahash::AHashMap<
    (
        *const ValueNode,
        *const super::HeapVersion,
        *const super::HeapVersion,
        ContentsMode,
    ),
    CoveredContentEntry,
>;

struct Query<'a> {
    inputs: &'a std::collections::BTreeMap<helm_schema_core::ValuesPath, super::InputBacking>,
    memo: &'a helm_schema_core::PredicateMemo,
    remaining: usize,
    prefix_only: bool,
    /// Per-object content-walk memo keyed by `(read heap, live heap, mode, object)` with owned
    /// `Rc` handles so heap addresses cannot be reused while memoized.
    content_objects: ContentObjectMemo,
    /// Memoized text shapes by `(value node, heap version, formatted)` with owned `Rc` handles
    /// so shared DAG branches (e.g. repeated `tpl`/`Select`/`Capture` subtrees) are evaluated once
    /// without pointer reuse.
    strings: StringShapeMemo,
    /// Memoized YAML escape/tag trigger conditions by `(value node, heap version)`.
    yaml_escapes: YamlEscapeMemo,
    /// Memoized decoded-text content checks by `(mode, decoder, source node, source heap)`.
    decoded_contents: DecodedContentsMemo,
    /// Memoized `ContentsFact::covered` results across shared merge layers with excluded keys.
    covered_contents: ahash::AHashMap<CoveredContentKey, CoveredContentEntry>,
    /// Memoized `original_unchanged` checks by `(heap version, path)` with owned `Rc` handles.
    unchanged_paths: UnchangedPathMemo,
    /// Memoized `TextBuffer` shapes across shared `Select`/`Capture` DAG nodes.
    buffers: BufferShapeMemo,
    /// Memoized `RepeatedOutput` shapes across shared `Repeat` DAG nodes.
    repeats: RepeatShapeMemo,
    /// Memoized YAML escape checks over shared `TextBuffer` DAG nodes.
    yaml_buffers: YamlBufferMemo,
    /// Memoized YAML escape checks over shared `RepeatedOutput` DAG nodes.
    yaml_repeats: YamlRepeatMemo,
    /// Memoized scalar checks (`Marker`, `Contained`, `DecodedScalar`) by
    /// `(value node, heap version, check, strict_string)`.
    scalar_checks: ScalarCheckMemo,
    /// Memoized `ContentsFact` value walks when `active` and `excluded` are empty.
    content_values: ContentValueMemo,
    /// Memoized scalar checks over shared `TextBuffer` DAG nodes by `(buffer, check)`.
    scalar_buffers: ScalarBufferMemo,
    /// Cycle hits encountered during `json_query` walks; gates `remember_value` when `active` is
    /// non-empty.
    cycle_hits: usize,
}

impl<'a> Query<'a> {
    fn new(
        inputs: &'a std::collections::BTreeMap<helm_schema_core::ValuesPath, super::InputBacking>,
        memo: &'a helm_schema_core::PredicateMemo,
        remaining: usize,
        prefix_only: bool,
    ) -> Self {
        Self {
            inputs,
            memo,
            remaining,
            prefix_only,
            content_objects: ahash::AHashMap::new(),
            strings: ahash::AHashMap::new(),
            yaml_escapes: ahash::AHashMap::new(),
            decoded_contents: ahash::AHashMap::new(),
            covered_contents: ahash::AHashMap::new(),
            unchanged_paths: ahash::AHashMap::new(),
            buffers: ahash::AHashMap::new(),
            repeats: ahash::AHashMap::new(),
            yaml_buffers: ahash::AHashMap::new(),
            yaml_repeats: ahash::AHashMap::new(),
            scalar_checks: ahash::AHashMap::new(),
            content_values: ahash::AHashMap::new(),
            scalar_buffers: ahash::AHashMap::new(),
            cycle_hits: 0,
        }
    }
    fn literal(&self, text: &str) -> TextShape {
        let mut shape = TextShape::literal(text);
        if self.prefix_only {
            shape.prefix = Prefix::literal(text);
        }
        shape
    }

    fn substring(&mut self, value: &FrozenValue, needle: &str, depth: usize) -> TruthCondition {
        if !self.charge(depth) {
            return TruthCondition::Unknown;
        }
        if let Some(helm_schema_core::GuardValue::String(text)) = value.literal() {
            return truth(text.contains(needle));
        }
        if let ValueNode::Select { decision, yes, no } = value.value.node.as_ref() {
            let yes = self.substring(
                &FrozenValue::at(Rc::clone(&value.heap), yes.clone()),
                needle,
                depth + 1,
            );
            let no = self.substring(
                &FrozenValue::at(Rc::clone(&value.heap), no.clone()),
                needle,
                depth + 1,
            );
            return self.choose(decision, yes, no);
        }
        if let Some(path) = value.identity() {
            return TruthCondition::Exact(Predicate::from(Guard::MatchesPattern {
                path: path.clone(),
                pattern: helm_schema_core::escape_regex_literal(needle),
                templated: false,
            }));
        }
        if let ValueNode::Leaf(Leaf {
            datum: Datum::Text(text),
            origin: _,
        }) = value.value.node.as_ref()
            && let TextTerm::Quote { value: source } = text.term()
            && self.original_input(source)
            && let Some(path) = source.identity()
        {
            // Every falsy JSON value has one of these quoted spellings; -0 preserves its sign.
            let spellings = [
                "",
                "\"\"",
                "\"0\"",
                "\"-0\"",
                "\"false\"",
                "\"[]\"",
                "\"map[]\"",
            ];
            let all_contain = spellings.iter().all(|text| text.contains(needle));
            let none_contain = spellings.iter().all(|text| !text.contains(needle));
            let falsy = Predicate::truthy_path(path.encode()).negated();
            return TruthCondition::from_subsets_with_memo(
                if all_contain {
                    falsy.clone()
                } else {
                    Predicate::False
                },
                if none_contain {
                    falsy
                } else {
                    Predicate::False
                },
                false,
                self.memo,
            );
        }
        TruthCondition::Unknown
    }

    fn charge(&mut self, depth: usize) -> bool {
        if !self.prefix_only && depth >= MAX_QUERY_DEPTH || self.remaining == 0 {
            return false;
        }
        self.remaining -= 1;
        true
    }

    fn all(&self, conditions: impl IntoIterator<Item = TruthCondition>) -> TruthCondition {
        TruthCondition::all_with_memo(conditions, self.memo)
    }

    fn any(&self, conditions: impl IntoIterator<Item = TruthCondition>) -> TruthCondition {
        TruthCondition::any_with_memo(conditions, self.memo)
    }

    fn decision_condition(&self, decision: &super::FrozenTest) -> TruthCondition {
        match decision.coverage {
            // Opaque raw choices do not certify their fields; runtime projections do.
            Coverage::Partial if decision.runtime.is_none() => TruthCondition::Unknown,
            Coverage::Exact | Coverage::Partial | Coverage::CertifiedPartial => {
                TruthCondition::from_subsets_with_memo(
                    decision.when_true.clone(),
                    decision.when_false.clone(),
                    decision.coverage == Coverage::Exact,
                    self.memo,
                )
            }
        }
    }

    fn choose(
        &self,
        decision: &super::FrozenTest,
        yes: TruthCondition,
        no: TruthCondition,
    ) -> TruthCondition {
        if yes == no {
            return yes;
        }
        let selected = self.decision_condition(decision);
        let selected_neg = selected.negated_with_memo(self.memo);
        self.choose_selected(&selected, &selected_neg, yes, no)
    }

    fn choose_selected(
        &self,
        selected: &TruthCondition,
        selected_neg: &TruthCondition,
        yes: TruthCondition,
        no: TruthCondition,
    ) -> TruthCondition {
        if yes == no {
            return yes;
        }
        if yes.when_true() == Predicate::False && no.when_true() == Predicate::False {
            let y_false = yes.when_false_with_memo(self.memo);
            let n_false = no.when_false_with_memo(self.memo);
            if y_false == Predicate::False && n_false == Predicate::False {
                return TruthCondition::Unknown;
            }
            let s_true = selected.when_true();
            let s_false = selected.when_false_with_memo(self.memo);
            let when_false = Predicate::all(vec![
                Predicate::Or(vec![s_false, y_false]),
                Predicate::Or(vec![s_true, n_false]),
            ]);
            return TruthCondition::from_subsets_with_memo(
                Predicate::False,
                when_false,
                false,
                self.memo,
            );
        }
        self.any([
            self.all([selected.clone(), yes]),
            self.all([selected_neg.clone(), no]),
        ])
    }

    fn select(&self, decision: &super::FrozenTest, yes: TextShape, no: TextShape) -> TextShape {
        let TextShape {
            opener: yes_opener,
            brace: yes_brace,
            starts: yes_starts,
            ends: yes_ends,
            empty: yes_empty,
            prefix: _,
        } = yes;
        let TextShape {
            opener: no_opener,
            brace: no_brace,
            starts: no_starts,
            ends: no_ends,
            empty: no_empty,
            prefix: _,
        } = no;
        if yes_opener == no_opener
            && yes_brace == no_brace
            && yes_starts == no_starts
            && yes_ends == no_ends
            && yes_empty == no_empty
        {
            return TextShape {
                opener: yes_opener,
                brace: yes_brace,
                starts: yes_starts,
                ends: yes_ends,
                empty: yes_empty,
                prefix: None,
            };
        }
        let selected = self.decision_condition(decision);
        let selected_neg = selected.negated_with_memo(self.memo);
        TextShape {
            opener: self.choose_selected(&selected, &selected_neg, yes_opener, no_opener),
            brace: self.choose_selected(&selected, &selected_neg, yes_brace, no_brace),
            starts: self.choose_selected(&selected, &selected_neg, yes_starts, no_starts),
            ends: self.choose_selected(&selected, &selected_neg, yes_ends, no_ends),
            empty: self.choose_selected(&selected, &selected_neg, yes_empty, no_empty),
            prefix: None,
        }
    }

    fn concatenate(&self, left: TextShape, right: TextShape) -> TextShape {
        let TextShape {
            opener: left_opener,
            brace: left_brace,
            starts: left_starts,
            ends: left_ends,
            empty: left_empty,
            prefix: left_prefix,
        } = left;
        let TextShape {
            opener: right_opener,
            brace: right_brace,
            starts: right_starts,
            ends: right_ends,
            empty: right_empty,
            prefix: right_prefix,
        } = right;
        TextShape {
            opener: self.any([
                left_opener,
                right_opener,
                self.all([left_ends.clone(), right_starts.clone()]),
            ]),
            brace: self.any([left_brace, right_brace]),
            starts: self.any([left_starts, self.all([left_empty.clone(), right_starts])]),
            ends: self.any([right_ends, self.all([right_empty.clone(), left_ends])]),
            empty: self.all([left_empty, right_empty]),
            prefix: left_prefix.map(|prefix| prefix.concatenate(right_prefix)),
        }
    }

    fn string(&mut self, frozen: &FrozenValue, depth: usize) -> TextShape {
        if !self.prefix_only {
            let key = (
                Rc::as_ptr(&frozen.value.node),
                Rc::as_ptr(&frozen.heap),
                false,
            );
            if let Some((_, _, cached)) = self.strings.get(&key) {
                return cached.clone();
            }
            if !self.charge(depth) {
                return TextShape::unknown();
            }
            let shape = if let Some(contents) = self.selected_member_contents(
                frozen,
                ContentsMode::Action {
                    bytes_as_text: true,
                },
                depth,
                &mut BTreeSet::new(),
            ) {
                TextShape {
                    opener: contents,
                    ..TextShape::unknown()
                }
            } else {
                self.string_node(frozen, depth)
            };
            if self.remaining > 0 && depth < MAX_MEMO_DEPTH {
                self.strings.insert(
                    key,
                    (
                        Rc::clone(&frozen.value.node),
                        Rc::clone(&frozen.heap),
                        shape.clone(),
                    ),
                );
            }
            return shape;
        }
        if !self.charge(depth) {
            return TextShape::unknown();
        }
        if let Some(contents) = self.selected_member_contents(
            frozen,
            ContentsMode::Action {
                bytes_as_text: true,
            },
            depth,
            &mut BTreeSet::new(),
        ) {
            return TextShape {
                opener: contents,
                ..TextShape::unknown()
            };
        }
        self.string_node(frozen, depth)
    }

    fn string_node(&mut self, frozen: &FrozenValue, depth: usize) -> TextShape {
        let FrozenValue { value, heap } = frozen;
        if let Some(helm_schema_core::GuardValue::String(text)) = value.constant() {
            return self.literal(text);
        }
        if let ValueNode::Select { decision, yes, no } = value.node.as_ref() {
            if self.prefix_only {
                return TextShape::unknown();
            }
            let yes = self.string(&FrozenValue::at(Rc::clone(heap), yes.clone()), depth + 1);
            let no = self.string(&FrozenValue::at(Rc::clone(heap), no.clone()), depth + 1);
            return self.select(decision, yes, no);
        }
        let ValueNode::Leaf(Leaf { datum, origin }) = value.node.as_ref() else {
            return TextShape::unknown();
        };
        if let Some(derivation) = &origin.derivation
            && let Some(shape) = self.derived_string(derivation, datum, heap, depth)
        {
            return if self.prefix_only {
                shape
            } else {
                refine_with_leaf_domain(value, shape)
            };
        }
        if let Some(shape) = self.loop_action_free_shape(datum, origin, heap, depth) {
            return shape;
        }
        if self.prefix_only && !matches!(datum, Datum::Text(_)) {
            return TextShape::unknown();
        }
        match datum {
            Datum::Text(text) => self.term(text.term(), depth + 1),
            Datum::Scalar {
                go_type: super::ScalarType::String,
                content: Some(ScalarContent::RangeKey(path)),
            } => {
                let any_opener = Predicate::from(Guard::CollectionPattern {
                    path: path.clone(),
                    domain: helm_schema_core::CollectionDomain::ObjectKeys,
                    quantifier: helm_schema_core::CollectionQuantifier::Any,
                    pattern: ACTION_OPENER_PATTERN.to_owned(),
                });
                TextShape {
                    opener: self.only_false(&TruthCondition::Exact(any_opener)),
                    ..TextShape::unknown()
                }
            }
            Datum::Scalar {
                go_type: _,
                content:
                    Some(ScalarContent::StringDomain {
                        pattern,
                        min_bytes,
                        max_bytes,
                    }),
            } => string_domain_shape(pattern, *min_bytes, *max_bytes),
            Datum::Scalar {
                go_type,
                content: _,
            }
            | Datum::Unknown(super::UnknownValue {
                types: super::TypeCoverage::Scalar(go_type),
                aliases: _,
            }) if *go_type != super::ScalarType::String => {
                if *go_type == super::ScalarType::Nil {
                    TextShape::literal("<no value>")
                } else {
                    TextShape::literal("number")
                }
            }
            Datum::Scalar {
                go_type: _,
                content: _,
            }
            | Datum::Unknown(_)
            | Datum::Map { view: _, target: _ } => self.string_leaf_with_member(frozen, depth),

            Datum::Sequence(_)
            | Datum::Strings(_)
            | Datum::Slot {
                backing: _,
                index: _,
            } => TextShape::unknown(),
        }
    }

    fn string_leaf_with_member(&mut self, frozen: &FrozenValue, depth: usize) -> TextShape {
        let mut shape = if frozen.go_type() == super::kinds::GoType::String {
            frozen
                .value
                .identity()
                .map_or_else(TextShape::unknown, input_shape)
        } else {
            TextShape::unknown()
        };
        if !self.prefix_only
            && let Some(contents) = self.selected_member_contents(
                frozen,
                ContentsMode::Action {
                    bytes_as_text: true,
                },
                depth,
                &mut BTreeSet::new(),
            )
        {
            let clean = contents.when_false_with_memo(self.memo);
            if clean != Predicate::False {
                shape.opener = add_false_subset(shape.opener, clean, self.memo);
            }
        }
        shape
    }

    fn derived_string(
        &mut self,
        derivation: &super::relationship::Derivation,
        datum: &Datum,
        live_heap: &Rc<super::HeapVersion>,
        depth: usize,
    ) -> Option<TextShape> {
        match &derivation.operation {
            ValueOperation::Text(transform) => {
                let source = self.string_input(&derivation.source, depth + 1);
                let mut result = self.transform(source, transform);
                if !self.prefix_only
                    && let TextTransform::Truncate(length) = *transform
                    && length.unsigned_abs() >= 2
                {
                    result.opener =
                        self.truncated_opener(&derivation.source, length, result.opener, depth + 1);
                }
                return Some(result);
            }
            ValueOperation::Trim => {
                let mut source = self.string_input(&derivation.source, depth + 1);
                source.prefix = source.prefix.map(Prefix::trim);
                source.starts = self.only_false(&source.brace);
                source.ends = source.starts.clone();
                source.empty = TruthCondition::Unknown;
                return Some(source);
            }
            ValueOperation::Format(TextFormat::Value | TextFormat::String) => {
                return Some(self.formatted(&derivation.source, depth + 1));
            }
            ValueOperation::Numeric(_)
            | ValueOperation::DecodedNumber
            | ValueOperation::Descriptor { kind_only: true } => {
                return Some(TextShape::literal("number"));
            }
            // A type is named with single braces, inside: `map[string]interface {}`.
            ValueOperation::Descriptor { kind_only: false } => {
                return Some(TextShape {
                    brace: TruthCondition::Unknown,
                    ..TextShape::literal("type")
                });
            }
            ValueOperation::Join { separator } => {
                if self.prefix_only || separator.contains('{') || separator.is_empty() {
                    return Some(TextShape::unknown());
                }
                let contents =
                    self.json_with_mode(&derivation.source, depth + 1, &mut BTreeSet::new(), true);
                return Some(TextShape {
                    opener: self.only_false(&contents),
                    ..TextShape::unknown()
                });
            }
            ValueOperation::DecodedMember(decoder) => {
                return Some(self.decoded_member_string(
                    *decoder,
                    &derivation.source,
                    datum,
                    live_heap,
                    depth,
                ));
            }
            ValueOperation::Member(key) if key.is_empty() => {
                return Some(self.empty_key_member_shape(&derivation.source));
            }
            ValueOperation::Copy
            | ValueOperation::Capability { decision: _ }
            | ValueOperation::Length { nonempty: _ }
            | ValueOperation::Decode(_)
            | ValueOperation::DecodeCapture {
                decoder: _,
                sealed: _,
            }
            | ValueOperation::IntProgression { nonempty: _ }
            | ValueOperation::SplitLiteral { separator: _ }
            | ValueOperation::SplitSegment(_)
            | ValueOperation::Item(_)
            | ValueOperation::Member(_)
            | ValueOperation::Pick(_)
            | ValueOperation::Merge { overwrite: _ }
            | ValueOperation::SequenceParts(_)
            | ValueOperation::MergedParts { post_heap: _ }
            | ValueOperation::JoinedParts {
                join_id: _,
                unknown_writes: _,
                input_path: _,
                layers: _,
            }
            | ValueOperation::LoopActionFree {
                guard: _,
                yaml_escape_free: _,
                unknown_writes: _,
                preserved_collections: _,
            } => {}
        }
        None
    }

    fn decoded_member_string(
        &mut self,
        decoder: super::relationship::Decoder,
        source: &FrozenValue,
        datum: &Datum,
        live_heap: &Rc<super::HeapVersion>,
        depth: usize,
    ) -> TextShape {
        if matches!(
            datum,
            Datum::Scalar {
                go_type: super::ScalarType::Float64,
                content: _,
            }
        ) {
            return TextShape::literal("number");
        }
        if self.prefix_only {
            return TextShape::unknown();
        }
        let opener = self.decoded_member(
            ContentsMode::Action {
                bytes_as_text: true,
            },
            (decoder, source),
            (datum, live_heap),
            depth + 1,
            &mut BTreeSet::new(),
        );
        TextShape {
            opener,
            ..TextShape::unknown()
        }
    }

    fn empty_key_member_shape(&mut self, source: &FrozenValue) -> TextShape {
        if self.prefix_only {
            return TextShape::unknown();
        }
        if self.original_input(source)
            && let Some(path) = source.value.identity()
        {
            let missing = Predicate::from(Guard::NotHasKey {
                path: path.clone(),
                key: String::new(),
            });
            let no_brace =
                TruthCondition::from_subsets_with_memo(Predicate::False, missing, false, self.memo);
            return TextShape {
                opener: no_brace.clone(),
                brace: no_brace.clone(),
                starts: no_brace.clone(),
                ends: no_brace,
                empty: TruthCondition::Unknown,
                prefix: None,
            };
        }
        TextShape::unknown()
    }

    fn truncated_opener(
        &mut self,
        source: &FrozenValue,
        length: i64,
        fallback: TruthCondition,
        depth: usize,
    ) -> TruthCondition {
        if !self.charge(depth) {
            return fallback;
        }
        if let ValueNode::Select { decision, yes, no } = source.value.node.as_ref() {
            let yes_source = FrozenValue::at(Rc::clone(&source.heap), yes.clone());
            let no_source = FrozenValue::at(Rc::clone(&source.heap), no.clone());
            let yes_shape = self.string_input(&yes_source, depth + 1);
            let yes_fallback = self
                .transform(yes_shape, &TextTransform::Truncate(length))
                .opener;
            let no_shape = self.string_input(&no_source, depth + 1);
            let no_fallback = self
                .transform(no_shape, &TextTransform::Truncate(length))
                .opener;
            let yes_opener = self.truncated_opener(&yes_source, length, yes_fallback, depth + 1);
            let no_opener = self.truncated_opener(&no_source, length, no_fallback, depth + 1);
            return self.choose(decision, yes_opener, no_opener);
        }
        let Some(path) = source.identity() else {
            return fallback;
        };
        let width = length.unsigned_abs().saturating_sub(2).min(4096);
        let pattern = if length > 0 {
            format!(r"^[\x00-\x7f]{{0,{width}}}\{{\{{")
        } else {
            format!(r"\{{\{{[\x00-\x7f]{{0,{width}}}$")
        };
        let when_true = Predicate::from(Guard::MatchesPattern {
            path: path.clone(),
            pattern,
            templated: false,
        });
        // An ASCII prefix/suffix gives an exact byte bound; other strings retain
        // the independently proved false subset instead of a guessed complement.
        if width == 0 {
            TruthCondition::Exact(when_true)
        } else {
            TruthCondition::from_subsets_with_memo(
                when_true,
                fallback.when_false_with_memo(self.memo),
                false,
                self.memo,
            )
        }
    }

    fn formatted(&mut self, source: &FrozenValue, depth: usize) -> TextShape {
        if self.prefix_only {
            return self.string(source, depth);
        }
        let key = (
            Rc::as_ptr(&source.value.node),
            Rc::as_ptr(&source.heap),
            true,
        );
        if let Some((_, _, cached)) = self.strings.get(&key) {
            return cached.clone();
        }
        let shape = self.formatted_uncached(source, depth);
        if self.remaining > 0 && depth < MAX_MEMO_DEPTH {
            self.strings.insert(
                key,
                (
                    Rc::clone(&source.value.node),
                    Rc::clone(&source.heap),
                    shape.clone(),
                ),
            );
        }
        shape
    }

    fn formatted_uncached(&mut self, source: &FrozenValue, depth: usize) -> TextShape {
        if let ValueNode::Select { decision, yes, no } = source.value.node.as_ref() {
            if !self.charge(depth) {
                return TextShape::unknown();
            }
            let yes = self.formatted(
                &FrozenValue::at(Rc::clone(&source.heap), yes.clone()),
                depth + 1,
            );
            let no = self.formatted(
                &FrozenValue::at(Rc::clone(&source.heap), no.clone()),
                depth + 1,
            );
            return self.select(decision, yes, no);
        }
        let mut shape = self.string(source, depth);
        if shape.opener == TruthCondition::Unknown
            && !matches!(
                source.value.node.as_ref(),
                ValueNode::Leaf(Leaf {
                    datum: Datum::Text(_),
                    origin: _,
                })
            )
        {
            shape.opener = self.json_with_mode(source, depth, &mut BTreeSet::new(), true);
        }
        match source.go_type() {
            super::kinds::GoType::Slice if !is_known_non_byte_slice(&source.value) => {}
            super::kinds::GoType::Map
            | super::kinds::GoType::Slice
            | super::kinds::GoType::Bool
            | super::kinds::GoType::Nil
            | super::kinds::GoType::Int
            | super::kinds::GoType::Int64
            | super::kinds::GoType::Uint64
            | super::kinds::GoType::Float64 => {
                // Go `fmt.Sprint` formats maps as `map[...]`, non-byte slices as `[...]`, nil as
                // `<no value>`, and booleans/numbers as literals: none starts or ends with `{`.
                shape.starts = truth(false);
                shape.ends = truth(false);
                shape.empty = truth(false);
            }
            super::kinds::GoType::String => {}
            super::kinds::GoType::Unknown => {
                if self.original_input(source)
                    && let Some(path) = source.identity()
                {
                    shape.starts = TruthCondition::Exact(Predicate::from(Guard::MatchesPattern {
                        path: path.clone(),
                        pattern: r"^\{".to_owned(),
                        templated: false,
                    }));
                    shape.ends = TruthCondition::Exact(Predicate::from(Guard::MatchesPattern {
                        path: path.clone(),
                        pattern: r"\{$".to_owned(),
                        templated: false,
                    }));
                    shape.empty = TruthCondition::Exact(Predicate::from(Guard::Eq {
                        path: path.clone(),
                        value: helm_schema_core::GuardValue::String(String::new()),
                    }));
                }
            }
        }
        shape
    }

    fn string_input(&mut self, frozen: &FrozenValue, depth: usize) -> TextShape {
        if self.prefix_only {
            return self.string(frozen, depth);
        }
        if let Some(path) = frozen.value.identity() {
            if !self.charge(depth) {
                return TextShape::unknown();
            }
            return input_shape(path);
        }
        self.string(frozen, depth)
    }

    fn only_false(&self, condition: &TruthCondition) -> TruthCondition {
        TruthCondition::from_subsets_with_memo(
            Predicate::False,
            condition.when_false_with_memo(self.memo),
            false,
            self.memo,
        )
    }

    fn transform(&self, mut source: TextShape, transform: &TextTransform) -> TextShape {
        if self.prefix_only {
            return TextShape {
                prefix: source.prefix.map(|prefix| prefix.edited(transform)),
                ..TextShape::unknown()
            };
        }
        match transform {
            TextTransform::Replace { from, to }
                if from.is_empty() && !to.is_empty() && !to.contains('{') =>
            {
                source.opener = truth(false);
                source.starts = truth(false);
                source.ends = truth(false);
                source.empty = truth(false);
                source
            }
            TextTransform::Replace { from, to } if from == to => source,
            TextTransform::Replace { from, to }
                if !from.contains('{') && !to.contains('{') && !to.is_empty() =>
            {
                source
            }
            TextTransform::Replace { from, to } if !from.contains('{') && to.is_empty() => {
                source.opener = TruthCondition::from_subsets_with_memo(
                    source.opener.when_true(),
                    source.brace.when_false_with_memo(self.memo),
                    false,
                    self.memo,
                );
                source.starts = self.only_false(&source.brace);
                source.ends = source.starts.clone();
                source.empty = TruthCondition::Unknown;
                source
            }
            TextTransform::Replace { from: _, to }
            | TextTransform::RegexReplace {
                pattern: _,
                replacement: to,
            } if !to.contains('{') => {
                source.opener = self.only_false(&source.brace);
                source.brace = source.opener.clone();
                source.starts = source.opener.clone();
                source.ends = source.opener.clone();
                source.empty = TruthCondition::Unknown;
                source
            }
            TextTransform::Replace { from: _, to: _ }
            | TextTransform::RegexReplace {
                pattern: _,
                replacement: _,
            } => TextShape::unknown(),
            TextTransform::Upper | TextTransform::Lower | TextTransform::CodecRoundTrip => source,
            TextTransform::TrimPrefix(prefix) if !prefix.contains('{') => {
                source.starts = self.only_false(&source.brace);
                source.empty = TruthCondition::Unknown;
                source
            }
            TextTransform::TrimSuffix(suffix) if !suffix.contains('{') => {
                source.ends = self.only_false(&source.brace);
                source.empty = TruthCondition::Unknown;
                source
            }
            TextTransform::Truncate(length) if length.unsigned_abs() < 2 => {
                source.opener = truth(false);
                if *length == 0 {
                    return TextShape::literal("");
                }
                let edge = if *length > 0 {
                    source.starts
                } else {
                    source.ends
                };
                source.brace = edge.clone();
                source.starts = edge.clone();
                source.ends = edge;
                source
            }
            TextTransform::Truncate(_)
            | TextTransform::TrimPrefix(_)
            | TextTransform::TrimSuffix(_)
            | TextTransform::TrimAll(_)
            | TextTransform::PathBase
            | TextTransform::PathDir
            | TextTransform::Cut(_) => {
                // Taking a contiguous substring can destroy an opener, but cannot create one.
                // In particular, byte truncation may split UTF-8 or cut between the two braces.
                // Keep only the proven false domain instead of calling its complement exact.
                source.opener = self.only_false(&source.opener);
                source.brace = self.only_false(&source.brace);
                source.starts = source.brace.clone();
                source.ends = source.brace.clone();
                source.empty = TruthCondition::Unknown;
                source
            }
        }
    }

    fn term(&mut self, term: &TextTerm, depth: usize) -> TextShape {
        if !self.prefix_only && !self.charge(depth) {
            return TextShape::unknown();
        }
        match term {
            TextTerm::Resolved { term: _, literal } => match literal {
                helm_schema_core::GuardValue::String(text) => self.literal(text),
                _ => TextShape::unknown(),
            },
            TextTerm::Encoded {
                value: _,
                alphabet: _,
            } => {
                if self.prefix_only {
                    return TextShape::unknown();
                }
                let mut shape = TextShape::literal("encoded");
                shape.empty = TruthCondition::Unknown;
                shape
            }
            TextTerm::Json {
                value,
                pretty: _,
                escape_html: _,
                literal: _,
            } => self.json_text(value, depth),

            TextTerm::Quote { value } => self.quoted(value, depth),

            TextTerm::Indent {
                value,
                width,
                newline,
            } => {
                if self.prefix_only {
                    return TextShape::unknown();
                }
                let mut shape = self.string(value, depth + 1);
                if *width > 0 || *newline {
                    shape.starts = truth(false);
                    shape.empty = truth(false);
                }
                shape
            }
            TextTerm::Capture {
                graph,
                strip_marker,
            } => {
                if !self.prefix_only
                    && let Some(text) = graph.exact_text()
                {
                    return self.literal(&if *strip_marker {
                        text.replace("<no value>", "")
                    } else {
                        text
                    });
                }
                let mut shape = self.buffer_rc(graph, depth + 1, *strip_marker);
                if self.prefix_only {
                    if *strip_marker {
                        shape.prefix = shape.prefix.map(Prefix::strip_marker);
                    }
                    return shape;
                }
                if *strip_marker {
                    // Marker deletion can join braces that were separated in the input.
                    shape.opener = TruthCondition::from_subsets_with_memo(
                        shape.opener.when_true(),
                        shape.brace.when_false_with_memo(self.memo),
                        false,
                        self.memo,
                    );
                    shape.starts = self.only_false(&shape.brace);
                    shape.ends = shape.starts.clone();
                    // Stripping can turn nonempty text into empty text.
                    shape.empty = TruthCondition::from_subsets_with_memo(
                        shape.empty.when_true(),
                        Predicate::False,
                        false,
                        self.memo,
                    );
                }
                shape
            }
            TextTerm::Tpl { source, result } => self.tpl_shape(source, result, depth),
            TextTerm::Yaml { value, pretty } => self.yaml_text(value, *pretty, depth),
        }
    }

    fn tpl_shape(&mut self, source: &FrozenValue, result: &FrozenValue, depth: usize) -> TextShape {
        let mut shape = self.string(result, depth + 1);
        if !self.prefix_only
            && (shape.empty.predicate().is_none()
                || shape.opener.predicate().is_none()
                || shape.brace.predicate().is_none()
                || shape.starts.predicate().is_none()
                || shape.ends.predicate().is_none())
        {
            let source_shape = self.string(source, depth + 1);
            if shape.empty.predicate().is_none() {
                // An empty program renders empty text in every context.
                let source_empty = source_shape.empty.when_true();
                if source_empty != Predicate::False {
                    shape.empty = TruthCondition::from_subsets_with_memo(
                        Predicate::Or(vec![shape.empty.when_true(), source_empty]),
                        shape.empty.when_false_with_memo(self.memo),
                        false,
                        self.memo,
                    );
                }
            }
            // Helm's `tpl` strips literal `<no value>` from its rendered output
            // (`pkg/engine/engine.go:191-192`), so an action-free source renders verbatim only
            // when it is also marker-free (or has no `{` at all, so deletion cannot form `{{`).
            let source_no_opener = source_shape.opener.when_false_with_memo(self.memo);
            let source_no_marker = self
                .scalar_check(ScalarTextCheck::Marker, source, depth + 1, true)
                .when_false_with_memo(self.memo);
            let source_no_brace = source_shape.brace.when_false_with_memo(self.memo);
            let source_verbatim_no_opener = self.memo.normalize(Predicate::Or(vec![
                source_no_brace.clone(),
                Predicate::all(vec![source_no_opener, source_no_marker]),
            ]));
            shape.opener = add_false_subset(shape.opener, source_verbatim_no_opener, self.memo);
            if source_no_brace != Predicate::False {
                shape.brace = add_false_subset(shape.brace, source_no_brace.clone(), self.memo);
                shape.starts = add_false_subset(shape.starts, source_no_brace.clone(), self.memo);
                shape.ends = add_false_subset(shape.ends, source_no_brace, self.memo);
            }
        }
        shape
    }

    fn quoted(&mut self, value: &FrozenValue, depth: usize) -> TextShape {
        if self.prefix_only {
            return TextShape::unknown();
        }
        let mut shape = TextShape::literal("quoted");
        let source = self.string(value, depth + 1);
        shape.opener = source.opener;
        shape.brace = source.brace;
        shape.empty = super::text::quote_nil_condition(value)
            .map_or(TruthCondition::Unknown, TruthCondition::Exact);
        if self.original_input(value) {
            // Go's scalar/collection formatting inserts separators between nested strings.
            // Quoting preserves braces; a nil interface is the only operand quote omits.
            shape.opener = self.json(value, depth + 1, &mut BTreeSet::new());
        }
        shape
    }

    fn contents_with_mode(
        &mut self,
        frozen: &FrozenValue,
        mode: ContentsMode,
        depth: usize,
        active: &mut BTreeSet<super::ObjectId>,
    ) -> TruthCondition {
        super::json_query::value(
            &frozen.value,
            &super::json_query::HeapRef::Shared(&frozen.heap),
            depth,
            active,
            &mut ContentsFact {
                query: self,
                live_heap: &frozen.heap,
                mode,
            },
        )
    }

    fn selected_member_contents(
        &mut self,
        value: &FrozenValue,
        mode: ContentsMode,
        depth: usize,
        active: &mut BTreeSet<super::ObjectId>,
    ) -> Option<TruthCondition> {
        let mut current = value;
        let mut depth = depth;
        while let Some(derivation) = current.value.operation_preimage() {
            if !self.charge(depth) {
                return None;
            }
            depth += 1;
            match &derivation.operation {
                ValueOperation::Member(_) => current = &derivation.source,
                ValueOperation::Item(_) => {
                    let source = &derivation.source;
                    if let Some(path) = source.identity() {
                        let present = FrozenValue::at(Rc::clone(&value.heap), source.value.clone());
                        let mut member = path.clone();
                        member.push_each_member();
                        if self.original_input(source)
                            && self.original_input(&present)
                            && !value.heap.member_input_may_be_written(
                                &member,
                                super::heap_snapshot::MemberRead::Contents,
                            )
                        {
                            let pattern = match mode {
                                ContentsMode::Action { .. } => ValuePattern::TemplateActionFree,
                                ContentsMode::YamlEscape { .. } => ValuePattern::YamlFlowStable,
                                ContentsMode::Marker | ContentsMode::Contained => {
                                    ValuePattern::Contained
                                }
                            };
                            let clean = Predicate::Or(vec![
                                Predicate::from(Guard::Absent { path: path.clone() }),
                                Predicate::from(Guard::MatchesValue {
                                    path: path.clone(),
                                    pattern: pattern.into(),
                                }),
                            ]);
                            return Some(TruthCondition::from_subsets_with_memo(
                                Predicate::False,
                                clean,
                                false,
                                self.memo,
                            ));
                        }
                    }
                    if !self.frozen_subtree_unchanged(source, &value.heap) {
                        return None;
                    }
                    let contents = self.contents_with_mode(source, mode, depth + 1, active);
                    let clean = contents.when_false_with_memo(self.memo);
                    if clean != Predicate::False {
                        return Some(TruthCondition::from_subsets_with_memo(
                            Predicate::False,
                            clean,
                            false,
                            self.memo,
                        ));
                    }
                    return None;
                }
                _ => return None,
            }
        }
        None
    }

    fn frozen_subtree_unchanged(
        &mut self,
        source: &FrozenValue,
        live_heap: &Rc<super::HeapVersion>,
    ) -> bool {
        let initial = super::heap::values_reach(std::iter::once(&source.value));
        self.reach_unchanged(initial, &source.heap, live_heap, None)
    }

    fn reach_unchanged(
        &mut self,
        initial: super::Reach,
        old_heap: &Rc<super::HeapVersion>,
        live_heap: &Rc<super::HeapVersion>,
        join_id: Option<super::SnapshotId>,
    ) -> bool {
        if Rc::ptr_eq(old_heap, live_heap) {
            return true;
        }
        if old_heap.unbounded_writes != live_heap.unbounded_writes {
            return false;
        }
        let super::Reach::Bounded(initial) = initial else {
            return false;
        };
        let mut pending: Vec<super::ObjectId> = initial.objects.iter().cloned().collect();
        let mut seen: BTreeSet<super::ObjectId> = initial.objects.iter().cloned().collect();
        let mut inputs: BTreeSet<helm_schema_core::ValuesPath> =
            initial.inputs.iter().cloned().collect();
        while let Some(id) = pending.pop() {
            if !self.charge(0) {
                return false;
            }
            match (old_heap.object(&id), live_heap.object(&id)) {
                (None, None) => {
                    let Some(path) = old_heap.input_paths.get(&id) else {
                        return false;
                    };
                    inputs.insert(path.clone());
                }
                (Some(old_obj), Some(new_obj)) => {
                    if old_obj.revision != new_obj.revision && Some(new_obj.revision) != join_id {
                        return false;
                    }
                    if let Some(path) = old_heap.input_paths.get(&id) {
                        inputs.insert(path.clone());
                    }
                    let has_lazy_children = super::layers::has_lazy_copy_children(&old_obj.data)
                        || super::layers::has_lazy_copy_children(&new_obj.data);
                    if !super::layers::compare_copy_children(
                        &id,
                        has_lazy_children,
                        (old_heap, live_heap),
                        (&mut seen, &mut pending),
                        || self.charge(0),
                    ) {
                        return false;
                    }
                    let super::Reach::Bounded(child_reach) = super::heap::data_reach(&old_obj.data)
                    else {
                        return false;
                    };
                    inputs.extend(child_reach.inputs.iter().cloned());
                    for next in &child_reach.objects {
                        if seen.insert(next.clone()) {
                            pending.push(next.clone());
                        }
                    }
                }
                (Some(_), None) | (None, Some(_)) => return false,
            }
        }
        for path in &inputs {
            if live_heap.input_members_changed_since(path, old_heap) {
                return false;
            }
        }
        true
    }

    fn transitive_reach_at(
        &mut self,
        initial: super::Reach,
        heap: &Rc<super::HeapVersion>,
    ) -> Option<(
        BTreeSet<super::ObjectId>,
        BTreeSet<helm_schema_core::ValuesPath>,
    )> {
        let super::Reach::Bounded(initial) = initial else {
            return None;
        };
        let mut pending: Vec<super::ObjectId> = initial.objects.iter().cloned().collect();
        let mut seen: BTreeSet<super::ObjectId> = initial.objects.iter().cloned().collect();
        let mut inputs: BTreeSet<helm_schema_core::ValuesPath> =
            initial.inputs.iter().cloned().collect();
        while let Some(id) = pending.pop() {
            if !self.charge(0) {
                return None;
            }
            if let Some(path) = heap.input_paths.get(&id) {
                inputs.insert(path.clone());
            }
            let Some(obj) = heap.object(&id) else {
                heap.input_paths.get(&id)?;
                continue;
            };
            if !super::layers::push_allocated_copy_children(
                &id,
                &obj.data,
                heap,
                (&mut seen, &mut pending),
                || self.charge(0),
            ) {
                return None;
            }
            let super::Reach::Bounded(child_reach) = super::heap::data_reach(&obj.data) else {
                return None;
            };
            inputs.extend(child_reach.inputs.iter().cloned());
            for next in &child_reach.objects {
                if seen.insert(next.clone()) {
                    pending.push(next.clone());
                }
            }
        }
        Some((seen, inputs))
    }

    fn original_path_unchanged(
        &mut self,
        path: &helm_schema_core::ValuesPath,
        heap: &Rc<super::HeapVersion>,
    ) -> bool {
        let key = (Rc::as_ptr(heap), path.clone());
        if let Some((_, cached)) = self.unchanged_paths.get(&key) {
            return *cached;
        }
        let inputs = self.inputs;
        let mut query =
            super::relationship::RelationshipQuery::new(inputs, self.memo, self.remaining);
        let unchanged = query.original_unchanged(path, heap);
        self.remaining = self.remaining.saturating_sub(query.work());
        if self.remaining > 0 {
            self.unchanged_paths
                .insert(key, (Rc::clone(heap), unchanged));
        }
        unchanged
    }

    fn original_path_or_member_unchanged(
        &mut self,
        path: &helm_schema_core::ValuesPath,
        heap: &Rc<super::HeapVersion>,
    ) -> bool {
        if !path
            .segments()
            .any(helm_schema_core::Segment::is_each_member)
        {
            let mut member = path.clone();
            member.push_each_member();
            return self.original_path_unchanged(path, heap)
                && !heap.member_input_may_be_written(
                    &member,
                    super::heap_snapshot::MemberRead::Contents,
                );
        }
        let prefix = super::heap::literal_prefix(path);
        if prefix.segments().next().is_none() {
            return false;
        }
        let mut member = prefix.clone();
        member.push_each_member();
        self.original_path_unchanged(&prefix, heap)
            && !heap
                .member_input_may_be_written(&member, super::heap_snapshot::MemberRead::Contents)
    }

    fn loop_action_free_shape(
        &mut self,
        datum: &Datum,
        origin: &super::Origin,
        heap: &Rc<super::HeapVersion>,
        depth: usize,
    ) -> Option<TextShape> {
        if self.prefix_only {
            return None;
        }
        let derivation = origin.derivation.as_ref()?;
        let ValueOperation::LoopActionFree {
            guard,
            yaml_escape_free: _,
            unknown_writes,
            preserved_collections: _,
        } = &derivation.operation
        else {
            return None;
        };
        if heap.unknown_writes != *unknown_writes {
            return None;
        }
        let clean = self.loop_contents_free_guard(
            guard,
            datum,
            heap,
            ContentsMode::Action {
                bytes_as_text: true,
            },
            depth,
            &mut BTreeSet::new(),
        )?;
        Some(TextShape {
            opener: TruthCondition::from_subsets_with_memo(
                Predicate::False,
                clean,
                false,
                self.memo,
            ),
            ..TextShape::unknown()
        })
    }

    fn loop_contents_free_guard(
        &mut self,
        guard: &Predicate,
        datum: &Datum,
        heap: &Rc<super::HeapVersion>,
        mode: ContentsMode,
        depth: usize,
        active: &mut BTreeSet<super::ObjectId>,
    ) -> Option<Predicate> {
        let Datum::Unknown(super::UnknownValue { types: _, aliases }) = datum else {
            return None;
        };
        let super::Reach::Bounded(reach) = aliases else {
            return None;
        };
        if reach.objects.len() > 8 {
            return None;
        }
        let paths = guard.value_paths();
        for path in reach.inputs.iter().chain(paths.iter()) {
            if !self.original_path_or_member_unchanged(path, heap) {
                return None;
            }
        }
        let mut guards = vec![guard.clone()];
        for object in &reach.objects {
            if active.contains(object) {
                self.cycle_hits += 1;
                continue;
            }
            let storage = heap.object(object)?;
            let live = match &storage.data {
                super::ObjectData::Map {
                    fields: _,
                    remainder: _,
                } => Value::leaf(Datum::Map {
                    view: super::MapType::Interface,
                    target: Some(object.clone()),
                }),
                super::ObjectData::Strings(slots) => Value::sequence(slots.clone()),
                super::ObjectData::Widened {
                    inputs: _,
                    reachable: _,
                }
                | super::ObjectData::Opaque { reachable: _ } => {
                    return None;
                }
            };
            let frozen = FrozenValue::at(Rc::clone(heap), live);
            let clean = self
                .contents_with_mode(&frozen, mode, depth + 1, active)
                .when_false_with_memo(self.memo);
            if clean == Predicate::False {
                return None;
            }
            guards.push(clean);
        }
        let combined = self.memo.normalize(Predicate::all(guards));
        (combined != Predicate::False && combined.node_work(512).is_some()).then_some(combined)
    }

    fn modulo_collection(
        &mut self,
        value: &Value,
        target: ModuloTarget<'_>,
        depth: usize,
        seen: &mut ModuloMemo,
    ) -> Option<Predicate> {
        let key = (Rc::as_ptr(&value.node), Rc::as_ptr(target.heap));
        if let Some((_, _, cached)) = seen.get(&key) {
            return cached.clone();
        }
        let result = self.modulo_collection_uncached(value, target, depth, seen);
        if self.remaining > 0 && depth < MAX_MEMO_DEPTH {
            seen.insert(
                key,
                (
                    Rc::clone(&value.node),
                    Rc::clone(target.heap),
                    result.clone(),
                ),
            );
        }
        result
    }

    fn modulo_collection_select(
        &mut self,
        decision: &super::FrozenTest,
        yes: &Value,
        no: &Value,
        target: ModuloTarget<'_>,
        depth: usize,
        seen: &mut ModuloMemo,
    ) -> Option<Predicate> {
        let yes_clean = self
            .modulo_collection(yes, target, depth + 1, seen)
            .unwrap_or(Predicate::False);
        let no_clean = self
            .modulo_collection(no, target, depth + 1, seen)
            .unwrap_or(Predicate::False);
        if yes_clean == Predicate::False && no_clean == Predicate::False {
            return None;
        }
        let mut disjuncts = Vec::new();
        if yes_clean != Predicate::False && no_clean != Predicate::False {
            disjuncts.push(Predicate::all(vec![yes_clean.clone(), no_clean.clone()]));
        }
        if let Some([when_true, when_false]) = decision.certified_guards() {
            if yes_clean != Predicate::False
                && *when_true != Predicate::False
                && !when_true
                    .value_paths()
                    .iter()
                    .any(|path| paths_overlap(path, target.collection))
            {
                disjuncts.push(Predicate::all(vec![when_true.clone(), yes_clean]));
            }
            if no_clean != Predicate::False
                && *when_false != Predicate::False
                && !when_false
                    .value_paths()
                    .iter()
                    .any(|path| paths_overlap(path, target.collection))
            {
                disjuncts.push(Predicate::all(vec![when_false.clone(), no_clean]));
            }
        }
        if disjuncts.is_empty() {
            return None;
        }
        let normalized = self.memo.normalize(Predicate::Or(disjuncts));
        (normalized != Predicate::False && normalized.node_work(512).is_some())
            .then_some(normalized)
    }

    fn modulo_collection_slice(
        &mut self,
        items: &[Value],
        target: ModuloTarget<'_>,
        depth: usize,
        seen: &mut ModuloMemo,
    ) -> Option<Predicate> {
        let mut parts = Vec::with_capacity(items.len());
        for item in items {
            parts.push(self.modulo_collection(item, target, depth + 1, seen)?);
        }
        let combined = self.memo.normalize(Predicate::all(parts));
        (combined != Predicate::False && combined.node_work(512).is_some()).then_some(combined)
    }

    fn modulo_collection_clean_json(
        &mut self,
        value: &Value,
        target: ModuloTarget<'_>,
        depth: usize,
    ) -> Option<Predicate> {
        let frozen = FrozenValue::at(Rc::clone(target.heap), value.clone());
        let clean = self
            .json_with_mode(&frozen, depth + 1, &mut BTreeSet::new(), true)
            .when_false_with_memo(self.memo);
        let normalized = self.memo.normalize(clean);
        (normalized != Predicate::False
            && normalized.node_work(512).is_some()
            && !normalized
                .value_paths()
                .iter()
                .any(|path| paths_overlap(path, target.collection)))
        .then_some(normalized)
    }

    fn modulo_collection_derivation(
        &mut self,
        derivation: &super::relationship::Derivation,
        datum: &Datum,
        target: ModuloTarget<'_>,
        depth: usize,
        seen: &mut ModuloMemo,
    ) -> std::ops::ControlFlow<Option<Predicate>> {
        let ModuloTarget { heap, collection } = target;
        match &derivation.operation {
            ValueOperation::SequenceParts(_) => std::ops::ControlFlow::Break(
                self.modulo_collection(&derivation.source.value, target, depth + 1, seen),
            ),
            ValueOperation::Copy => {
                let mut copy_budget = 64_usize;
                let value = Value::leaf(datum.clone());
                if !copy_value_unchanged(&value, &derivation.source.heap, heap, &mut copy_budget) {
                    return std::ops::ControlFlow::Continue(());
                }
                std::ops::ControlFlow::Break(self.modulo_collection(
                    &derivation.source.value,
                    ModuloTarget {
                        heap: &derivation.source.heap,
                        collection,
                    },
                    depth + 1,
                    seen,
                ))
            }
            ValueOperation::LoopActionFree {
                guard: _,
                yaml_escape_free: _,
                unknown_writes,
                preserved_collections,
            } if heap.unknown_writes == *unknown_writes
                && let Some(rest) = preserved_collections.get(collection) =>
            {
                let combined = self
                    .loop_contents_free_guard(
                        rest,
                        datum,
                        heap,
                        ContentsMode::Action {
                            bytes_as_text: true,
                        },
                        depth,
                        &mut BTreeSet::new(),
                    )
                    .filter(|predicate| {
                        !predicate
                            .value_paths()
                            .iter()
                            .any(|path| paths_overlap(path, collection))
                    });
                std::ops::ControlFlow::Break(combined)
            }
            _ => std::ops::ControlFlow::Continue(()),
        }
    }

    fn modulo_collection_uncached(
        &mut self,
        value: &Value,
        target: ModuloTarget<'_>,
        depth: usize,
        seen: &mut ModuloMemo,
    ) -> Option<Predicate> {
        if !self.charge(depth) {
            return None;
        }
        let ModuloTarget { heap, collection } = target;
        match value.node.as_ref() {
            ValueNode::Select { decision, yes, no } => {
                self.modulo_collection_select(decision, yes, no, target, depth, seen)
            }
            ValueNode::Leaf(Leaf { datum, origin }) => {
                if origin.derivation.is_none()
                    && let Some(path) = &origin.identity
                {
                    if path == collection {
                        let mut wildcard = collection.clone();
                        wildcard.push_each_member();
                        let unchanged = self.original_path_unchanged(collection, heap)
                            && !heap.member_input_may_be_written(
                                &wildcard,
                                super::heap_snapshot::MemberRead::Contents,
                            );
                        return unchanged.then_some(Predicate::True);
                    }
                    if paths_overlap(path, collection) {
                        return None;
                    }
                    return self.modulo_collection_clean_json(value, target, depth);
                }
                if let Datum::Sequence(sequence) = datum {
                    let Some(storage) = &sequence.storage else {
                        return Some(Predicate::True);
                    };
                    return match storage.as_ref() {
                        super::SequenceStorage::Bytes {
                            content: _,
                            values: _,
                        } => sequence
                            .byte_slice()
                            .is_some_and(|bytes| !bytes.windows(2).any(|window| window == b"{{"))
                            .then_some(Predicate::True),
                        super::SequenceStorage::Interfaces { values: items } => {
                            let end = sequence
                                .start
                                .saturating_add(sequence.length)
                                .min(items.len());
                            let slice = items.get(sequence.start..end).unwrap_or_default();
                            self.modulo_collection_slice(slice, target, depth, seen)
                        }
                    };
                }
                if let Datum::Strings(slice) = datum {
                    if slice.length == 0 {
                        return Some(Predicate::True);
                    }
                    let storage = heap.object(&slice.backing)?;
                    if let super::ObjectData::Strings(items) = &storage.data {
                        let end = slice.start.saturating_add(slice.length).min(items.len());
                        let sub = items.get(slice.start..end).unwrap_or_default();
                        return self.modulo_collection_slice(sub, target, depth, seen);
                    }
                }
                if let Some(derivation) = &origin.derivation
                    && let std::ops::ControlFlow::Break(result) =
                        self.modulo_collection_derivation(derivation, datum, target, depth, seen)
                {
                    return result;
                }
                let frozen = FrozenValue::at(Rc::clone(heap), value.clone());
                let mut input_budget = super::work::WorkBudget::new(4096);
                let inputs = frozen.collect_inputs_with_budget(true, &mut input_budget);
                if input_budget.is_exhausted()
                    || inputs.iter().any(|path| paths_overlap(path, collection))
                {
                    return None;
                }
                self.modulo_collection_clean_json(value, target, depth)
            }
        }
    }

    fn original_input(&mut self, frozen: &FrozenValue) -> bool {
        let Some(path) = frozen.identity() else {
            return false;
        };
        self.original_path_unchanged(path, &frozen.heap)
    }

    fn yaml_text(&mut self, value: &FrozenValue, pretty: bool, depth: usize) -> TextShape {
        if self.prefix_only {
            return TextShape::unknown();
        }
        let mut opener = self.json(value, depth + 1, &mut BTreeSet::new());
        let inputs = self.inputs;
        let mut encoding =
            super::relationship::RelationshipQuery::new(inputs, self.memo, self.remaining);
        let encodable = encoding.serializable_value(&value.value, &value.heap);
        self.remaining = self.remaining.saturating_sub(encoding.work());
        // The pretty encoder writes invalid UTF-8 as binary, which can hide an opener.
        if !encodable || pretty {
            opener = self.only_false(&opener);
        }
        // `toYaml` returns an empty text only where its encoding fails, which a contained value's
        // never does; every other value, nil and empty collections included, has a spelling.
        let empty = if pretty {
            TruthCondition::Unknown
        } else {
            let contained = self.contents_with_mode(
                value,
                ContentsMode::Contained,
                depth + 1,
                &mut BTreeSet::new(),
            );
            self.only_false(&contained)
        };
        TextShape {
            opener,
            empty,
            ..TextShape::unknown()
        }
    }

    fn json_text(&mut self, value: &FrozenValue, depth: usize) -> TextShape {
        if self.prefix_only {
            return TextShape::unknown();
        }
        let mut shape = TextShape::literal("json");
        shape.opener = self.json(value, depth + 1, &mut BTreeSet::new());
        let inputs = self.inputs;
        let mut encoding =
            super::relationship::RelationshipQuery::new(inputs, self.memo, self.remaining);
        let encodable = encoding.serializable_value(&value.value, &value.heap);
        self.remaining = self.remaining.saturating_sub(encoding.work());
        if !encodable {
            shape.opener = self.only_false(&shape.opener);
            shape.empty = TruthCondition::Unknown;
        }
        shape.brace = TruthCondition::Unknown;
        shape.starts = match value.go_type() {
            super::kinds::GoType::Map => truth(true),
            super::kinds::GoType::Unknown => {
                value.identity().map_or(TruthCondition::Unknown, |path| {
                    TruthCondition::Exact(Predicate::from(Guard::TypeIs {
                        path: path.clone(),
                        schema_type: "object".to_owned(),
                    }))
                })
            }
            super::kinds::GoType::Nil
            | super::kinds::GoType::String
            | super::kinds::GoType::Bool
            | super::kinds::GoType::Slice
            | super::kinds::GoType::Int
            | super::kinds::GoType::Int64
            | super::kinds::GoType::Uint64
            | super::kinds::GoType::Float64 => truth(false),
        };
        if !encodable {
            shape.starts = self.only_false(&shape.starts);
        }
        shape
    }

    fn buffer_rc(&mut self, graph: &Rc<TextBuffer>, depth: usize, strip_marker: bool) -> TextShape {
        if !self.prefix_only {
            let key = (Rc::as_ptr(graph), strip_marker);
            if let Some((_, cached)) = self.buffers.get(&key) {
                return cached.clone();
            }
            let shape = self.buffer(graph, depth, strip_marker);
            if self.remaining > 0 && depth < MAX_MEMO_DEPTH {
                self.buffers.insert(key, (Rc::clone(graph), shape.clone()));
            }
            return shape;
        }
        self.buffer(graph, depth, strip_marker)
    }

    fn buffer(&mut self, graph: &TextBuffer, depth: usize, strip_marker: bool) -> TextShape {
        if !self.prefix_only && !self.charge(depth) {
            return TextShape::unknown();
        }
        let mut shape = self.literal("");
        for node in &graph.parts {
            if !self.charge(depth) {
                if self.prefix_only {
                    shape.prefix = shape.prefix.map(|prefix| prefix.concatenate(None));
                    return shape;
                }
                return TextShape::unknown();
            }
            let next = match node.content() {
                TextPart::Bytes(text) => self.literal(&if strip_marker && !self.prefix_only {
                    text.replace("<no value>", "")
                } else {
                    text.clone()
                }),
                TextPart::Frozen(value) => self.formatted(value, depth + 1),
                TextPart::Select { decision, yes, no } => {
                    if self.prefix_only {
                        return self.concatenate(shape, TextShape::unknown());
                    }
                    let yes = self.buffer_rc(yes, depth + 1, strip_marker);
                    let no = self.buffer_rc(no, depth + 1, strip_marker);
                    self.select(decision, yes, no)
                }
                TextPart::Repeat(repeat) => self.repeat_shape(repeat, depth + 1, strip_marker),
                TextPart::Unknown(_) => TextShape::unknown(),
            };
            shape = self.concatenate(shape, next);
            if self.prefix_only && shape.prefix.as_ref().is_none_or(|prefix| !prefix.complete) {
                break;
            }
        }
        shape
    }

    fn repeat_shape(
        &mut self,
        repeat: &Rc<super::RepeatedOutput>,
        depth: usize,
        strip_marker: bool,
    ) -> TextShape {
        if self.prefix_only {
            return TextShape::unknown();
        }
        let key = (Rc::as_ptr(repeat), strip_marker);
        if let Some((_, cached)) = self.repeats.get(&key) {
            return cached.clone();
        }
        let shape = self.repeat_shape_uncached(repeat, depth, strip_marker);
        if self.remaining > 0 && depth < MAX_MEMO_DEPTH {
            self.repeats.insert(key, (Rc::clone(repeat), shape.clone()));
        }
        shape
    }

    fn repeat_shape_uncached(
        &mut self,
        repeat: &super::RepeatedOutput,
        depth: usize,
        strip_marker: bool,
    ) -> TextShape {
        if repeat.bodies.is_empty() && repeat.breaks.is_empty() {
            return self.literal("");
        }
        let mut body_shapes = Vec::with_capacity(repeat.bodies.len());
        for body in &repeat.bodies {
            if !self.charge(depth) {
                return TextShape::unknown();
            }
            body_shapes.push(self.buffer(body, depth + 1, strip_marker));
        }
        let mut break_shapes = Vec::with_capacity(repeat.breaks.len());
        for br in &repeat.breaks {
            if !self.charge(depth) {
                return TextShape::unknown();
            }
            break_shapes.push(self.buffer(br, depth + 1, strip_marker));
        }
        let body_ends = self.any(body_shapes.iter().map(|s| s.ends.clone()));
        let any_starts = self.any(
            body_shapes
                .iter()
                .chain(break_shapes.iter())
                .map(|s| s.starts.clone()),
        );
        // Distinct iterations can read distinct wildcard members, so only form a disjunctive
        // `!(ends) || !(starts)` boundary check when neither side holds a wildcard; otherwise
        // require `!(ends) && !(starts)` (unless either side is identically false).
        let boundary = if body_ends == truth(false) || any_starts == truth(false) {
            truth(false)
        } else {
            let has_wildcard = |cond: &TruthCondition| {
                cond.when_false_with_memo(self.memo)
                    .value_paths()
                    .iter()
                    .any(|p| p.segments().any(helm_schema_core::Segment::is_each_member))
            };
            if has_wildcard(&body_ends) || has_wildcard(&any_starts) {
                self.any([body_ends.clone(), any_starts.clone()])
            } else {
                self.all([body_ends.clone(), any_starts.clone()])
            }
        };
        let mut openers: Vec<TruthCondition> = body_shapes
            .iter()
            .chain(break_shapes.iter())
            .map(|s| s.opener.clone())
            .collect();
        openers.push(boundary);
        let may_open = self.any(openers);
        let may_brace = self.any(
            body_shapes
                .iter()
                .chain(break_shapes.iter())
                .map(|s| s.brace.clone()),
        );
        let may_end = self.any(
            body_shapes
                .iter()
                .chain(break_shapes.iter())
                .map(|s| s.ends.clone()),
        );
        let all_empty = body_shapes
            .iter()
            .chain(break_shapes.iter())
            .all(|s| s.empty == truth(true));
        TextShape {
            opener: self.only_false(&may_open),
            brace: self.only_false(&may_brace),
            starts: self.only_false(&any_starts),
            ends: self.only_false(&may_end),
            empty: if all_empty {
                truth(true)
            } else {
                TruthCondition::Unknown
            },
            prefix: None,
        }
    }

    fn json_decode_unsafe(
        &mut self,
        frozen: &FrozenValue,
        depth: usize,
        strict_string: bool,
    ) -> TruthCondition {
        if !self.charge(depth) {
            return TruthCondition::Unknown;
        }
        let FrozenValue { value, heap } = frozen;
        if let Some(helm_schema_core::GuardValue::String(text)) = value.constant() {
            return truth(
                text.contains("{{") || text.contains("\\u007b") || text.contains("\\u007B"),
            );
        }
        if let ValueNode::Select { decision, yes, no } = value.node.as_ref() {
            let yes = self.json_decode_unsafe(
                &FrozenValue::at(Rc::clone(heap), yes.clone()),
                depth + 1,
                strict_string,
            );
            let no = self.json_decode_unsafe(
                &FrozenValue::at(Rc::clone(heap), no.clone()),
                depth + 1,
                strict_string,
            );
            return self.choose(decision, yes, no);
        }
        if let Some(derivation) = value.operation_preimage() {
            match &derivation.operation {
                ValueOperation::Copy => {
                    let mut copy_budget = 64_usize;
                    if copy_value_unchanged(value, &derivation.source.heap, heap, &mut copy_budget)
                    {
                        return self.json_decode_unsafe(
                            &derivation.source,
                            depth + 1,
                            strict_string,
                        );
                    }
                }
                ValueOperation::Trim => {
                    let inner = self.json_decode_unsafe(&derivation.source, depth + 1, true);
                    return self.only_false(&inner);
                }
                ValueOperation::Text(TextTransform::Upper) => {
                    // Uppercasing converts `\u007b` to invalid `\U007B` and can never create
                    // `\u007b`, `\u007B`, or `{{`; `Lower` is excluded because `\U007B` lowers to `\u007b`.
                    let inner = self.json_decode_unsafe(&derivation.source, depth + 1, true);
                    return self.only_false(&inner);
                }
                ValueOperation::Text(TextTransform::CodecRoundTrip) => {
                    return self.json_decode_unsafe(&derivation.source, depth + 1, true);
                }
                ValueOperation::Numeric(_)
                | ValueOperation::DecodedNumber
                | ValueOperation::Descriptor { kind_only: _ } => return truth(false),
                _ => {}
            }
        }
        let ValueNode::Leaf(Leaf { datum, origin: _ }) = value.node.as_ref() else {
            return TruthCondition::Unknown;
        };
        match datum {
            Datum::Text(text) => self.json_decode_unsafe_term(text.term(), depth, strict_string),
            Datum::Scalar {
                go_type,
                content: _,
            }
            | Datum::Unknown(super::UnknownValue {
                types: super::TypeCoverage::Scalar(go_type),
                aliases: _,
            }) if *go_type != super::ScalarType::String => truth(false),
            Datum::Scalar {
                go_type: _,
                content: _,
            }
            | Datum::Unknown(_)
            | Datum::Map { view: _, target: _ } => {
                self.json_decode_unsafe_identity(frozen, strict_string)
            }
            Datum::Sequence(_)
            | Datum::Strings(_)
            | Datum::Slot {
                backing: _,
                index: _,
            } => TruthCondition::Unknown,
        }
    }

    fn json_decode_unsafe_term(
        &mut self,
        term: &TextTerm,
        depth: usize,
        strict_string: bool,
    ) -> TruthCondition {
        match term {
            TextTerm::Resolved {
                term: _,
                literal: helm_schema_core::GuardValue::String(s),
            } => truth(s.contains("{{") || s.contains("\\u007b") || s.contains("\\u007B")),
            TextTerm::Encoded {
                value: _,
                alphabet: _,
            } => truth(false),
            TextTerm::Indent {
                value,
                width: _,
                newline: _,
            } => self.json_decode_unsafe(value, depth + 1, true),
            TextTerm::Json {
                value,
                pretty: _,
                escape_html: _,
                literal: _,
            } => self.json(value, depth + 1, &mut BTreeSet::new()),
            TextTerm::Tpl { source, result } => {
                let result_unsafe = self.json_decode_unsafe(result, depth + 1, strict_string);
                let source_unsafe = self.json_decode_unsafe(source, depth + 1, true);
                let source_marker =
                    self.scalar_check(ScalarTextCheck::Marker, source, depth + 1, true);
                let source_clean = self
                    .any([source_unsafe, source_marker])
                    .when_false_with_memo(self.memo);
                add_false_subset(result_unsafe, source_clean, self.memo)
            }
            TextTerm::Capture {
                graph,
                strip_marker: false,
            } => {
                let opener = self.buffer(graph, depth + 1, false).opener;
                let escape = self.yaml_escape_buffer(graph, depth + 1);
                self.only_false(&self.any([opener, escape]))
            }
            _ => TruthCondition::Unknown,
        }
    }

    fn json_decode_unsafe_identity(
        &mut self,
        frozen: &FrozenValue,
        strict_string: bool,
    ) -> TruthCondition {
        let Some(path) = frozen.value.identity() else {
            return TruthCondition::Unknown;
        };
        if frozen.value.operation_preimage().is_some() {
            return TruthCondition::Unknown;
        }
        if strict_string || frozen.go_type() == super::kinds::GoType::String {
            if !path
                .segments()
                .any(helm_schema_core::Segment::is_each_member)
                || self.original_input(frozen)
                || self.original_path_or_member_unchanged(path, &frozen.heap)
            {
                TruthCondition::Exact(Predicate::from(Guard::MatchesPattern {
                    path: path.clone(),
                    pattern: JSON_DECODE_UNSAFE_PATTERN.to_owned(),
                    templated: false,
                }))
            } else {
                TruthCondition::Unknown
            }
        } else if self.original_input(frozen)
            || self.original_path_or_member_unchanged(path, &frozen.heap)
        {
            let clean = Predicate::Or(vec![
                Predicate::from(Guard::Absent { path: path.clone() }),
                Predicate::from(Guard::MatchesValue {
                    path: path.clone(),
                    pattern: ValuePattern::YamlFlowStable.into(),
                }),
                Predicate::all(vec![
                    Predicate::from(Guard::TypeIs {
                        path: path.clone(),
                        schema_type: "string".to_owned(),
                    }),
                    Predicate::from(Guard::MatchesPattern {
                        path: path.clone(),
                        pattern: JSON_DECODE_UNSAFE_PATTERN.to_owned(),
                        templated: false,
                    })
                    .negated(),
                ]),
            ]);
            TruthCondition::from_subsets_with_memo(Predicate::False, clean, false, self.memo)
        } else {
            TruthCondition::Unknown
        }
    }

    fn payload_contained(
        &mut self,
        mode: PayloadContainment,
        frozen: &FrozenValue,
        depth: usize,
    ) -> TruthCondition {
        if depth >= 16 || !self.charge(depth) {
            return TruthCondition::Unknown;
        }
        if let PayloadContainment::Decoded(decoder) = mode
            && let Some(helm_schema_core::GuardValue::String(text)) = frozen.value.constant()
        {
            return decoded_literal_contained(decoder, text);
        }
        match frozen.value.node.as_ref() {
            ValueNode::Select {
                decision: _,
                yes: _,
                no: _,
            } if matches!(mode, PayloadContainment::Serialized { .. })
                && let Some(text) = super::text::shared_capture_serialization(&frozen.value) =>
            {
                self.payload_contained_term(mode, text.term(), depth + 1)
            }
            ValueNode::Select { decision, yes, no } => {
                let mut eval_branch = |branch: &Value| {
                    let branch_frozen = FrozenValue::at(Rc::clone(&frozen.heap), branch.clone());
                    match mode {
                        PayloadContainment::Decoded(decoder) => self.decoded_text(
                            ContentsMode::Contained,
                            decoder,
                            &branch_frozen,
                            depth + 1,
                        ),
                        PayloadContainment::Serialized { .. } => {
                            self.payload_contained(mode, &branch_frozen, depth + 1)
                        }
                    }
                };
                let yes = eval_branch(yes);
                let no = eval_branch(no);
                self.choose(decision, yes, no)
            }
            ValueNode::Leaf(Leaf {
                datum: Datum::Text(text),
                origin: _,
            }) => self.payload_contained_term(mode, text.term(), depth + 1),
            ValueNode::Leaf(_) => match mode {
                PayloadContainment::Serialized { allow_raw: true } => {
                    self.scalar_check(ScalarTextCheck::Contained, frozen, depth + 1, true)
                }
                _ => TruthCondition::Unknown,
            },
        }
    }

    fn payload_contained_term(
        &mut self,
        mode: PayloadContainment,
        term: &TextTerm,
        depth: usize,
    ) -> TruthCondition {
        if depth >= 16 || !self.charge(depth) {
            return TruthCondition::Unknown;
        }
        match term {
            TextTerm::Resolved { term, literal: _ } => {
                self.payload_contained_term(mode, term, depth + 1)
            }
            TextTerm::Indent {
                value,
                width: _,
                newline: _,
            } => self.payload_contained(mode, value, depth + 1),
            TextTerm::Capture {
                graph,
                strip_marker,
            } => self.payload_contained_buffer(mode, graph, *strip_marker, depth + 1),
            TextTerm::Yaml {
                value,
                pretty: false,
            }
            | TextTerm::Json {
                value,
                pretty: _,
                escape_html: _,
                literal: _,
            } => {
                let contained = self.contents_with_mode(
                    value,
                    ContentsMode::Contained,
                    depth + 1,
                    &mut BTreeSet::new(),
                );
                self.only_false(&contained)
            }
            TextTerm::Tpl { source, result } => {
                let from_result = self.payload_contained(mode, result, depth + 1);
                let source_opener = self.string(source, depth + 1).opener;
                let source_clean = match mode {
                    PayloadContainment::Serialized { .. } => {
                        let source_payload = self.payload_contained(
                            PayloadContainment::Serialized { allow_raw: true },
                            source,
                            depth + 1,
                        );
                        self.any([source_opener, source_payload])
                            .when_false_with_memo(self.memo)
                    }
                    PayloadContainment::Decoded(_) => {
                        let source_marker =
                            self.scalar_check(ScalarTextCheck::Marker, source, depth + 1, true);
                        let source_decoded = self.payload_contained(mode, source, depth + 1);
                        self.any([source_opener, source_marker, source_decoded])
                            .when_false_with_memo(self.memo)
                    }
                };
                add_false_subset(from_result, source_clean, self.memo)
            }
            TextTerm::Yaml {
                value: _,
                pretty: true,
            }
            | TextTerm::Encoded {
                value: _,
                alphabet: _,
            }
            | TextTerm::Quote { value: _ } => TruthCondition::Unknown,
        }
    }

    fn payload_contained_buffer(
        &mut self,
        mode: PayloadContainment,
        graph: &TextBuffer,
        strip_marker: bool,
        depth: usize,
    ) -> TruthCondition {
        if depth >= 16 || !self.charge(depth) {
            return TruthCondition::Unknown;
        }
        if let PayloadContainment::Decoded(decoder) = mode
            && let Some(text) = graph.exact_text()
        {
            let rendered = if strip_marker {
                text.replace(HELM_MARKER_PATTERN, "")
            } else {
                text
            };
            return decoded_literal_contained(decoder, &rendered);
        }
        let allow_json_ws = matches!(
            mode,
            PayloadContainment::Decoded(
                super::relationship::Decoder::JsonMap
                    | super::relationship::Decoder::JsonSequence
                    | super::relationship::Decoder::JsonValue
            )
        );
        let mut single: Option<&TextPart> = None;
        for part in &graph.parts {
            match part.content() {
                TextPart::Bytes(bytes)
                    if bytes.bytes().all(|byte| {
                        matches!(byte, b' ' | b'\n')
                            || (allow_json_ws && matches!(byte, b'\t' | b'\r'))
                    }) => {}
                content @ (TextPart::Frozen(_) | TextPart::Select { .. }) if single.is_none() => {
                    single = Some(content);
                }
                _ => return TruthCondition::Unknown,
            }
        }
        match single {
            None if matches!(mode, PayloadContainment::Decoded(_)) => truth(false),
            Some(TextPart::Frozen(inner)) => {
                let cond = self.payload_contained(mode, inner, depth + 1);
                if strip_marker && matches!(mode, PayloadContainment::Decoded(_)) {
                    let marker = self.scalar_check(ScalarTextCheck::Marker, inner, depth + 1, true);
                    self.only_false(&self.any([marker, cond]))
                } else {
                    cond
                }
            }
            Some(TextPart::Select { decision, yes, no }) => {
                let yes = self.payload_contained_buffer(mode, yes, strip_marker, depth + 1);
                let no = self.payload_contained_buffer(mode, no, strip_marker, depth + 1);
                self.choose(decision, yes, no)
            }
            _ => TruthCondition::Unknown,
        }
    }

    fn scalar_check(
        &mut self,
        check: ScalarTextCheck,
        frozen: &FrozenValue,
        depth: usize,
        strict_string: bool,
    ) -> TruthCondition {
        let key = (
            Rc::as_ptr(&frozen.value.node),
            Rc::as_ptr(&frozen.heap),
            check,
            strict_string,
        );
        if let Some((_, _, cached)) = self.scalar_checks.get(&key) {
            return cached.clone();
        }
        let cond = self.scalar_check_uncached(check, frozen, depth, strict_string);
        if self.remaining > 0 && depth < MAX_MEMO_DEPTH {
            self.scalar_checks.insert(
                key,
                (
                    Rc::clone(&frozen.value.node),
                    Rc::clone(&frozen.heap),
                    cond.clone(),
                ),
            );
        }
        cond
    }

    fn scalar_check_constant(
        check: ScalarTextCheck,
        constant: &helm_schema_core::GuardValue,
        allow_null: bool,
    ) -> TruthCondition {
        match constant {
            helm_schema_core::GuardValue::String(text) => truth(check.literal_has_hazard(text)),
            helm_schema_core::GuardValue::Null => truth(!allow_null),
            helm_schema_core::GuardValue::Bool(_) | helm_schema_core::GuardValue::Int(_) => {
                truth(false)
            }
            helm_schema_core::GuardValue::Float(text) => {
                if check != ScalarTextCheck::Contained
                    || text.parse::<f64>().is_ok_and(f64::is_finite)
                {
                    truth(false)
                } else {
                    TruthCondition::Unknown
                }
            }
        }
    }

    /// A number or the name of a type: a word that Go prints without looking at any text.
    fn scalar_check_printed_word(
        check: ScalarTextCheck,
        operation: &ValueOperation,
    ) -> Option<TruthCondition> {
        use super::ScalarType::{Complex128, Float64};
        match (operation, check) {
            // The type of nil is `<nil>`.
            (
                ValueOperation::Descriptor { kind_only: false },
                ScalarTextCheck::DecodedScalar { allow_bang: _ },
            ) => Some(TruthCondition::Unknown),
            (ValueOperation::Numeric(Float64 | Complex128), ScalarTextCheck::Contained)
            | (
                ValueOperation::Numeric(Complex128),
                ScalarTextCheck::DecodedScalar { allow_bang: _ },
            ) => None,
            (
                ValueOperation::Numeric(_)
                | ValueOperation::DecodedNumber
                | ValueOperation::Descriptor { kind_only: _ },
                _,
            ) => Some(truth(false)),
            _ => None,
        }
    }

    fn scalar_check_derivation(
        &mut self,
        check: ScalarTextCheck,
        frozen: &FrozenValue,
        derivation: &super::relationship::Derivation,
        depth: usize,
        strict_string: Option<bool>,
    ) -> Option<TruthCondition> {
        let FrozenValue { value, heap } = frozen;
        match &derivation.operation {
            ValueOperation::Copy => {
                let mut copy_budget = 64_usize;
                if copy_value_unchanged(value, &derivation.source.heap, heap, &mut copy_budget) {
                    return Some(match strict_string {
                        Some(strict) => {
                            self.scalar_check(check, &derivation.source, depth + 1, strict)
                        }
                        None => self.scalar_check_formatted(check, &derivation.source, depth + 1),
                    });
                }
                None
            }
            ValueOperation::Format(TextFormat::Value | TextFormat::String) => {
                if matches!(check, ScalarTextCheck::DecodedScalar { .. }) {
                    // `fmt.Sprint(nil)` yields `"<nil>"`, which still contains `'<'`.
                    Some(self.scalar_check(check, &derivation.source, depth + 1, false))
                } else {
                    Some(self.scalar_check_formatted(check, &derivation.source, depth + 1))
                }
            }
            ValueOperation::Member(key)
                if key.is_empty()
                    && strict_string.is_none()
                    && check == ScalarTextCheck::Marker =>
            {
                if self.original_input(&derivation.source)
                    && let Some(path) = derivation.source.value.identity()
                {
                    let missing = Predicate::from(Guard::NotHasKey {
                        path: path.clone(),
                        key: String::new(),
                    });
                    return Some(TruthCondition::from_subsets_with_memo(
                        Predicate::False,
                        missing,
                        false,
                        self.memo,
                    ));
                }
                Some(TruthCondition::Unknown)
            }
            operation @ (ValueOperation::Numeric(_)
            | ValueOperation::DecodedNumber
            | ValueOperation::Descriptor { kind_only: _ }) => {
                Self::scalar_check_printed_word(check, operation)
            }
            ValueOperation::DecodedMember(decoder) if check == ScalarTextCheck::Contained => {
                if matches!(
                    value.node.as_ref(),
                    ValueNode::Leaf(Leaf {
                        datum: Datum::Scalar {
                            go_type: super::ScalarType::Float64,
                            content: _,
                        },
                        origin: _,
                    })
                ) {
                    return Some(truth(false));
                }
                Some(self.decoded_scalar_contained(*decoder, &derivation.source, depth + 1))
            }
            ValueOperation::Member(_)
                if check == ScalarTextCheck::Contained && strict_string == Some(true) =>
            {
                self.member_container_contents(
                    &derivation.source,
                    heap,
                    ContentsMode::Contained,
                    depth,
                    &mut BTreeSet::new(),
                )
            }
            ValueOperation::Trim | ValueOperation::Text(_) => self.scalar_check_text_transform(
                check,
                &derivation.operation,
                &derivation.source,
                depth,
                strict_string,
            ),
            _ => None,
        }
    }

    fn scalar_check_text_transform(
        &mut self,
        check: ScalarTextCheck,
        operation: &ValueOperation,
        source: &FrozenValue,
        depth: usize,
        strict_string: Option<bool>,
    ) -> Option<TruthCondition> {
        match operation {
            ValueOperation::Text(TextTransform::Upper) => {
                if check == ScalarTextCheck::Marker {
                    Some(truth(false))
                } else {
                    let inner = self.scalar_check(check, source, depth + 1, true);
                    Some(self.only_false(&inner))
                }
            }
            ValueOperation::Text(TextTransform::CodecRoundTrip) => {
                if check == ScalarTextCheck::Marker {
                    Some(match strict_string {
                        Some(strict) => self.scalar_check(check, source, depth + 1, strict),
                        None => self.scalar_check_formatted(check, source, depth + 1),
                    })
                } else {
                    let inner = self.scalar_check(check, source, depth + 1, true);
                    Some(self.only_false(&inner))
                }
            }
            ValueOperation::Trim | ValueOperation::Text(TextTransform::TrimSuffix(_)) => {
                let inner = self.scalar_check(check, source, depth + 1, true);
                Some(self.only_false(&inner))
            }
            ValueOperation::Text(TextTransform::Truncate(len))
                if check != ScalarTextCheck::Contained || *len >= 0 =>
            {
                let inner = self.scalar_check(check, source, depth + 1, true);
                Some(self.only_false(&inner))
            }
            ValueOperation::Text(
                TextTransform::TrimPrefix(_)
                | TextTransform::TrimAll(_)
                | TextTransform::PathBase
                | TextTransform::PathDir
                | TextTransform::Cut(_),
            ) if check != ScalarTextCheck::Contained => {
                let inner = self.scalar_check(check, source, depth + 1, true);
                Some(self.only_false(&inner))
            }
            ValueOperation::Text(
                TextTransform::Replace { from: _, to }
                | TextTransform::RegexReplace {
                    pattern: _,
                    replacement: to,
                },
            ) if matches!(check, ScalarTextCheck::DecodedScalar { .. })
                && is_safe_decoded_replacement(to) =>
            {
                let inner = self.scalar_check(check, source, depth + 1, true);
                Some(self.only_false(&inner))
            }
            _ => None,
        }
    }

    fn scalar_check_uncached(
        &mut self,
        check: ScalarTextCheck,
        frozen: &FrozenValue,
        depth: usize,
        strict_string: bool,
    ) -> TruthCondition {
        if !self.charge(depth) {
            return TruthCondition::Unknown;
        }
        let FrozenValue { value, heap } = frozen;
        if let Some(constant) = value.constant() {
            return Self::scalar_check_constant(
                check,
                constant,
                check.allow_null_unformatted(strict_string),
            );
        }
        if let ValueNode::Select { decision, yes, no } = value.node.as_ref() {
            let yes = self.scalar_check(
                check,
                &FrozenValue::at(Rc::clone(heap), yes.clone()),
                depth + 1,
                strict_string,
            );
            let no = self.scalar_check(
                check,
                &FrozenValue::at(Rc::clone(heap), no.clone()),
                depth + 1,
                strict_string,
            );
            return self.choose(decision, yes, no);
        }
        if check == ScalarTextCheck::Contained
            && strict_string
            && let Some(contents) = self.selected_member_contents(
                frozen,
                ContentsMode::Contained,
                depth,
                &mut BTreeSet::new(),
            )
        {
            return contents;
        }
        if let Some(derivation) = value.operation_preimage()
            && let Some(cond) =
                self.scalar_check_derivation(check, frozen, derivation, depth, Some(strict_string))
        {
            return cond;
        }
        let ValueNode::Leaf(Leaf { datum, origin: _ }) = value.node.as_ref() else {
            return TruthCondition::Unknown;
        };
        self.scalar_check_datum(check, datum, frozen, depth, strict_string)
    }

    fn scalar_check_datum(
        &mut self,
        check: ScalarTextCheck,
        datum: &Datum,
        frozen: &FrozenValue,
        depth: usize,
        strict_string: bool,
    ) -> TruthCondition {
        match datum {
            Datum::Text(text) => self.scalar_check_term(check, text.term(), depth, strict_string),
            Datum::Scalar {
                go_type: super::ScalarType::String,
                content:
                    Some(ScalarContent::StringDomain {
                        pattern,
                        min_bytes: _,
                        max_bytes: _,
                    }),
            } if check.domain_excludes(pattern) => truth(false),
            Datum::Scalar {
                go_type: super::ScalarType::String,
                content: Some(ScalarContent::RangeKey(path)),
            } if check == ScalarTextCheck::Contained => {
                if self.original_path_or_member_unchanged(path, &frozen.heap) {
                    let any_bad = Predicate::from(Guard::CollectionPattern {
                        path: path.clone(),
                        domain: helm_schema_core::CollectionDomain::ObjectKeys,
                        quantifier: helm_schema_core::CollectionQuantifier::Any,
                        pattern: UNCONTAINED_STRING_PATTERN.to_owned(),
                    });
                    self.only_false(&TruthCondition::Exact(any_bad))
                } else {
                    TruthCondition::Unknown
                }
            }
            Datum::Scalar {
                go_type: super::ScalarType::Nil | super::ScalarType::Invalid,
                content: _,
            }
            | Datum::Unknown(super::UnknownValue {
                types:
                    super::TypeCoverage::Scalar(super::ScalarType::Nil | super::ScalarType::Invalid),
                aliases: _,
            }) => truth(!check.allow_null_unformatted(strict_string)),
            Datum::Scalar {
                go_type:
                    super::ScalarType::Bool
                    | super::ScalarType::Int
                    | super::ScalarType::Int64
                    | super::ScalarType::Uint8
                    | super::ScalarType::Uint64,
                content: _,
            }
            | Datum::Unknown(super::UnknownValue {
                types:
                    super::TypeCoverage::Scalar(
                        super::ScalarType::Bool
                        | super::ScalarType::Int
                        | super::ScalarType::Int64
                        | super::ScalarType::Uint8
                        | super::ScalarType::Uint64,
                    ),
                aliases: _,
            }) => truth(false),
            Datum::Scalar {
                go_type: super::ScalarType::Float64,
                content: _,
            }
            | Datum::Unknown(super::UnknownValue {
                types: super::TypeCoverage::Scalar(super::ScalarType::Float64),
                aliases: _,
            }) if check != ScalarTextCheck::Contained => truth(false),
            Datum::Scalar {
                go_type: _,
                content: _,
            }
            | Datum::Unknown(_) => self.scalar_check_identity(check, frozen, strict_string),
            Datum::Map { view: _, target: _ } if check == ScalarTextCheck::Marker => {
                self.scalar_check_identity(check, frozen, strict_string)
            }
            Datum::Map { view: _, target: _ }
            | Datum::Sequence(_)
            | Datum::Strings(_)
            | Datum::Slot {
                backing: _,
                index: _,
            } => TruthCondition::Unknown,
        }
    }

    /// Checks whether formatting `frozen` via Go `fmt.Sprint` / `fmt.Sprintf` / `toString` /
    /// `quote` satisfies `check`. Unlike raw template emission (`{{ . }}`), `fmt` formats `nil` as
    /// `<nil>` (never `<no value>`), while slices/maps can join elements with spaces, so only
    /// scalars and clean strings are guaranteed safe.
    fn scalar_check_formatted(
        &mut self,
        check: ScalarTextCheck,
        frozen: &FrozenValue,
        depth: usize,
    ) -> TruthCondition {
        if !self.charge(depth) {
            return TruthCondition::Unknown;
        }
        let FrozenValue { value, heap } = frozen;
        if let Some(constant) = value.constant() {
            return Self::scalar_check_constant(check, constant, true);
        }
        if let ValueNode::Select { decision, yes, no } = value.node.as_ref() {
            let yes = self.scalar_check_formatted(
                check,
                &FrozenValue::at(Rc::clone(heap), yes.clone()),
                depth + 1,
            );
            let no = self.scalar_check_formatted(
                check,
                &FrozenValue::at(Rc::clone(heap), no.clone()),
                depth + 1,
            );
            return self.choose(decision, yes, no);
        }
        if let Some(derivation) = value.operation_preimage()
            && let Some(cond) = self.scalar_check_derivation(check, frozen, derivation, depth, None)
        {
            return cond;
        }
        match frozen.go_type() {
            super::kinds::GoType::Nil
            | super::kinds::GoType::Bool
            | super::kinds::GoType::Int
            | super::kinds::GoType::Int64
            | super::kinds::GoType::Uint64 => truth(false),
            super::kinds::GoType::Float64 if check != ScalarTextCheck::Contained => truth(false),
            super::kinds::GoType::String => self.scalar_check(check, frozen, depth + 1, true),
            super::kinds::GoType::Map | super::kinds::GoType::Slice => TruthCondition::Unknown,
            super::kinds::GoType::Float64 | super::kinds::GoType::Unknown => {
                self.scalar_check_formatted_unknown(check, frozen, depth)
            }
        }
    }

    fn scalar_check_formatted_unknown(
        &mut self,
        check: ScalarTextCheck,
        frozen: &FrozenValue,
        depth: usize,
    ) -> TruthCondition {
        let FrozenValue { value, heap } = frozen;
        if let ValueNode::Leaf(Leaf {
            datum: Datum::Text(text),
            origin: _,
        }) = value.node.as_ref()
        {
            return self.scalar_check_term(check, text.term(), depth, true);
        }
        let Some(path) = value.identity() else {
            return TruthCondition::Unknown;
        };
        if value.operation_preimage().is_some() {
            return TruthCondition::Unknown;
        }
        let concrete_float = check == ScalarTextCheck::Contained
            && frozen.go_type() == super::kinds::GoType::Float64
            && is_unmodified_scalar_input_leaf(frozen, path);
        if concrete_float
            || self.original_input(frozen)
            || self.original_path_or_member_unchanged(path, heap)
        {
            let clean = scalar_input_clean_predicate(path, check, true);
            TruthCondition::from_subsets_with_memo(Predicate::False, clean, false, self.memo)
        } else {
            TruthCondition::Unknown
        }
    }

    fn scalar_check_term(
        &mut self,
        check: ScalarTextCheck,
        term: &TextTerm,
        depth: usize,
        strict_string: bool,
    ) -> TruthCondition {
        if !self.charge(depth) {
            return TruthCondition::Unknown;
        }
        match term {
            TextTerm::Resolved { term, literal } => match check {
                ScalarTextCheck::DecodedScalar { .. } => {
                    self.scalar_check_term(check, term, depth + 1, strict_string)
                }
                ScalarTextCheck::Marker | ScalarTextCheck::Contained => match literal {
                    helm_schema_core::GuardValue::String(text) => {
                        truth(check.literal_has_hazard(text))
                    }
                    _ => TruthCondition::Unknown,
                },
            },
            TextTerm::Encoded {
                value: _,
                alphabet: _,
            } => truth(false),
            TextTerm::Json {
                value: _,
                pretty: _,
                escape_html: true,
                literal: _,
            } if check == ScalarTextCheck::Marker => truth(false),
            TextTerm::Yaml { value, pretty }
                if matches!(check, ScalarTextCheck::Marker)
                    || (check == ScalarTextCheck::Contained && !*pretty) =>
            {
                self.scalar_check_serialized_contents(check, value, depth)
            }
            TextTerm::Json {
                value,
                pretty: _,
                escape_html,
                literal: _,
            } if (check == ScalarTextCheck::Marker && !*escape_html)
                || check == ScalarTextCheck::Contained =>
            {
                self.scalar_check_serialized_contents(check, value, depth)
            }
            TextTerm::Quote { value }
                if !matches!(check, ScalarTextCheck::DecodedScalar { .. }) =>
            {
                self.scalar_check_formatted(check, value, depth + 1)
            }
            TextTerm::Indent {
                value,
                width,
                newline,
            } => match check {
                ScalarTextCheck::Marker => {
                    let inner = self.scalar_check(check, value, depth + 1, true);
                    self.only_false(&inner)
                }
                ScalarTextCheck::Contained if *width == 0 && !*newline => {
                    let inner = self.scalar_check(check, value, depth + 1, true);
                    self.only_false(&inner)
                }
                ScalarTextCheck::DecodedScalar { .. } if !*newline => {
                    self.scalar_check(check, value, depth + 1, true)
                }
                ScalarTextCheck::Contained | ScalarTextCheck::DecodedScalar { .. } => {
                    TruthCondition::Unknown
                }
            },
            TextTerm::Tpl { source, result } => {
                let result_cond = self.scalar_check(check, result, depth + 1, strict_string);
                let source_opener = self.string(source, depth + 1).opener;
                let source_cond = self.scalar_check(check, source, depth + 1, true);
                let source_clean = self
                    .any([source_opener, source_cond])
                    .when_false_with_memo(self.memo);
                add_false_subset(result_cond, source_clean, self.memo)
            }
            TextTerm::Capture {
                graph,
                strip_marker,
            } => self.scalar_check_capture(check, graph, *strip_marker, depth),
            TextTerm::Yaml {
                value: _,
                pretty: _,
            }
            | TextTerm::Json {
                value: _,
                pretty: _,
                escape_html: _,
                literal: _,
            }
            | TextTerm::Quote { value: _ } => TruthCondition::Unknown,
        }
    }

    fn scalar_check_serialized_contents(
        &mut self,
        check: ScalarTextCheck,
        value: &FrozenValue,
        depth: usize,
    ) -> TruthCondition {
        let mode = if check == ScalarTextCheck::Marker {
            ContentsMode::Marker
        } else {
            ContentsMode::Contained
        };
        let has = self.contents_with_mode(value, mode, depth + 1, &mut BTreeSet::new());
        self.only_false(&has)
    }

    fn scalar_check_capture_rc(
        &mut self,
        check: ScalarTextCheck,
        graph: &Rc<TextBuffer>,
        depth: usize,
    ) -> TruthCondition {
        let key = (Rc::as_ptr(graph), check);
        if let Some((_, cached)) = self.scalar_buffers.get(&key) {
            return cached.clone();
        }
        let cond = self.scalar_check_capture(check, graph, false, depth);
        if self.remaining > 0 && depth < MAX_MEMO_DEPTH {
            self.scalar_buffers
                .insert(key, (Rc::clone(graph), cond.clone()));
        }
        cond
    }

    fn scalar_check_capture(
        &mut self,
        check: ScalarTextCheck,
        graph: &TextBuffer,
        strip_marker: bool,
        depth: usize,
    ) -> TruthCondition {
        if !self.charge(depth) {
            return TruthCondition::Unknown;
        }
        if let ScalarTextCheck::DecodedScalar { allow_bang } = check {
            return self.scalar_check_decoded_capture(check, graph, allow_bang, depth);
        }
        if let Some(text) = graph.exact_text() {
            let rendered = if strip_marker {
                text.replace(HELM_MARKER_PATTERN, "")
            } else {
                text
            };
            return truth(check.literal_has_hazard(&rendered));
        }
        let mut conds = Vec::new();
        let mut non_empty_parts = 0_usize;
        let mut first_safe_start = false;
        let mut saw_dynamic = false;
        let mut prev_was_dynamic = false;
        let mut bytes_since_dynamic_has_non_marker_byte = false;
        let mut bytes_ends_with_prefix = false;
        for node in &graph.parts {
            match node.content() {
                TextPart::Bytes(text) if text.is_empty() => {}
                TextPart::Bytes(text) => {
                    if non_empty_parts == 0 {
                        first_safe_start = !text.starts_with(' ') && !text.starts_with('\n');
                    }
                    non_empty_parts += 1;
                    if check == ScalarTextCheck::Contained
                        && text.chars().any(ValuePattern::is_contained_forbidden_char)
                    {
                        return truth(true);
                    }
                    if text.contains(HELM_MARKER_PATTERN) {
                        return if strip_marker {
                            TruthCondition::Unknown
                        } else {
                            truth(true)
                        };
                    }
                    if bytes_ends_with_prefix
                        || (saw_dynamic
                            && !bytes_since_dynamic_has_non_marker_byte
                            && starts_with_marker_suffix(text))
                    {
                        return TruthCondition::Unknown;
                    }
                    bytes_since_dynamic_has_non_marker_byte |= text
                        .bytes()
                        .any(|byte| !HELM_MARKER_PATTERN.as_bytes().contains(&byte));
                    bytes_ends_with_prefix = ends_with_marker_prefix(text);
                    prev_was_dynamic = false;
                }
                TextPart::Frozen(inner) => {
                    if non_empty_parts == 0 {
                        first_safe_start = value_cannot_start_space_or_lf(inner);
                    }
                    non_empty_parts += 1;
                    if prev_was_dynamic
                        || bytes_ends_with_prefix
                        || (saw_dynamic && !bytes_since_dynamic_has_non_marker_byte)
                    {
                        return TruthCondition::Unknown;
                    }
                    conds.push(self.scalar_check(check, inner, depth + 1, false));
                    saw_dynamic = true;
                    prev_was_dynamic = true;
                    bytes_since_dynamic_has_non_marker_byte = false;
                    bytes_ends_with_prefix = false;
                }
                TextPart::Select { decision, yes, no } => {
                    non_empty_parts += 1;
                    if prev_was_dynamic
                        || bytes_ends_with_prefix
                        || (saw_dynamic && !bytes_since_dynamic_has_non_marker_byte)
                    {
                        return TruthCondition::Unknown;
                    }
                    let yes_cond = self.scalar_check_capture_rc(check, yes, depth + 1);
                    let no_cond = self.scalar_check_capture_rc(check, no, depth + 1);
                    conds.push(self.choose(decision, yes_cond, no_cond));
                    saw_dynamic = true;
                    prev_was_dynamic = true;
                    bytes_since_dynamic_has_non_marker_byte = false;
                    bytes_ends_with_prefix = false;
                }
                TextPart::Repeat(_) | TextPart::Unknown(_) => return TruthCondition::Unknown,
            }
        }
        if check == ScalarTextCheck::Contained && non_empty_parts > 1 && !first_safe_start {
            return TruthCondition::Unknown;
        }
        if conds.is_empty() {
            truth(false)
        } else {
            let any = self.any(conds);
            self.only_false(&any)
        }
    }

    fn scalar_check_decoded_capture(
        &mut self,
        check: ScalarTextCheck,
        graph: &TextBuffer,
        allow_bang: bool,
        depth: usize,
    ) -> TruthCondition {
        let mut parts = Vec::with_capacity(graph.parts.len());
        for node in &graph.parts {
            if !self.charge(depth) {
                return TruthCondition::Unknown;
            }
            let part = match node.content() {
                TextPart::Bytes(text) => truth(
                    text.chars()
                        .any(|ch| is_decoded_scalar_hazard_char(ch, allow_bang)),
                ),
                TextPart::Frozen(value) => self.scalar_check(check, value, depth + 1, false),
                TextPart::Select { decision, yes, no } => {
                    let yes = self.scalar_check_capture_rc(check, yes, depth + 1);
                    let no = self.scalar_check_capture_rc(check, no, depth + 1);
                    self.choose(decision, yes, no)
                }
                TextPart::Repeat(repeat) => {
                    let mut arms = Vec::with_capacity(repeat.bodies.len() + repeat.breaks.len());
                    for buf in repeat.bodies.iter().chain(repeat.breaks.iter()) {
                        arms.push(self.scalar_check_capture(check, buf, false, depth + 1));
                    }
                    let combined = self.any(arms);
                    self.only_false(&combined)
                }
                TextPart::Unknown(_) => TruthCondition::Unknown,
            };
            if part == truth(true) {
                return truth(true);
            }
            parts.push(part);
        }
        self.any(parts)
    }

    fn scalar_check_identity(
        &mut self,
        check: ScalarTextCheck,
        frozen: &FrozenValue,
        strict_string: bool,
    ) -> TruthCondition {
        let Some(path) = frozen.value.identity() else {
            return TruthCondition::Unknown;
        };
        if frozen.value.operation_preimage().is_some() {
            return TruthCondition::Unknown;
        }
        let unchanged = self.original_input(frozen)
            || self.original_path_or_member_unchanged(path, &frozen.heap);
        let refined_scalar_leaf = is_unmodified_scalar_input_leaf(frozen, path);
        if matches!(check, ScalarTextCheck::DecodedScalar { .. }) && !unchanged {
            return TruthCondition::Unknown;
        }
        let is_string = strict_string || frozen.go_type() == super::kinds::GoType::String;
        if is_string && !matches!(check, ScalarTextCheck::DecodedScalar { .. }) {
            let allowed = if check == ScalarTextCheck::Marker {
                unchanged
                    || !path
                        .segments()
                        .any(helm_schema_core::Segment::is_each_member)
            } else {
                unchanged || refined_scalar_leaf
            };
            if !allowed {
                return TruthCondition::Unknown;
            }
            if check == ScalarTextCheck::Marker {
                return TruthCondition::Exact(Predicate::from(Guard::MatchesPattern {
                    path: path.clone(),
                    pattern: HELM_MARKER_PATTERN.to_owned(),
                    templated: false,
                }));
            }
            let clean = if strict_string && frozen.go_type() != super::kinds::GoType::String {
                scalar_input_clean_predicate(path, check, true)
            } else if strict_string {
                Predicate::Or(vec![
                    Predicate::from(Guard::Absent { path: path.clone() }),
                    scalar_string_clean_guard(check, path),
                ])
            } else {
                scalar_string_clean_guard(check, path)
            };
            return TruthCondition::from_subsets_with_memo(
                Predicate::False,
                clean,
                false,
                self.memo,
            );
        }
        if matches!(check, ScalarTextCheck::DecodedScalar { .. })
            && frozen.go_type() == super::kinds::GoType::String
        {
            return TruthCondition::from_subsets_with_memo(
                Predicate::False,
                scalar_string_clean_guard(check, path),
                false,
                self.memo,
            );
        }
        if unchanged {
            // Go `text/template` prints absent and `null` values as `<no value>`, and prints
            // slices/maps with space separators. Only booleans, numbers, and clean strings are
            // guaranteed safe.
            let clean = scalar_input_clean_predicate(path, check, false);
            TruthCondition::from_subsets_with_memo(Predicate::False, clean, false, self.memo)
        } else {
            TruthCondition::Unknown
        }
    }

    fn yaml_escape(&mut self, frozen: &FrozenValue, depth: usize) -> TruthCondition {
        let key = (Rc::as_ptr(&frozen.value.node), Rc::as_ptr(&frozen.heap));
        if let Some((_, _, cached)) = self.yaml_escapes.get(&key) {
            return cached.clone();
        }
        if !self.charge(depth) {
            return TruthCondition::Unknown;
        }
        let cond = self.yaml_escape_node(frozen, depth);
        if self.remaining > 0 && depth < MAX_MEMO_DEPTH {
            self.yaml_escapes.insert(
                key,
                (
                    Rc::clone(&frozen.value.node),
                    Rc::clone(&frozen.heap),
                    cond.clone(),
                ),
            );
        }
        cond
    }

    fn yaml_escape_node(&mut self, frozen: &FrozenValue, depth: usize) -> TruthCondition {
        let FrozenValue { value, heap } = frozen;
        if let Some(helm_schema_core::GuardValue::String(text)) = value.constant() {
            return truth(text.contains('\\') || text.contains('!'));
        }
        if let ValueNode::Select { decision, yes, no } = value.node.as_ref() {
            let yes = self.yaml_escape(&FrozenValue::at(Rc::clone(heap), yes.clone()), depth + 1);
            let no = self.yaml_escape(&FrozenValue::at(Rc::clone(heap), no.clone()), depth + 1);
            return self.choose(decision, yes, no);
        }
        if let Some(contents) = self.selected_member_contents(
            frozen,
            ContentsMode::YamlEscape {
                strict_flow_stable: false,
                bytes_as_text: true,
            },
            depth,
            &mut BTreeSet::new(),
        ) {
            return contents;
        }
        if let Some(derivation) = value.operation_preimage()
            && let Some(cond) = self.derived_yaml_escape(frozen, derivation, depth)
        {
            return cond;
        }
        let ValueNode::Leaf(Leaf { datum, origin }) = value.node.as_ref() else {
            return TruthCondition::Unknown;
        };
        if let Some(cond) = self.loop_yaml_escape_free_cond(datum, origin, heap, depth) {
            return cond;
        }
        match datum {
            Datum::Text(text) => self.yaml_escape_term(text.term(), depth + 1),
            Datum::Scalar {
                go_type: super::ScalarType::String,
                content: Some(ScalarContent::RangeKey(path)),
            } => {
                let any_esc = Predicate::from(Guard::CollectionPattern {
                    path: path.clone(),
                    domain: helm_schema_core::CollectionDomain::ObjectKeys,
                    quantifier: helm_schema_core::CollectionQuantifier::Any,
                    pattern: YAML_ESCAPE_PATTERN.to_owned(),
                });
                self.only_false(&TruthCondition::Exact(any_esc))
            }
            Datum::Scalar {
                go_type: _,
                content:
                    Some(ScalarContent::StringDomain {
                        pattern,
                        min_bytes: _,
                        max_bytes: _,
                    }),
            } => {
                if excludes_yaml_escape(pattern) {
                    truth(false)
                } else {
                    TruthCondition::Unknown
                }
            }
            Datum::Scalar {
                go_type,
                content: _,
            }
            | Datum::Unknown(super::UnknownValue {
                types: super::TypeCoverage::Scalar(go_type),
                aliases: _,
            }) if *go_type != super::ScalarType::String => truth(false),
            Datum::Scalar {
                go_type: _,
                content: _,
            }
            | Datum::Unknown(_)
            | Datum::Map { view: _, target: _ } => self.yaml_escape_identity(frozen, depth),
            Datum::Sequence(_)
            | Datum::Strings(_)
            | Datum::Slot {
                backing: _,
                index: _,
            } => self.yaml_escape_contents_with_mode(frozen, depth + 1, &mut BTreeSet::new(), true),
        }
    }

    fn yaml_escape_identity(&mut self, frozen: &FrozenValue, depth: usize) -> TruthCondition {
        if frozen.go_type() == super::kinds::GoType::String {
            if let Some(path) = frozen.value.identity()
                && frozen.value.operation_preimage().is_none()
                && (!path
                    .segments()
                    .any(helm_schema_core::Segment::is_each_member)
                    || self.original_input(frozen)
                    || self.original_path_or_member_unchanged(path, &frozen.heap))
            {
                TruthCondition::Exact(Predicate::from(Guard::MatchesPattern {
                    path: path.clone(),
                    pattern: YAML_ESCAPE_PATTERN.to_owned(),
                    templated: false,
                }))
            } else {
                TruthCondition::Unknown
            }
        } else if let Some(path) = frozen.value.identity()
            && frozen.value.operation_preimage().is_none()
            && (self.original_input(frozen)
                || self.original_path_or_member_unchanged(path, &frozen.heap))
        {
            let clean = yaml_escape_free_unknown_input(path);
            TruthCondition::from_subsets_with_memo(Predicate::False, clean, false, self.memo)
        } else {
            self.yaml_escape_contents_with_mode(frozen, depth + 1, &mut BTreeSet::new(), true)
        }
    }

    fn derived_yaml_escape(
        &mut self,
        frozen: &FrozenValue,
        derivation: &super::relationship::Derivation,
        depth: usize,
    ) -> Option<TruthCondition> {
        match &derivation.operation {
            ValueOperation::Copy => {
                let mut copy_budget = 64_usize;
                copy_value_unchanged(
                    &frozen.value,
                    &derivation.source.heap,
                    &frozen.heap,
                    &mut copy_budget,
                )
                .then(|| self.yaml_escape(&derivation.source, depth + 1))
            }
            ValueOperation::Format(TextFormat::Value) => {
                Some(self.yaml_escape(&derivation.source, depth + 1))
            }
            ValueOperation::Format(TextFormat::String) => {
                // Go `fmt.Sprintf("%s", v)` produces `%!s(...)` containing `!` on non-string
                // scalars (`nil`, `bool`, numbers), which later edits can turn into a YAML tag.
                // Require the source (or every iterated member) to be a clean string.
                Some(self.yaml_escape_printf_string(&derivation.source, depth + 1))
            }
            ValueOperation::Trim | ValueOperation::SplitLiteral { separator: _ } => {
                let inner = self.yaml_escape_string_input(&derivation.source, depth + 1);
                Some(self.only_false(&inner))
            }
            ValueOperation::Join { separator } => {
                if separator.contains('\\') || separator.contains('!') {
                    return Some(TruthCondition::Unknown);
                }
                let inner = self.yaml_escape_contents_with_mode(
                    &derivation.source,
                    depth + 1,
                    &mut BTreeSet::new(),
                    true,
                );
                Some(self.only_false(&inner))
            }
            ValueOperation::Numeric(_)
            | ValueOperation::DecodedNumber
            | ValueOperation::Descriptor { kind_only: _ } => Some(truth(false)),
            ValueOperation::Text(transform) => {
                let source = self.yaml_escape_string_input(&derivation.source, depth + 1);
                Some(match transform {
                    TextTransform::Upper | TextTransform::Lower | TextTransform::CodecRoundTrip => {
                        source
                    }
                    TextTransform::Truncate(_)
                    | TextTransform::TrimPrefix(_)
                    | TextTransform::TrimSuffix(_)
                    | TextTransform::TrimAll(_)
                    | TextTransform::PathBase
                    | TextTransform::PathDir
                    | TextTransform::Cut(_) => self.only_false(&source),
                    TextTransform::Replace { from: _, to }
                    | TextTransform::RegexReplace {
                        pattern: _,
                        replacement: to,
                    } if !to.contains('\\') && !to.contains('!') => self.only_false(&source),
                    TextTransform::Replace { from: _, to: _ }
                    | TextTransform::RegexReplace {
                        pattern: _,
                        replacement: _,
                    } => TruthCondition::Unknown,
                })
            }
            _ => None,
        }
    }

    fn yaml_escape_printf_string(&mut self, frozen: &FrozenValue, depth: usize) -> TruthCondition {
        if !self.charge(depth) {
            return TruthCondition::Unknown;
        }
        if frozen.go_type() == super::kinds::GoType::String {
            return self.yaml_escape(frozen, depth + 1);
        }
        if let ValueNode::Select { decision, yes, no } = frozen.value.node.as_ref() {
            let yes = self.yaml_escape_printf_string(
                &FrozenValue::at(Rc::clone(&frozen.heap), yes.clone()),
                depth + 1,
            );
            let no = self.yaml_escape_printf_string(
                &FrozenValue::at(Rc::clone(&frozen.heap), no.clone()),
                depth + 1,
            );
            return self.choose(decision, yes, no);
        }
        if let Some(derivation) = frozen.value.operation_preimage()
            && let ValueOperation::Item(_) = derivation.operation
            && let Some(path) = derivation.source.identity()
        {
            let present = FrozenValue::at(Rc::clone(&frozen.heap), derivation.source.value.clone());
            let mut member = path.clone();
            member.push_each_member();
            if self.original_input(&derivation.source)
                && self.original_input(&present)
                && !frozen.heap.member_input_may_be_written(
                    &member,
                    super::heap_snapshot::MemberRead::Contents,
                )
            {
                let clean_string = ValuePattern::AllOf(vec![
                    ValuePattern::String {
                        pattern: String::new(),
                    },
                    ValuePattern::Not(Box::new(ValuePattern::String {
                        pattern: YAML_ESCAPE_PATTERN.to_owned(),
                    })),
                ]);
                let clean = Predicate::Or(vec![
                    Predicate::from(Guard::Absent { path: path.clone() }),
                    Predicate::from(Guard::MatchesValue {
                        path: path.clone(),
                        pattern: ValuePattern::AnyOf(vec![
                            ValuePattern::Array {
                                prefix: Vec::new(),
                                items: Some(Box::new(clean_string.clone())),
                            },
                            ValuePattern::Object {
                                keys: Box::new(ValuePattern::Any),
                                values: Box::new(clean_string),
                            },
                        ])
                        .into(),
                    }),
                ]);
                return TruthCondition::from_subsets_with_memo(
                    Predicate::False,
                    clean,
                    false,
                    self.memo,
                );
            }
        }
        if let Some(path) = frozen.value.identity()
            && (self.original_input(frozen)
                || self.original_path_or_member_unchanged(path, &frozen.heap))
        {
            let clean = Predicate::all(vec![
                Predicate::from(Guard::TypeIs {
                    path: path.clone(),
                    schema_type: "string".to_owned(),
                }),
                Predicate::from(Guard::MatchesPattern {
                    path: path.clone(),
                    pattern: YAML_ESCAPE_PATTERN.to_owned(),
                    templated: false,
                })
                .negated(),
            ]);
            return TruthCondition::from_subsets_with_memo(
                Predicate::False,
                clean,
                false,
                self.memo,
            );
        }
        TruthCondition::Unknown
    }

    fn yaml_escape_string_input(&mut self, frozen: &FrozenValue, depth: usize) -> TruthCondition {
        if let Some(path) = frozen.value.identity()
            && frozen.value.operation_preimage().is_none()
            && (!path
                .segments()
                .any(helm_schema_core::Segment::is_each_member)
                || self.original_input(frozen)
                || self.original_path_or_member_unchanged(path, &frozen.heap))
        {
            if !self.charge(depth) {
                return TruthCondition::Unknown;
            }
            return TruthCondition::Exact(Predicate::from(Guard::MatchesPattern {
                path: path.clone(),
                pattern: YAML_ESCAPE_PATTERN.to_owned(),
                templated: false,
            }));
        }
        self.yaml_escape(frozen, depth)
    }

    fn yaml_escape_term(&mut self, term: &TextTerm, depth: usize) -> TruthCondition {
        if !self.charge(depth) {
            return TruthCondition::Unknown;
        }
        match term {
            TextTerm::Resolved {
                term: _,
                literal: helm_schema_core::GuardValue::String(text),
            } => truth(text.contains('\\') || text.contains('!')),
            TextTerm::Encoded {
                value: _,
                alphabet: _,
            } => truth(false),
            TextTerm::Indent {
                value,
                width: _,
                newline: _,
            } => self.yaml_escape(value, depth + 1),
            TextTerm::Capture {
                graph,
                strip_marker: _,
            } => self.yaml_escape_buffer_rc(graph, depth + 1),
            TextTerm::Tpl { source, result } => {
                let result_esc = self.yaml_escape(result, depth + 1);
                let source_opener = self.string(source, depth + 1).opener;
                let source_marker =
                    self.scalar_check(ScalarTextCheck::Marker, source, depth + 1, true);
                let source_esc = self.yaml_escape(source, depth + 1);
                let source_clean = self
                    .any([source_opener, source_marker, source_esc])
                    .when_false_with_memo(self.memo);
                add_false_subset(result_esc, source_clean, self.memo)
            }
            TextTerm::Yaml { value, pretty: _ } => {
                let unstable =
                    self.yaml_flow_stable_contents(value, depth + 1, &mut BTreeSet::new());
                self.only_false(&unstable)
            }
            // Quote / JSON serializers can emit `\` escapes for quotes or control chars.
            TextTerm::Quote { value: _ }
            | TextTerm::Json {
                value: _,
                pretty: _,
                escape_html: _,
                literal: _,
            }
            | TextTerm::Resolved {
                term: _,
                literal: _,
            } => TruthCondition::Unknown,
        }
    }

    fn yaml_escape_buffer_rc(&mut self, graph: &Rc<TextBuffer>, depth: usize) -> TruthCondition {
        let key = Rc::as_ptr(graph);
        if let Some((_, cached)) = self.yaml_buffers.get(&key) {
            return cached.clone();
        }
        let cond = self.yaml_escape_buffer(graph, depth);
        if self.remaining > 0 && depth < MAX_MEMO_DEPTH {
            self.yaml_buffers
                .insert(key, (Rc::clone(graph), cond.clone()));
        }
        cond
    }

    fn yaml_escape_repeat(
        &mut self,
        repeat: &Rc<super::RepeatedOutput>,
        depth: usize,
    ) -> TruthCondition {
        let key = Rc::as_ptr(repeat);
        if let Some((_, cached)) = self.yaml_repeats.get(&key) {
            return cached.clone();
        }
        let mut arms = Vec::with_capacity(repeat.bodies.len() + repeat.breaks.len());
        for buf in repeat.bodies.iter().chain(repeat.breaks.iter()) {
            arms.push(self.yaml_escape_buffer(buf, depth + 1));
        }
        let may_esc = self.any(arms);
        let cond = self.only_false(&may_esc);
        if self.remaining > 0 && depth < MAX_MEMO_DEPTH {
            self.yaml_repeats
                .insert(key, (Rc::clone(repeat), cond.clone()));
        }
        cond
    }

    fn yaml_escape_buffer(&mut self, graph: &TextBuffer, depth: usize) -> TruthCondition {
        if !self.charge(depth) {
            return TruthCondition::Unknown;
        }
        let mut parts = Vec::with_capacity(graph.parts.len());
        for node in &graph.parts {
            if !self.charge(depth) {
                return TruthCondition::Unknown;
            }
            let part = match node.content() {
                TextPart::Bytes(text) => truth(text.contains('\\') || text.contains('!')),
                TextPart::Frozen(value) => self.yaml_escape(value, depth + 1),
                TextPart::Select { decision, yes, no } => {
                    let yes = self.yaml_escape_buffer_rc(yes, depth + 1);
                    let no = self.yaml_escape_buffer_rc(no, depth + 1);
                    self.choose(decision, yes, no)
                }
                TextPart::Repeat(repeat) => self.yaml_escape_repeat(repeat, depth + 1),
                TextPart::Unknown(_) => TruthCondition::Unknown,
            };
            if part == truth(true) {
                return truth(true);
            }
            parts.push(part);
        }
        self.any(parts)
    }

    fn loop_yaml_escape_free_cond(
        &mut self,
        datum: &Datum,
        origin: &super::Origin,
        heap: &Rc<super::HeapVersion>,
        depth: usize,
    ) -> Option<TruthCondition> {
        let derivation = origin.derivation.as_ref()?;
        let ValueOperation::LoopActionFree {
            guard: _,
            yaml_escape_free: Some(yaml_guard),
            unknown_writes,
            preserved_collections: _,
        } = &derivation.operation
        else {
            return None;
        };
        if heap.unknown_writes != *unknown_writes {
            return None;
        }
        let clean = self.loop_contents_free_guard(
            yaml_guard,
            datum,
            heap,
            ContentsMode::YamlEscape {
                strict_flow_stable: false,
                bytes_as_text: true,
            },
            depth,
            &mut BTreeSet::new(),
        )?;
        Some(TruthCondition::from_subsets_with_memo(
            Predicate::False,
            clean,
            false,
            self.memo,
        ))
    }

    fn yaml_escape_contents_with_mode(
        &mut self,
        frozen: &FrozenValue,
        depth: usize,
        active: &mut BTreeSet<super::ObjectId>,
        bytes_as_text: bool,
    ) -> TruthCondition {
        self.contents_with_mode(
            frozen,
            ContentsMode::YamlEscape {
                strict_flow_stable: false,
                bytes_as_text,
            },
            depth,
            active,
        )
    }

    fn yaml_flow_stable_contents(
        &mut self,
        frozen: &FrozenValue,
        depth: usize,
        active: &mut BTreeSet<super::ObjectId>,
    ) -> TruthCondition {
        self.contents_with_mode(
            frozen,
            ContentsMode::YamlEscape {
                strict_flow_stable: true,
                bytes_as_text: false,
            },
            depth,
            active,
        )
    }

    fn json(
        &mut self,
        frozen: &FrozenValue,
        depth: usize,
        active: &mut BTreeSet<super::ObjectId>,
    ) -> TruthCondition {
        self.json_with_mode(frozen, depth, active, false)
    }

    fn json_with_mode(
        &mut self,
        frozen: &FrozenValue,
        depth: usize,
        active: &mut BTreeSet<super::ObjectId>,
        bytes_as_text: bool,
    ) -> TruthCondition {
        self.contents_with_mode(
            frozen,
            ContentsMode::Action { bytes_as_text },
            depth,
            active,
        )
    }

    fn decoded_text(
        &mut self,
        mode: ContentsMode,
        decoder: super::relationship::Decoder,
        source: &FrozenValue,
        depth: usize,
    ) -> TruthCondition {
        let normalized_mode = match mode {
            ContentsMode::Action { .. } => ContentsMode::Action {
                bytes_as_text: false,
            },
            ContentsMode::Contained => ContentsMode::Contained,
            ContentsMode::YamlEscape { .. } | ContentsMode::Marker => {
                return TruthCondition::Unknown;
            }
        };
        let key = (
            normalized_mode,
            decoder,
            Rc::as_ptr(&source.value.node),
            Rc::as_ptr(&source.heap),
        );
        if let Some((_, _, cached)) = self.decoded_contents.get(&key) {
            return cached.clone();
        }
        let unsafe_cond = match normalized_mode {
            ContentsMode::Action { .. } => match decoder {
                super::relationship::Decoder::JsonMap
                | super::relationship::Decoder::JsonSequence
                | super::relationship::Decoder::JsonValue => {
                    self.json_decode_unsafe(source, depth, true)
                }
                super::relationship::Decoder::YamlMap
                | super::relationship::Decoder::YamlSequence => {
                    let opener = self.formatted(source, depth).opener;
                    let escape = self.yaml_escape(source, depth);
                    self.any([opener, escape])
                }
            },
            ContentsMode::Contained => {
                self.payload_contained(PayloadContainment::Decoded(decoder), source, depth)
            }
            ContentsMode::YamlEscape { .. } | ContentsMode::Marker => TruthCondition::Unknown,
        };
        let cond = self.only_false(&unsafe_cond);
        if self.remaining > 0 && depth < MAX_MEMO_DEPTH {
            self.decoded_contents.insert(
                key,
                (
                    Rc::clone(&source.value.node),
                    Rc::clone(&source.heap),
                    cond.clone(),
                ),
            );
        }
        cond
    }

    fn decoded_member(
        &mut self,
        mode: ContentsMode,
        origin: (super::relationship::Decoder, &FrozenValue),
        target: (&Datum, &Rc<super::HeapVersion>),
        depth: usize,
        active: &mut BTreeSet<super::ObjectId>,
    ) -> TruthCondition {
        let (decoder, source) = origin;
        let (datum, live_heap) = target;
        if matches!(
            datum,
            Datum::Scalar {
                go_type: _,
                content: _,
            } | Datum::Unknown(super::UnknownValue {
                types: super::TypeCoverage::Scalar(_),
                aliases: _,
            })
        ) {
            return self.decoded_text(mode, decoder, source, depth + 1);
        }
        let Datum::Unknown(super::UnknownValue {
            types: _,
            aliases: super::Reach::Bounded(reach),
        }) = datum
        else {
            return TruthCondition::Unknown;
        };
        if reach.objects.is_empty() || !reach.inputs.is_empty() {
            return TruthCondition::Unknown;
        }
        let mut results = Vec::with_capacity(reach.objects.len() + 1);
        results.push(self.decoded_text(mode, decoder, source, depth + 1));
        for owner in &reach.objects {
            let Some(storage) = live_heap.object(owner) else {
                return TruthCondition::Unknown;
            };
            match &storage.data {
                super::ObjectData::Opaque { reachable: _ }
                | super::ObjectData::Widened {
                    inputs: _,
                    reachable: _,
                }
                | super::ObjectData::Strings(_) => {
                    return TruthCondition::Unknown;
                }
                super::ObjectData::Map { fields, remainder } => {
                    if fields.is_empty()
                        && let super::Remainder::Decoded {
                            decoder: owner_decoder,
                            source: owner_source,
                        } = remainder
                        && *owner_decoder == decoder
                        && Rc::ptr_eq(&owner_source.value.node, &source.value.node)
                        && Rc::ptr_eq(&owner_source.heap, &source.heap)
                    {
                        continue;
                    }
                    if active.contains(owner) {
                        self.cycle_hits += 1;
                        continue;
                    }
                    let empty = BTreeSet::new();
                    results.push(super::json_query::object(
                        owner,
                        &super::json_query::HeapRef::Shared(live_heap),
                        depth + 1,
                        active,
                        &empty,
                        &mut ContentsFact {
                            query: self,
                            live_heap,
                            mode,
                        },
                    ));
                }
            }
        }
        let combined = self.any(results);
        self.only_false(&combined)
    }

    fn member_container_contents(
        &mut self,
        source: &FrozenValue,
        live_heap: &Rc<super::HeapVersion>,
        mode: ContentsMode,
        depth: usize,
        active: &mut BTreeSet<super::ObjectId>,
    ) -> Option<TruthCondition> {
        let mut current = source;
        let mut walk_depth = depth;
        while let Some(parent) = current.value.operation_preimage() {
            if !self.charge(walk_depth) {
                return None;
            }
            walk_depth += 1;
            if matches!(parent.operation, ValueOperation::Member(_)) {
                current = &parent.source;
            } else {
                break;
            }
        }
        if !self.frozen_subtree_unchanged(current, live_heap) {
            return None;
        }
        let contents = self.contents_with_mode(current, mode, walk_depth + 1, active);
        let clean = contents.when_false_with_memo(self.memo);
        (clean != Predicate::False).then(|| {
            TruthCondition::from_subsets_with_memo(Predicate::False, clean, false, self.memo)
        })
    }

    /// Containment check for a scalar leaf decoded from YAML/JSON (`ValueOperation::DecodedMember`
    /// reached via `scalar_check_derivation`). Never applies to decoded mapping containers, whose
    /// keys need the 170-character and `<<` checks enforced by `decoded_member`.
    fn decoded_scalar_contained(
        &mut self,
        decoder: super::relationship::Decoder,
        source: &FrozenValue,
        depth: usize,
    ) -> TruthCondition {
        let from_decoded = self.decoded_text(ContentsMode::Contained, decoder, source, depth + 1);
        if from_decoded == truth(false) {
            return truth(false);
        }
        let allow_bang = matches!(
            decoder,
            super::relationship::Decoder::JsonMap
                | super::relationship::Decoder::JsonSequence
                | super::relationship::Decoder::JsonValue
        );
        let from_text = self.scalar_check(
            ScalarTextCheck::DecodedScalar { allow_bang },
            source,
            depth + 1,
            false,
        );
        let clean = self.memo.normalize(Predicate::Or(vec![
            from_decoded.when_false_with_memo(self.memo),
            from_text.when_false_with_memo(self.memo),
        ]));
        TruthCondition::from_subsets_with_memo(Predicate::False, clean, false, self.memo)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "shared covered-input helper carries both heap snapshots, active object, and exclusions"
    )]
    fn covered_input_contents(
        &self,
        path: &helm_schema_core::ValuesPath,
        decoded: bool,
        heaps: (&super::HeapVersion, &super::HeapVersion),
        target: Option<&super::ObjectId>,
        excluded: &BTreeSet<String>,
        own_fields: &BTreeSet<String>,
        pattern: ValuePattern,
    ) -> TruthCondition {
        let (heap, live_heap) = heaps;
        if !decoded {
            let written = if std::ptr::eq(heap, live_heap) {
                let mut combined = excluded.clone();
                combined.extend(own_fields.iter().cloned());
                live_heap.input_members_may_be_written_excluding_object(path, &combined, target)
            } else {
                live_heap.input_members_may_be_written_excluding_object(path, excluded, target)
            };
            if written {
                return TruthCondition::Unknown;
            }
        }
        let contents = TruthCondition::Exact(
            Predicate::Or(vec![
                Predicate::from(Guard::Absent { path: path.clone() }),
                Predicate::from(Guard::MatchesValue {
                    path: path.clone(),
                    pattern: pattern.into(),
                }),
            ])
            .negated(),
        );
        self.only_false(&contents)
    }

    fn sequence_parts_contents(
        &mut self,
        source: &Value,
        frozen: &FrozenValue,
        live_heap: &Rc<super::HeapVersion>,
        mode: ContentsMode,
        depth: usize,
        active: &mut BTreeSet<super::ObjectId>,
    ) -> TruthCondition {
        let present = FrozenValue::at(Rc::clone(live_heap), source.clone());
        let mut contents = self.contents_with_mode(&present, mode, depth + 1, active);
        if !Rc::ptr_eq(&frozen.heap, live_heap) {
            let at_frozen = FrozenValue::at(Rc::clone(&frozen.heap), source.clone());
            let other = self.contents_with_mode(&at_frozen, mode, depth + 1, active);
            contents = self.any([contents, other]);
        }
        self.only_false(&contents)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "carries merge derivation, post-merge heap, live query context, mode, depth, and active cycle set"
    )]
    fn merged_parts_contents(
        &mut self,
        derivation: &super::relationship::Derivation,
        post_heap: &Rc<super::HeapVersion>,
        frozen: &FrozenValue,
        live_heap: &Rc<super::HeapVersion>,
        mode: ContentsMode,
        depth: usize,
        active: &mut BTreeSet<super::ObjectId>,
    ) -> TruthCondition {
        if !self.charge(depth) {
            return TruthCondition::Unknown;
        }
        let post = FrozenValue::at(Rc::clone(post_heap), frozen.value.clone());
        if self.frozen_subtree_unchanged(&post, &frozen.heap)
            && self.frozen_subtree_unchanged(&post, live_heap)
        {
            let contents = self.contents_with_mode(&derivation.source, mode, depth + 1, active);
            return self.only_false(&contents);
        }
        let initial = super::heap::values_reach([&frozen.value, &derivation.source.value]);
        let Some((objects, inputs)) = self.transitive_reach_at(initial, post_heap) else {
            return TruthCondition::Unknown;
        };
        let empty = BTreeSet::new();
        if inputs.iter().any(|path| {
            live_heap.input_members_may_be_written(path, &empty)
                || frozen.heap.input_members_may_be_written(path, &empty)
        }) {
            return TruthCondition::Unknown;
        }
        let mut results =
            vec![self.contents_with_mode(&derivation.source, mode, depth + 1, active)];
        let heaps: [&Rc<super::HeapVersion>; 2] = [live_heap, &frozen.heap];
        for (index, heap) in heaps.into_iter().enumerate() {
            if index == 1 && Rc::ptr_eq(&frozen.heap, live_heap) {
                continue;
            }
            for owner in &objects {
                let Some(storage) = heap.object(owner) else {
                    if heap.input_paths.get(owner).is_some() {
                        continue;
                    }
                    return TruthCondition::Unknown;
                };
                match &storage.data {
                    super::ObjectData::Map {
                        fields: _,
                        remainder: _,
                    } => {
                        if active.contains(owner) {
                            self.cycle_hits += 1;
                            continue;
                        }
                        let empty = BTreeSet::new();
                        results.push(super::json_query::object(
                            owner,
                            &super::json_query::HeapRef::Shared(heap),
                            depth + 1,
                            active,
                            &empty,
                            &mut ContentsFact {
                                query: self,
                                live_heap: heap,
                                mode,
                            },
                        ));
                    }
                    super::ObjectData::Opaque { reachable: _ }
                    | super::ObjectData::Widened {
                        inputs: _,
                        reachable: _,
                    }
                    | super::ObjectData::Strings(_) => {
                        return TruthCondition::Unknown;
                    }
                }
            }
        }
        let combined = self.any(results);
        self.only_false(&combined)
    }

    fn structural_json(&mut self, frozen: &FrozenValue) -> TruthCondition {
        let inputs = self.inputs;
        let mut query =
            super::relationship::RelationshipQuery::new(inputs, self.memo, self.remaining);
        let view = query.value(frozen, &[]);
        self.remaining = self.remaining.saturating_sub(query.work());
        if view.unknown != Predicate::False {
            return TruthCondition::Unknown;
        }
        let [payload] = view.known.as_slice() else {
            return TruthCondition::Unknown;
        };
        if payload.condition != Predicate::True
            || !payload.output_path.is_empty()
            || payload.capture.is_some()
            || !payload.omitted_members.is_empty()
            || !super::relationship::structural_preimage(&payload.preimage)
        {
            return TruthCondition::Unknown;
        }
        TruthCondition::Exact(
            Predicate::Or(vec![
                Predicate::from(Guard::Absent {
                    path: payload.source.as_ref().clone(),
                }),
                Predicate::from(Guard::MatchesValue {
                    path: payload.source.as_ref().clone(),
                    pattern: ValuePattern::TemplateActionFree.into(),
                }),
            ])
            .negated(),
        )
    }
}

/// Unified `json_query::Fact` walk for template openers, YAML escape/tag/flow-stability checks,
/// and Helm `<no value>` marker checks, sharing reach, snapshot, live-heap, and memoization
/// machinery while keeping per-mode conversion semantics distinct.
struct ContentsFact<'query, 'inputs, 'heap> {
    query: &'query mut Query<'inputs>,
    live_heap: &'heap Rc<super::HeapVersion>,
    mode: ContentsMode,
}

impl super::json_query::Fact for ContentsFact<'_, '_, '_> {
    type Output = TruthCondition;

    fn covered(
        &mut self,
        source: &FrozenValue,
        shallow: bool,
        excluded: &BTreeSet<String>,
        depth: usize,
        active: &mut BTreeSet<super::ObjectId>,
    ) -> TruthCondition {
        let key = (
            Rc::as_ptr(&source.value.node),
            Rc::as_ptr(&source.heap),
            Rc::as_ptr(self.live_heap),
            shallow,
            self.mode,
            excluded.iter().cloned().collect::<Box<[String]>>(),
        );
        if let Some((_, _, _, cached)) = self.query.covered_contents.get(&key) {
            return cached.clone();
        }
        let start_cycles = self.query.cycle_hits;
        let contents = if shallow {
            super::json_query::value_excluding(
                &source.value,
                &super::json_query::HeapRef::Shared(&source.heap),
                depth + 1,
                active,
                excluded,
                self,
            )
        } else {
            super::json_query::value_excluding(
                &source.value,
                &super::json_query::HeapRef::Shared(&source.heap),
                depth + 1,
                active,
                excluded,
                &mut ContentsFact {
                    query: self.query,
                    live_heap: &source.heap,
                    mode: self.mode,
                },
            )
        };
        let result = self.query.only_false(&contents);
        if self.query.remaining > 0
            && depth < MAX_MEMO_DEPTH
            && (self.query.cycle_hits == start_cycles || active.is_empty())
        {
            self.query.covered_contents.insert(
                key,
                (
                    Rc::clone(&source.value.node),
                    Rc::clone(&source.heap),
                    Rc::clone(self.live_heap),
                    result.clone(),
                ),
            );
        }
        result
    }

    fn remembered(
        &self,
        heap: &super::HeapVersion,
        object: &super::ObjectId,
    ) -> Option<TruthCondition> {
        self.query
            .content_objects
            .get(&(
                std::ptr::from_ref(heap),
                std::ptr::from_ref(self.live_heap.as_ref()),
                self.mode,
                object.clone(),
            ))
            .map(|(_, _, cached)| cached.clone())
    }

    fn remember(
        &mut self,
        heap: &super::json_query::HeapRef<'_>,
        object: &super::ObjectId,
        output: &TruthCondition,
    ) {
        if self.query.remaining == 0 {
            return;
        }
        let Some(shared) = heap.shared() else {
            return;
        };
        self.query.content_objects.insert(
            (
                std::ptr::from_ref(shared.as_ref()),
                std::ptr::from_ref(self.live_heap.as_ref()),
                self.mode,
                object.clone(),
            ),
            (Rc::clone(shared), Rc::clone(self.live_heap), output.clone()),
        );
    }

    fn note_cycle(&mut self) {
        self.query.cycle_hits += 1;
    }

    fn cycles(&self) -> usize {
        self.query.cycle_hits
    }

    fn remembered_value(&self, value: &Value, heap: &super::HeapVersion) -> Option<TruthCondition> {
        self.query
            .content_values
            .get(&(
                Rc::as_ptr(&value.node),
                std::ptr::from_ref(heap),
                std::ptr::from_ref(self.live_heap.as_ref()),
                self.mode,
            ))
            .map(|(_, _, _, cached)| cached.clone())
    }

    fn remember_value(
        &mut self,
        value: &Value,
        heap: &super::json_query::HeapRef<'_>,
        depth: usize,
        output: &TruthCondition,
    ) {
        if self.query.remaining == 0 || depth >= MAX_MEMO_DEPTH {
            return;
        }
        let Some(shared) = heap.shared() else {
            return;
        };
        self.query.content_values.insert(
            (
                Rc::as_ptr(&value.node),
                std::ptr::from_ref(shared.as_ref()),
                std::ptr::from_ref(self.live_heap.as_ref()),
                self.mode,
            ),
            (
                Rc::clone(&value.node),
                Rc::clone(shared),
                Rc::clone(self.live_heap),
                output.clone(),
            ),
        );
    }

    fn covered_input(
        &mut self,
        path: &helm_schema_core::ValuesPath,
        decoded: bool,
        heap: &super::HeapVersion,
        target: Option<&super::ObjectId>,
        excluded: &BTreeSet<String>,
        own_fields: &BTreeSet<String>,
    ) -> TruthCondition {
        let pattern = match self.mode {
            ContentsMode::Action { .. } => ValuePattern::TemplateActionFree,
            ContentsMode::YamlEscape { .. } => ValuePattern::YamlFlowStable,
            ContentsMode::Marker | ContentsMode::Contained => ValuePattern::Contained,
        };
        self.query.covered_input_contents(
            path,
            decoded,
            (heap, self.live_heap),
            target,
            excluded,
            own_fields,
            pattern,
        )
    }

    fn decoded_text(
        &mut self,
        decoder: super::relationship::Decoder,
        source: &FrozenValue,
        depth: usize,
    ) -> TruthCondition {
        self.query
            .decoded_text(self.mode, decoder, source, depth + 1)
    }

    fn shallow_live_delta(
        &mut self,
        target: &super::ObjectId,
        source: &super::json_query::HeapRef<'_>,
        source_object: &super::ObjectVersion,
        excluded: &BTreeSet<String>,
        depth: usize,
        active: &mut BTreeSet<super::ObjectId>,
    ) -> Option<TruthCondition> {
        let source_heap = source.shared()?;
        let live_heap = Rc::clone(self.live_heap);
        if Rc::ptr_eq(source_heap, &live_heap) {
            return None;
        }
        let super::ObjectData::Map {
            fields: source_fields,
            remainder: source_remainder,
        } = &source_object.data
        else {
            return Some(TruthCondition::Unknown);
        };
        let Some(live_object) = live_heap.object(target) else {
            return Some(TruthCondition::Unknown);
        };
        let super::ObjectData::Map {
            fields: live_fields,
            remainder: live_remainder,
        } = &live_object.data
        else {
            return Some(TruthCondition::Unknown);
        };
        let mut extras = Vec::new();
        if let Some(decisive) = self.shallow_live_copy_children(
            target,
            (source_heap, &live_heap),
            source_fields,
            (live_remainder, excluded),
            (depth, active),
            &mut extras,
        ) {
            return Some(decisive);
        }
        let empty = BTreeSet::new();
        let live_ref = super::json_query::HeapRef::Shared(&live_heap);
        if live_object.revision != source_object.revision {
            if live_remainder != source_remainder {
                let extra_rem = match live_remainder {
                    super::Remainder::Closed => None,
                    super::Remainder::Input => Some(match live_heap.input_paths.get(target) {
                        Some(path) => self.covered_input(
                            path,
                            false,
                            &live_heap,
                            Some(target),
                            excluded,
                            &empty,
                        ),
                        None => TruthCondition::Unknown,
                    }),
                    super::Remainder::Decoded { decoder, source } => {
                        Some(self.decoded_text(*decoder, source, depth + 1))
                    }
                    super::Remainder::Layered(layers) => Some(layers.contents(
                        &super::layers::MapContentsContext {
                            target: Some(target),
                            path: live_heap.input_paths.get(target),
                            heap: &live_heap,
                            excluded,
                            own_fields: &empty,
                        },
                        depth + 1,
                        active,
                        self,
                    )),
                    super::Remainder::Open | super::Remainder::Unknown { inputs: _ } => {
                        Some(TruthCondition::Unknown)
                    }
                };
                if let Some(extra_rem) = extra_rem {
                    if self.decisive(&extra_rem) {
                        return Some(extra_rem);
                    }
                    extras.push(extra_rem);
                }
            }
            for (key, live_field) in live_fields.iter() {
                if excluded.contains(key) {
                    continue;
                }
                if source_fields.get(key) != Some(live_field) {
                    let extra_field = super::json_query::field(
                        live_field,
                        key,
                        &live_ref,
                        depth + 1,
                        active,
                        self,
                    );
                    if self.decisive(&extra_field) {
                        return Some(extra_field);
                    }
                    extras.push(extra_field);
                }
            }
        }
        (!extras.is_empty()).then(|| self.query.any(extras))
    }

    fn charge(&mut self, depth: usize) -> bool {
        self.query.charge(depth)
    }

    fn unknown(&self) -> TruthCondition {
        TruthCondition::Unknown
    }

    fn key(&self, key: &str) -> TruthCondition {
        match self.mode {
            ContentsMode::Action { .. } => truth(key.contains("{{")),
            ContentsMode::YamlEscape {
                strict_flow_stable: true,
                ..
            } => truth(!is_yaml_flow_stable_text(key)),
            ContentsMode::YamlEscape {
                strict_flow_stable: false,
                ..
            } => truth(key.contains('\\') || key.contains('!')),
            ContentsMode::Marker => truth(key.contains(HELM_MARKER_PATTERN)),
            ContentsMode::Contained => truth(!ValuePattern::is_contained_key(key)),
        }
    }

    fn join(&self, values: Vec<TruthCondition>) -> TruthCondition {
        self.query.any(values)
    }

    fn select(
        &self,
        decision: &super::FrozenTest,
        yes: TruthCondition,
        no: TruthCondition,
    ) -> TruthCondition {
        self.query.choose(decision, yes, no)
    }

    fn decisive(&self, value: &TruthCondition) -> bool {
        *value == truth(true)
    }

    fn examine(
        &mut self,
        value: &Value,
        heap: &super::json_query::HeapRef<'_>,
        depth: usize,
        excluded: &BTreeSet<String>,
        active: &mut BTreeSet<super::ObjectId>,
    ) -> Option<TruthCondition> {
        let ValueNode::Leaf(Leaf { datum, origin }) = value.node.as_ref() else {
            return None;
        };
        let heap = heap.shared()?;
        if !matches!(self.mode, ContentsMode::Marker) {
            let live_frozen = FrozenValue::at(Rc::clone(self.live_heap), value.clone());
            if let Some(contents) =
                self.query
                    .selected_member_contents(&live_frozen, self.mode, depth, active)
            {
                return Some(contents);
            }
        }
        let frozen = FrozenValue::at(Rc::clone(heap), value.clone());
        if let Some(cond) = self.examine_identity(&frozen, excluded) {
            return Some(cond);
        }
        if let ContentsMode::YamlEscape {
            strict_flow_stable: true,
            bytes_as_text,
        } = self.mode
        {
            return Self::examine_strict_flow_stable(value, datum, bytes_as_text);
        }
        match datum {
            Datum::Text(_)
            | Datum::Scalar {
                go_type: _,
                content: _,
            }
            | Datum::Unknown(super::UnknownValue {
                types: super::TypeCoverage::Scalar(_),
                aliases: _,
            }) => Some(match self.mode {
                ContentsMode::Action { .. } => self.query.string(&frozen, depth + 1).opener,
                ContentsMode::YamlEscape { .. } => self.query.yaml_escape(&frozen, depth + 1),
                ContentsMode::Marker => {
                    self.query
                        .scalar_check(ScalarTextCheck::Marker, &frozen, depth + 1, true)
                }
                ContentsMode::Contained => {
                    self.query
                        .scalar_check(ScalarTextCheck::Contained, &frozen, depth + 1, true)
                }
            }),
            Datum::Map {
                view: _,
                target: None,
            } => Some(truth(false)),
            Datum::Sequence(sequence)
                if sequence
                    .storage
                    .as_ref()
                    .is_some_and(|storage| storage.is_bytes()) =>
            {
                Some(Self::examine_bytes(sequence, self.mode))
            }
            Datum::Slot {
                backing: _,
                index: _,
            }
            | Datum::Unknown(_) => {
                Some(self.examine_unknown(datum, origin, &frozen, depth, active))
            }
            Datum::Map {
                view: _,
                target: Some(_),
            }
            | Datum::Sequence(_)
            | Datum::Strings(_) => None,
        }
    }
}

impl ContentsFact<'_, '_, '_> {
    fn shallow_live_copy_children(
        &mut self,
        target: &super::ObjectId,
        heaps: (&super::HeapVersion, &Rc<super::HeapVersion>),
        source_fields: &super::ObjectFields,
        scope: (&super::Remainder, &BTreeSet<String>),
        walk: (usize, &mut BTreeSet<super::ObjectId>),
        extras: &mut Vec<TruthCondition>,
    ) -> Option<TruthCondition> {
        let (source_heap, live_heap) = heaps;
        let (live_remainder, excluded) = scope;
        let (depth, active) = walk;
        let arena = live_heap.arena.upgrade()?;
        if arena.aggregate_summary.get().is_some()
            && matches!(
                live_remainder,
                super::Remainder::Layered(layers) if layers.has_decoded_or_deep_copy_base()
            )
        {
            return Some(TruthCondition::Unknown);
        }
        // Inspect copy children lazily allocated in the live heap after `source_heap` was
        // frozen, even if the parent key was later overwritten in `live_heap`.
        let new_copy_children: Vec<super::ObjectId> = {
            let children = arena.copy_children.borrow();
            super::layers::copy_child_entries(&children, target)
                .filter(|(key, child)| {
                    !excluded.contains(*key)
                        && !source_fields.contains_key(*key)
                        && live_heap.has_allocated_object(child)
                        && !source_heap.has_allocated_object(child)
                })
                .map(|(_, child)| child.clone())
                .collect()
        };
        let empty = BTreeSet::new();
        let live_ref = super::json_query::HeapRef::Shared(live_heap);
        for child in new_copy_children {
            let child_result =
                super::json_query::object(&child, &live_ref, depth + 1, active, &empty, self);
            if super::json_query::Fact::decisive(self, &child_result) {
                return Some(child_result);
            }
            extras.push(child_result);
        }
        None
    }

    fn examine_bytes(sequence: &super::InterfaceSequence, mode: ContentsMode) -> TruthCondition {
        match mode {
            ContentsMode::Action {
                bytes_as_text: false,
            }
            | ContentsMode::YamlEscape {
                bytes_as_text: false,
                ..
            }
            | ContentsMode::Marker
            | ContentsMode::Contained => truth(false),
            ContentsMode::Action {
                bytes_as_text: true,
            } => sequence
                .byte_slice()
                .map_or(TruthCondition::Unknown, |bytes| {
                    truth(bytes.windows(2).any(|window| window == b"{{"))
                }),
            ContentsMode::YamlEscape {
                strict_flow_stable: false,
                bytes_as_text: true,
            } => sequence
                .byte_slice()
                .map_or(TruthCondition::Unknown, |bytes| {
                    truth(bytes.iter().any(|byte| matches!(byte, b'\\' | b'!')))
                }),
            ContentsMode::YamlEscape {
                strict_flow_stable: true,
                bytes_as_text: true,
            } => sequence
                .byte_slice()
                .and_then(|bytes| std::str::from_utf8(bytes).ok())
                .map_or(TruthCondition::Unknown, |text| {
                    truth(!is_yaml_flow_stable_text(text))
                }),
        }
    }

    fn examine_identity(
        &mut self,
        frozen: &FrozenValue,
        excluded: &BTreeSet<String>,
    ) -> Option<TruthCondition> {
        let path = frozen.value.identity()?;
        let written = self.live_heap.input_members_may_be_written(path, excluded);
        let unchanged = !written
            && (self.query.original_input(frozen)
                || (excluded.is_empty()
                    && self
                        .query
                        .original_path_or_member_unchanged(path, &frozen.heap)
                    && self
                        .query
                        .original_path_or_member_unchanged(path, self.live_heap)));
        if !unchanged {
            return self.examine_written_contained_identity(frozen, path, excluded);
        }
        match self.mode {
            ContentsMode::Action { .. } => {
                let exact = TruthCondition::Exact(
                    Predicate::Or(vec![
                        Predicate::from(Guard::Absent { path: path.clone() }),
                        Predicate::from(Guard::MatchesValue {
                            path: path.clone(),
                            pattern: ValuePattern::TemplateActionFree.into(),
                        }),
                    ])
                    .negated(),
                );
                Some(if excluded.is_empty() {
                    exact
                } else {
                    self.query.only_false(&exact)
                })
            }
            ContentsMode::Marker => {
                let exact = TruthCondition::Exact(
                    Predicate::Or(vec![
                        Predicate::from(Guard::Absent { path: path.clone() }),
                        Predicate::from(Guard::MatchesValue {
                            path: path.clone(),
                            pattern: ValuePattern::Contained.into(),
                        }),
                    ])
                    .negated(),
                );
                Some(self.query.only_false(&exact))
            }
            ContentsMode::Contained => self.examine_contained_identity(frozen, path),
            ContentsMode::YamlEscape {
                strict_flow_stable: true,
                ..
            } => {
                let clean = Predicate::Or(vec![
                    Predicate::from(Guard::Absent { path: path.clone() }),
                    Predicate::from(Guard::MatchesValue {
                        path: path.clone(),
                        pattern: ValuePattern::YamlFlowStable.into(),
                    }),
                ]);
                Some(TruthCondition::from_subsets_with_memo(
                    Predicate::False,
                    clean,
                    false,
                    self.query.memo,
                ))
            }
            ContentsMode::YamlEscape {
                strict_flow_stable: false,
                ..
            } => {
                if frozen.go_type() == super::kinds::GoType::String {
                    let exact = TruthCondition::Exact(Predicate::from(Guard::MatchesPattern {
                        path: path.clone(),
                        pattern: YAML_ESCAPE_PATTERN.to_owned(),
                        templated: false,
                    }));
                    return Some(if excluded.is_empty() {
                        exact
                    } else {
                        self.query.only_false(&exact)
                    });
                }
                let clean = yaml_escape_free_unknown_input(path);
                Some(TruthCondition::from_subsets_with_memo(
                    Predicate::False,
                    clean,
                    false,
                    self.query.memo,
                ))
            }
        }
    }

    /// Map-member writes (such as `merge` mutating a map in place) can never mutate a non-object
    /// value (for same-path map writes) or a scalar value (for descendant map writes) read
    /// directly from a concrete input path.
    fn examine_written_contained_identity(
        &self,
        frozen: &FrozenValue,
        path: &helm_schema_core::ValuesPath,
        excluded: &BTreeSet<String>,
    ) -> Option<TruthCondition> {
        use super::heap_snapshot::InputWriteScope;

        if self.mode != ContentsMode::Contained
            || frozen.value.operation_preimage().is_some()
            || path
                .segments()
                .any(helm_schema_core::Segment::is_each_member)
            || !matches!(
                frozen.value.node.as_ref(),
                ValueNode::Leaf(Leaf {
                    datum: Datum::Unknown(_) | Datum::Scalar { .. },
                    origin: _,
                })
            )
        {
            return None;
        }
        let live_scope = self.live_heap.input_write_scope(path, excluded);
        let frozen_scope = frozen.heap.input_write_scope(path, excluded);
        let clean = match (live_scope, frozen_scope) {
            (InputWriteScope::SameMapOnly, InputWriteScope::SameMapOnly) => Predicate::all(vec![
                Predicate::from(Guard::TypeIs {
                    path: path.clone(),
                    schema_type: "object".to_owned(),
                })
                .negated(),
                Predicate::Or(vec![
                    Predicate::from(Guard::Absent { path: path.clone() }),
                    Predicate::from(Guard::MatchesValue {
                        path: path.clone(),
                        pattern: ValuePattern::Contained.into(),
                    }),
                ]),
            ]),
            (
                InputWriteScope::SameMapOnly | InputWriteScope::SameOrDescendantMapOnly,
                InputWriteScope::SameMapOnly | InputWriteScope::SameOrDescendantMapOnly,
            ) => scalar_input_clean_predicate(path, ScalarTextCheck::Contained, true),
            _ => return None,
        };
        Some(TruthCondition::from_subsets_with_memo(
            Predicate::False,
            clean,
            false,
            self.query.memo,
        ))
    }

    fn examine_contained_identity(
        &self,
        frozen: &FrozenValue,
        path: &helm_schema_core::ValuesPath,
    ) -> Option<TruthCondition> {
        if !frozen
            .value
            .operation_preimage()
            .is_none_or(|derivation| matches!(derivation.operation, ValueOperation::Decode(_)))
        {
            return None;
        }
        let clean = Predicate::Or(vec![
            Predicate::from(Guard::Absent { path: path.clone() }),
            Predicate::from(Guard::MatchesValue {
                path: path.clone(),
                pattern: ValuePattern::Contained.into(),
            }),
        ]);
        Some(TruthCondition::from_subsets_with_memo(
            Predicate::False,
            clean,
            false,
            self.query.memo,
        ))
    }

    fn examine_strict_flow_stable(
        value: &Value,
        datum: &Datum,
        bytes_as_text: bool,
    ) -> Option<TruthCondition> {
        if let Some(helm_schema_core::GuardValue::String(text)) = value.constant() {
            return Some(truth(!is_yaml_flow_stable_text(text)));
        }
        match datum {
            Datum::Scalar {
                go_type,
                content: _,
            }
            | Datum::Unknown(super::UnknownValue {
                types: super::TypeCoverage::Scalar(go_type),
                aliases: _,
            }) if *go_type != super::ScalarType::String => Some(truth(false)),
            Datum::Map {
                view: _,
                target: None,
            } => Some(truth(false)),
            Datum::Sequence(sequence)
                if sequence
                    .storage
                    .as_ref()
                    .is_some_and(|storage| storage.is_bytes()) =>
            {
                Some(Self::examine_bytes(
                    sequence,
                    ContentsMode::YamlEscape {
                        strict_flow_stable: true,
                        bytes_as_text,
                    },
                ))
            }
            Datum::Map {
                view: _,
                target: Some(_),
            }
            | Datum::Sequence(_)
            | Datum::Strings(_) => None,
            Datum::Text(_)
            | Datum::Scalar {
                go_type: _,
                content: _,
            }
            | Datum::Slot {
                backing: _,
                index: _,
            }
            | Datum::Unknown(_) => Some(TruthCondition::Unknown),
        }
    }

    fn examine_joined_parts(
        &mut self,
        datum: &Datum,
        derivation: &super::relationship::Derivation,
        frozen: &FrozenValue,
        depth: usize,
        active: &mut BTreeSet<super::ObjectId>,
    ) -> TruthCondition {
        let ValueOperation::JoinedParts {
            join_id,
            unknown_writes,
            input_path,
            layers,
        } = &derivation.operation
        else {
            return TruthCondition::Unknown;
        };
        let live_heap = Rc::clone(self.live_heap);
        if live_heap.unknown_writes != *unknown_writes
            || frozen.heap.unknown_writes != *unknown_writes
        {
            return TruthCondition::Unknown;
        }
        let mut results = Vec::new();
        let present = FrozenValue::at(Rc::clone(&live_heap), derivation.source.value.clone());
        results.push(
            self.query
                .contents_with_mode(&present, self.mode, depth + 1, active),
        );
        if !Rc::ptr_eq(&frozen.heap, &live_heap) {
            let at_frozen =
                FrozenValue::at(Rc::clone(&frozen.heap), derivation.source.value.clone());
            results.push(
                self.query
                    .contents_with_mode(&at_frozen, self.mode, depth + 1, active),
            );
        }
        let empty = BTreeSet::new();
        let mut has_owned_decoded_layer = false;
        for (branch_heap, layer) in layers {
            has_owned_decoded_layer |= layer.0.has_decoded_or_deep_copy_base();
            let mut layer_reach = layer.0.references();
            if layer.0.reaches_input_base() {
                let path = input_path.clone().unwrap_or_default();
                layer_reach = layer_reach.union(&super::Reach::bounded(
                    BTreeSet::new(),
                    BTreeSet::from([path]),
                ));
            }
            let unchanged = self.query.reach_unchanged(
                layer_reach.clone(),
                &branch_heap.0,
                &live_heap,
                Some(*join_id),
            ) && (Rc::ptr_eq(&frozen.heap, &live_heap)
                || self.query.reach_unchanged(
                    layer_reach,
                    &branch_heap.0,
                    &frozen.heap,
                    Some(*join_id),
                ));
            if !unchanged {
                return TruthCondition::Unknown;
            }
            results.push(layer.0.contents(
                &super::layers::MapContentsContext {
                    target: None,
                    path: input_path.as_ref(),
                    heap: &branch_heap.0,
                    excluded: &empty,
                    own_fields: &empty,
                },
                depth + 1,
                active,
                self,
            ));
        }
        if has_owned_decoded_layer {
            let Datum::Unknown(super::UnknownValue {
                types: _,
                aliases: super::Reach::Bounded(reach),
            }) = datum
            else {
                return TruthCondition::Unknown;
            };
            for owner in &reach.objects {
                if active.contains(owner) {
                    self.query.cycle_hits += 1;
                } else {
                    results.push(super::json_query::object(
                        owner,
                        &super::json_query::HeapRef::Shared(&live_heap),
                        depth + 1,
                        active,
                        &empty,
                        self,
                    ));
                }
            }
        }
        let joined = self.query.any(results);
        self.query.only_false(&joined)
    }

    fn examine_unknown(
        &mut self,
        datum: &Datum,
        origin: &super::Origin,
        frozen: &FrozenValue,
        depth: usize,
        active: &mut BTreeSet<super::ObjectId>,
    ) -> TruthCondition {
        if matches!(self.mode, ContentsMode::Marker) {
            return TruthCondition::Unknown;
        }
        if let Some(derivation) = &origin.derivation
            && let Some(cond) =
                self.examine_unknown_derivation(datum, derivation, frozen, depth, active)
        {
            return cond;
        }
        if matches!(self.mode, ContentsMode::Action { .. })
            && std::ptr::eq(frozen.heap.as_ref(), self.live_heap.as_ref())
        {
            let structural = self.query.structural_json(frozen);
            if structural != TruthCondition::Unknown {
                return structural;
            }
        }
        if let Some(derivation) = &origin.derivation
            && let ValueOperation::Pick(keys) = &derivation.operation
        {
            let keys_clean = match self.mode {
                ContentsMode::Action { .. } => !keys.iter().any(|key| key.contains("{{")),
                ContentsMode::YamlEscape { .. } => !keys
                    .iter()
                    .any(|key| key.contains('\\') || key.contains('!')),
                ContentsMode::Marker => false,
                ContentsMode::Contained => {
                    keys.iter().all(|key| ValuePattern::is_contained_key(key))
                }
            };
            if keys_clean {
                return super::json_query::Fact::covered(
                    self,
                    &derivation.source,
                    true,
                    &BTreeSet::new(),
                    depth,
                    active,
                );
            }
        }
        TruthCondition::Unknown
    }

    fn examine_unknown_derivation(
        &mut self,
        datum: &Datum,
        derivation: &super::relationship::Derivation,
        frozen: &FrozenValue,
        depth: usize,
        active: &mut BTreeSet<super::ObjectId>,
    ) -> Option<TruthCondition> {
        match &derivation.operation {
            ValueOperation::SequenceParts(_) => Some(self.query.sequence_parts_contents(
                &derivation.source.value,
                frozen,
                self.live_heap,
                self.mode,
                depth,
                active,
            )),
            ValueOperation::MergedParts { post_heap } => Some(self.query.merged_parts_contents(
                derivation,
                &post_heap.0,
                frozen,
                self.live_heap,
                self.mode,
                depth,
                active,
            )),
            ValueOperation::JoinedParts {
                join_id: _,
                unknown_writes: _,
                input_path: _,
                layers: _,
            } => Some(self.examine_joined_parts(datum, derivation, frozen, depth, active)),
            ValueOperation::DecodedMember(decoder) => Some(match self.mode {
                ContentsMode::Action { .. } | ContentsMode::Contained => self.query.decoded_member(
                    self.mode,
                    (*decoder, &derivation.source),
                    (datum, self.live_heap),
                    depth,
                    active,
                ),
                ContentsMode::YamlEscape { .. } | ContentsMode::Marker => TruthCondition::Unknown,
            }),
            ValueOperation::Member(_) => self.query.member_container_contents(
                &derivation.source,
                self.live_heap,
                self.mode,
                depth,
                active,
            ),
            ValueOperation::SplitLiteral { separator: _ } => {
                let inner = match self.mode {
                    ContentsMode::Action { .. } => {
                        self.query
                            .string_input(&derivation.source, depth + 1)
                            .opener
                    }
                    ContentsMode::YamlEscape { .. } => self
                        .query
                        .yaml_escape_string_input(&derivation.source, depth + 1),
                    ContentsMode::Marker | ContentsMode::Contained => TruthCondition::Unknown,
                };
                Some(self.query.only_false(&inner))
            }
            ValueOperation::LoopActionFree {
                guard,
                yaml_escape_free,
                unknown_writes,
                preserved_collections: _,
            } => {
                let selected_guard = match self.mode {
                    ContentsMode::Action { .. } => Some(guard),
                    ContentsMode::YamlEscape { .. } => yaml_escape_free.as_ref(),
                    ContentsMode::Marker | ContentsMode::Contained => None,
                };
                if self.live_heap.unknown_writes == *unknown_writes
                    && let Some(loop_guard) = selected_guard
                    && let Some(clean) = self.query.loop_contents_free_guard(
                        loop_guard,
                        datum,
                        self.live_heap,
                        self.mode,
                        depth,
                        active,
                    )
                {
                    return Some(TruthCondition::from_subsets_with_memo(
                        Predicate::False,
                        clean,
                        false,
                        self.query.memo,
                    ));
                }
                Some(TruthCondition::Unknown)
            }
            _ => None,
        }
    }
}

fn is_yaml_flow_stable_text(text: &str) -> bool {
    text.bytes().all(|byte| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b' ' | b'.' | b'/' | b'-')
    })
}

fn yaml_escape_free_unknown_input(path: &helm_schema_core::ValuesPath) -> Predicate {
    Predicate::Or(vec![
        Predicate::from(Guard::Absent { path: path.clone() }),
        Predicate::from(Guard::MatchesValue {
            path: path.clone(),
            pattern: ValuePattern::YamlFlowStable.into(),
        }),
        Predicate::all(vec![
            Predicate::from(Guard::TypeIs {
                path: path.clone(),
                schema_type: "string".to_owned(),
            }),
            Predicate::from(Guard::MatchesPattern {
                path: path.clone(),
                pattern: YAML_ESCAPE_PATTERN.to_owned(),
                templated: false,
            })
            .negated(),
        ]),
    ])
}

fn is_unmodified_scalar_input_leaf(
    frozen: &FrozenValue,
    path: &helm_schema_core::ValuesPath,
) -> bool {
    !path
        .segments()
        .any(helm_schema_core::Segment::is_each_member)
        && !frozen.heap.store.has_unknown_write()
        && frozen.value.operation_preimage().is_none()
        && matches!(
            frozen.value.node.as_ref(),
            ValueNode::Leaf(Leaf {
                datum: Datum::Scalar { .. }
                    | Datum::Unknown(super::UnknownValue {
                        types: super::TypeCoverage::Scalar(_),
                        aliases: _,
                    }),
                origin: _,
            })
        )
}

fn scalar_input_clean_predicate(
    path: &helm_schema_core::ValuesPath,
    check: ScalarTextCheck,
    allow_absent_null: bool,
) -> Predicate {
    if check == ScalarTextCheck::Contained {
        // Express the scalar-and-contained domain with negated container guards so it never
        // introduces positive self-type guards (`TypeIs(number)` etc.) into conditional overlays.
        let mut parts = vec![
            Predicate::from(Guard::TypeIs {
                path: path.clone(),
                schema_type: "object".to_owned(),
            })
            .negated(),
            Predicate::from(Guard::TypeIs {
                path: path.clone(),
                schema_type: "array".to_owned(),
            })
            .negated(),
        ];
        if allow_absent_null {
            parts.push(Predicate::Or(vec![
                Predicate::from(Guard::Absent { path: path.clone() }),
                Predicate::from(Guard::MatchesValue {
                    path: path.clone(),
                    pattern: ValuePattern::Contained.into(),
                }),
            ]));
        } else {
            parts.push(Predicate::from(Guard::Absent { path: path.clone() }).negated());
            parts.push(
                Predicate::from(Guard::TypeIs {
                    path: path.clone(),
                    schema_type: "null".to_owned(),
                })
                .negated(),
            );
            parts.push(Predicate::from(Guard::MatchesValue {
                path: path.clone(),
                pattern: ValuePattern::Contained.into(),
            }));
        }
        return Predicate::all(parts);
    }
    let mut arms = Vec::with_capacity(if allow_absent_null { 5 } else { 3 });
    if allow_absent_null {
        arms.push(Predicate::from(Guard::Absent { path: path.clone() }));
        arms.push(Predicate::from(Guard::TypeIs {
            path: path.clone(),
            schema_type: "null".to_owned(),
        }));
    }
    arms.push(Predicate::from(Guard::TypeIs {
        path: path.clone(),
        schema_type: "boolean".to_owned(),
    }));
    arms.push(Predicate::from(Guard::TypeIs {
        path: path.clone(),
        schema_type: "number".to_owned(),
    }));
    arms.push(Predicate::all(vec![
        Predicate::from(Guard::TypeIs {
            path: path.clone(),
            schema_type: "string".to_owned(),
        }),
        scalar_string_clean_guard(check, path),
    ]));
    Predicate::Or(arms)
}

fn scalar_string_clean_guard(
    check: ScalarTextCheck,
    path: &helm_schema_core::ValuesPath,
) -> Predicate {
    match check {
        ScalarTextCheck::Marker => Predicate::from(Guard::MatchesPattern {
            path: path.clone(),
            pattern: HELM_MARKER_PATTERN.to_owned(),
            templated: false,
        })
        .negated(),
        ScalarTextCheck::Contained => Predicate::from(Guard::MatchesValue {
            path: path.clone(),
            pattern: ValuePattern::Contained.into(),
        }),
        ScalarTextCheck::DecodedScalar { .. } => Predicate::from(Guard::MatchesValue {
            path: path.clone(),
            pattern: ValuePattern::YamlFlowStable.into(),
        }),
    }
}

fn hir_contains_any(
    hir: &regex_syntax::hir::Hir,
    forbidden_ascii: &[u8],
    forbid_contained_ctl: bool,
) -> bool {
    use regex_syntax::hir::{Class, HirKind};
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) => false,
        HirKind::Literal(literal) => {
            let Ok(text) = std::str::from_utf8(&literal.0) else {
                return true;
            };
            text.chars().any(|ch| {
                (ch.is_ascii() && forbidden_ascii.contains(&(ch as u8)))
                    || (forbid_contained_ctl && ValuePattern::is_contained_forbidden_char(ch))
            })
        }
        HirKind::Class(Class::Unicode(class)) => class.iter().any(|range| {
            let (start, end) = (range.start(), range.end());
            forbidden_ascii
                .iter()
                .any(|&byte| start <= char::from(byte) && end >= char::from(byte))
                || (forbid_contained_ctl
                    && ((start <= '\u{9f}' && end >= '\u{7f}')
                        || (start <= '\u{2029}' && end >= '\u{2028}')
                        || (start <= '\u{ffff}' && end >= '\u{fffe}')))
        }),
        HirKind::Class(Class::Bytes(class)) => class.iter().any(|range| {
            let (start, end) = (range.start(), range.end());
            forbidden_ascii
                .iter()
                .any(|&byte| start <= byte && end >= byte)
                || (forbid_contained_ctl && end >= 0x7f)
        }),
        HirKind::Repetition(repetition) => {
            hir_contains_any(&repetition.sub, forbidden_ascii, forbid_contained_ctl)
        }
        HirKind::Capture(capture) => {
            hir_contains_any(&capture.sub, forbidden_ascii, forbid_contained_ctl)
        }
        HirKind::Concat(parts) | HirKind::Alternation(parts) => parts
            .iter()
            .any(|part| hir_contains_any(part, forbidden_ascii, forbid_contained_ctl)),
    }
}

pub(super) fn hir_excludes(
    pattern: &str,
    forbidden_ascii: &[u8],
    forbid_contained_ctl: bool,
) -> bool {
    regex_syntax::Parser::new()
        .parse(pattern)
        .is_ok_and(|hir| !hir_contains_any(&hir, forbidden_ascii, forbid_contained_ctl))
}

fn hir_first_char_excludes_node(hir: &regex_syntax::hir::Hir, forbidden_ascii: &[u8]) -> bool {
    use regex_syntax::hir::HirKind;
    if hir.properties().minimum_len().is_none_or(|len| len == 0) {
        return false;
    }
    match hir.kind() {
        HirKind::Capture(capture) => hir_first_char_excludes_node(&capture.sub, forbidden_ascii),
        HirKind::Alternation(alts) => {
            !alts.is_empty()
                && alts
                    .iter()
                    .all(|alt| hir_first_char_excludes_node(alt, forbidden_ascii))
        }
        HirKind::Concat(parts) => {
            for part in parts {
                if part.properties().minimum_len().is_some_and(|len| len > 0) {
                    return hir_first_char_excludes_node(part, forbidden_ascii);
                }
                if part.properties().maximum_len().is_none_or(|len| len > 0) {
                    return false;
                }
            }
            false
        }
        HirKind::Repetition(repetition) if repetition.min > 0 => {
            hir_first_char_excludes_node(&repetition.sub, forbidden_ascii)
        }
        _ => !hir_contains_any(hir, forbidden_ascii, false),
    }
}

pub(super) fn hir_first_char_excludes(pattern: &str, forbidden_ascii: &[u8]) -> bool {
    regex_syntax::Parser::new()
        .parse(pattern)
        .is_ok_and(|hir| hir_first_char_excludes_node(&hir, forbidden_ascii))
}

fn excludes_yaml_escape(pattern: &str) -> bool {
    hir_excludes(pattern, b"\\!", false)
}

fn refine_with_leaf_domain(value: &Value, shape: TextShape) -> TextShape {
    if let ValueNode::Leaf(Leaf {
        datum:
            Datum::Scalar {
                go_type: _,
                content:
                    Some(ScalarContent::StringDomain {
                        pattern,
                        min_bytes,
                        max_bytes,
                    }),
            },
        origin: _,
    }) = value.node.as_ref()
    {
        refine_text_shape_with_domain(shape, string_domain_shape(pattern, *min_bytes, *max_bytes))
    } else {
        shape
    }
}

fn refine_text_shape_with_domain(mut base: TextShape, domain: TextShape) -> TextShape {
    let pick = |current: TruthCondition, refined: TruthCondition| match refined {
        TruthCondition::Exact(pred) if pred == Predicate::True || pred == Predicate::False => {
            TruthCondition::Exact(pred)
        }
        _ => current,
    };
    base.opener = pick(base.opener, domain.opener);
    base.brace = pick(base.brace, domain.brace);
    base.starts = pick(base.starts, domain.starts);
    base.ends = pick(base.ends, domain.ends);
    base.empty = pick(base.empty, domain.empty);
    base
}

fn string_domain_shape(pattern: &str, min_bytes: usize, max_bytes: usize) -> TextShape {
    let mut shape = if excludes_brace(pattern) {
        TextShape::literal("host")
    } else {
        TextShape::unknown()
    };
    shape.empty = if min_bytes > 0 {
        truth(false)
    } else if max_bytes == 0 {
        truth(true)
    } else {
        TruthCondition::Unknown
    };
    shape
}

fn excludes_brace(pattern: &str) -> bool {
    hir_excludes(pattern, b"{", false)
}

fn excludes_marker(pattern: &str) -> bool {
    regex_syntax::Parser::new().parse(pattern).is_ok_and(|hir| {
        !hir_contains_any(&hir, b"<", false) || !hir_contains_any(&hir, b">", false)
    })
}

fn excludes_uncontained(pattern: &str) -> bool {
    excludes_marker(pattern) && hir_excludes(pattern, b"\n", true)
}

fn is_decoded_scalar_hazard_char(character: char, allow_bang: bool) -> bool {
    ValuePattern::is_contained_forbidden_char(character)
        || matches!(character, '<' | '\\' | '\r')
        || (!allow_bang && matches!(character, '!' | '|' | '>' | '\'' | '"'))
}

fn is_safe_decoded_replacement(text: &str) -> bool {
    text.bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'/' | b'-'))
}

fn excludes_decoded_scalar_hazard(pattern: &str, allow_bang: bool) -> bool {
    let forbidden: &[u8] = if allow_bang {
        b"\n\r<\\"
    } else {
        b"\n\r<\\!|>'\""
    };
    hir_excludes(pattern, forbidden, true)
}

fn value_cannot_start_space_or_lf(frozen: &FrozenValue) -> bool {
    if let Some(constant) = frozen.value.constant() {
        return match constant {
            helm_schema_core::GuardValue::String(text) => {
                !text.is_empty() && !text.starts_with(' ') && !text.starts_with('\n')
            }
            helm_schema_core::GuardValue::Bool(_)
            | helm_schema_core::GuardValue::Int(_)
            | helm_schema_core::GuardValue::Float(_) => true,
            helm_schema_core::GuardValue::Null => false,
        };
    }
    let ValueNode::Leaf(Leaf { datum, origin: _ }) = frozen.value.node.as_ref() else {
        return false;
    };
    match datum {
        Datum::Text(text) => match text.term() {
            TextTerm::Quote { value } => {
                super::text::quote_nil_condition(value) == Some(Predicate::False)
            }
            TextTerm::Yaml { .. } | TextTerm::Json { .. } => true,
            _ => false,
        },
        Datum::Scalar {
            go_type: super::ScalarType::String,
            content:
                Some(ScalarContent::StringDomain {
                    pattern,
                    min_bytes,
                    max_bytes: _,
                }),
        } => *min_bytes > 0 && hir_excludes(pattern, b" \n", false),
        Datum::Scalar {
            go_type:
                super::ScalarType::Bool
                | super::ScalarType::Int
                | super::ScalarType::Int64
                | super::ScalarType::Uint8
                | super::ScalarType::Uint64
                | super::ScalarType::Float64,
            content: _,
        } => true,
        _ => false,
    }
}

fn decoded_literal_contained(decoder: super::relationship::Decoder, text: &str) -> TruthCondition {
    use super::relationship::Decoder;
    use helm_schema_syntax::{HelmYamlDocument, HelmYamlError, helm_yaml_document};
    let parsed = match decoder {
        Decoder::YamlMap | Decoder::YamlSequence => match helm_yaml_document(text) {
            HelmYamlDocument::Decoded { value, unknown } if unknown.is_empty() => value,
            HelmYamlDocument::Failed(HelmYamlError::Rejected) => return truth(false),
            HelmYamlDocument::Decoded {
                value: _,
                unknown: _,
            }
            | HelmYamlDocument::Failed(_) => return TruthCondition::Unknown,
        },
        Decoder::JsonMap | Decoder::JsonSequence | Decoder::JsonValue => {
            let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
                return truth(false);
            };
            value
        }
    };
    if parsed.is_null() {
        return truth(false);
    }
    match decoder {
        Decoder::YamlMap | Decoder::JsonMap if !parsed.is_object() => truth(false),
        Decoder::YamlSequence | Decoder::JsonSequence if !parsed.is_array() => truth(false),
        Decoder::YamlMap
        | Decoder::JsonMap
        | Decoder::YamlSequence
        | Decoder::JsonSequence
        | Decoder::JsonValue => truth(ValuePattern::Contained.matches(&parsed) != Some(true)),
    }
}

fn is_known_non_byte_slice(value: &Value) -> bool {
    match value.node.as_ref() {
        ValueNode::Leaf(Leaf {
            datum: Datum::Strings(_),
            origin: _,
        }) => true,
        ValueNode::Leaf(Leaf {
            datum: Datum::Sequence(sequence),
            origin: _,
        }) => !sequence
            .storage
            .as_ref()
            .is_some_and(|storage| storage.is_bytes()),
        ValueNode::Leaf(_)
        | ValueNode::Select {
            decision: _,
            yes: _,
            no: _,
        } => false,
    }
}

/// Whether a `ValueOperation::Copy` result still matches its pre-copy source at `at_heap`.
pub(super) fn copy_value_unchanged(
    value: &Value,
    copy_source_heap: &super::HeapVersion,
    at_heap: &super::HeapVersion,
    budget: &mut usize,
) -> bool {
    let Some(next) = budget.checked_sub(1) else {
        return false;
    };
    *budget = next;
    match value.node.as_ref() {
        ValueNode::Select {
            decision: _,
            yes,
            no,
        } => {
            copy_value_unchanged(yes, copy_source_heap, at_heap, budget)
                && copy_value_unchanged(no, copy_source_heap, at_heap, budget)
        }
        ValueNode::Leaf(Leaf { datum, origin: _ }) => match datum {
            Datum::Text(_)
            | Datum::Scalar {
                go_type: _,
                content: _,
            }
            | Datum::Map {
                view: _,
                target: None,
            } => true,
            Datum::Map {
                view: _,
                target: Some(id),
            } => at_heap.deep_copy_object_unchanged(id, || {
                let Some(rem) = budget.checked_sub(1) else {
                    return false;
                };
                *budget = rem;
                true
            }),
            Datum::Unknown(unknown) => {
                if matches!(unknown.types, super::TypeCoverage::Scalar(_))
                    && unknown.aliases == super::Reach::empty()
                {
                    return true;
                }
                let super::Reach::Bounded(reach) = &unknown.aliases else {
                    return false;
                };
                if !reach.inputs.is_empty() || reach.objects.len() != 1 {
                    return false;
                }
                let Some(region) = reach.objects.iter().next() else {
                    return false;
                };
                !at_heap.store.has_unknown_write()
                    && at_heap.unknown_writes == copy_source_heap.unknown_writes
                    && matches!(
                        at_heap.borrowed_object(region),
                        Some(super::ObjectVersion {
                            data: super::ObjectData::Opaque { reachable },
                            multiplicity: super::Multiplicity::Singleton,
                            revision: _,
                        }) if *reachable == super::Reach::empty()
                    )
            }
            Datum::Sequence(sequence) => match &sequence.storage {
                None => true,
                Some(storage) if storage.is_bytes() => true,
                Some(_) => sequence.items().is_some_and(|items| {
                    items
                        .iter()
                        .all(|item| copy_value_unchanged(item, copy_source_heap, at_heap, budget))
                }),
            },
            Datum::Strings(_)
            | Datum::Slot {
                backing: _,
                index: _,
            } => false,
        },
    }
}

const ACTION_OPENER_PATTERN: &str = r"\{\{";
const HELM_MARKER_PATTERN: &str = "<no value>";
const JSON_DECODE_UNSAFE_PATTERN: &str = r"\{\{|\\u007[bB]";
const YAML_ESCAPE_PATTERN: &str = r"\\|!";
const UNCONTAINED_STRING_PATTERN: &str =
    "<no value>|[\u{7f}-\u{9f}\u{2028}\u{2029}\u{fffe}\u{ffff}]|^\\n|^ [^\\n]*\\n";

fn ends_with_marker_prefix(text: &str) -> bool {
    (1..HELM_MARKER_PATTERN.len()).any(|len| {
        HELM_MARKER_PATTERN
            .get(..len)
            .is_some_and(|prefix| text.ends_with(prefix))
    })
}

fn starts_with_marker_suffix(text: &str) -> bool {
    (1..HELM_MARKER_PATTERN.len()).any(|start| {
        HELM_MARKER_PATTERN
            .get(start..)
            .is_some_and(|suffix| text.starts_with(suffix))
    })
}

pub(super) fn is_action_free_member_input(
    predicate: &Predicate,
    member: &helm_schema_core::ValuesPath,
) -> bool {
    if predicate.node_work(512).is_none() {
        return false;
    }
    let action_free = Predicate::all(
        predicate
            .value_paths()
            .into_iter()
            .filter(|path| path == member || path.is_descendant_of(member))
            .map(|path| {
                Predicate::from(Guard::MatchesPattern {
                    path,
                    pattern: ACTION_OPENER_PATTERN.to_owned(),
                    templated: false,
                })
                .negated()
            })
            .collect(),
    );
    action_free.exactly_implies(predicate)
}

fn input_shape(path: &helm_schema_core::ValuesPath) -> TextShape {
    let matches = |pattern: &str| {
        TruthCondition::Exact(Predicate::from(Guard::MatchesPattern {
            path: path.clone(),
            pattern: pattern.to_owned(),
            templated: false,
        }))
    };
    TextShape {
        opener: matches(ACTION_OPENER_PATTERN),
        brace: matches(r"\{"),
        starts: matches(r"^\{"),
        ends: matches(r"\{$"),
        empty: TruthCondition::Exact(Predicate::from(Guard::Eq {
            path: path.clone(),
            value: helm_schema_core::GuardValue::String(String::new()),
        })),
        prefix: None,
    }
}
