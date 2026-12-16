//! Bounded text queries over canonical values and their frozen transforms.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use helm_schema_core::{Guard, Predicate, PredicateMemo, ValuePattern};

use super::relationship::{TextFormat, TextTransform, ValueOperation};
use super::scalar_value::{ScalarContent, TruthCondition};
use super::text::TextTerm;
use super::text_prefix::Prefix;
use super::{Coverage, Datum, FrozenValue, Leaf, State, TextBuffer, TextPart, Value, ValueNode};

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
    let mut query = Query {
        inputs: &inputs,
        memo: &state.heap.arena.predicate_memo,
        remaining: 512,
        prefix_only: false,
        objects: ahash::AHashMap::new(),
        strings: ahash::AHashMap::new(),
    };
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
    let mut query = Query {
        inputs: &inputs,
        memo: &state.heap.arena.predicate_memo,
        remaining: 512,
        prefix_only: false,
        objects: ahash::AHashMap::new(),
        strings: ahash::AHashMap::new(),
    };
    let frozen = FrozenValue::at(Rc::clone(&state.heap.version), value.clone());
    query.string(&frozen, 0).empty
}

/// A sufficient input predicate proving that no string serialized from `value` in `state` can
/// contain a Go template opener `{{`, or `None` when none can be proved within budget.
pub(super) fn action_free_contents(value: &Value, state: &State) -> Option<Predicate> {
    let inputs = state.heap.arena.input_objects.borrow();
    let mut query = Query {
        inputs: &inputs,
        memo: &state.heap.arena.predicate_memo,
        remaining: 2048,
        prefix_only: false,
        objects: ahash::AHashMap::new(),
        strings: ahash::AHashMap::new(),
    };
    let frozen = FrozenValue::at(Rc::clone(&state.heap.version), value.clone());
    let clean = state.heap.arena.predicate_memo.normalize(
        query
            .json(&frozen, 0, &mut BTreeSet::new())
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
            helm_schema_core::PredicateKind::Approximate { sound_subset, .. } => {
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
    let mut query = Query {
        inputs: &inputs,
        memo: &state.heap.arena.predicate_memo,
        remaining: 2048,
        prefix_only: false,
        objects: ahash::AHashMap::new(),
        strings: ahash::AHashMap::new(),
    };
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
    let mut query = Query {
        inputs,
        memo,
        remaining: (*remaining).min(2048),
        prefix_only: false,
        objects: ahash::AHashMap::new(),
        strings: ahash::AHashMap::new(),
    };
    let initial = query.remaining;
    let condition = query.string(value, 0).opener;
    *remaining = remaining.saturating_sub(initial - query.remaining);
    condition.when_false_with_memo(memo)
}

/// The edited prefix of a text that continues after `value`: the edits see an unfinished text,
/// so an affix that may reach into the continuation is not applied.
pub(super) fn leading_prefix(
    value: &FrozenValue,
    transforms: &[TextTransform],
    remaining: &mut usize,
) -> String {
    let mut query = Query {
        inputs: &BTreeMap::default(),
        memo: &PredicateMemo::default(),
        remaining: *remaining,
        prefix_only: true,
        objects: ahash::AHashMap::new(),
        strings: ahash::AHashMap::new(),
    };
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
    let mut query = Query {
        inputs: &BTreeMap::default(),
        memo: &PredicateMemo::default(),
        remaining: *remaining,
        prefix_only: true,
        objects: ahash::AHashMap::new(),
        strings: ahash::AHashMap::new(),
    };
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

struct Query<'a> {
    inputs: &'a std::collections::BTreeMap<helm_schema_core::ValuesPath, super::InputBacking>,
    memo: &'a helm_schema_core::PredicateMemo,
    remaining: usize,
    prefix_only: bool,
    /// Whether each object's serialized contents hold an opener, by heap version and object:
    /// merge layers and choices reach one object along many paths.
    objects: ahash::AHashMap<(*const super::HeapVersion, super::ObjectId), TruthCondition>,
    /// Memoized text shapes by `(value node, heap version, formatted)` with owned `Rc` handles
    /// so shared DAG branches (e.g. repeated `tpl`/`Select`/`Capture` subtrees) are evaluated once
    /// without pointer reuse.
    strings: StringShapeMemo,
}

impl Query<'_> {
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
        if !self.prefix_only && depth >= 64 || self.remaining == 0 {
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

    fn choose(
        &self,
        decision: &super::FrozenTest,
        yes: TruthCondition,
        no: TruthCondition,
    ) -> TruthCondition {
        if yes == no {
            return yes;
        }
        let selected = match decision.coverage {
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
        };
        self.any([
            self.all([selected.clone(), yes]),
            self.all([selected.negated_with_memo(self.memo), no]),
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
        TextShape {
            opener: self.choose(decision, yes_opener, no_opener),
            brace: self.choose(decision, yes_brace, no_brace),
            starts: self.choose(decision, yes_starts, no_starts),
            ends: self.choose(decision, yes_ends, no_ends),
            empty: self.choose(decision, yes_empty, no_empty),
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
            let shape = if let Some(contents) = self.selected_contents(frozen, depth) {
                TextShape {
                    opener: contents,
                    ..TextShape::unknown()
                }
            } else {
                self.string_node(frozen, depth)
            };
            if self.remaining > 0 && depth < 48 {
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
        if let Some(contents) = self.selected_contents(frozen, depth) {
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
        if let Some(derivation) = value.operation_preimage()
            && let Some(shape) = self.derived_string(derivation, depth)
        {
            return if self.prefix_only {
                shape
            } else {
                refine_with_leaf_domain(value, shape)
            };
        }
        let ValueNode::Leaf(Leaf { datum, origin }) = value.node.as_ref() else {
            return TextShape::unknown();
        };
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
            | Datum::Map { view: _, target: _ } => {
                if frozen.go_type() == super::kinds::GoType::String {
                    value
                        .identity()
                        .map_or_else(TextShape::unknown, input_shape)
                } else {
                    TextShape::unknown()
                }
            }

            Datum::Sequence(_)
            | Datum::Strings(_)
            | Datum::Slot {
                backing: _,
                index: _,
            } => TextShape::unknown(),
        }
    }

    fn derived_string(
        &mut self,
        derivation: &super::relationship::Derivation,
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
            | ValueOperation::Descriptor { kind_only: _ } => {
                return Some(TextShape::literal("number"));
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
            | ValueOperation::SequenceParts
            | ValueOperation::LoopActionFree {
                guard: _,
                unknown_writes: _,
                preserved_collections: _,
            } => {}
        }
        None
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
        if self.remaining > 0 && depth < 48 {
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
            shape.opener = self.json(source, depth, &mut BTreeSet::new());
        }
        match source.go_type() {
            super::kinds::GoType::Map
            | super::kinds::GoType::Slice
            | super::kinds::GoType::Bool
            | super::kinds::GoType::Nil
            | super::kinds::GoType::Int
            | super::kinds::GoType::Int64
            | super::kinds::GoType::Uint64
            | super::kinds::GoType::Float64 => {
                // Go `fmt.Sprint` formats maps as `map[...]`, slices as `[...]`, nil as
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
                let mut shape = self.buffer(graph, depth + 1, *strip_marker);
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
            // A template program with no `{{` action opener renders verbatim, so its
            // output cannot contain `{{` (and cannot contain `{` when the source has none).
            let source_no_opener = source_shape.opener.when_false_with_memo(self.memo);
            shape.opener = add_false_subset(shape.opener, source_no_opener, self.memo);
            let source_no_brace = source_shape.brace.when_false_with_memo(self.memo);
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

    fn selected_contents(&mut self, value: &FrozenValue, depth: usize) -> Option<TruthCondition> {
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
                            let clean = Predicate::Or(vec![
                                Predicate::from(Guard::Absent { path: path.clone() }),
                                Predicate::from(Guard::MatchesValue {
                                    path: path.clone(),
                                    pattern: ValuePattern::TemplateActionFree.into(),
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
                    let present = FrozenValue::at(Rc::clone(&value.heap), source.value.clone());
                    let contents = self.json(&present, depth + 1, &mut BTreeSet::new());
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

    fn original_path_unchanged(
        &mut self,
        path: &helm_schema_core::ValuesPath,
        heap: &super::HeapVersion,
    ) -> bool {
        let inputs = self.inputs;
        let mut query =
            super::relationship::RelationshipQuery::new(inputs, self.memo, self.remaining);
        let unchanged = query.original_unchanged(path, heap);
        self.remaining = self.remaining.saturating_sub(query.work());
        unchanged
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
            unknown_writes,
            preserved_collections: _,
        } = &derivation.operation
        else {
            return None;
        };
        if heap.unknown_writes != *unknown_writes {
            return None;
        }
        let clean = self.loop_action_free_guard(guard, datum, heap, depth)?;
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

    fn loop_action_free_guard(
        &mut self,
        guard: &Predicate,
        datum: &Datum,
        heap: &Rc<super::HeapVersion>,
        depth: usize,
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
            let mut member = path.clone();
            member.push_each_member();
            if !self.original_path_unchanged(path, heap)
                || heap.member_input_may_be_written(
                    &member,
                    super::heap_snapshot::MemberRead::Contents,
                )
            {
                return None;
            }
        }
        let mut guards = vec![guard.clone()];
        for object in &reach.objects {
            let storage = heap.object(object)?;
            let live = match &storage.data {
                super::ObjectData::Map { .. } => Value::leaf(Datum::Map {
                    view: super::MapType::Interface,
                    target: Some(object.clone()),
                }),
                super::ObjectData::Strings(slots) => Value::sequence(slots.clone()),
                super::ObjectData::Widened { .. } | super::ObjectData::Opaque { .. } => {
                    return None;
                }
            };
            let frozen = FrozenValue::at(Rc::clone(heap), live);
            let clean = self
                .json(&frozen, depth + 1, &mut BTreeSet::new())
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
        if self.remaining > 0 && depth < 48 {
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
            .json(&frozen, depth + 1, &mut BTreeSet::new())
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
            ValueOperation::SequenceParts => std::ops::ControlFlow::Break(self.modulo_collection(
                &derivation.source.value,
                target,
                depth + 1,
                seen,
            )),
            ValueOperation::Copy => std::ops::ControlFlow::Break(self.modulo_collection(
                &derivation.source.value,
                ModuloTarget {
                    heap: &derivation.source.heap,
                    collection,
                },
                depth + 1,
                seen,
            )),
            ValueOperation::LoopActionFree {
                guard: _,
                unknown_writes,
                preserved_collections,
            } if heap.unknown_writes == *unknown_writes
                && let Some(rest) = preserved_collections.get(collection) =>
            {
                let combined = self
                    .loop_action_free_guard(rest, datum, heap, depth)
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
                        } => Some(Predicate::True),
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
        TextShape {
            opener,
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
                    let yes = self.buffer(yes, depth + 1, strip_marker);
                    let no = self.buffer(no, depth + 1, strip_marker);
                    self.select(decision, yes, no)
                }
                TextPart::Unknown(_) | TextPart::Repeat(_) => TextShape::unknown(),
            };
            shape = self.concatenate(shape, next);
            if self.prefix_only && shape.prefix.as_ref().is_none_or(|prefix| !prefix.complete) {
                break;
            }
        }
        shape
    }

    fn json(
        &mut self,
        frozen: &FrozenValue,
        depth: usize,
        active: &mut BTreeSet<super::ObjectId>,
    ) -> TruthCondition {
        super::json_query::value(
            &frozen.value,
            &super::json_query::HeapRef::Shared(&frozen.heap),
            depth,
            active,
            &mut ActionContents {
                query: self,
                live_heap: &frozen.heap,
            },
        )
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

struct ActionContents<'query, 'inputs, 'heap> {
    query: &'query mut Query<'inputs>,
    live_heap: &'heap Rc<super::HeapVersion>,
}

impl super::json_query::Fact for ActionContents<'_, '_, '_> {
    type Output = TruthCondition;
    fn covered(
        &mut self,
        source: &FrozenValue,
        shallow: bool,
        excluded: &BTreeSet<String>,
        depth: usize,
        active: &mut BTreeSet<super::ObjectId>,
    ) -> TruthCondition {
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
                &mut ActionContents {
                    query: self.query,
                    live_heap: &source.heap,
                },
            )
        };
        self.query.only_false(&contents)
    }
    fn remembered(
        &self,
        heap: &super::HeapVersion,
        object: &super::ObjectId,
    ) -> Option<TruthCondition> {
        if !std::ptr::eq(heap, self.live_heap.as_ref()) {
            return None;
        }
        self.query
            .objects
            .get(&(std::ptr::from_ref(heap), object.clone()))
            .cloned()
    }
    fn remember(
        &mut self,
        heap: &super::HeapVersion,
        object: &super::ObjectId,
        output: &TruthCondition,
    ) {
        if !std::ptr::eq(heap, self.live_heap.as_ref()) {
            return;
        }
        self.query
            .objects
            .insert((std::ptr::from_ref(heap), object.clone()), output.clone());
    }
    fn covered_input(
        &mut self,
        path: &helm_schema_core::ValuesPath,
        decoded: bool,
        heap: &super::HeapVersion,
        excluded: &BTreeSet<String>,
        own_fields: &BTreeSet<String>,
    ) -> TruthCondition {
        if !decoded {
            let written = if std::ptr::eq(heap, self.live_heap.as_ref()) {
                let mut combined = excluded.clone();
                combined.extend(own_fields.iter().cloned());
                self.live_heap.input_members_may_be_written(path, &combined)
            } else {
                self.live_heap.input_members_may_be_written(path, excluded)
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
                    pattern: ValuePattern::TemplateActionFree.into(),
                }),
            ])
            .negated(),
        );
        self.query.only_false(&contents)
    }
    fn charge(&mut self, depth: usize) -> bool {
        self.query.charge(depth)
    }
    fn unknown(&self) -> TruthCondition {
        TruthCondition::Unknown
    }
    fn key(&self, key: &str) -> TruthCondition {
        truth(key.contains("{{"))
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
    ) -> Option<TruthCondition> {
        let ValueNode::Leaf(Leaf { datum, origin }) = value.node.as_ref() else {
            return None;
        };
        let heap = heap.shared()?;
        let live_frozen = FrozenValue::at(Rc::clone(self.live_heap), value.clone());
        if let Some(contents) = self.query.selected_contents(&live_frozen, depth) {
            return Some(contents);
        }
        let frozen = FrozenValue::at(Rc::clone(heap), value.clone());
        if let Some(path) = value.identity()
            && !self.live_heap.input_members_may_be_written(path, excluded)
            && self.query.original_input(&frozen)
        {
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
            return Some(if excluded.is_empty() {
                exact
            } else {
                self.query.only_false(&exact)
            });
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
            }) => Some(self.query.string(&frozen, depth + 1).opener),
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
                Some(truth(false))
            }
            Datum::Slot {
                backing: _,
                index: _,
            }
            | Datum::Unknown(_) => Some(self.examine_unknown(datum, origin, &frozen, depth)),
            Datum::Map {
                view: _,
                target: Some(_),
            }
            | Datum::Sequence(_)
            | Datum::Strings(_) => None,
        }
    }
}

impl ActionContents<'_, '_, '_> {
    fn examine_unknown(
        &mut self,
        datum: &Datum,
        origin: &super::Origin,
        frozen: &FrozenValue,
        depth: usize,
    ) -> TruthCondition {
        if let Some(derivation) = &origin.derivation
            && derivation.operation == ValueOperation::SequenceParts
        {
            let present =
                FrozenValue::at(Rc::clone(self.live_heap), derivation.source.value.clone());
            let contents = self.query.json(&present, depth + 1, &mut BTreeSet::new());
            return self.query.only_false(&contents);
        }
        if let Some(derivation) = &origin.derivation
            && let ValueOperation::LoopActionFree {
                guard,
                unknown_writes,
                preserved_collections: _,
            } = &derivation.operation
        {
            if self.live_heap.unknown_writes == *unknown_writes
                && let Some(clean) =
                    self.query
                        .loop_action_free_guard(guard, datum, self.live_heap, depth)
            {
                return TruthCondition::from_subsets_with_memo(
                    Predicate::False,
                    clean,
                    false,
                    self.query.memo,
                );
            }
            return TruthCondition::Unknown;
        }
        if std::ptr::eq(frozen.heap.as_ref(), self.live_heap.as_ref()) {
            let structural = self.query.structural_json(frozen);
            if structural != TruthCondition::Unknown {
                return structural;
            }
        }
        if let Some(derivation) = &origin.derivation
            && let ValueOperation::Pick(keys) = &derivation.operation
            && !keys.iter().any(|key| key.contains("{{"))
        {
            return super::json_query::Fact::covered(
                self,
                &derivation.source,
                true,
                &BTreeSet::new(),
                depth,
                &mut BTreeSet::new(),
            );
        }
        TruthCondition::Unknown
    }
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
    use regex_syntax::hir::{Class, Hir, HirKind};
    fn contains(hir: &Hir) -> bool {
        match hir.kind() {
            HirKind::Empty | HirKind::Look(_) => false,
            HirKind::Literal(literal) => literal.0.contains(&b'{'),
            HirKind::Class(Class::Unicode(class)) => class
                .iter()
                .any(|range| range.start() <= '{' && range.end() >= '{'),
            HirKind::Class(Class::Bytes(class)) => class
                .iter()
                .any(|range| range.start() <= b'{' && range.end() >= b'{'),
            HirKind::Repetition(repetition) => contains(&repetition.sub),
            HirKind::Capture(capture) => contains(&capture.sub),
            HirKind::Concat(parts) | HirKind::Alternation(parts) => parts.iter().any(contains),
        }
    }
    regex_syntax::Parser::new()
        .parse(pattern)
        .is_ok_and(|hir| !contains(&hir))
}

const ACTION_OPENER_PATTERN: &str = r"\{\{";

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
