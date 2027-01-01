//! The member a merged map holds at every key it has not written (ADR 0072 §4).
//!
//! Sprig's `merge` and `mergeOverwrite` run dario.cat/mergo v1.0.1 (`merge.go:58-166`), which
//! decides a key from whether each layer's member there is absent, nil, empty, a map or something
//! else. The wildcard read [`super::State::selected_payload_member`] returns that decision as a
//! choice tree over the layers' members, the same for every key. Evaluated on every tuple of
//! member classes, the tree is a finite table; nothing here restates mergo's rule.
//!
//! A fact about some or every member of the merged map projects through the table onto two
//! statements about each input map `S`, both expressible in draft-07:
//!
//! - `Some(S, W)`: `S` is a map holding a member whose class is in `W`;
//! - `All(S, D)`: every member of `S` has its class in `D`, which a non-map and a map without
//!   members both satisfy.
//!
//! The projection gives a lower bound that implies the fact and an upper bound the fact implies.
//! A relation between the same dynamic key in two maps has no finite schema that keeps every
//! shadowed document Helm renders, so the lower bound leaves it out and accepts.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use ahash::{AHashMap, AHashSet};
use helm_schema_core::{
    Guard, GuardValue, Predicate, PredicateKind, ValueLiteral, ValuePattern, ValuesPath,
};

use super::{Datum, FrozenTest, Leaf, TypeCoverage, Value, ValueNode};

/// What one merge layer holds at a key, as far as mergo and a YAML sink can tell. The classes
/// partition every member state, absence included.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MemberClass {
    Absent,
    Null,
    EmptyString,
    String,
    /// `false`, `0` or `0.0`.
    Zero,
    /// `true` or a non-zero number.
    Scalar,
    EmptyList,
    List,
    EmptyMap,
    Map,
}

const CLASSES: [MemberClass; 10] = [
    MemberClass::Absent,
    MemberClass::Null,
    MemberClass::EmptyString,
    MemberClass::String,
    MemberClass::Zero,
    MemberClass::Scalar,
    MemberClass::EmptyList,
    MemberClass::List,
    MemberClass::EmptyMap,
    MemberClass::Map,
];

/// Class tuples one table holds at most, over every key-independent context. Past it the member
/// is unknown.
const MAX_TUPLES: usize = 4096;

/// Assignments of the key-independent decisions one table splits on at most. Past it the member
/// is unknown.
const MAX_CONTEXTS: usize = 64;

/// Node visits one capped member tree evaluation may take before widening remaining layers.
const MAX_CAPPED_WORK: usize = 65_536;

impl MemberClass {
    fn bit(self) -> u16 {
        match self {
            Self::Absent => 1,
            Self::Null => 1 << 1,
            Self::EmptyString => 1 << 2,
            Self::String => 1 << 3,
            Self::Zero => 1 << 4,
            Self::Scalar => 1 << 5,
            Self::EmptyList => 1 << 6,
            Self::List => 1 << 7,
            Self::EmptyMap => 1 << 8,
            Self::Map => 1 << 9,
        }
    }

    /// Go template truthiness, which mergo's emptiness test agrees with.
    fn truthy(self) -> bool {
        match self {
            Self::String | Self::Scalar | Self::List | Self::Map => true,
            Self::Absent
            | Self::Null
            | Self::EmptyString
            | Self::Zero
            | Self::EmptyList
            | Self::EmptyMap => false,
        }
    }

    /// Whether a member of this class has JSON type `schema_type`; `None` where the class holds
    /// values of several types.
    fn type_is(self, schema_type: &str) -> Option<bool> {
        let (classes, ambiguous): (&[Self], &[Self]) = match schema_type {
            "object" => (&[Self::EmptyMap, Self::Map], &[]),
            "array" => (&[Self::EmptyList, Self::List], &[]),
            "string" => (&[Self::EmptyString, Self::String], &[]),
            "null" => (&[Self::Null], &[Self::Absent]),
            "boolean" | "number" | "integer" => (&[], &[Self::Zero, Self::Scalar]),
            _ => (&[], &[]),
        };
        if ambiguous.contains(&self) {
            None
        } else {
            Some(classes.contains(&self))
        }
    }
}

/// A set of member classes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Classes(u16);

impl Classes {
    const NONE: Self = Self(0);
    const ALL: Self = Self(0x3ff);
    const ABSENT: Self = Self(1);
    /// Every class a present member can have.
    pub(crate) const PRESENT: Self = Self(0x3fe);
    /// The members a metadata map decodes: absent, null or a string.
    pub(crate) const STRING_OR_NULL: Self = Self(0b1111);

    fn of(class: MemberClass) -> Self {
        Self(class.bit())
    }

    fn contains(self, class: MemberClass) -> bool {
        self.0 & class.bit() != 0
    }

    fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    fn includes(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    fn present(self) -> Self {
        Self(self.0 & Self::PRESENT.0)
    }

    fn complement(self) -> Self {
        Self(!self.0 & Self::ALL.0)
    }

    fn iter(self) -> impl Iterator<Item = MemberClass> {
        CLASSES
            .into_iter()
            .filter(move |class| self.contains(*class))
    }

    /// The pattern a present member matches exactly when its class is in this set.
    fn pattern(self) -> ValuePattern {
        let direct = self.present().parts();
        let inverse = self.complement().present().parts();
        if inverse.len() < direct.len() {
            return match <[ValuePattern; 1]>::try_from(inverse) {
                Ok([single]) => ValuePattern::Not(Box::new(single)),
                Err(inverse) if inverse.is_empty() => ValuePattern::Any,
                Err(inverse) => ValuePattern::Not(Box::new(ValuePattern::AnyOf(inverse))),
            };
        }
        match <[ValuePattern; 1]>::try_from(direct) {
            Ok([single]) => single,
            Err(direct) => ValuePattern::AnyOf(direct),
        }
    }

    /// The disjuncts of this set's present classes, pairing a class with its empty form.
    fn parts(self) -> Vec<ValuePattern> {
        let literal = |value| ValuePattern::Literal(ValueLiteral::Scalar(value));
        let any_array = || ValuePattern::Array {
            prefix: Vec::new(),
            items: Some(Box::new(ValuePattern::Any)),
        };
        let any_object = || ValuePattern::Object {
            keys: Box::new(ValuePattern::Any),
            values: Box::new(ValuePattern::Any),
        };
        let any_string = || {
            ValuePattern::Not(Box::new(ValuePattern::AnyOf(vec![
                ValuePattern::Scalar,
                any_array(),
                any_object(),
            ])))
        };
        let zero = || {
            ValuePattern::AnyOf(vec![
                literal(GuardValue::Bool(false)),
                literal(GuardValue::Int(0)),
            ])
        };
        let not = |pattern| ValuePattern::Not(Box::new(pattern));
        let pair = |empty: MemberClass, full: MemberClass, both, only_empty, only_full| match (
            self.contains(empty),
            self.contains(full),
        ) {
            (true, true) => Some(both),
            (true, false) => Some(only_empty),
            (false, true) => Some(only_full),
            (false, false) => None,
        };
        let mut parts = Vec::new();
        if self.contains(MemberClass::Null) {
            parts.push(ValuePattern::Null);
        }
        parts.extend(pair(
            MemberClass::EmptyString,
            MemberClass::String,
            any_string(),
            literal(GuardValue::String(String::new())),
            ValuePattern::AllOf(vec![
                any_string(),
                not(literal(GuardValue::String(String::new()))),
            ]),
        ));
        parts.extend(pair(
            MemberClass::Zero,
            MemberClass::Scalar,
            ValuePattern::AllOf(vec![ValuePattern::Scalar, not(ValuePattern::Null)]),
            zero(),
            ValuePattern::AllOf(vec![
                ValuePattern::Scalar,
                not(ValuePattern::Null),
                not(zero()),
            ]),
        ));
        parts.extend(pair(
            MemberClass::EmptyList,
            MemberClass::List,
            any_array(),
            ValuePattern::Literal(ValueLiteral::Array(Vec::new())),
            ValuePattern::Contains(Box::new(ValuePattern::Any)),
        ));
        parts.extend(pair(
            MemberClass::EmptyMap,
            MemberClass::Map,
            any_object(),
            ValuePattern::Literal(ValueLiteral::Object(BTreeMap::new())),
            ValuePattern::AllOf(vec![
                any_object(),
                not(ValuePattern::Literal(ValueLiteral::Object(BTreeMap::new()))),
            ]),
        ));
        parts
    }
}

/// A fact with sound bounds: it holds wherever `must` does and nowhere outside `may`.
#[derive(Clone, Debug)]
pub(crate) struct Bounds {
    pub(crate) must: Predicate,
    pub(crate) may: Predicate,
}

/// A sufficient condition for the selected arm to establish a fact.
pub(super) fn combine_select_guards(
    decision: &FrozenTest,
    yes: Predicate,
    no: Predicate,
) -> Predicate {
    select_proof(
        decision.coverage,
        decision.certified_guards(),
        yes,
        no,
        std::convert::identity,
    )
}

/// Only a union needs normalization. A single proof keeps its existing form.
pub(super) fn select_proof(
    coverage: super::Coverage,
    guards: Option<[&Predicate; 2]>,
    yes: Predicate,
    no: Predicate,
    normalize_union: impl FnOnce(Predicate) -> Predicate,
) -> Predicate {
    if yes == no {
        return yes;
    }
    let Some([on, off]) = guards else {
        return if yes == Predicate::False || no == Predicate::False {
            Predicate::False
        } else {
            Predicate::all(vec![yes, no])
        };
    };
    if yes == Predicate::False {
        return Predicate::all(vec![off.clone(), no]);
    }
    if no == Predicate::False {
        return Predicate::all(vec![on.clone(), yes]);
    }
    let mut guards = Vec::new();
    // A shared fact survives even where neither outcome is certified.
    if coverage != super::Coverage::Exact {
        guards.push(Predicate::all(vec![yes.clone(), no.clone()]));
    }
    guards.push(Predicate::all(vec![on.clone(), yes]));
    guards.push(Predicate::all(vec![off.clone(), no]));
    normalize_union(Predicate::Or(guards))
}

/// A missing key supplies no proof.
/// A key proved on both sides survives an unknown test.
pub(super) fn select_facts<K: Ord>(
    decision: &FrozenTest,
    [yes, mut no]: [BTreeMap<K, Predicate>; 2],
    normalize: impl Fn(Predicate) -> Predicate,
) -> BTreeMap<K, Predicate> {
    if yes == no {
        return yes;
    }
    let guards = decision.certified_guards();
    let mut result = BTreeMap::new();
    let mut select = |key, on, off| {
        let proof = select_proof(decision.coverage, guards, on, off, &normalize);
        if proof != Predicate::False {
            result.insert(key, proof);
        }
    };
    for (key, on) in yes {
        let off = no.remove(&key).unwrap_or(Predicate::False);
        select(key, on, off);
    }
    for (key, off) in no {
        select(key, Predicate::False, off);
    }
    result
}

impl Bounds {
    pub(super) fn select(decision: &FrozenTest, yes: Self, no: Self) -> Self {
        Self {
            must: combine_select_guards(decision, yes.must, no.must).normalize_boolean(),
            may: combine_select_guards(decision, yes.may.negated(), no.may.negated())
                .negated()
                .normalize_boolean(),
        }
    }

    pub(crate) fn exact(predicate: Predicate) -> Self {
        Self {
            must: predicate.clone(),
            may: predicate,
        }
    }

    pub(crate) fn decided(holds: bool) -> Self {
        Self::exact(if holds {
            Predicate::True
        } else {
            Predicate::False
        })
    }

    pub(crate) fn unknown() -> Self {
        Self {
            must: Predicate::False,
            may: Predicate::True,
        }
    }

    pub(crate) fn all(parts: Vec<Self>) -> Self {
        let (must, may) = parts
            .into_iter()
            .map(|Self { must, may }| (must, may))
            .unzip();
        Self {
            must: Predicate::all(must),
            may: Predicate::all(may),
        }
    }

    pub(crate) fn any(parts: Vec<Self>) -> Self {
        let (must, may) = parts
            .into_iter()
            .map(|Self { must, may }| (must, may))
            .unzip();
        Self {
            must: any(must),
            may: any(may),
        }
    }
}

impl std::ops::Not for Bounds {
    type Output = Self;

    fn not(self) -> Self {
        let Self { must, may } = self;
        Self {
            must: may.negated(),
            may: must.negated(),
        }
    }
}

fn any(mut predicates: Vec<Predicate>) -> Predicate {
    match predicates.len() {
        0 => Predicate::False,
        1 => predicates.pop().unwrap_or(Predicate::False),
        _ => Predicate::Or(predicates),
    }
}

/// What the merged map holds at a key, for one tuple of layer classes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyOutcome {
    /// The member of this layer, unchanged; absent where the layer lacks the key.
    Input(usize),
    Absent,
    /// The deep merge of two maps: a map.
    Deep,
    Unknown,
}

/// The known layer classes for one member evaluation: either a full tuple or one layer while
/// every other layer is unknown.
#[derive(Clone, Copy)]
enum LayerClasses<'t> {
    All(&'t [MemberClass]),
    One { layer: usize, class: MemberClass },
}

impl LayerClasses<'_> {
    fn get(self, index: usize) -> Option<MemberClass> {
        match self {
            Self::All(classes) => classes.get(index).copied(),
            Self::One { layer, class } => (layer == index).then_some(class),
        }
    }
}

/// The merged member at one key, as a fact sees it.
pub(crate) struct MergedKey<'t> {
    outcome: KeyOutcome,
    classes: LayerClasses<'t>,
}

impl MergedKey<'_> {
    /// Whether the merged member's class lies in `classes`, where the table decides it.
    pub(crate) fn is_in(&self, classes: Classes) -> Option<bool> {
        let possible = match self.outcome {
            KeyOutcome::Input(layer) => Classes::of(self.classes.get(layer)?),
            KeyOutcome::Absent => Classes::ABSENT,
            KeyOutcome::Deep => {
                Classes::of(MemberClass::EmptyMap).union(Classes::of(MemberClass::Map))
            }
            KeyOutcome::Unknown => return None,
        };
        if classes.includes(possible) {
            Some(true)
        } else if classes.0 & possible.0 == 0 {
            Some(false)
        } else {
            None
        }
    }

    /// Whether the merged member is `layer`'s own member, absence included.
    fn reads_layer(&self, layer: usize) -> Option<bool> {
        let absent_here = |index: usize| {
            self.classes
                .get(index)
                .map(|class| class == MemberClass::Absent)
        };
        let merged_absent = match self.outcome {
            KeyOutcome::Input(index) if index == layer => return Some(true),
            KeyOutcome::Input(index) => absent_here(index)?,
            KeyOutcome::Absent => true,
            KeyOutcome::Deep => false,
            KeyOutcome::Unknown => return None,
        };
        let layer_absent = absent_here(layer)?;
        if merged_absent {
            Some(layer_absent)
        } else {
            // Both hold the key; another layer's member or a deep merge may still be equal.
            layer_absent.then_some(false)
        }
    }
}

/// One input map of the merge.
#[derive(Debug)]
struct MergeInput {
    path: ValuesPath,
    /// Where this layer supplies the wildcard key unchanged, over member wildcard paths.
    selection: Predicate,
    /// Whether the member tree reads this layer's member as a leaf.
    leaf: bool,
}

/// One feasible assignment of the decisions that do not depend on the key: a merge under `if`,
/// a layer chosen by `default (dict) X`.
struct MergeContext {
    /// The outcome of each such decision, by decision id.
    taken: Vec<(u64, bool)>,
    /// Where the assignment holds.
    must: Predicate,
    /// Where it may hold.
    may: Predicate,
}

struct MemberTable {
    /// The layer classes of each tuple, in tuple order.
    tuples: Vec<Vec<MemberClass>>,
    /// The outcome per tuple, for each context in order.
    outcomes: Vec<Vec<KeyOutcome>>,
}

/// The member a merged map holds at any key it has not written: one function of the layers'
/// members at that key, the same for every key.
pub(crate) struct MergedMember {
    /// The wildcard member, as [`super::State::selected_payload_member`] reads it.
    member: Value,
    layers: Vec<MergeInput>,
    /// Whether every layer still holds its input members.
    pristine: bool,
    /// The feasible key-independent contexts; `None` past their bound.
    contexts: Option<Vec<MergeContext>>,
    table: OnceCell<Option<MemberTable>>,
}

impl std::fmt::Debug for MergedMember {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MergedMember")
            .field("layers", &self.layers)
            .field("pristine", &self.pristine)
            .finish_non_exhaustive()
    }
}

/// Two merged members are the same only when they are one query result.
impl PartialEq for MergedMember {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl Eq for MergedMember {}

impl MergedMember {
    /// Reads the layers of `member` and where each supplies the key unchanged.
    pub(super) fn new(
        member: Value,
        mut normalize: impl FnMut(Predicate) -> Predicate,
        mut charge: impl FnMut() -> bool,
        mut pristine: impl FnMut(&ValuesPath) -> bool,
    ) -> Self {
        let mut pending = vec![(Predicate::True, &member)];
        let mut selections = BTreeMap::<ValuesPath, Vec<Predicate>>::new();
        let mut tested = BTreeSet::new();
        while let Some((guard, value)) = pending.pop() {
            if !charge() {
                break;
            }
            match value.node.as_ref() {
                ValueNode::Select { decision, yes, no } => {
                    if let Some([on, off]) = decision.certified_guards() {
                        for path in on.value_paths().into_iter().chain(off.value_paths()) {
                            if let Some(source) = path.item_parent() {
                                tested.insert(source);
                            }
                        }
                        for (arm, outcome) in [(yes, on), (no, off)] {
                            let condition =
                                normalize(Predicate::all(vec![guard.clone(), outcome.clone()]));
                            if condition != Predicate::False {
                                pending.push((condition, arm));
                            }
                        }
                    }
                }
                ValueNode::Leaf(_) => {
                    if let Some(source) = value.identity().and_then(ValuesPath::item_parent) {
                        selections.entry(source).or_default().push(guard);
                    }
                }
            }
        }
        for source in tested {
            selections.entry(source).or_default();
        }
        let mut all_pristine = true;
        let layers = selections
            .into_iter()
            .map(|(path, conditions)| {
                all_pristine &= pristine(&path);
                MergeInput {
                    leaf: !conditions.is_empty(),
                    selection: normalize(Predicate::Or(conditions)),
                    path,
                }
            })
            .collect();
        let contexts = contexts(&member, &mut normalize);
        Self {
            member,
            layers,
            pristine: all_pristine,
            contexts,
            table: OnceCell::new(),
        }
    }

    /// The input maps whose members reach the merged map unchanged at some key.
    pub(super) fn sources(&self) -> impl Iterator<Item = &ValuesPath> {
        self.layers
            .iter()
            .filter(|layer| layer.leaf && self.pristine)
            .map(|layer| &layer.path)
    }

    /// Where `source` supplies the wildcard key unchanged. Exact; the generator binds the
    /// wildcard per literal key.
    pub(crate) fn selection(&self, source: &ValuesPath) -> Option<&Predicate> {
        self.layers
            .iter()
            .find(|layer| layer.path == *source)
            .map(|layer| &layer.selection)
    }

    /// The input maps of the merge.
    pub(crate) fn layer_paths(&self) -> impl Iterator<Item = &ValuesPath> {
        self.layers.iter().map(|layer| &layer.path)
    }

    /// Where each layer can supply a visited key. A deep merge keeps a key shared
    /// by its inputs, so checking either present layer suffices.
    pub(super) fn key_sources(&self) -> Option<Vec<(&ValuesPath, Predicate)>> {
        let table = self.table()?;
        let mut sources = BTreeMap::<usize, Vec<Predicate>>::new();
        for (context, outcomes) in self.contexts.as_ref()?.iter().zip(&table.outcomes) {
            let mut used = BTreeSet::new();
            for (tuple, outcome) in table.tuples.iter().zip(outcomes) {
                let layer = match outcome {
                    KeyOutcome::Absent => continue,
                    KeyOutcome::Input(index) => *index,
                    KeyOutcome::Deep => tuple
                        .iter()
                        .position(|class| *class != MemberClass::Absent)?,
                    KeyOutcome::Unknown => return None,
                };
                used.insert(layer);
            }
            for layer in used {
                sources.entry(layer).or_default().push(context.may.clone());
            }
        }
        sources
            .into_iter()
            .map(|(index, guards)| Some((&self.layers.get(index)?.path, any(guards))))
            .collect()
    }

    /// Bounds for nil at an arbitrary visited key. An absent key is never visited.
    pub(super) fn nil_at_entry(&self) -> Bounds {
        // An unresolved member may come from a key outside the named inputs.
        if self.table().is_none_or(|table| {
            table
                .outcomes
                .iter()
                .any(|row| row.contains(&KeyOutcome::Unknown))
        }) {
            return Bounds::unknown();
        }
        let null = Classes::of(MemberClass::Null);
        Bounds {
            must: self
                .every(&BTreeSet::new(), |k| k.is_in(null.union(Classes::ABSENT)))
                .must,
            may: self.some(&BTreeSet::new(), |k| k.is_in(null)).may,
        }
    }

    /// Some member of the merged map satisfies `fact`. An edit hides the old value
    /// and may supply a new one, so only an unedited key can decide the lower bound,
    /// and the input maps alone cannot disprove the fact.
    pub(crate) fn some(
        &self,
        edited: &BTreeSet<String>,
        fact: impl Fn(&MergedKey<'_>) -> Option<bool>,
    ) -> Bounds {
        let Some(table) = self.table() else {
            return self.some_capped(edited, &fact);
        };
        let mut must = Vec::new();
        let mut may = Vec::new();
        for (context, outcomes) in self.contexts.iter().flatten().zip(&table.outcomes) {
            let truth = table
                .tuples
                .iter()
                .zip(outcomes)
                .map(|(classes, outcome)| {
                    if *outcome != KeyOutcome::Unknown
                        && classes.iter().all(|class| *class == MemberClass::Absent)
                    {
                        // A key no layer holds is no member of the merged map, unless a source
                        // that is no layer may hold it.
                        Some(false)
                    } else {
                        fact(&MergedKey {
                            outcome: *outcome,
                            classes: LayerClasses::All(classes),
                        })
                    }
                })
                .collect::<Vec<_>>();
            if edited.is_empty() {
                may.push(Predicate::all(vec![
                    context.may.clone(),
                    self.upper(table, &truth),
                ]));
            }
            must.push(Predicate::all(vec![
                context.must.clone(),
                self.lower(&truth, edited),
            ]));
        }
        Bounds {
            must: any(must),
            may: if edited.is_empty() {
                any(may)
            } else {
                Predicate::True
            },
        }
    }

    /// Lower bound of `some(fact)` when the full class table exceeds its cap: retains what the
    /// member tree proves from one layer's present member while every other layer is unknown.
    fn some_capped(
        &self,
        edited: &BTreeSet<String>,
        fact: &impl Fn(&MergedKey<'_>) -> Option<bool>,
    ) -> Bounds {
        if !self.pristine || self.layers.is_empty() {
            return Bounds::unknown();
        }
        let unconditional = [MergeContext {
            taken: Vec::new(),
            must: Predicate::True,
            may: Predicate::True,
        }];
        let contexts = self.contexts.as_deref().unwrap_or(&unconditional);
        let mut budget = MAX_CAPPED_WORK;
        let mut memo = AHashMap::new();
        let mut must = Vec::new();
        for context in contexts {
            if budget == 0 {
                break;
            }
            let mut deciding = Vec::new();
            for (owner, layer) in self.layers.iter().enumerate() {
                if budget == 0 {
                    break;
                }
                let mut classes = Classes::NONE;
                for class in Classes::PRESENT.iter() {
                    if budget == 0 {
                        break;
                    }
                    memo.clear();
                    let partial = LayerClasses::One {
                        layer: owner,
                        class,
                    };
                    if self.eval_partial(
                        &self.member,
                        partial,
                        &context.taken,
                        fact,
                        &mut memo,
                        &mut budget,
                    ) == Some(true)
                    {
                        classes = classes.union(Classes::of(class));
                    }
                }
                if classes != Classes::NONE {
                    deciding.push(some_member(&layer.path, classes, edited));
                }
            }
            if !deciding.is_empty() {
                must.push(Predicate::all(vec![context.must.clone(), any(deciding)]));
            }
        }
        Bounds {
            must: any(must),
            may: Predicate::True,
        }
    }

    fn eval_partial(
        &self,
        value: &Value,
        classes: LayerClasses<'_>,
        context: &[(u64, bool)],
        fact: &impl Fn(&MergedKey<'_>) -> Option<bool>,
        memo: &mut AHashMap<*const ValueNode, Option<bool>>,
        budget: &mut usize,
    ) -> Option<bool> {
        let node = Rc::as_ptr(&value.node);
        if let Some(cached) = memo.get(&node) {
            return *cached;
        }
        let remaining = budget.checked_sub(1)?;
        *budget = remaining;
        let result = match value.node.as_ref() {
            ValueNode::Select { decision, yes, no } => {
                match self.branch(decision, classes, context) {
                    Some(true) => self.eval_partial(yes, classes, context, fact, memo, budget),
                    Some(false) => self.eval_partial(no, classes, context, fact, memo, budget),
                    None => {
                        let yes = self.eval_partial(yes, classes, context, fact, memo, budget);
                        if yes.is_none() {
                            None
                        } else {
                            let no = self.eval_partial(no, classes, context, fact, memo, budget);
                            (yes == no).then_some(yes).flatten()
                        }
                    }
                }
            }
            ValueNode::Leaf(leaf) => {
                let outcome = self.leaf_outcome(value, leaf);
                fact(&MergedKey { outcome, classes })
            }
        };
        if *budget > 0 {
            memo.insert(node, result);
        }
        result
    }

    /// Every member of the merged map satisfies `fact`.
    pub(crate) fn every(
        &self,
        edited: &BTreeSet<String>,
        fact: impl Fn(&MergedKey<'_>) -> Option<bool>,
    ) -> Bounds {
        !self.some(edited, |member| fact(member).map(|holds| !holds))
    }

    /// The merged map is `source` itself: `source` is a map, and each key reads that layer's
    /// member or is absent in both. Agreement at every key alone holds vacuously of a non-map,
    /// which the merged map never is.
    pub(crate) fn is_layer(&self, source: &ValuesPath) -> Bounds {
        let Some(layer) = self.layers.iter().position(|layer| layer.path == *source) else {
            return Bounds::unknown();
        };
        Bounds::all(vec![
            Bounds::exact(Predicate::from(Guard::TypeIs {
                path: source.clone(),
                schema_type: "object".to_owned(),
            })),
            self.every(&BTreeSet::new(), |member| member.reads_layer(layer)),
        ])
    }

    fn table(&self) -> Option<&MemberTable> {
        self.table.get_or_init(|| self.tabulate()).as_ref()
    }

    /// Evaluates the member tree once per assignment of its key-independent decisions and per
    /// tuple of layer classes.
    fn tabulate(&self) -> Option<MemberTable> {
        let bound = || {
            let _bound =
                tracing::debug_span!(target: "helm_schema_ir::counters", "merged_member_bound")
                    .entered();
        };
        if !self.pristine || self.layers.is_empty() {
            return None;
        }
        let Some(contexts) = &self.contexts else {
            bound();
            return None;
        };
        let Some(count) = u32::try_from(self.layers.len())
            .ok()
            .and_then(|layers| CLASSES.len().checked_pow(layers))
            .filter(|count| {
                count
                    .checked_mul(contexts.len())
                    .is_some_and(|work| work <= MAX_TUPLES)
            })
        else {
            bound();
            return None;
        };
        let tuples = (0..count)
            .map(|tuple| {
                let mut rest = tuple;
                self.layers
                    .iter()
                    .map(|_| {
                        let class = CLASSES.get(rest % CLASSES.len()).copied();
                        rest /= CLASSES.len();
                        class.unwrap_or(MemberClass::Absent)
                    })
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        let outcomes = contexts
            .iter()
            .map(|context| {
                tuples
                    .iter()
                    .map(|classes| self.outcome(&self.member, classes, &context.taken))
                    .collect()
            })
            .collect();
        Some(MemberTable { tuples, outcomes })
    }

    fn branch(
        &self,
        decision: &FrozenTest,
        classes: LayerClasses<'_>,
        context: &[(u64, bool)],
    ) -> Option<bool> {
        if let Some((_, taken)) = context.iter().find(|(known, _)| *known == decision.id) {
            return Some(*taken);
        }
        let [on, off] = decision.certified_guards()?;
        if self.holds(on, classes) == Some(true) {
            Some(true)
        } else if self.holds(off, classes) == Some(true) {
            Some(false)
        } else {
            None
        }
    }

    fn leaf_outcome(&self, value: &Value, leaf: &Leaf) -> KeyOutcome {
        let Leaf { datum, origin } = leaf;
        if value.is_invalid() {
            return KeyOutcome::Absent;
        }
        if let Some(source) = origin.identity.as_ref().and_then(ValuesPath::item_parent) {
            return self
                .layers
                .iter()
                .position(|layer| layer.path == source)
                .map_or(KeyOutcome::Unknown, KeyOutcome::Input);
        }
        match datum {
            Datum::Unknown(super::UnknownValue {
                types: TypeCoverage::Map(_),
                aliases: _,
            }) if origin.identity.is_none() => KeyOutcome::Deep,
            Datum::Unknown(_)
            | Datum::Text(_)
            | Datum::Scalar {
                go_type: _,
                content: _,
            }
            | Datum::Map { view: _, target: _ }
            | Datum::Sequence(_)
            | Datum::Strings(_)
            | Datum::Slot {
                backing: _,
                index: _,
            } => KeyOutcome::Unknown,
        }
    }

    fn outcome(
        &self,
        value: &Value,
        classes: &[MemberClass],
        context: &[(u64, bool)],
    ) -> KeyOutcome {
        match value.node.as_ref() {
            ValueNode::Select { decision, yes, no } => {
                match self.branch(decision, LayerClasses::All(classes), context) {
                    Some(true) => self.outcome(yes, classes, context),
                    Some(false) => self.outcome(no, classes, context),
                    None => KeyOutcome::Unknown,
                }
            }
            ValueNode::Leaf(leaf) => self.leaf_outcome(value, leaf),
        }
    }

    /// The truth of `predicate` when each layer's wildcard member has its class in `classes`.
    fn holds(&self, predicate: &Predicate, classes: LayerClasses<'_>) -> Option<bool> {
        match predicate.kind() {
            PredicateKind::True => Some(true),
            PredicateKind::False => Some(false),
            PredicateKind::Approximate { .. } => None,
            PredicateKind::Not(inner) => self.holds(inner, classes).map(|holds| !holds),
            PredicateKind::And(terms) => {
                let mut result = Some(true);
                for term in terms {
                    match self.holds(term, classes) {
                        Some(false) => return Some(false),
                        Some(true) => {}
                        None => result = None,
                    }
                }
                result
            }
            PredicateKind::Or(terms) => {
                let mut result = Some(false);
                for term in terms {
                    match self.holds(term, classes) {
                        Some(true) => return Some(true),
                        Some(false) => {}
                        None => result = None,
                    }
                }
                result
            }
            PredicateKind::Guard(guard) => class_guard(guard, |path| {
                let source = path.item_parent()?;
                let layer = self.layers.iter().position(|layer| layer.path == source)?;
                classes.get(layer)
            }),
        }
    }

    /// `may`: the tuples where the fact is not false, each as the members it requires of its
    /// layers, joined while that stays exact.
    fn upper(&self, table: &MemberTable, truth: &[Option<bool>]) -> Predicate {
        let mut terms = table
            .tuples
            .iter()
            .zip(truth)
            .filter(|(_, holds)| **holds != Some(false))
            .map(|(classes, _)| {
                classes
                    .iter()
                    .map(|class| (*class != MemberClass::Absent).then(|| Classes::of(*class)))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        simplify(&mut terms);
        any(terms
            .into_iter()
            .map(|term| {
                Predicate::all(
                    term.iter()
                        .zip(&self.layers)
                        .filter_map(|(classes, layer)| {
                            classes
                                .map(|classes| some_member(&layer.path, classes, &BTreeSet::new()))
                        })
                        .collect(),
                )
            })
            .collect())
    }

    /// `must`: one layer holds a member of a class that decides the fact over the box of what
    /// every other layer may hold, the box grown in layer order and in reverse.
    fn lower(&self, truth: &[Option<bool>], edited: &BTreeSet<String>) -> Predicate {
        let width = self.layers.len();
        // The fact is true on every tuple of the box, enumerated as a product of class sets.
        let true_on = |box_: &[Classes]| {
            let mut tuples = vec![0_usize];
            let mut place = 1;
            for allowed in box_ {
                tuples = tuples
                    .iter()
                    .flat_map(|tuple| {
                        CLASSES
                            .iter()
                            .enumerate()
                            .filter(|(_, class)| allowed.contains(**class))
                            .map(move |(digit, _)| tuple + digit * place)
                    })
                    .collect();
                place *= CLASSES.len();
            }
            tuples
                .into_iter()
                .all(|tuple| truth.get(tuple).copied().flatten() == Some(true))
        };
        let mut terms = BTreeMap::<(usize, Vec<Classes>), Classes>::new();
        for owner in 0..width {
            for class in Classes::PRESENT.iter() {
                let forward = (0..width).collect::<Vec<_>>();
                let reverse = (0..width).rev().collect::<Vec<_>>();
                for order in [forward, reverse] {
                    let mut box_ = vec![Classes::ABSENT; width];
                    let Some(slot) = box_.get_mut(owner) else {
                        continue;
                    };
                    *slot = Classes::of(class);
                    if !true_on(&box_) {
                        break;
                    }
                    for other in order.into_iter().filter(|other| *other != owner) {
                        let mut grown = Classes::NONE;
                        for candidate in CLASSES {
                            if let Some(slot) = box_.get_mut(other) {
                                *slot = Classes::of(candidate);
                            }
                            if true_on(&box_) {
                                grown = grown.union(Classes::of(candidate));
                            }
                        }
                        if let Some(slot) = box_.get_mut(other) {
                            *slot = grown;
                        }
                    }
                    if let Some(slot) = box_.get_mut(owner) {
                        *slot = Classes::NONE;
                    }
                    let entry = terms.entry((owner, box_)).or_insert(Classes::NONE);
                    *entry = entry.union(Classes::of(class));
                }
            }
        }
        any(terms
            .into_iter()
            .filter_map(|((owner, box_), classes)| {
                let mut conjuncts =
                    vec![some_member(&self.layers.get(owner)?.path, classes, edited)];
                for (index, (allowed, layer)) in box_.iter().zip(&self.layers).enumerate() {
                    if index != owner {
                        conjuncts.push(every_member(&layer.path, *allowed));
                    }
                }
                Some(Predicate::all(conjuncts))
            })
            .collect())
    }
}

/// The feasible assignments of the certified decisions in `member` that read no member wildcard;
/// `None` past [`MAX_CONTEXTS`].
///
/// An assignment decides only what it reaches.
/// What one source is read from thus adds its own outcomes and does not double those of the rest.
fn contexts(
    member: &Value,
    normalize: &mut impl FnMut(Predicate) -> Predicate,
) -> Option<Vec<MergeContext>> {
    let mut contexts = Vec::new();
    let mut open = vec![MergeContext {
        taken: Vec::new(),
        must: Predicate::True,
        may: Predicate::True,
    }];
    while let Some(context) = open.pop() {
        let Some((decision, [on, off])) = open_decision(member, &context.taken) else {
            contexts.push(context);
            continue;
        };
        if contexts.len() + open.len() + 2 > MAX_CONTEXTS {
            return None;
        }
        let MergeContext { taken, must, may } = context;
        for (outcome, guard) in [(true, on), (false, off)] {
            let may = normalize(Predicate::all(vec![
                may.clone(),
                decision.possible_predicate(outcome),
            ]));
            if may == Predicate::False {
                continue;
            }
            let mut taken = taken.clone();
            taken.push((decision.id, outcome));
            open.push(MergeContext {
                taken,
                must: normalize(Predicate::all(vec![must.clone(), guard.clone()])),
                may,
            });
        }
    }
    Some(contexts)
}

/// The first certified decision of `value` that `taken` reaches and leaves open. Decisions about
/// a single loop round are no part of a context, and both their sides are reached.
fn open_decision<'v>(
    value: &'v Value,
    taken: &[(u64, bool)],
) -> Option<(&'v FrozenTest, [&'v Predicate; 2])> {
    let mut seen = AHashSet::new();
    let mut pending = vec![value];
    while let Some(value) = pending.pop() {
        let ValueNode::Select { decision, yes, no } = value.node.as_ref() else {
            continue;
        };
        if !seen.insert(Rc::as_ptr(&value.node)) {
            continue;
        }
        if let Some((_, outcome)) = taken.iter().find(|(known, _)| *known == decision.id) {
            pending.push(if *outcome { yes } else { no });
            continue;
        }
        if let Some([on, off]) = decision.certified_guards()
            && !super::validity::predicate_about_one_round(on)
            && !super::validity::predicate_about_one_round(off)
        {
            return Some((decision, [on, off]));
        }
        pending.extend([no, yes]);
    }
    None
}

/// The truth of `guard` where `class_at` gives the class of each layer's wildcard member; `None`
/// where the guard reads anything else or the class does not decide it.
fn class_guard(
    guard: &Guard,
    class_at: impl Fn(&ValuesPath) -> Option<MemberClass>,
) -> Option<bool> {
    match guard {
        Guard::Truthy { path } | Guard::With { path } => Some(class_at(path)?.truthy()),
        Guard::Not { path } => Some(!class_at(path)?.truthy()),
        Guard::Absent { path } => Some(class_at(path)? == MemberClass::Absent),
        Guard::Eq {
            path,
            value: GuardValue::Null,
        } => Some(class_at(path)? == MemberClass::Null),
        Guard::NotEq {
            path,
            value: GuardValue::Null,
        } => Some(class_at(path)? != MemberClass::Null),
        Guard::TypeIs { path, schema_type } => class_at(path)?.type_is(schema_type),
        Guard::NotTypeIs { path, schema_type } => {
            class_at(path)?.type_is(schema_type).map(|holds| !holds)
        }
        Guard::Eq { path: _, value: _ }
        | Guard::NotEq { path: _, value: _ }
        | Guard::MatchesPattern { .. }
        | Guard::MatchesValue { .. }
        | Guard::CollectionPattern { .. }
        | Guard::NotMatchesPattern { .. }
        | Guard::RangeKeyPrefix { .. }
        | Guard::RangeKeyEquals { .. }
        | Guard::RangeKeyMatches { .. }
        | Guard::Or { .. }
        | Guard::AnyOf { .. }
        | Guard::Range { .. }
        | Guard::Default { .. }
        | Guard::IntGt { .. }
        | Guard::IntLt { .. }
        | Guard::AtMostOneMember { .. }
        | Guard::MinMembers { .. }
        | Guard::HasKey { .. }
        | Guard::NotHasKey { .. }
        | Guard::ContainsEquals { .. }
        | Guard::ContainsMemberEquals { .. }
        | Guard::ContainsTruthyMember { .. }
        | Guard::Validity(_) => None,
    }
}

/// Joins terms that differ in one layer's classes and drops terms a weaker one implies; both
/// steps keep the disjunction exact.
fn simplify(terms: &mut Vec<Vec<Option<Classes>>>) {
    loop {
        let before = terms.len();
        let width = terms.first().map_or(0, Vec::len);
        for layer in 0..width {
            let mut joined = BTreeMap::<Vec<Option<Classes>>, Classes>::new();
            let mut kept = Vec::new();
            for term in terms.drain(..) {
                match term.get(layer).copied().flatten() {
                    Some(classes) => {
                        let mut key = term;
                        if let Some(slot) = key.get_mut(layer) {
                            *slot = None;
                        }
                        let entry = joined.entry(key).or_insert(Classes::NONE);
                        *entry = entry.union(classes);
                    }
                    None => kept.push(term),
                }
            }
            for (mut term, classes) in joined {
                if let Some(slot) = term.get_mut(layer) {
                    *slot = Some(classes);
                }
                kept.push(term);
            }
            *terms = kept;
        }
        let implied = |weaker: &[Option<Classes>], stronger: &[Option<Classes>]| {
            weaker
                .iter()
                .zip(stronger)
                .all(|(weaker, stronger)| match (weaker, stronger) {
                    (None, _) => true,
                    (Some(weaker), Some(stronger)) => weaker.includes(*stronger),
                    (Some(_), None) => false,
                })
        };
        let mut index = 0;
        while index < terms.len() {
            let redundant = terms.get(index).is_some_and(|term| {
                terms.iter().enumerate().any(|(other, weaker)| {
                    other != index && implied(weaker, term) && (weaker != term || other < index)
                })
            });
            if redundant {
                terms.remove(index);
            } else {
                index += 1;
            }
        }
        if terms.len() == before {
            return;
        }
    }
}

/// A matching member proves the fact only when no key hidden by an edit could be its witness.
fn some_member(source: &ValuesPath, classes: Classes, edited: &BTreeSet<String>) -> Predicate {
    let mut terms = vec![
        Predicate::from(Guard::TypeIs {
            path: source.clone(),
            schema_type: "object".to_owned(),
        }),
        members_within(source, classes.complement()).negated(),
    ];
    for key in edited {
        terms.push(
            Predicate::from(Guard::MatchesValue {
                path: source.clone(),
                pattern: ValuePattern::Field {
                    key: key.clone(),
                    value: Box::new(classes.pattern()),
                }
                .into(),
            })
            .negated(),
        );
    }
    Predicate::all(terms)
}

/// `All(S, D)`: every member of `S` has its class in `classes`, true of a non-map.
fn every_member(source: &ValuesPath, classes: Classes) -> Predicate {
    if classes.includes(Classes::PRESENT) {
        return Predicate::True;
    }
    Predicate::Or(vec![
        Predicate::from(Guard::TypeIs {
            path: source.clone(),
            schema_type: "object".to_owned(),
        })
        .negated(),
        members_within(source, classes),
    ])
}

/// `S` is a map whose every member has its class in `classes`.
fn members_within(source: &ValuesPath, classes: Classes) -> Predicate {
    Predicate::from(Guard::MatchesValue {
        path: source.clone(),
        pattern: ValuePattern::Object {
            keys: Box::new(ValuePattern::Any),
            values: Box::new(classes.pattern()),
        }
        .into(),
    })
}

#[cfg(test)]
#[path = "../tests/runtime_merged_member.rs"]
mod tests;
