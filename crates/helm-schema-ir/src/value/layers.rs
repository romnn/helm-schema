//! Maps built over open key sets, read key by key (ADR 0072 §1).
//!
//! Sprig's `merge` and `mergeOverwrite` run dario.cat/mergo v1.0.1 (`merge.go:58-166`): they
//! mutate the destination in place, recurse into a nested map both sides hold, and assign a
//! source member by reference where the destination lacks a non-empty one. `deepCopy` separates
//! every nested map, while `omit` shares the retained nested maps. When a key set is open, the object keeps its
//! sources as layers and resolves each key when it is read. A nested map receives its share of the layers
//! when it is first used as an object, so an alias taken before the merge sees the merge.

use std::any::Any;
use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::{Rc, Weak};

use ahash::AHashMap;
use helm_schema_core::{Guard, Predicate, ValuesPath};

use super::merged::Bounds;
use super::operations::MapFields;
use super::string_contents::StringContents;
use super::work::WorkBudget;
use super::{
    Coverage, Datum, DecisionEdge, Field, FrozenTest, FrozenValue, Leaf, MapType, Multiplicity,
    ObjectData, ObjectId, ObjectVersion, Remainder, State, TypeCoverage, UnknownValue, Value,
    ValueNode,
};
use crate::losses::lost;

/// Nested merges deeper than this stop recursing and leave the member unknown.
const MAX_MERGE_DEPTH: usize = 32;

/// The branch outcomes under which a merge runs; empty when it runs on every path.
pub(super) type Outcomes = Rc<[(Rc<FrozenTest>, bool)]>;

/// `guard` narrowed by one more branch outcome.
pub(super) fn extended(guard: &Outcomes, decision: &Rc<FrozenTest>, taken: bool) -> Outcomes {
    guard
        .iter()
        .cloned()
        .chain(std::iter::once((Rc::clone(decision), taken)))
        .collect()
}

/// Steps one member merge may take before it reads unknown (shared choices multiply).
const MAX_MERGE_WORK: usize = 1024;
const MAX_NESTED_MERGE_WORK: usize = 256;

type GuardKey = Vec<(u64, bool)>;

fn guard_key(guard: &Outcomes) -> GuardKey {
    let mut key: GuardKey = guard
        .iter()
        .map(|(decision, taken)| (decision.id, *taken))
        .collect();
    key.sort_unstable();
    key.dedup();
    key
}

struct NestedMergeWork {
    widened_unknown: bool,
    widened_anon: ahash::AHashSet<usize>,
    noop_fields: ahash::AHashSet<(usize, GuardKey)>,
    noop_values: ahash::AHashSet<(usize, GuardKey)>,
    layered_owners: ahash::AHashSet<(ObjectId, usize, GuardKey)>,
    layered_influences: BTreeSet<ValuesPath>,
    remaining: usize,
}

impl Default for NestedMergeWork {
    fn default() -> Self {
        Self {
            widened_unknown: false,
            widened_anon: ahash::AHashSet::new(),
            noop_fields: ahash::AHashSet::new(),
            noop_values: ahash::AHashSet::new(),
            layered_owners: ahash::AHashSet::new(),
            layered_influences: BTreeSet::new(),
            remaining: MAX_NESTED_MERGE_WORK,
        }
    }
}

/// Work one lookup at a symbolic key may take over the map's keys and the key's alternatives; past
/// it the whole lookup reads unknown (ADR 0072 §10).
const MAX_KEY_CHOICES: usize = 128;

/// Layers one object keeps; past it the object's unwritten keys widen to unknown (ADR 0072 §10).
const MAX_LAYERS: usize = 64;

/// Whether a layer list stays within its bound, counting the widening when it does not.
fn within_layer_bound(merges: &[MergeLayer]) -> bool {
    if merges.len() <= MAX_LAYERS {
        return true;
    }
    let _bound =
        tracing::debug_span!(target: "helm_schema_ir::counters", "merge_layer_bound").entered();
    false
}

/// How an object resolves a key it has not written.
pub(super) struct Layers {
    pub(super) base: Base,
    /// Merges applied over the base, oldest first.
    merges: Vec<MergeLayer>,
    alias_reach: OnceCell<super::Reach>,
}

/// Read-only context for walking a map's layered remainder.
pub(super) struct MapContentsContext<'a> {
    pub(super) target: Option<&'a ObjectId>,
    pub(super) path: Option<&'a ValuesPath>,
    pub(super) heap: &'a super::HeapVersion,
    pub(super) excluded: &'a BTreeSet<String>,
    pub(super) own_fields: &'a BTreeSet<String>,
}

impl Layers {
    fn new(base: Base, merges: Vec<MergeLayer>) -> Self {
        Self {
            base,
            merges,
            alias_reach: OnceCell::new(),
        }
    }

    /// Whether every live arm of this layer tree under `guard` has an unknown (widened) base and
    /// no concrete merge layers applied over it.
    pub(super) fn is_widened_under(
        &self,
        guard: &super::guard::RuntimeGuard,
        depth: usize,
    ) -> bool {
        if depth == 0 || !self.merges.is_empty() {
            return false;
        }
        match &self.base {
            Base::Unknown(_, _) => true,
            Base::Select {
                decision,
                yes,
                no,
                unknown_inputs: _,
            } => match guard.implies_test(decision) {
                Some(true) => yes.is_widened_under(guard, depth - 1),
                Some(false) => no.is_widened_under(guard, depth - 1),
                None => {
                    yes.is_widened_under(guard, depth - 1) && no.is_widened_under(guard, depth - 1)
                }
            },
            Base::Closed
            | Base::Input
            | Base::Copy {
                source: _,
                depth: _,
            }
            | Base::DecodedInput(_)
            | Base::DecodedText {
                decoder: _,
                source: _,
            } => false,
        }
    }
}

/// Whether `remainder` is widened on every live arm of `guard`.
pub(super) fn remainder_is_widened(
    remainder: &Remainder,
    guard: &super::guard::RuntimeGuard,
) -> bool {
    match remainder {
        Remainder::Unknown { inputs: _ } => true,
        Remainder::Layered(layers) => layers.is_widened_under(guard, 32),
        Remainder::Closed
        | Remainder::Input
        | Remainder::Open
        | Remainder::Decoded {
            decoder: _,
            source: _,
        } => false,
    }
}

impl PartialEq for Layers {
    fn eq(&self, other: &Self) -> bool {
        let Self {
            base,
            merges,
            alias_reach: _,
        } = self;
        *base == other.base && *merges == other.merges
    }
}

impl Eq for Layers {}

impl std::fmt::Debug for Layers {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            base,
            merges,
            alias_reach: _,
        } = self;
        formatter
            .debug_struct("Layers")
            .field("base", base)
            .field("merges", merges)
            .finish()
    }
}

/// The remainder of a map whose other keys and members are unknown: they depend on `inputs`
/// and may reference `aliases`.
pub(super) fn unknown_members(
    inputs: &Rc<BTreeSet<ValuesPath>>,
    aliases: &super::Reach,
) -> Remainder {
    match aliases {
        super::Reach::Top => Remainder::Unknown {
            inputs: Rc::clone(inputs),
        },
        super::Reach::Bounded(_) => Remainder::Layered(Rc::new(Layers::new(
            Base::Unknown(Rc::clone(inputs), aliases.clone()),
            Vec::new(),
        ))),
    }
}

/// The unwritten slots of a shallow copy read their values at the copy.
pub(super) fn shallow_map_remainder(source: FrozenValue) -> Remainder {
    Remainder::Layered(Rc::new(Layers::new(
        Base::Copy {
            source,
            depth: CopyDepth::Shallow,
        },
        Vec::new(),
    )))
}

/// A remainder covering both remainders when their layers cannot be joined exactly: unknown
/// members depending on both sides' inputs and referencing what either side may reference.
pub(super) fn covering_remainder(yes: &Remainder, no: &Remainder) -> Remainder {
    let mut inputs = BTreeSet::new();
    let mut aliases = super::Reach::empty();
    for remainder in [yes, no] {
        match remainder {
            // Unknown keys of an open map reference no object.
            Remainder::Closed | Remainder::Input | Remainder::Open => {}
            Remainder::Decoded { decoder: _, source } => {
                inputs.extend(source.inputs());
            }
            Remainder::Unknown { inputs: known } => {
                inputs.extend(known.iter().cloned());
                aliases = super::Reach::Top;
            }
            Remainder::Layered(layers) => {
                if let Some(known) = layers.unknown_inputs() {
                    inputs.extend(known.iter().cloned());
                }
                aliases = aliases.union(&layers.references());
            }
        }
    }
    if inputs.is_empty() && aliases.is_empty() {
        return Remainder::Open;
    }
    unknown_members(&Rc::new(inputs), &aliases)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Base {
    /// The key is absent.
    Closed,
    /// The key reads the object's own input path.
    Input,
    /// The key reads the frozen slot, sharing or copying its contents according to depth.
    Copy {
        source: FrozenValue,
        depth: CopyDepth,
    },
    /// The decoded copy of an unmodified input map.
    DecodedInput(ValuesPath),
    /// The decoded copy of a frozen text value (`fromJson` / `fromYaml`).
    DecodedText {
        decoder: super::relationship::Decoder,
        source: Rc<FrozenValue>,
    },
    /// The key set and members are unknown (a decoded map of unknown text, a widened map):
    /// they depend on these inputs and may alias these objects.
    Unknown(Rc<BTreeSet<ValuesPath>>, super::Reach),
    Select {
        decision: Rc<FrozenTest>,
        yes: Rc<Layers>,
        no: Rc<Layers>,
        unknown_inputs: Option<Rc<BTreeSet<ValuesPath>>>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CopyDepth {
    Shallow,
    Deep,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum InputSlot {
    /// The value proxy used by merge and deep-copy lookups.
    SymbolicValue,
    /// A shallow copy keeps the source slot's membership as well as its value.
    PreservePresence,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct MergeLayer {
    /// The source map, frozen at the merge: its scalars are read as they were then.
    pub(super) source: FrozenValue,
    pub(super) overwrite: bool,
    /// Keys the merge resolved eagerly; the layer does not apply to them.
    pub(super) explicit: Rc<BTreeSet<String>>,
    /// The branch outcomes under which the merge ran; empty when it ran on every path.
    pub(super) guard: Outcomes,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum MemberVisit {
    Layers {
        object: u64,
        read_version: u64,
        choice: *const Layers,
    },
    Value {
        read_version: u64,
        choice: *const ValueNode,
    },
}

/// How a merge reads a source slot. `mergeOverwrite` writes every member its source holds, nil
/// included, so whether the slot exists is read apart from the value stored in it: a stored value
/// may itself read an absent input. `merge` skips a nil and a missing member alike.
fn merge_source_slot(key: Option<&str>, overwrite: bool) -> InputSlot {
    if overwrite && key.is_some() {
        InputSlot::PreservePresence
    } else {
        InputSlot::SymbolicValue
    }
}

/// The member that the input map at `path` holds at every key; unknown below another wildcard.
fn input_member_wildcard(path: &ValuesPath) -> Field {
    if path
        .segments()
        .any(helm_schema_core::Segment::is_each_member)
    {
        return Field::Unknown;
    }
    let mut member = path.clone();
    member.push_each_member();
    Field::Present(Value::input(member))
}

struct MemberRead<'key> {
    key: Option<&'key str>,
    work: super::work::WorkBudget,
    answers: AHashMap<(MemberVisit, InputSlot), Field>,
    /// Reserves the address of every choice that names one of the `answers`.
    ///
    /// A read derives choices and drops them before it ends.
    /// A later choice at such an address would be given the earlier one's answer.
    pins: Vec<Weak<dyn Any>>,
    slot: InputSlot,
    active: Option<super::guard::RuntimeGuard>,
}

impl<'key> MemberRead<'key> {
    fn new(key: Option<&'key str>) -> Self {
        Self {
            key,
            work: super::work::WorkBudget::new(64),
            answers: AHashMap::new(),
            pins: Vec::new(),
            slot: InputSlot::SymbolicValue,
            active: None,
        }
    }

    /// The answer where `decision` picks one of two. No input tells the arms of an uncertified
    /// decision apart, so an answer for every key is unknown as soon as one of them is.
    fn choose(&self, decision: &Rc<FrozenTest>, yes: Field, no: Field) -> Field {
        if self.key.is_none()
            && decision.certified_guards().is_none()
            && [&yes, &no].contains(&&Field::Unknown)
        {
            return Field::Unknown;
        }
        Field::select(Rc::clone(decision), yes, no)
    }

    fn accepts_decision(&self, decision: &FrozenTest) -> bool {
        self.key.is_some()
            || [&decision.when_true, &decision.when_false]
                .into_iter()
                .all(|guard| {
                    guard.value_paths().iter().all(|path| {
                        !path
                            .segments()
                            .any(helm_schema_core::Segment::is_each_member)
                    })
                })
    }

    fn visit<Choice: 'static>(
        &mut self,
        visit: MemberVisit,
        choice: &Rc<Choice>,
        resolve: impl FnOnce(&mut Self) -> Field,
    ) -> Field {
        let visit = (visit, self.slot);
        if let Some(field) = self.answers.get(&visit) {
            return field.clone();
        }
        if !self.work.charge(1) {
            return Field::Unknown;
        }
        self.pins.push(Rc::<Choice>::downgrade(choice));
        self.answers.insert(visit, Field::Unknown);
        let field = resolve(self);
        self.answers.insert(visit, field.clone());
        field
    }
}

impl State {
    /// The field `key` of `object` when its remainder is layered and the key is unwritten.
    ///
    /// `enclosing` are the choices the reader sits under, which leave some layers out.
    pub(super) fn layered_field(
        &mut self,
        object: &ObjectId,
        key: &str,
        enclosing: &[(Rc<FrozenTest>, bool)],
    ) -> Option<Field> {
        let storage = self.heap.version.object(object)?;
        let ObjectData::Map {
            fields,
            remainder: Remainder::Layered(layers),
        } = &storage.data
        else {
            return None;
        };
        if fields.contains_key(key) {
            return None;
        }
        let path = self.heap.version.input_paths.get(object).cloned();
        let mut query = MemberRead::new(Some(key));
        query.active = (!enclosing.is_empty()).then(|| {
            let arena = &self.heap.arena;
            enclosing.iter().fold(
                arena.path_guard(&self.active),
                |active, (decision, taken)| {
                    let edge = super::DecisionEdge {
                        test: Rc::clone(decision),
                        taken: *taken,
                    };
                    arena.conjoin_edge(&active, &edge)
                },
            )
        });
        let heap = Rc::clone(&self.heap.version);
        let field = self.resolve_layers_at(object, &heap, path.as_ref(), layers, &mut query, 0);
        let arena = &self.heap.arena;
        Some(match field {
            Field::Select { decision, yes, no } => {
                super::heap_select::bounded_field(arena, &decision, &yes, &no)
                    .unwrap_or(Field::Unknown)
            }
            Field::Present(value) => match value.node.as_ref() {
                ValueNode::Select { decision, yes, no } => super::heap_select::bounded_field(
                    arena,
                    decision,
                    &Field::Present(yes.clone()),
                    &Field::Present(no.clone()),
                )
                .unwrap_or(Field::Unknown),
                ValueNode::Leaf(Leaf {
                    datum: _,
                    origin: _,
                }) => Field::Present(value),
            },
            Field::Absent | Field::Unknown => field,
        })
    }

    /// Reads an unwritten key symbolically, with a member wildcard bound to that key.
    pub(super) fn selected_payload_member(
        heap: &Rc<super::HeapVersion>,
        object: &ObjectId,
    ) -> Option<Value> {
        let arena = heap.arena.upgrade()?;
        let mut state = Self::with_heap(
            Value::invalid(),
            super::Heap {
                arena,
                version: Rc::clone(heap),
            },
        );
        field_as_value(state.object_member_at(heap, object, &mut MemberRead::new(None), 0))
    }

    fn resolve_layers_base(
        &mut self,
        object: &ObjectId,
        heap: &Rc<super::HeapVersion>,
        path: Option<&ValuesPath>,
        base: &Base,
        query: &mut MemberRead<'_>,
        depth: usize,
    ) -> Field {
        match base {
            Base::Closed => Field::Absent,
            Base::Unknown(_, _) => Field::Unknown,
            // The layout of the text is not known: no answer holds for every key.
            Base::DecodedText {
                decoder: _,
                source: _,
            } if query.key.is_none() => Field::Unknown,
            Base::DecodedText { decoder, source } => {
                super::heap::decoded_missing_field(object, *decoder, source, &self.heap.arena)
            }
            Base::Input => path.map_or(Field::Unknown, |path| self.input_slot(heap, path, query)),
            Base::Copy {
                source,
                depth: copy_depth,
            } => self.copied_slot(object, source, *copy_depth, query, depth + 1),
            Base::DecodedInput(path) => match query.key {
                Some(key) => self.decoded_input_field(object, path, key),
                None if self
                    .heap
                    .version
                    .decoded_children_unchanged(object, || query.work.charge(1)) =>
                {
                    input_member_wildcard(path)
                }
                None => Field::Unknown,
            },
            Base::Select {
                decision,
                yes,
                no,
                unknown_inputs: _,
            } => match query
                .active
                .get_or_insert_with(|| self.heap.arena.path_guard(&self.active))
                .implies_test(decision)
            {
                Some(taken) => self.resolve_layers_at(
                    object,
                    heap,
                    path,
                    if taken { yes } else { no },
                    query,
                    depth + 1,
                ),
                None if !query.accepts_decision(decision) => Field::Unknown,
                None => {
                    let yes = self.resolve_layers_at(object, heap, path, yes, query, depth + 1);
                    let no = self.resolve_layers_at(object, heap, path, no, query, depth + 1);
                    query.choose(decision, yes, no)
                }
            },
        }
    }

    fn resolve_layers(
        &mut self,
        object: &ObjectId,
        path: Option<&ValuesPath>,
        layers: &Rc<Layers>,
        key: &str,
    ) -> Field {
        let heap = Rc::clone(&self.heap.version);
        self.resolve_layers_at(
            object,
            &heap,
            path,
            layers,
            &mut MemberRead::new(Some(key)),
            0,
        )
    }

    fn resolve_layers_at(
        &mut self,
        object: &ObjectId,
        heap: &Rc<super::HeapVersion>,
        path: Option<&ValuesPath>,
        layers: &Rc<Layers>,
        query: &mut MemberRead<'_>,
        depth: usize,
    ) -> Field {
        if depth > MAX_MERGE_DEPTH {
            return Field::Unknown;
        }
        let visit = MemberVisit::Layers {
            object: object.ordinal,
            read_version: heap.id.ordinal,
            choice: Rc::as_ptr(layers),
        };
        query.visit(visit, layers, |query| {
            let key = query.key;
            let Layers {
                base,
                merges,
                alias_reach: _,
            } = layers.as_ref();
            let mut field = self.resolve_layers_base(object, heap, path, base, query, depth);
            for MergeLayer {
                source,
                overwrite,
                explicit,
                guard,
            } in merges
            {
                if key.is_none()
                    && (!explicit.is_empty()
                        || guard
                            .iter()
                            .any(|(decision, _)| !query.accepts_decision(decision)))
                {
                    return Field::Unknown;
                }
                if key.is_some_and(|key| explicit.contains(key)) {
                    continue;
                }
                if !query.work.charge(1) {
                    return Field::Unknown;
                }
                let mut active_guard = Vec::with_capacity(guard.len());
                let mut skipped = false;
                if !guard.is_empty() {
                    let active = query
                        .active
                        .get_or_insert_with(|| self.heap.arena.path_guard(&self.active));
                    for (decision, taken) in guard.iter() {
                        match active.implies_test(decision) {
                            Some(outcome) if outcome != *taken => {
                                skipped = true;
                                break;
                            }
                            Some(_) => {}
                            None => active_guard.push((Rc::clone(decision), *taken)),
                        }
                    }
                }
                if skipped {
                    continue;
                }
                let slot = query.slot;
                query.slot = merge_source_slot(query.key, *overwrite);
                let member = self.member_of(&source.heap, &source.value, query, depth + 1);
                query.slot = slot;
                if matches!(member, Field::Absent) {
                    continue;
                }
                let mut layer_budget = MAX_MERGE_WORK;
                let applied = self.apply_merge_layer(
                    field,
                    &active_guard,
                    &member,
                    *overwrite,
                    key.is_none(),
                    &mut layer_budget,
                );
                field = bounded_member(applied);
            }
            field
        })
    }

    /// A member of a frozen map, read at the heap version it was frozen at.
    pub(super) fn member_at(&mut self, frozen: &FrozenValue, key: &str) -> Field {
        self.member_of(
            &frozen.heap,
            &frozen.value,
            &mut MemberRead::new(Some(key)),
            0,
        )
    }

    /// The slot `key` of a merge source, frozen at the merge.
    fn merge_source_member(&mut self, source: &FrozenValue, key: &str, overwrite: bool) -> Field {
        let mut query = MemberRead::new(Some(key));
        query.slot = merge_source_slot(query.key, overwrite);
        self.member_of(&source.heap, &source.value, &mut query, 0)
    }

    fn copied_slot(
        &mut self,
        copy: &ObjectId,
        source: &FrozenValue,
        copy_depth: CopyDepth,
        query: &mut MemberRead<'_>,
        depth: usize,
    ) -> Field {
        let slot = query.slot;
        if copy_depth == CopyDepth::Shallow {
            query.slot = InputSlot::PreservePresence;
        }
        let member = self.member_of(&source.heap, &source.value, query, depth);
        query.slot = slot;
        match copy_depth {
            CopyDepth::Shallow => member,
            CopyDepth::Deep => match query.key {
                Some(key) => self.copy_member(copy, key, source, member),
                None if self
                    .heap
                    .version
                    .deep_copy_children_unchanged(copy, || query.work.charge(1)) =>
                {
                    rebind_unknown_aliases_field(copy, member)
                }
                None => Field::Unknown,
            },
        }
    }

    fn input_slot(
        &self,
        heap: &super::HeapVersion,
        path: &ValuesPath,
        query: &mut MemberRead<'_>,
    ) -> Field {
        let Some(key) = query.key else {
            return if heap.input_children_pristine(path, || query.work.charge(1)) {
                input_member_wildcard(path)
            } else {
                Field::Unknown
            };
        };
        let mut child = path.clone();
        child.push(key);
        match query.slot {
            InputSlot::SymbolicValue => Field::Present(Value::input(child)),
            InputSlot::PreservePresence => {
                let active = query
                    .active
                    .get_or_insert_with(|| self.heap.arena.path_guard(&self.active));
                if self.input_is_missing(path, active) {
                    return Field::Absent;
                }
                let present = self.input_decision(Guard::HasKey {
                    path: path.clone(),
                    key: key.to_owned(),
                });
                let member = if key.is_empty() {
                    Value::influenced(BTreeSet::from([path.clone()]), lost!(flat MergeLayer))
                } else {
                    Value::input(child)
                };
                Field::select(present, Field::Present(member), Field::Absent)
            }
        }
    }

    /// Whether the input at `path` lies below a key that is missing wherever `active` holds. The
    /// guard solver keeps the presence of a key and of its parent apart, so each ancestor is asked.
    fn input_is_missing(&self, path: &ValuesPath, active: &super::guard::RuntimeGuard) -> bool {
        let mut slot = path.clone();
        while let Some(parent) = slot.parent() {
            let key = slot
                .segments()
                .next_back()
                .and_then(helm_schema_core::Segment::literal)
                .map(str::to_owned);
            if let Some(key) = key {
                let present = self.input_decision(Guard::HasKey {
                    path: parent.clone(),
                    key,
                });
                if active.implies_test(&present) == Some(false) {
                    return true;
                }
            }
            slot = parent;
        }
        false
    }

    fn member_of(
        &mut self,
        heap: &Rc<super::HeapVersion>,
        value: &Value,
        query: &mut MemberRead<'_>,
        depth: usize,
    ) -> Field {
        if depth > MAX_MERGE_DEPTH {
            return Field::Unknown;
        }
        match value.node.as_ref() {
            ValueNode::Select { decision, .. } if !query.accepts_decision(decision) => {
                Field::Unknown
            }
            ValueNode::Select { decision, yes, no } => query.visit(
                MemberVisit::Value {
                    read_version: heap.id.ordinal,
                    choice: Rc::as_ptr(&value.node),
                },
                &value.node,
                |query| {
                    let yes = self.member_of(heap, yes, query, depth + 1);
                    let no = self.member_of(heap, no, query, depth + 1);
                    query.choose(decision, yes, no)
                },
            ),
            ValueNode::Leaf(Leaf { datum, origin }) => match datum {
                Datum::Map {
                    view: _,
                    target: Some(id),
                } => self.object_member_at(heap, id, query, depth),
                Datum::Unknown(UnknownValue { types, aliases }) => {
                    if let Some(derivation) = &origin.derivation
                        && let super::relationship::ValueOperation::DecodedMember(decoder) =
                            derivation.operation
                    {
                        return match types {
                            TypeCoverage::InputNonMap
                            | TypeCoverage::Scalar(_)
                            | TypeCoverage::Sequence => Field::Absent,
                            TypeCoverage::Unresolved | TypeCoverage::Map(_)
                                if query.key.is_none() =>
                            {
                                Field::Unknown
                            }
                            TypeCoverage::Unresolved | TypeCoverage::Map(_) => {
                                super::heap::decoded_missing_field_with_aliases(
                                    aliases.clone(),
                                    decoder,
                                    &Rc::new(derivation.source.clone()),
                                    &self.heap.arena,
                                )
                            }
                        };
                    }
                    let Some(path) = &origin.identity else {
                        return Field::Unknown;
                    };
                    let backing = self
                        .heap
                        .arena
                        .input_objects
                        .borrow()
                        .get(path)
                        .map(|backing| backing.object.clone());
                    if let Some(id) = backing
                        && heap.has_allocated_object(&id)
                    {
                        return self.object_member_at(heap, &id, query, depth);
                    }
                    match types {
                        TypeCoverage::InputNonMap
                        | TypeCoverage::Scalar(_)
                        | TypeCoverage::Sequence => Field::Absent,
                        TypeCoverage::Unresolved | TypeCoverage::Map(_) => {
                            self.input_slot(heap, path, query)
                        }
                    }
                }
                Datum::Map {
                    view: _,
                    target: None,
                }
                | Datum::Text(_)
                | Datum::Scalar {
                    go_type: _,
                    content: _,
                }
                | Datum::Sequence(_)
                | Datum::Strings(_)
                | Datum::Slot {
                    backing: _,
                    index: _,
                } => Field::Absent,
            },
        }
    }

    fn object_member_at(
        &mut self,
        heap: &Rc<super::HeapVersion>,
        id: &ObjectId,
        query: &mut MemberRead<'_>,
        depth: usize,
    ) -> Field {
        // A copy child allocated after `heap` was frozen was pristine at that version: its
        // initial storage is what the frozen read sees. An unallocated input object inherits
        // whatever remainder its ancestors hold in `heap` itself, never another branch's state.
        let storage = heap.object(id).or_else(|| {
            if let Some(path) = heap.input_paths.get(id).cloned() {
                let remainder = self
                    .derived_input_remainder_at(heap, &path)
                    .unwrap_or(Remainder::Input);
                Some(Rc::new(ObjectVersion {
                    revision: heap.id,
                    multiplicity: Multiplicity::Singleton,
                    data: ObjectData::Map {
                        fields: Rc::default(),
                        remainder,
                    },
                    strings: None,
                }))
            } else {
                self.heap
                    .arena
                    .derived
                    .borrow()
                    .get(id)
                    .filter(|_| !heap.has_allocated_object(id))
                    .cloned()
            }
        });
        let Some(storage) = storage else {
            return Field::Unknown;
        };
        let ObjectData::Map { fields, remainder } = &storage.data else {
            return Field::Unknown;
        };
        if query.key.is_none() && !fields.is_empty() {
            return Field::Unknown;
        }
        if let Some(field) = query.key.and_then(|key| fields.get(key)) {
            return field.clone();
        }
        match remainder {
            Remainder::Closed => Field::Absent,
            Remainder::Input => heap
                .input_paths
                .get(id)
                .map_or(Field::Unknown, |path| self.input_slot(heap, path, query)),
            Remainder::Decoded {
                decoder: _,
                source: _,
            } if query.key.is_none() => Field::Unknown,
            Remainder::Decoded { decoder, source } => {
                super::heap::decoded_missing_field(id, *decoder, source, &self.heap.arena)
            }
            Remainder::Open | Remainder::Unknown { inputs: _ } => Field::Unknown,
            Remainder::Layered(layers) => {
                self.resolve_layers_at(id, heap, heap.input_paths.get(id), layers, query, depth)
            }
        }
    }

    /// The destination member after mergo merged the source member into it.
    ///
    /// Without overwrite, an absent or nil source member leaves the destination; two maps merge
    /// in place; an absent or empty destination member takes the source's; otherwise the
    /// destination keeps its own. With overwrite, an absent source member leaves the destination,
    /// a nil one is written, two maps merge in place and anything else is replaced.
    fn merge_field(
        &self,
        destination: &Field,
        source: &Field,
        overwrite: bool,
        payload: bool,
    ) -> Field {
        let mut budget = MAX_MERGE_WORK;
        let mut memo = AHashMap::new();
        let field = self.merge_within(
            destination,
            source,
            overwrite,
            payload,
            &mut budget,
            &mut memo,
        );
        if budget == 0 {
            let _bound =
                tracing::debug_span!(target: "helm_schema_ir::counters", "merge_field_bound")
                    .entered();
        }
        field
    }

    fn merge_within(
        &self,
        destination: &Field,
        source: &Field,
        overwrite: bool,
        payload: bool,
        budget: &mut usize,
        memo: &mut AHashMap<MergeMemoKey, Field>,
    ) -> Field {
        let key = MergeMemoKey {
            destination: field_memo_key(destination),
            source: field_memo_key(source),
        };
        if let Some(cached) = memo.get(&key) {
            return cached.clone();
        }
        let Some(remaining) = budget.checked_sub(1) else {
            return Field::Unknown;
        };
        *budget = remaining;
        let result = match (destination, source) {
            (destination, Field::Absent) => destination.clone(),
            (destination, Field::Select { decision, yes, no })
                if payload || opaque_optional_select_value(decision, yes, no).is_none() =>
            {
                Field::select(
                    Rc::clone(decision),
                    self.merge_within(destination, yes, overwrite, payload, budget, memo),
                    self.merge_within(destination, no, overwrite, payload, budget, memo),
                )
            }
            (Field::Select { decision, yes, no }, source)
                if payload || opaque_optional_select_value(decision, yes, no).is_none() =>
            {
                Field::select(
                    Rc::clone(decision),
                    self.merge_within(yes, source, overwrite, payload, budget, memo),
                    self.merge_within(no, source, overwrite, payload, budget, memo),
                )
            }
            (destination, source)
                if !payload
                    && (opaque_optional_unresolved(destination).is_some()
                        || opaque_optional_unresolved(source).is_some()) =>
            {
                self.merge_opaque_optional(destination, source, overwrite)
            }
            (Field::Present(value), Field::Unknown) if !overwrite => {
                self.merge_unknown(value, payload)
            }
            // An unknown earlier member decides nothing `mergeOverwrite` writes over; an unknown
            // final member decides the key.
            (Field::Unknown, Field::Present(_)) if !overwrite => Field::Unknown,
            (Field::Absent | Field::Present(_) | Field::Unknown, Field::Unknown)
            | (Field::Select { .. }, _)
            | (_, Field::Select { .. }) => Field::Unknown,
            (destination, Field::Present(source)) => {
                if let ValueNode::Select { decision, yes, no } = source.node.as_ref() {
                    let yes_field = Field::Present(yes.clone());
                    let no_field = Field::Present(no.clone());
                    Field::select(
                        Rc::clone(decision),
                        self.merge_within(
                            destination,
                            &yes_field,
                            overwrite,
                            payload,
                            budget,
                            memo,
                        ),
                        self.merge_within(destination, &no_field, overwrite, payload, budget, memo),
                    )
                } else if let Field::Present(value) = destination
                    && let ValueNode::Select { decision, yes, no } = value.node.as_ref()
                {
                    let yes_field = Field::Present(yes.clone());
                    let no_field = Field::Present(no.clone());
                    let source_field = Field::Present(source.clone());
                    Field::select(
                        Rc::clone(decision),
                        self.merge_within(
                            &yes_field,
                            &source_field,
                            overwrite,
                            payload,
                            budget,
                            memo,
                        ),
                        self.merge_within(
                            &no_field,
                            &source_field,
                            overwrite,
                            payload,
                            budget,
                            memo,
                        ),
                    )
                } else {
                    self.merge_leaf(destination.clone(), source, overwrite, payload)
                }
            }
        };
        if *budget > 0 {
            memo.insert(key, result.clone());
        }
        result
    }

    /// Collapses a non-payload merge involving an opaque-optional unresolved field (`Select(opaque,
    /// Absent, Present(val))`) directly to its exact value set without multiplying `merge_leaf`'s
    /// map/non-map branches across opaque unknowns.
    fn merge_opaque_optional(&self, destination: &Field, source: &Field, overwrite: bool) -> Field {
        let dst_opt = opaque_optional_unresolved(destination);
        let src_opt = opaque_optional_unresolved(source);
        match (dst_opt, src_opt) {
            (Some(dst_val), Some(src_val)) => Field::select(
                self.unknown_test(),
                Field::Absent,
                Field::Present(Value::select(
                    self.unknown_test(),
                    dst_val.clone(),
                    src_val.clone(),
                )),
            ),
            (None, Some(src_val)) => match destination {
                Field::Absent => source.clone(),
                Field::Unknown | Field::Select { .. } => Field::Unknown,
                Field::Present(dst_val) => {
                    if !overwrite
                        && self.map_test(dst_val).constant_outcome() == Some(false)
                        && known_nonempty_nonmap(dst_val)
                    {
                        Field::Present(dst_val.clone())
                    } else {
                        Field::Present(Value::select(
                            self.unknown_test(),
                            dst_val.clone(),
                            src_val.clone(),
                        ))
                    }
                }
            },
            (Some(dst_val), None) => match source {
                Field::Absent => destination.clone(),
                Field::Unknown | Field::Select { .. } => Field::Unknown,
                Field::Present(src_val) => {
                    let skipped = if overwrite {
                        self.absent_test(src_val, false)
                    } else {
                        self.nil_test(src_val)
                    };
                    Field::select(
                        skipped,
                        destination.clone(),
                        Field::Present(Value::select(
                            self.unknown_test(),
                            dst_val.clone(),
                            src_val.clone(),
                        )),
                    )
                }
            },
            (None, None) => Field::Unknown,
        }
    }

    /// Merges one source leaf into one destination leaf (`merge.go:58-166`): with overwrite the
    /// destination stays where the source lacks the key or both are maps (merged in place), and
    /// takes the source member, nil included, elsewhere; without overwrite the source member is
    /// assigned where it is not nil, the destination is empty and not both are maps.
    fn merge_leaf(
        &self,
        destination: Field,
        source: &Value,
        overwrite: bool,
        payload: bool,
    ) -> Field {
        let destination_value = match &destination {
            Field::Present(value) => Some(value.clone()),
            Field::Absent => None,
            Field::Unknown if overwrite => return self.overwrite_unknown(source, payload),
            Field::Unknown
            | Field::Select {
                decision: _,
                yes: _,
                no: _,
            } => return Field::Unknown,
        };
        let kept = if payload {
            destination
        } else {
            self.split_field(destination)
        };
        let assigned = Field::Present(if payload {
            source.clone()
        } else {
            self.split_leaf(source).unwrap_or_else(|| source.clone())
        });
        let Some(value) = destination_value else {
            return if overwrite {
                Field::select(self.absent_test(source, payload), kept, assigned)
            } else {
                Field::select(self.nil_test(source), kept, assigned)
            };
        };
        let destination_is_nil_map = matches!(
            value.node.as_ref(),
            ValueNode::Leaf(Leaf {
                datum: Datum::Map {
                    target: None,
                    view: _,
                },
                origin: _,
            })
        );
        if destination_is_nil_map {
            let skipped = if overwrite {
                self.absent_test(source, payload)
            } else {
                self.nil_test(source)
            };
            return Field::select(skipped, kept, assigned);
        }
        let (dst_is_map, dst_map, dst_nonmap) = if payload {
            (self.map_test(&value), value.clone(), value.clone())
        } else {
            self.map_split(&value)
        };
        let (src_is_map, _src_map, src_nonmap) = if payload {
            (self.map_test(source), source.clone(), source.clone())
        } else {
            self.map_split(source)
        };
        let nonempty = (!overwrite).then(|| {
            if payload && let Some(path) = value.identity() {
                self.input_decision(Guard::Truthy { path: path.clone() })
            } else {
                self.test(&value)
            }
        });
        let map_src_nonmap = if let Some(nonempty) = &nonempty {
            Field::select(
                Rc::clone(nonempty),
                Field::Present(dst_map.clone()),
                Field::Present(src_nonmap),
            )
        } else {
            Field::Present(src_nonmap)
        };
        let nonmap_replacement = if let Some(nonempty) = nonempty {
            Field::select(nonempty, Field::Present(dst_nonmap), assigned)
        } else {
            assigned
        };
        // A recursive merge retains the destination object's identity but changes its contents.
        let recursive = Field::Present(if payload {
            merged_map_member()
        } else {
            dst_map
        });
        let merged = Field::select(
            dst_is_map,
            Field::select(src_is_map, recursive, map_src_nonmap),
            nonmap_replacement,
        );
        let skipped = if overwrite {
            self.absent_test(source, payload)
        } else {
            self.nil_test(source)
        };
        Field::select(skipped, kept, merged)
    }

    /// `merge` of an unknown source member into the destination member `value`: it leaves a
    /// member alone that is neither empty nor a map, and a map that is not empty stays one.
    fn merge_unknown(&self, value: &Value, payload: bool) -> Field {
        if known_nonempty_nonmap(value) {
            return Field::Present(value.clone());
        }
        if !payload {
            return Field::Unknown;
        }
        if let ValueNode::Select { decision, yes, no } = value.node.as_ref() {
            return Field::select(
                Rc::clone(decision),
                self.merge_unknown(yes, payload),
                self.merge_unknown(no, payload),
            );
        }
        let Some(path) = value.identity() else {
            return Field::Unknown;
        };
        Field::select(
            self.input_decision(Guard::Truthy { path: path.clone() }),
            Field::select(
                self.map_test(value),
                Field::Present(merged_map_member()),
                Field::Present(value.clone()),
            ),
            Field::Unknown,
        )
    }

    /// `mergeOverwrite` of one source leaf over an unknown destination member: it stays unknown
    /// where the source lacks the key; whatever it holds, a present non-map source member
    /// replaces it, and a map source member merges into a map or replaces a non-map, a map
    /// either way.
    fn overwrite_unknown(&self, source: &Value, payload: bool) -> Field {
        let (map, assigned) = if payload {
            (Field::Present(merged_map_member()), source.clone())
        } else {
            (
                Field::Unknown,
                self.split_leaf(source).unwrap_or_else(|| source.clone()),
            )
        };
        Field::select(
            self.absent_test(source, payload),
            Field::Unknown,
            Field::select(self.map_test(source), map, Field::Present(assigned)),
        )
    }

    fn apply_merge_layer(
        &self,
        field: Field,
        guard: &[(Rc<FrozenTest>, bool)],
        member: &Field,
        overwrite: bool,
        payload: bool,
        budget: &mut usize,
    ) -> Field {
        let Some(remaining) = budget.checked_sub(1) else {
            return Field::Unknown;
        };
        *budget = remaining;
        if guard.is_empty() {
            return self.merge_field(&field, member, overwrite, payload);
        }
        let split_root = match &field {
            Field::Select { decision, yes, no } => Some((
                Rc::clone(decision),
                yes.as_ref().clone(),
                no.as_ref().clone(),
            )),
            Field::Present(value) => match value.node.as_ref() {
                ValueNode::Select { decision, yes, no } => Some((
                    Rc::clone(decision),
                    Field::Present(yes.clone()),
                    Field::Present(no.clone()),
                )),
                ValueNode::Leaf(_) => None,
            },
            Field::Absent | Field::Unknown => None,
        };
        if let Some((decision, yes, no)) = split_root
            && guard.iter().any(|(edge, _)| {
                decision.implies_outcome(true, edge).is_some()
                    || decision.implies_outcome(false, edge).is_some()
            })
        {
            let apply_arm = |arm: Field, branch: bool, budget: &mut usize| -> Field {
                let mut rest = Vec::with_capacity(guard.len());
                for (edge, edge_taken) in guard {
                    match decision.implies_outcome(branch, edge) {
                        Some(outcome) if outcome != *edge_taken => return arm,
                        Some(_) => {}
                        None => rest.push((Rc::clone(edge), *edge_taken)),
                    }
                }
                let mut restrict_budget = MAX_MERGE_WORK;
                let arm_member = field_under(member, &decision, branch, &mut restrict_budget);
                self.apply_merge_layer(arm, &rest, &arm_member, overwrite, payload, budget)
            };
            let new_yes = apply_arm(yes, true, budget);
            let new_no = apply_arm(no, false, budget);
            return Field::select(decision, new_yes, new_no);
        }
        let Some(((decision, taken), tail)) = guard.split_first() else {
            return self.merge_field(&field, member, overwrite, payload);
        };
        if let Some(constant) = decision.constant_outcome() {
            if constant != *taken {
                return field;
            }
            return self.apply_merge_layer(field, tail, member, overwrite, payload, budget);
        }
        let mut rest = Vec::with_capacity(tail.len());
        for (edge, edge_taken) in tail {
            match decision.implies_outcome(*taken, edge) {
                Some(outcome) if outcome != *edge_taken => return field,
                Some(_) => {}
                None => rest.push((Rc::clone(edge), *edge_taken)),
            }
        }
        let mut restrict_budget = MAX_MERGE_WORK;
        let active_field = field_under(&field, decision, *taken, &mut restrict_budget);
        let active_member = field_under(member, decision, *taken, &mut restrict_budget);
        let merged = self.apply_merge_layer(
            active_field,
            &rest,
            &active_member,
            overwrite,
            payload,
            budget,
        );
        let untouched = field_under(&field, decision, !*taken, &mut restrict_budget);
        if *taken {
            Field::select(Rc::clone(decision), merged, untouched)
        } else {
            Field::select(Rc::clone(decision), untouched, merged)
        }
    }

    /// A destination field with its unresolved input leaf split by whether it is a map.
    fn split_field(&self, field: Field) -> Field {
        match field {
            Field::Present(value) => Field::Present(self.split_leaf(&value).unwrap_or(value)),
            Field::Absent
            | Field::Unknown
            | Field::Select {
                decision: _,
                yes: _,
                no: _,
            } => field,
        }
    }

    /// Whether a source member is nil or absent: mergo skips it unless it overwrites.
    fn nil_test(&self, value: &Value) -> Rc<FrozenTest> {
        let ValueNode::Leaf(Leaf { datum, origin }) = value.node.as_ref() else {
            return self.unknown_test();
        };
        match datum {
            Datum::Scalar {
                go_type: super::ScalarType::Nil | super::ScalarType::Invalid,
                content: _,
            } => self.constant_test(true),
            Datum::Unknown(UnknownValue { types, aliases: _ }) => match (&origin.identity, types) {
                (
                    Some(path),
                    TypeCoverage::Unresolved | TypeCoverage::Map(_) | TypeCoverage::InputNonMap,
                ) => {
                    let nil = super::kinds::input_nil_predicate(path);
                    self.heap
                        .arena
                        .decision(nil.clone(), nil.negated(), Coverage::Exact)
                }
                // A value of a Go map type, a nested merge's member among them, is never the nil
                // interface, like a known map.
                (None, TypeCoverage::Map(_)) => self.constant_test(false),
                (
                    _,
                    TypeCoverage::Unresolved
                    | TypeCoverage::InputNonMap
                    | TypeCoverage::Scalar(_)
                    | TypeCoverage::Sequence,
                ) => self.unknown_test(),
            },
            Datum::Text(_)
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
            } => self.constant_test(false),
        }
    }

    /// Whether a source member is absent: its key is not in the source map. A literal key reads
    /// its slot's presence with the member ([`merge_source_slot`]); a member wildcard keeps the
    /// absence atom, which the merged member table reads as the absent class.
    fn absent_test(&self, value: &Value, wildcard: bool) -> Rc<FrozenTest> {
        let ValueNode::Leaf(Leaf { datum, origin }) = value.node.as_ref() else {
            return self.unknown_test();
        };
        match datum {
            Datum::Scalar {
                go_type: super::ScalarType::Invalid,
                content: _,
            } => self.constant_test(true),
            Datum::Unknown(UnknownValue { types, aliases: _ }) => {
                // A decoded member, or a value of a Go map type outside the inputs such as a
                // nested merge's member, is present wherever it is read.
                if matches!(
                    origin.derivation.as_ref().map(|d| &d.operation),
                    Some(super::relationship::ValueOperation::DecodedMember(_))
                ) || (origin.identity.is_none() && matches!(types, TypeCoverage::Map(_)))
                {
                    return self.constant_test(false);
                }
                match &origin.identity {
                    None => self.unknown_test(),
                    Some(_) if !wildcard => self.constant_test(false),
                    Some(path) => {
                        let absent = Predicate::from(Guard::Absent { path: path.clone() });
                        self.heap
                            .arena
                            .decision(absent.clone(), absent.negated(), Coverage::Exact)
                    }
                }
            }
            Datum::Text(_)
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
            } => self.constant_test(false),
        }
    }

    /// Whether a member holds a map, the case where mergo recurses instead of assigning.
    fn map_test(&self, value: &Value) -> Rc<FrozenTest> {
        let mut budget = 64_usize;
        self.map_test_within(value, &mut budget)
    }

    fn map_test_within(&self, value: &Value, budget: &mut usize) -> Rc<FrozenTest> {
        let Some(next) = budget.checked_sub(1) else {
            return self.unknown_test();
        };
        *budget = next;
        match value.node.as_ref() {
            ValueNode::Select {
                decision: _,
                yes,
                no,
            } => {
                let yes = self.map_test_within(yes, budget);
                let Some(outcome) = yes.constant_outcome() else {
                    return self.unknown_test();
                };
                let no = self.map_test_within(no, budget);
                if no.constant_outcome() == Some(outcome) {
                    yes
                } else {
                    self.unknown_test()
                }
            }
            ValueNode::Leaf(Leaf { datum, origin }) => match datum {
                Datum::Map { view: _, target: _ } => self.constant_test(true),
                Datum::Unknown(UnknownValue { types, aliases: _ }) => match types {
                    TypeCoverage::Map(_) => self.constant_test(true),
                    TypeCoverage::InputNonMap
                    | TypeCoverage::Scalar(_)
                    | TypeCoverage::Sequence => self.constant_test(false),
                    TypeCoverage::Unresolved => origin.identity.as_ref().map_or_else(
                        || self.unknown_test(),
                        |path| {
                            let object = Predicate::from(Guard::TypeIs {
                                path: path.clone(),
                                schema_type: "object".to_owned(),
                            });
                            self.heap.arena.decision(
                                object.clone(),
                                object.negated(),
                                Coverage::Exact,
                            )
                        },
                    ),
                },
                Datum::Text(_)
                | Datum::Scalar {
                    go_type: _,
                    content: _,
                }
                | Datum::Sequence(_)
                | Datum::Strings(_)
                | Datum::Slot {
                    backing: _,
                    index: _,
                } => self.constant_test(false),
            },
        }
    }

    /// Whether a member is a map, and the member as seen where it is and where it is not:
    /// an unresolved input reads as a map in one arm and as a non-map in the other.
    fn map_split(&self, value: &Value) -> (Rc<FrozenTest>, Value, Value) {
        let test = self.map_test(value);
        let ValueNode::Leaf(Leaf {
            datum:
                Datum::Unknown(UnknownValue {
                    types: TypeCoverage::Unresolved,
                    aliases,
                }),
            origin,
        }) = value.node.as_ref()
        else {
            return (test, value.clone(), value.clone());
        };
        let nonmap_aliases = if origin.derivation.is_none()
            && let Some(path) = &origin.identity
            && *aliases == super::Reach::Top
        {
            super::Reach::bounded(BTreeSet::new(), BTreeSet::from([path.clone()]))
        } else {
            aliases.clone()
        };
        let typed = |types, aliases| Value {
            node: Rc::new(ValueNode::Leaf(Leaf {
                datum: Datum::Unknown(UnknownValue { types, aliases }),
                origin: origin.clone(),
            })),
        };
        (
            test,
            typed(TypeCoverage::Map(MapType::Interface), aliases.clone()),
            typed(TypeCoverage::InputNonMap, nonmap_aliases),
        )
    }

    /// An unresolved input leaf split by whether it is a map; `None` for any other value.
    fn split_leaf(&self, value: &Value) -> Option<Value> {
        let ValueNode::Leaf(Leaf {
            datum:
                Datum::Unknown(UnknownValue {
                    types: TypeCoverage::Unresolved,
                    aliases: _,
                }),
            origin,
        }) = value.node.as_ref()
        else {
            return None;
        };
        origin.identity.as_ref()?;
        let (test, map, scalar) = self.map_split(value);
        Some(Value::select(test, map, scalar))
    }

    pub(super) fn constant_test(&self, value: bool) -> Rc<FrozenTest> {
        let (when_true, when_false) = if value {
            (Predicate::True, Predicate::False)
        } else {
            (Predicate::False, Predicate::True)
        };
        self.heap
            .arena
            .decision(when_true, when_false, Coverage::Exact)
    }

    pub(super) fn unknown_test(&self) -> Rc<FrozenTest> {
        self.heap
            .arena
            .decision(Predicate::False, Predicate::False, Coverage::Partial)
    }

    fn merge_select_into(
        &mut self,
        target: &ObjectId,
        mut source: &Value,
        active: &super::guard::RuntimeGuard,
        overwrite: bool,
        depth: usize,
        guard: &Outcomes,
    ) -> bool {
        if active.is_impossible() {
            return true;
        }
        while let ValueNode::Select { decision, yes, no } = source.node.as_ref() {
            match active.implies_test(decision) {
                Some(true) => source = yes,
                Some(false) => source = no,
                None => {
                    let yes_nonmap = is_known_nonmap(yes);
                    let no_nonmap = is_known_nonmap(no);
                    if yes_nonmap && no_nonmap {
                        return true;
                    }
                    if depth >= MAX_MERGE_DEPTH || guard.len() >= 24 {
                        return false;
                    }
                    let mut branch = |arm: &Value, taken: bool, next_depth: usize| -> bool {
                        let arm_guard = extended(guard, decision, taken);
                        let arm_active = self.heap.arena.conjoin_edge(
                            active,
                            &super::DecisionEdge {
                                test: Rc::clone(decision),
                                taken,
                            },
                        );
                        self.merge_select_into(
                            target,
                            arm,
                            &arm_active,
                            overwrite,
                            next_depth,
                            &arm_guard,
                        )
                    };
                    if yes_nonmap {
                        return branch(no, false, depth);
                    }
                    if no_nonmap {
                        return branch(yes, true, depth);
                    }
                    if guard.len() >= 12 {
                        return false;
                    }
                    return branch(yes, true, depth + 1) && branch(no, false, depth + 1);
                }
            }
        }
        self.merge_map_into(target, source, overwrite, depth, guard)
    }

    /// Merges `source` into the map object `target` as mergo does, in place. Returns false when
    /// the merge cannot be represented; the caller then widens its operands.
    pub(super) fn merge_into(
        &mut self,
        target: &ObjectId,
        source: &Value,
        overwrite: bool,
        depth: usize,
        guard: &Outcomes,
    ) -> bool {
        if depth > MAX_MERGE_DEPTH {
            return false;
        }
        let source = self.consumed(source);
        if matches!(source.node.as_ref(), ValueNode::Select { .. }) {
            let mut active = self.heap.arena.path_guard(&self.active);
            for (edge_decision, taken) in guard.iter() {
                active = self.heap.arena.conjoin_edge(
                    &active,
                    &super::DecisionEdge {
                        test: Rc::clone(edge_decision),
                        taken: *taken,
                    },
                );
            }
            return self.merge_select_into(target, &source, &active, overwrite, depth, guard);
        }
        self.merge_map_into(target, &source, overwrite, depth, guard)
    }

    #[inline(never)]
    fn merge_map_into(
        &mut self,
        target: &ObjectId,
        source: &Value,
        overwrite: bool,
        depth: usize,
        guard: &Outcomes,
    ) -> bool {
        let Some(source) = map_operand(source) else {
            return false;
        };
        let Some(storage) = self.heap.version.object(target) else {
            return false;
        };
        let ObjectVersion {
            revision: _,
            multiplicity: Multiplicity::Singleton,
            data,
            strings: _,
        } = storage.as_ref()
        else {
            return false;
        };
        let ObjectData::Map { fields, remainder } = data else {
            return matches!(data, ObjectData::Widened { .. })
                && self.widen_single_object(target, &source);
        };
        let frozen = self.heap.freeze(&source);
        let mut explicit: BTreeSet<String> = fields.keys().cloned().collect();
        let source_keys = Self::known_member_keys(&frozen);
        let Some((source_keys, source_open)) = source_keys else {
            return false;
        };
        // An unwritten key receiving a scalar on one branch can stay in its source
        // layer. No nested map is mutated, and a join can still read the other arm.
        let mut layered = source_open;
        let closed_base = matches!(remainder, Remainder::Closed)
            || matches!(remainder, Remainder::Layered(layers) if matches!(layers.base, Base::Closed));
        for key in source_keys {
            if closed_base
                && (!self.active.is_empty() || !guard.is_empty())
                && !explicit.contains(&key)
                && matches!(self.member_at(&frozen, &key), Field::Present(ref value)
                    if self.map_test(value).constant_outcome() == Some(false))
            {
                layered = true;
            } else {
                explicit.insert(key);
            }
        }
        let path = self.heap.version.input_paths.get(target).cloned();
        // An unknown member of the source says nothing of its strings, but the source may.
        let strings = (source_open && source.operation_preimage().is_some())
            .then(|| self.merged_strings(target, &source))
            .flatten();
        let mut undescribed = false;
        let mut writes = Vec::new();
        // Mergo walks source keys in Go's random map order; when two of them recurse into one
        // shared nested map, the result depends on that order, so it is not represented.
        let mut nested = BTreeSet::new();
        for key in &explicit {
            let destination =
                self.merge_destination_field(target, path.as_ref(), fields, remainder, key);
            let member = self.merge_source_member(&frozen, key, overwrite);
            if matches!(member, Field::Absent) {
                continue;
            }
            undescribed |= matches!(member, Field::Unknown);
            let effective_destination = if guard.is_empty() {
                destination.clone()
            } else {
                restrict_field_by_guard(&destination, guard, 0)
            };
            let Some(merged) = self.merge_explicit_key(
                target,
                path.as_ref(),
                key,
                &effective_destination,
                &member,
                overwrite,
                depth,
                guard,
                &mut nested,
            ) else {
                return false;
            };
            writes.push((key.clone(), guarded(guard, merged, &destination)));
        }
        for (key, field) in writes {
            if !self.heap.write(target, &key, field) {
                return false;
            }
        }
        if layered {
            let layer = MergeLayer {
                source: frozen,
                overwrite,
                explicit: Rc::new(explicit),
                guard: Rc::clone(guard),
            };
            if !self.push_layer(target, &layer, depth) {
                return false;
            }
        }
        if undescribed && let Some(strings) = strings {
            let read_at = self.heap.version.id;
            self.heap
                .state_strings(target, StringContents { read_at, ..strings });
        }
        true
    }

    /// What holds of the strings of `target` once it also holds members of `source`.
    fn merged_strings(&self, target: &ObjectId, source: &Value) -> Option<StringContents> {
        let target = Value::leaf(Datum::Map {
            view: MapType::Interface,
            target: Some(target.clone()),
        });
        StringContents::of(&target, self)?.and(
            &StringContents::of(source, self)?,
            &self.heap.arena.predicate_memo,
        )
    }

    fn widen_single_object(&mut self, target: &ObjectId, source: &Value) -> bool {
        let mut reach = super::ReachSet::default();
        reach.objects.insert(target.clone());
        super::operations::widen_key_aliases(&reach, source, self, lost!(flat Merge))
    }

    fn merge_destination_field(
        &mut self,
        target: &ObjectId,
        path: Option<&ValuesPath>,
        fields: &super::ObjectFields,
        remainder: &Remainder,
        key: &str,
    ) -> Field {
        if let Some(field) = fields.get(key) {
            return field.clone();
        }
        match remainder {
            Remainder::Closed => Field::Absent,
            Remainder::Input => path.map_or(Field::Unknown, |path| {
                let mut child = path.clone();
                child.push(key);
                Field::Present(Value::input(child))
            }),
            Remainder::Layered(layers) => {
                let layers = Rc::clone(layers);
                self.resolve_layers(target, path, &layers, key)
            }
            Remainder::Decoded { decoder, source } => {
                super::heap::decoded_missing_field(target, *decoder, source, &self.heap.arena)
            }
            Remainder::Open | Remainder::Unknown { inputs: _ } => Field::Unknown,
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "keeps explicit key merge parameters together without a single-use wrapper"
    )]
    fn merge_explicit_key(
        &mut self,
        target: &ObjectId,
        path: Option<&ValuesPath>,
        key: &str,
        destination: &Field,
        member: &Field,
        overwrite: bool,
        depth: usize,
        guard: &Outcomes,
        nested: &mut BTreeSet<ObjectId>,
    ) -> Option<Field> {
        let pre_heap = Rc::clone(&self.heap.version);
        let mut nested_unknown: Option<(super::ReachSet, bool)> = None;
        let mut key_nested = BTreeSet::new();
        let mut nested_work = NestedMergeWork::default();
        self.merge_nested(
            target,
            key,
            destination,
            member,
            overwrite,
            depth,
            (guard, guard),
            (nested, &mut key_nested),
            &mut nested_unknown,
            &mut nested_work,
        )
        .ok()?;
        nested.extend(key_nested);
        let merged = self.merge_field(destination, member, overwrite, false);
        Some(if let Some((aliases, replace_anon)) = nested_unknown {
            let unknown_value =
                self.unknown_nested_value(&aliases, &pre_heap, destination, member, path, key);
            replace_unknown_fields(
                &merged,
                Some(&unknown_value),
                replace_anon,
                &nested_work.layered_influences,
            )
        } else if !nested_work.layered_influences.is_empty() {
            replace_unknown_fields(&merged, None, false, &nested_work.layered_influences)
        } else {
            merged
        })
    }

    /// Recurses into a nested map both members may hold, mutating the destination's own object
    /// so that its earlier aliases see the merge.
    /// Merges a source member into the destination member's own map where both may be maps.
    /// Each alternative of the destination is a separate map; its merge applies only under the
    /// branch outcomes that select it. Returns `Ok(true)` when a guard-dependent nested merge
    /// mutated a child map, `Ok(false)` when only guard-independent leaves were visited, and
    /// `Err(())` when the merge must widen the parent destination.
    #[expect(
        clippy::too_many_arguments,
        reason = "keeps parent key context, nested unknown accumulator, and DAG work tracker together across recursive field/value arms"
    )]
    fn merge_nested(
        &mut self,
        parent: &ObjectId,
        key: &str,
        destination: &Field,
        source: &Field,
        overwrite: bool,
        depth: usize,
        guards: (&Outcomes, &Outcomes),
        nested: (&BTreeSet<ObjectId>, &mut BTreeSet<ObjectId>),
        unknown: &mut Option<(super::ReachSet, bool)>,
        work: &mut NestedMergeWork,
    ) -> Result<bool, ()> {
        let (guard, source_guard) = guards;
        let (earlier_nested, key_nested) = nested;
        if matches!(destination, Field::Absent) {
            return Ok(false);
        }
        let source = match source {
            Field::Absent | Field::Unknown => return Ok(false),
            Field::Select { decision, yes, no } => {
                return self.merge_nested_select_source(
                    parent,
                    key,
                    destination,
                    (decision, yes, no),
                    overwrite,
                    depth,
                    (guard, source_guard),
                    (earlier_nested, key_nested),
                    unknown,
                    work,
                );
            }
            Field::Present(source) => source,
        };
        if self.map_test(source).constant_outcome() == Some(false) {
            return Ok(false);
        }
        let Some(remaining) = work.remaining.checked_sub(1) else {
            return Err(());
        };
        work.remaining = remaining;
        match destination {
            Field::Absent => Ok(false),
            Field::Unknown => self.merge_nested_unknown_dest(parent, key, source, unknown, work),
            Field::Select { decision, yes, no } => {
                if let Some((_, taken)) = guard.iter().find(|(test, _)| Rc::ptr_eq(test, decision))
                {
                    let arm = if *taken { yes } else { no };
                    let key_entry = (Rc::as_ptr(arm).addr(), guard_key(guard));
                    if work.noop_fields.contains(&key_entry) {
                        return Ok(false);
                    }
                    return self.merge_nested(
                        parent,
                        key,
                        arm,
                        &Field::Present(source.clone()),
                        overwrite,
                        depth,
                        (guard, source_guard),
                        (earlier_nested, key_nested),
                        unknown,
                        work,
                    );
                }
                let mut mutated = false;
                for (arm, taken) in [(yes, true), (no, false)] {
                    let arm_guard = extended(guard, decision, taken);
                    let key_entry = (Rc::as_ptr(arm).addr(), guard_key(&arm_guard));
                    if work.noop_fields.contains(&key_entry) {
                        continue;
                    }
                    let arm_mutated = self.merge_nested(
                        parent,
                        key,
                        arm,
                        &Field::Present(source.clone()),
                        overwrite,
                        depth,
                        (&arm_guard, source_guard),
                        (earlier_nested, key_nested),
                        unknown,
                        work,
                    )?;
                    if !arm_mutated {
                        work.noop_fields.insert(key_entry);
                    }
                    mutated |= arm_mutated;
                }
                Ok(mutated)
            }
            Field::Present(destination) => self.merge_nested_value(
                parent,
                destination,
                source,
                overwrite,
                depth,
                (guard, source_guard),
                (earlier_nested, key_nested),
                unknown,
                work,
            ),
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors merge_nested for Field::Select source splitting without allocating a wrapper"
    )]
    fn merge_nested_select_source(
        &mut self,
        parent: &ObjectId,
        key: &str,
        destination: &Field,
        choice: (&Rc<FrozenTest>, &Field, &Field),
        overwrite: bool,
        depth: usize,
        guards: (&Outcomes, &Outcomes),
        nested: (&BTreeSet<ObjectId>, &mut BTreeSet<ObjectId>),
        unknown: &mut Option<(super::ReachSet, bool)>,
        work: &mut NestedMergeWork,
    ) -> Result<bool, ()> {
        let (decision, yes, no) = choice;
        let (guard, source_guard) = guards;
        let (earlier_nested, key_nested) = nested;
        let Some(remaining) = work.remaining.checked_sub(1) else {
            return Err(());
        };
        work.remaining = remaining;
        if let Some((_, taken)) = guard.iter().find(|(test, _)| Rc::ptr_eq(test, decision)) {
            let arm = if *taken { yes } else { no };
            let arm_source_guard = if source_guard
                .iter()
                .any(|(test, _)| Rc::ptr_eq(test, decision))
            {
                Rc::clone(source_guard)
            } else {
                extended(source_guard, decision, *taken)
            };
            return self.merge_nested(
                parent,
                key,
                destination,
                arm,
                overwrite,
                depth,
                (guard, &arm_source_guard),
                (earlier_nested, key_nested),
                unknown,
                work,
            );
        }
        let mut mutated = false;
        for (arm, taken) in [(yes, true), (no, false)] {
            let arm_guard = extended(guard, decision, taken);
            let arm_source_guard = extended(source_guard, decision, taken);
            mutated |= self.merge_nested(
                parent,
                key,
                destination,
                arm,
                overwrite,
                depth,
                (&arm_guard, &arm_source_guard),
                (earlier_nested, key_nested),
                unknown,
                work,
            )?;
        }
        Ok(mutated)
    }

    fn merge_nested_unknown_dest(
        &mut self,
        parent: &ObjectId,
        key: &str,
        source: &Value,
        unknown: &mut Option<(super::ReachSet, bool)>,
        work: &mut NestedMergeWork,
    ) -> Result<bool, ()> {
        if work.widened_unknown {
            return Ok(false);
        }
        let Some(reach) = self.key_aliases_of_map(&self.heap.version, parent, key, 0) else {
            return Err(());
        };
        if !super::operations::widen_key_aliases(&reach, source, self, lost!(flat Merge)) {
            return Err(());
        }
        record_nested_unknown(unknown, &reach, false);
        work.widened_unknown = true;
        Ok(false)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "matches merge_nested's recursive signature without allocating a per-call wrapper"
    )]
    fn merge_nested_value(
        &mut self,
        parent: &ObjectId,
        destination: &Value,
        source: &Value,
        overwrite: bool,
        depth: usize,
        guards: (&Outcomes, &Outcomes),
        nested: (&BTreeSet<ObjectId>, &mut BTreeSet<ObjectId>),
        unknown: &mut Option<(super::ReachSet, bool)>,
        work: &mut NestedMergeWork,
    ) -> Result<bool, ()> {
        let (guard, source_guard) = guards;
        let (earlier_nested, key_nested) = nested;
        let node_addr = Rc::as_ptr(&destination.node).addr();
        let value_key = (node_addr, guard_key(guard));
        if work.noop_values.contains(&value_key) {
            return Ok(false);
        }
        let Some(remaining) = work.remaining.checked_sub(1) else {
            return Err(());
        };
        work.remaining = remaining;
        if let ValueNode::Select { decision, yes, no } = destination.node.as_ref() {
            if let Some((_, taken)) = guard.iter().find(|(test, _)| Rc::ptr_eq(test, decision)) {
                let arm = if *taken { yes } else { no };
                return self.merge_nested_value(
                    parent,
                    arm,
                    source,
                    overwrite,
                    depth,
                    (guard, source_guard),
                    (earlier_nested, key_nested),
                    unknown,
                    work,
                );
            }
            let mut mutated = false;
            for (arm, taken) in [(yes, true), (no, false)] {
                let arm_guard = extended(guard, decision, taken);
                mutated |= self.merge_nested_value(
                    parent,
                    arm,
                    source,
                    overwrite,
                    depth,
                    (&arm_guard, source_guard),
                    (earlier_nested, key_nested),
                    unknown,
                    work,
                )?;
            }
            if !mutated {
                work.noop_values.insert(value_key);
            }
            return Ok(mutated);
        }
        if self.map_test(destination).constant_outcome() == Some(false)
            || matches!(
                destination.node.as_ref(),
                ValueNode::Leaf(Leaf {
                    datum: Datum::Map {
                        target: None,
                        view: _,
                    },
                    origin: _,
                })
            )
        {
            work.noop_values.insert(value_key);
            return Ok(false);
        }
        let Some(target) = self.nested_target(destination) else {
            return self.widen_anonymous_nested_value(
                (overwrite, depth, source_guard),
                (destination, node_addr, value_key),
                source,
                unknown,
                work,
            );
        };
        if self
            .map_target(source)
            .is_some_and(|source_id| source_id == target)
        {
            work.noop_values.insert(value_key);
            return Ok(false);
        }
        if earlier_nested.contains(&target) {
            return Err(());
        }
        key_nested.insert(target.clone());
        if self.merge_into(&target, source, overwrite, depth + 1, guard) {
            return Ok(true);
        }
        if target == *parent {
            return Err(());
        }
        if self.widen_single_object(&target, source)
            && self
                .heap
                .version
                .object(parent)
                .is_some_and(|object| matches!(&object.data, ObjectData::Map { .. }))
        {
            Ok(true)
        } else {
            Err(())
        }
    }

    fn widen_anonymous_nested_value(
        &mut self,
        context: (bool, usize, &Outcomes),
        target: (&Value, usize, (usize, GuardKey)),
        source: &Value,
        unknown: &mut Option<(super::ReachSet, bool)>,
        work: &mut NestedMergeWork,
    ) -> Result<bool, ()> {
        let (overwrite, depth, source_guard) = context;
        let (destination, node_addr, value_key) = target;
        let ValueNode::Leaf(Leaf {
            datum:
                Datum::Unknown(UnknownValue {
                    types: TypeCoverage::Unresolved | TypeCoverage::Map(_),
                    aliases: super::Reach::Bounded(reach),
                }),
            origin,
        }) = destination.node.as_ref()
        else {
            return Err(());
        };
        if origin.identity.is_some() {
            return Err(());
        }
        let source_reach = super::heap::values_reach(std::iter::once(source));
        if reach.inputs.is_empty()
            && !reach.objects.is_empty()
            && reach.objects.len() <= 4
            && depth < MAX_MERGE_DEPTH
            && let super::Reach::Bounded(src_reach) = &source_reach
        {
            let source_addr = Rc::as_ptr(&source.node).addr();
            let src_guard_key = guard_key(source_guard);
            let pending_owners: Vec<ObjectId> = reach
                .objects
                .iter()
                .filter(|owner| {
                    !work.layered_owners.contains(&(
                        (*owner).clone(),
                        source_addr,
                        src_guard_key.clone(),
                    ))
                })
                .cloned()
                .collect();
            if pending_owners.is_empty() {
                return Ok(true);
            }
            if pending_owners.iter().all(|owner| {
                !src_reach.objects.contains(owner)
                    && self.heap.version.object(owner).is_some_and(|storage| {
                        storage.multiplicity == Multiplicity::Singleton
                            && matches!(
                                &storage.data,
                                ObjectData::Map {
                                    fields: _,
                                    remainder,
                                } if remainder_accepts_nested_layer(remainder)
                            )
                    })
            }) {
                // A decoded descendant aliases its owning decoded region at an unknown nested key.
                // Recording the merged source once per `(owner, source, source_guard)` as a
                // sequence layer preserves its contents and aliases on the region without
                // polluting top-level keys, letting later top-level writes hide the nested
                // mutation, or multiplying layers across destination choice branches.
                let nested_layer = MergeLayer {
                    source: self.heap.freeze(&Value::sequence(vec![source.clone()])),
                    overwrite,
                    explicit: Rc::default(),
                    guard: Rc::clone(source_guard),
                };
                let mut all_pushed = true;
                for owner in &pending_owners {
                    if !self.push_layer(owner, &nested_layer, depth + 1) {
                        all_pushed = false;
                        break;
                    }
                }
                if all_pushed {
                    for owner in pending_owners {
                        work.layered_owners
                            .insert((owner, source_addr, src_guard_key.clone()));
                    }
                    work.layered_influences
                        .extend(self.heap.freeze(source).inputs());
                    return Ok(true);
                }
            }
        }
        if work.widened_anon.insert(node_addr) {
            if !super::operations::widen_key_aliases(reach, source, self, lost!(flat Merge)) {
                return Err(());
            }
            record_nested_unknown(unknown, reach, true);
        }
        work.noop_values.insert(value_key);
        Ok(false)
    }

    fn unknown_nested_value(
        &self,
        key_aliases: &super::ReachSet,
        pre_heap: &Rc<super::HeapVersion>,
        destination: &Field,
        member: &Field,
        parent_path: Option<&ValuesPath>,
        key: &str,
    ) -> Value {
        let mut influences = BTreeSet::new();
        if let Some(path) = parent_path {
            let mut child = path.clone();
            child.push(key);
            influences.insert(child);
        }
        if let Field::Present(value) = member {
            influences.extend(self.heap.freeze(value).inputs());
        }
        let aliases = super::Reach::Bounded(Rc::new(key_aliases.clone()))
            .union(&super::operations::field_reach(member));
        let value = Value::with_influences(
            Value::leaf(Datum::Unknown(UnknownValue {
                types: TypeCoverage::Unresolved,
                aliases,
            })),
            influences,
            lost!(flat Merge),
        );
        let mut parts = Vec::new();
        let mut seen_fields = ahash::AHashSet::new();
        let mut seen_values = ahash::AHashSet::new();
        let mut budget = 64_usize;
        if collect_field_values(
            destination,
            &mut parts,
            &mut seen_fields,
            &mut seen_values,
            &mut budget,
        ) && collect_field_values(
            member,
            &mut parts,
            &mut seen_fields,
            &mut seen_values,
            &mut budget,
        ) && !parts.is_empty()
            && parts.len() <= 16
        {
            return value.derived_with_inputs(
                FrozenValue::at(Rc::clone(pre_heap), Value::sequence(parts)),
                super::relationship::ValueOperation::MergedParts {
                    post_heap: super::relationship::HeapHandle(Rc::clone(&self.heap.version)),
                },
                BTreeSet::new(),
            );
        }
        value
    }

    fn key_aliases_of_map(
        &self,
        heap: &super::HeapVersion,
        id: &ObjectId,
        key: &str,
        depth: usize,
    ) -> Option<super::ReachSet> {
        if depth > MAX_MERGE_DEPTH {
            return None;
        }
        let storage = heap.object(id)?;
        match &storage.data {
            ObjectData::Map { fields, remainder } => {
                let mut out = super::ReachSet::default();
                let mut check_remainder = true;
                if let Some(field) = fields.get(key) {
                    if !field_contains_unknown(field) {
                        check_remainder = false;
                    }
                    let super::Reach::Bounded(reach) = super::operations::field_reach(field) else {
                        return None;
                    };
                    extend_reach_set(&mut out, &reach);
                }
                if check_remainder {
                    match remainder {
                        Remainder::Closed | Remainder::Open => {}
                        Remainder::Decoded {
                            decoder: _,
                            source: _,
                        } => {
                            out.objects.insert(id.clone());
                        }
                        Remainder::Unknown { inputs: _ } => return None,
                        Remainder::Input => {
                            let mut child = heap.input_paths.get(id)?.clone();
                            child.push(key);
                            out.inputs.insert(child);
                        }
                        Remainder::Layered(layers) => {
                            let layered = self.key_aliases_of_layers(
                                heap,
                                id,
                                heap.input_paths.get(id),
                                layers,
                                key,
                                depth + 1,
                            )?;
                            extend_reach_set(&mut out, &layered);
                        }
                    }
                }
                minimize_reach_set(out)
            }
            ObjectData::Widened {
                inputs: _,
                reachable,
            }
            | ObjectData::Opaque { reachable } => match reachable {
                super::Reach::Bounded(reach) => Some(reach.as_ref().clone()),
                super::Reach::Top => None,
            },
            ObjectData::Strings(_) => Some(super::ReachSet::default()),
        }
    }

    fn key_aliases_of_layers(
        &self,
        heap: &super::HeapVersion,
        id: &ObjectId,
        path: Option<&ValuesPath>,
        layers: &Layers,
        key: &str,
        depth: usize,
    ) -> Option<super::ReachSet> {
        if depth > MAX_MERGE_DEPTH {
            return None;
        }
        let mut out = super::ReachSet::default();
        for (child_key, child) in copy_child_entries(&self.heap.arena.copy_children.borrow(), id) {
            if child_key == key && heap.has_allocated_object(child) {
                out.objects.insert(child.clone());
            }
        }
        match &layers.base {
            Base::Closed | Base::DecodedInput(_) => {}
            Base::DecodedText {
                decoder: _,
                source: _,
            } => {
                out.objects.insert(id.clone());
            }
            Base::Copy {
                source,
                depth: CopyDepth::Deep,
            } => {
                if frozen_has_decoded_descendants(source, depth + 1) {
                    out.objects.insert(id.clone());
                }
            }
            Base::Copy {
                source,
                depth: CopyDepth::Shallow,
            } => {
                let shallow = self.key_aliases_of_frozen(source, key, depth + 1)?;
                extend_reach_set(&mut out, &shallow);
            }
            Base::Input => {
                let mut child = path?.clone();
                child.push(key);
                out.inputs.insert(child);
            }
            Base::Unknown(_, aliases) => match aliases {
                super::Reach::Bounded(reach) => extend_reach_set(&mut out, reach),
                super::Reach::Top => return None,
            },
            Base::Select {
                decision: _,
                yes,
                no,
                unknown_inputs: _,
            } => {
                for arm in [yes, no] {
                    let arm_reach =
                        self.key_aliases_of_layers(heap, id, path, arm, key, depth + 1)?;
                    extend_reach_set(&mut out, &arm_reach);
                }
            }
        }
        for layer in &layers.merges {
            if !layer.explicit.contains(key) {
                let layer_reach = self.key_aliases_of_frozen(&layer.source, key, depth + 1)?;
                extend_reach_set(&mut out, &layer_reach);
            }
        }
        minimize_reach_set(out)
    }

    fn key_aliases_of_frozen(
        &self,
        frozen: &FrozenValue,
        key: &str,
        depth: usize,
    ) -> Option<super::ReachSet> {
        if depth > MAX_MERGE_DEPTH {
            return None;
        }
        let mut out = super::ReachSet::default();
        let mut pending = vec![&frozen.value];
        while let Some(value) = pending.pop() {
            match value.node.as_ref() {
                ValueNode::Select {
                    decision: _,
                    yes,
                    no,
                } => pending.extend([yes, no]),
                ValueNode::Leaf(Leaf { datum, origin }) => match datum {
                    Datum::Map {
                        view: _,
                        target: Some(src_id),
                    } => {
                        let nested =
                            self.key_aliases_of_map(&frozen.heap, src_id, key, depth + 1)?;
                        extend_reach_set(&mut out, &nested);
                    }
                    Datum::Unknown(UnknownValue { types, aliases }) => {
                        if matches!(types, TypeCoverage::Scalar(_)) {
                            continue;
                        }
                        if let Some(path) = &origin.identity {
                            let mut child = super::heap::literal_prefix(path);
                            child.push(key);
                            out.inputs.insert(child);
                        } else {
                            match aliases {
                                super::Reach::Bounded(reach) => extend_reach_set(&mut out, reach),
                                super::Reach::Top => return None,
                            }
                        }
                    }
                    Datum::Sequence(sequence) => {
                        let items = sequence.items()?;
                        pending.extend(items);
                    }
                    Datum::Map {
                        view: _,
                        target: None,
                    }
                    | Datum::Text(_)
                    | Datum::Scalar {
                        go_type: _,
                        content: _,
                    }
                    | Datum::Strings(_)
                    | Datum::Slot {
                        backing: _,
                        index: _,
                    } => {}
                },
            }
        }
        minimize_reach_set(out)
    }

    fn nested_target(&mut self, value: &Value) -> Option<ObjectId> {
        match value.node.as_ref() {
            ValueNode::Leaf(Leaf {
                datum: Datum::Map { view: _, target },
                origin: _,
            }) => target.clone(),
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Unknown(UnknownValue {
                        types: TypeCoverage::Unresolved | TypeCoverage::Map(_),
                        aliases: _,
                    }),
                origin,
            }) if origin.derivation.is_none() => {
                let path = origin.identity.clone()?;
                Some(self.input_object(&path))
            }
            ValueNode::Leaf(Leaf {
                datum: _,
                origin: _,
            })
            | ValueNode::Select {
                decision: _,
                yes: _,
                no: _,
            } => None,
        }
    }

    /// The keys a frozen map lists, and whether its key set is open beyond them.
    fn known_member_keys(frozen: &FrozenValue) -> Option<(BTreeSet<String>, bool)> {
        match frozen.value.node.as_ref() {
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Map {
                        view: _,
                        target: None,
                    },
                origin: _,
            }) => Some((BTreeSet::new(), false)),
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Map {
                        view: _,
                        target: Some(id),
                    },
                origin: _,
            }) => {
                let storage = frozen.heap.object(id)?;
                match &storage.data {
                    ObjectData::Map { fields, remainder } => Some((
                        fields.keys().cloned().collect(),
                        !matches!(remainder, Remainder::Closed),
                    )),
                    ObjectData::Widened {
                        inputs: _,
                        reachable: _,
                    } => Some((BTreeSet::new(), true)),
                    ObjectData::Strings(_) | ObjectData::Opaque { reachable: _ } => None,
                }
            }
            // An input map, or a map of unknown content: any key may follow.
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Unknown(UnknownValue {
                        types: TypeCoverage::Unresolved | TypeCoverage::Map(_),
                        aliases: _,
                    }),
                origin: _,
            }) => Some((BTreeSet::new(), true)),
            ValueNode::Leaf(Leaf {
                datum: _,
                origin: _,
            })
            | ValueNode::Select {
                decision: _,
                yes: _,
                no: _,
            } => None,
        }
    }

    /// Adds a merge layer to `target`, and to each nested map already allocated beneath it, so
    /// that existing aliases of those maps see their share of the merge.
    fn push_layer(&mut self, target: &ObjectId, layer: &MergeLayer, depth: usize) -> bool {
        let Some(storage) = self.heap.version.object(target) else {
            return false;
        };
        let ObjectData::Map { fields, remainder } = &storage.data else {
            return false;
        };
        let layers = match remainder {
            Remainder::Closed => Layers::new(Base::Closed, vec![layer.clone()]),
            Remainder::Input => Layers::new(Base::Input, vec![layer.clone()]),
            Remainder::Layered(layers) => {
                if layers
                    .merges
                    .iter()
                    .any(|existing| nested_sequence_layer_covered(existing, layer))
                {
                    return true;
                }
                let mut merges = layers.merges.clone();
                merges.push(layer.clone());
                let layers = Layers::new(layers.base.clone(), merges);
                if within_layer_bound(&layers.merges) {
                    layers
                } else {
                    // Past the bound only this object's unwritten keys widen, keeping what
                    // they depend on; the rest of the heap is untouched.
                    let path = self.heap.version.input_paths.get(target).cloned();
                    layers.widened_with_input_reach(path.as_ref())
                }
            }
            Remainder::Open => Layers::new(
                Base::Unknown(Rc::default(), super::Reach::empty()),
                vec![layer.clone()],
            ),
            Remainder::Decoded { decoder, source } => Layers::new(
                Base::DecodedText {
                    decoder: *decoder,
                    source: Rc::clone(source),
                },
                vec![layer.clone()],
            ),
            Remainder::Unknown { inputs } => Layers::new(
                Base::Unknown(Rc::clone(inputs), super::Reach::Top),
                vec![layer.clone()],
            ),
        };
        let mut storage = storage.as_ref().clone();
        storage.strings = None;
        storage.data = ObjectData::Map {
            fields: Rc::clone(fields),
            remainder: Remainder::Layered(Rc::new(layers)),
        };
        storage.revision = self.heap.arena.snapshot();
        self.heap.arena.layered.set(true);
        self.heap.install(target.clone(), storage);
        let children = self.allocated_children(target);
        for (key, child) in children {
            if layer.explicit.contains(&key) {
                continue;
            }
            let Some(member) = self.layer_member_value(&layer.source, &key) else {
                continue;
            };
            if self.map_test(&member).constant_outcome() == Some(false) {
                continue;
            }
            if !self.merge_into(&child, &member, layer.overwrite, depth + 1, &layer.guard) {
                return false;
            }
        }
        true
    }

    /// Nested maps allocated beneath `target` for unwritten keys: input children and copies.
    pub(super) fn allocated_children(&self, target: &ObjectId) -> Vec<(String, ObjectId)> {
        use std::ops::Bound;
        let mut children = Vec::new();
        if let Some(path) = self.heap.version.input_paths.get(target) {
            let depth = path.segments().len() + 1;
            let encoded = path.encode();
            // Paths order by their encoding, so a non-root path's descendants follow it within
            // the encodings that continue it with a separator.
            let end = (!encoded.is_empty()).then(|| format!("{encoded}/"));
            let input_objects = self.heap.arena.input_objects.borrow();
            for (child, backing) in
                input_objects.range((Bound::Excluded(path.clone()), Bound::Unbounded))
            {
                if let Some(end) = &end
                    && child.encode() >= *end
                {
                    break;
                }
                if child.segments().len() == depth
                    && child.is_descendant_of(path)
                    && let Some(key) = child
                        .segments()
                        .last()
                        .and_then(|segment| segment.literal())
                    && self.heap.version.has_allocated_object(&backing.object)
                {
                    children.push((key.to_owned(), backing.object.clone()));
                }
            }
        }
        for (key, child) in copy_child_entries(&self.heap.arena.copy_children.borrow(), target) {
            if self.heap.version.has_allocated_object(child) {
                children.push((key.to_owned(), child.clone()));
            }
        }
        children
    }

    /// The remainder of the input map at `path` when its parent's layers or widening reach it.
    pub(super) fn derived_input_remainder(&mut self, path: &ValuesPath) -> Option<Remainder> {
        if !self.heap.arena.layered.get() && !self.heap.arena.widened_input.get() {
            return None;
        }
        let has_merges = {
            let input_objects = self.heap.arena.input_objects.borrow();
            ancestor_has_merges_in(&self.heap.version, &input_objects, path)
        };
        if !has_merges {
            let input_objects = self.heap.arena.input_objects.borrow();
            return input_remainder_without_merges(&self.heap.version, &input_objects, path);
        }
        let parent = path.parent()?;
        let key = path.segments().last()?.literal()?.to_owned();
        let existing = self
            .heap
            .arena
            .input_objects
            .borrow()
            .get(&parent)
            .map(|backing| backing.object.clone())
            .filter(|id| self.heap.version.has_allocated_object(id));
        let parent_object = if let Some(id) = existing {
            id
        } else {
            self.derived_input_remainder(&parent)?;
            self.input_object(&parent)
        };
        let storage = self.heap.version.object(&parent_object)?;
        if let ObjectData::Widened { inputs, reachable } = &storage.data {
            return Some(unknown_members(inputs, reachable));
        }
        let ObjectData::Map { fields, remainder } = &storage.data else {
            return None;
        };
        if fields.contains_key(&key) {
            return None;
        }
        match remainder {
            Remainder::Unknown { inputs } => Some(Remainder::Unknown {
                inputs: Rc::clone(inputs),
            }),
            Remainder::Layered(layers) => {
                let child = self.child_layers(layers, path, &key)?;
                Some(Remainder::Layered(Rc::new(child)))
            }
            Remainder::Closed
            | Remainder::Input
            | Remainder::Open
            | Remainder::Decoded {
                decoder: _,
                source: _,
            } => None,
        }
    }

    /// The remainder of the input map at `path` in a specific `heap` version, without allocating
    /// intermediate parent objects in `self.heap`.
    pub(super) fn derived_input_remainder_at(
        &mut self,
        heap: &Rc<super::HeapVersion>,
        path: &ValuesPath,
    ) -> Option<Remainder> {
        if !self.heap.arena.layered.get()
            && !self.heap.arena.widened_input.get()
            && !heap.store.has_unknown_write()
        {
            return None;
        }
        let (storage, keys) = {
            let input_objects = self.heap.arena.input_objects.borrow();
            nearest_allocated_ancestor(heap, &input_objects, path)
        };
        let Some((storage, keys)) = storage.zip(Some(keys)) else {
            return heap.store.epoch_inputs().map(|inputs| Remainder::Unknown {
                inputs: Rc::clone(inputs),
            });
        };
        let first_key = keys.last()?;
        match &storage.data {
            ObjectData::Widened { inputs, reachable } => Some(unknown_members(inputs, reachable)),
            ObjectData::Map { fields, remainder } => {
                if fields.contains_key(first_key) {
                    return None;
                }
                match remainder {
                    Remainder::Unknown { inputs } => Some(Remainder::Unknown {
                        inputs: Rc::clone(inputs),
                    }),
                    Remainder::Layered(layers) => {
                        if !layers_depend_on_key(layers) {
                            return match &layers.base {
                                Base::Unknown(_, _)
                                | Base::Select {
                                    decision: _,
                                    yes: _,
                                    no: _,
                                    unknown_inputs: _,
                                } => Some(Remainder::Layered(Rc::clone(layers))),
                                Base::Closed
                                | Base::Input
                                | Base::Copy {
                                    source: _,
                                    depth: _,
                                }
                                | Base::DecodedInput(_)
                                | Base::DecodedText {
                                    decoder: _,
                                    source: _,
                                } => None,
                            };
                        }
                        let mut step_path = path.clone();
                        for _ in 0..keys.len() {
                            step_path = step_path.parent()?;
                        }
                        let mut segments = keys.iter().rev();
                        let first = segments.next()?;
                        step_path.push(first);
                        let mut current = self.child_layers(layers, &step_path, first)?;
                        for key in segments {
                            step_path.push(key);
                            current = self.child_layers(&current, &step_path, key)?;
                        }
                        Some(Remainder::Layered(Rc::new(current)))
                    }
                    Remainder::Closed
                    | Remainder::Input
                    | Remainder::Open
                    | Remainder::Decoded {
                        decoder: _,
                        source: _,
                    } => None,
                }
            }
            ObjectData::Strings(_) | ObjectData::Opaque { reachable: _ } => None,
        }
    }

    /// The share of a parent's layers that reaches its nested map at `key`.
    fn child_layers(&mut self, layers: &Layers, path: &ValuesPath, key: &str) -> Option<Layers> {
        let Layers {
            base,
            merges,
            alias_reach: _,
        } = layers;
        let mut prefix_merges = Vec::new();
        let base = match base {
            Base::Closed
            | Base::Copy {
                source: _,
                depth: CopyDepth::Shallow,
            } => return None,
            Base::Unknown(inputs, aliases) => Base::Unknown(Rc::clone(inputs), aliases.clone()),
            Base::Input => Base::Input,
            Base::Select {
                decision,
                yes,
                no,
                unknown_inputs: _,
            } => {
                let (selected_base, selected_merges) =
                    self.join_child_select(decision, yes, no, path, key);
                prefix_merges = selected_merges;
                selected_base
            }
            Base::DecodedInput(path) => {
                let mut child = path.clone();
                child.push(key);
                Base::DecodedInput(child)
            }
            Base::DecodedText { decoder, source } => Base::DecodedText {
                decoder: *decoder,
                source: Rc::clone(source),
            },
            Base::Copy {
                source,
                depth: CopyDepth::Deep,
            } => {
                let Field::Present(member) = self.member_at(source, key) else {
                    return None;
                };
                Base::Copy {
                    source: FrozenValue::at(Rc::clone(&source.heap), member),
                    depth: CopyDepth::Deep,
                }
            }
        };
        prefix_merges.extend(
            merges
                .iter()
                .filter(|layer| !layer.explicit.contains(key))
                .filter_map(|layer| {
                    let member = self.layer_member_value(&layer.source, key)?;
                    (self.map_test(&member).constant_outcome() != Some(false)).then(|| MergeLayer {
                        source: FrozenValue::at(Rc::clone(&layer.source.heap), member),
                        overwrite: layer.overwrite,
                        explicit: Rc::default(),
                        guard: Rc::clone(&layer.guard),
                    })
                }),
        );
        if matches!(base, Base::Input) && prefix_merges.is_empty() {
            return None;
        }
        let result = Layers::new(base, prefix_merges);
        Some(if within_layer_bound(&result.merges) {
            result
        } else {
            result.widened_with_input_reach(Some(path))
        })
    }

    fn join_child_select(
        &mut self,
        decision: &Rc<super::FrozenTest>,
        yes: &Layers,
        no: &Layers,
        path: &ValuesPath,
        key: &str,
    ) -> (Base, Vec<MergeLayer>) {
        let mut child = |layers: &Layers| {
            let original = if matches!(&layers.base, Base::Closed) {
                Remainder::Closed
            } else {
                Remainder::Input
            };
            self.child_layers(layers, path, key)
                .map_or_else(|| as_layers(&original), Rc::new)
        };
        let yes = child(yes);
        let no = child(no);
        let joined = join_remainders(
            decision,
            &Remainder::Layered(Rc::clone(&yes)),
            &Remainder::Layered(Rc::clone(&no)),
            &mut super::work::WorkBudget::new(super::work::OBJECT_WORK),
        );
        if let Some(Remainder::Layered(joined)) = joined {
            return (joined.base.clone(), joined.merges.clone());
        }
        // Keep the bounded union of both arms' inputs and aliases at `path` instead of
        // escalating to root/Top across chart-instance boundaries.
        let mut inputs = BTreeSet::new();
        let mut aliases = super::Reach::empty();
        for arm in [
            yes.widened_with_input_reach(Some(path)),
            no.widened_with_input_reach(Some(path)),
        ] {
            if let Base::Unknown(known, arm_aliases) = arm.base {
                inputs.extend(known.iter().cloned());
                aliases = aliases.union(&arm_aliases);
            }
        }
        (Base::Unknown(Rc::new(inputs), aliases), Vec::new())
    }

    /// Resolves `key` on a frozen merge source while preserving its bounded key-local alias reach
    /// on `Field::Unknown` (so open `fromYaml` / deep-copy sources never fabricate `Reach::Top`).
    fn layer_member_value(&mut self, source: &FrozenValue, key: &str) -> Option<Value> {
        let field = self.member_at(source, key);
        if !field_contains_unknown(&field) {
            return field_as_value(field);
        }
        let aliases = self
            .key_aliases_of_frozen(source, key, 0)
            .map_or(super::Reach::Top, |reach| {
                super::Reach::Bounded(Rc::new(reach))
            });
        let unknown = Value::with_influences(
            Value::leaf(Datum::Unknown(UnknownValue {
                types: TypeCoverage::Unresolved,
                aliases,
            })),
            source.inputs(),
            lost!(flat Merge),
        );
        field_as_value_with_unknown(field, &unknown)
    }

    /// Remembers the storage a derived object starts from, for joins that never allocated it.
    pub(super) fn remember_derived(&self, id: &ObjectId, storage: &ObjectVersion) {
        if let ObjectData::Map {
            fields: _,
            remainder: Remainder::Layered(_),
        } = &storage.data
        {
            self.heap
                .arena
                .derived
                .borrow_mut()
                .insert(id.clone(), Rc::new(storage.clone()));
        }
    }

    /// `deepCopy` of a map whose key set is open: a new object that reads a frozen copy of the
    /// source key by key, allocating a separate object for each nested map it reads.
    pub(super) fn copy_open_map(&mut self, source: &Value) -> Option<Value> {
        let frozen = self.heap.freeze(source);
        let (_, open) = Self::known_member_keys(&frozen)?;
        if !open {
            return None;
        }
        let id = self.allocate_copy(
            None,
            Base::Copy {
                source: frozen,
                depth: CopyDepth::Deep,
            },
        );
        let map = Value::leaf(Datum::Map {
            view: MapType::Interface,
            target: Some(id),
        });
        Some(match source.node.as_ref() {
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Unknown(UnknownValue {
                        types: TypeCoverage::Unresolved,
                        aliases: _,
                    }),
                origin,
            }) => self.map_or_input(origin.identity.as_ref(), map),
            ValueNode::Leaf(Leaf {
                datum: _,
                origin: _,
            })
            | ValueNode::Select {
                decision: _,
                yes: _,
                no: _,
            } => map,
        })
    }

    /// `deepCopy` of a deep copy nothing has written to since: it reads the same source, in the
    /// heap that still holds it.
    pub(super) fn copy_unchanged_copy(&mut self, copy: &ObjectId, view: MapType) -> Option<Value> {
        let mut budget = super::work::WorkBudget::new(super::work::OBJECT_WORK);
        let source = self
            .heap
            .version
            .unchanged_deep_copy_source(copy, || budget.charge(1))?
            .clone();
        let id = self.allocate_copy(
            None,
            Base::Copy {
                source,
                depth: CopyDepth::Deep,
            },
        );
        Some(Value::leaf(Datum::Map {
            view,
            target: Some(id),
        }))
    }

    fn allocate_copy(&mut self, slot: Option<&ObjectId>, base: Base) -> ObjectId {
        let storage = ObjectVersion {
            revision: self.heap.arena.snapshot(),
            multiplicity: Multiplicity::Singleton,
            data: ObjectData::Map {
                fields: Rc::default(),
                remainder: Remainder::Layered(Rc::new(Layers::new(base, Vec::new()))),
            },
            strings: None,
        };
        self.heap.arena.layered.set(true);
        let id = self
            .heap
            .allocate_at(slot, storage.data.clone(), Multiplicity::Singleton);
        self.remember_derived(&id, &storage);
        id
    }

    pub(super) fn decoded_input_map(&mut self, path: &ValuesPath) -> Value {
        let id = self.allocate_copy(None, Base::DecodedInput(path.clone()));
        Self::decoded_input_map_value(id, path)
    }

    fn decoded_input_map_value(id: ObjectId, path: &ValuesPath) -> Value {
        Value::leaf(Datum::Map {
            view: MapType::Interface,
            target: Some(id),
        })
        .with_influences(BTreeSet::from([path.clone()]), lost!(flat MergeLayer))
    }

    fn decoded_input_field(&mut self, object: &ObjectId, path: &ValuesPath, key: &str) -> Field {
        let present = self.input_decision(Guard::HasKey {
            path: path.clone(),
            key: key.to_owned(),
        });
        let mut child_path = path.clone();
        child_path.push(key);
        let child = self.copy_child(object, key, 0, Base::DecodedInput(child_path.clone()));
        let map = Self::decoded_input_map_value(child, &child_path);
        let member = self.decoded_input_member(&child_path, map);
        Field::select(present, Field::Present(member), Field::Absent)
    }

    pub(super) fn input_decision(&self, guard: Guard) -> Rc<FrozenTest> {
        let yes = Predicate::from(guard);
        self.heap
            .arena
            .decision(yes.clone(), yes.negated(), Coverage::Exact)
    }

    pub(super) fn decoded_input_member(&self, path: &ValuesPath, map: Value) -> Value {
        let typed = |schema_type: &str| {
            self.input_decision(Guard::TypeIs {
                path: path.clone(),
                schema_type: schema_type.to_owned(),
            })
        };
        let scalar = Value {
            node: Rc::new(ValueNode::Leaf(Leaf {
                datum: Datum::Unknown(UnknownValue {
                    types: TypeCoverage::InputNonMap,
                    aliases: super::Reach::empty(),
                }),
                origin: super::Origin {
                    identity: Some(path.clone()),
                    ..super::Origin::default()
                },
            })),
        };
        // Decoded JSON/YAML numbers are always finite float64; keep Go's float64 runtime type
        // and opaque text spelling while preserving their JSON number identity across placement.
        let number = Value::scalar(super::ScalarType::Float64, None).derived(
            self.heap.freeze(&scalar),
            super::relationship::ValueOperation::DecodedNumber,
        );
        let array = Value {
            node: Rc::new(ValueNode::Leaf(Leaf {
                datum: Datum::Unknown(UnknownValue {
                    types: TypeCoverage::Sequence,
                    aliases: super::Reach::empty(),
                }),
                origin: super::Origin {
                    identity: Some(path.clone()),
                    ..super::Origin::default()
                },
            })),
        };
        Value::select(
            typed("object"),
            map,
            Value::select(
                typed("array"),
                array,
                Value::select(typed("number"), number, scalar),
            ),
        )
    }

    /// An input member that may be a map reads as the copy's own object when it is one.
    fn map_or_input(&self, path: Option<&ValuesPath>, map: Value) -> Value {
        let Some(path) = path else {
            return map;
        };
        let object = Predicate::from(Guard::TypeIs {
            path: path.clone(),
            schema_type: "object".to_owned(),
        });
        let decision = self
            .heap
            .arena
            .decision(object.clone(), object.negated(), Coverage::Exact);
        let nonmap = Value {
            node: Rc::new(ValueNode::Leaf(Leaf {
                datum: Datum::Unknown(UnknownValue {
                    types: TypeCoverage::InputNonMap,
                    aliases: super::Reach::empty(),
                }),
                origin: super::Origin {
                    derivation: None,
                    identity: Some(path.clone()),
                    influences: BTreeSet::new(),
                    lost: None,
                    read: None,
                },
            })),
        };
        Value::select(decision, map, nonmap)
    }

    /// A deep-copy member: nested maps become objects of the copy.
    fn copy_member(
        &mut self,
        copy: &ObjectId,
        key: &str,
        source: &FrozenValue,
        member: Field,
    ) -> Field {
        let mut arm = 0;
        self.copy_field(copy, key, source, member, &mut arm)
    }

    /// A copy of each alternative member, keeping its decision; every map alternative is a
    /// separate copy object, numbered by `arm` in a fixed order.
    fn copy_field(
        &mut self,
        copy: &ObjectId,
        key: &str,
        source: &FrozenValue,
        member: Field,
        arm: &mut u32,
    ) -> Field {
        match member {
            Field::Present(value) => {
                Field::Present(self.copy_value(copy, key, source, &value, arm))
            }
            Field::Select { decision, yes, no } => {
                let yes = self.copy_field(copy, key, source, yes.as_ref().clone(), arm);
                let no = self.copy_field(copy, key, source, no.as_ref().clone(), arm);
                Field::select(decision, yes, no)
            }
            Field::Absent | Field::Unknown => member,
        }
    }

    fn copy_value(
        &mut self,
        copy: &ObjectId,
        key: &str,
        source: &FrozenValue,
        value: &Value,
        arm: &mut u32,
    ) -> Value {
        let (datum, origin) = match value.node.as_ref() {
            ValueNode::Leaf(Leaf { datum, origin }) => (datum, origin),
            ValueNode::Select { decision, yes, no } => {
                let yes = self.copy_value(copy, key, source, yes, arm);
                let no = self.copy_value(copy, key, source, no, arm);
                return Value::select(Rc::clone(decision), yes, no);
            }
        };
        let map_like = match datum {
            Datum::Map {
                view: _,
                target: Some(_),
            } => true,
            Datum::Unknown(UnknownValue { types, aliases: _ }) => {
                origin.identity.is_some()
                    && matches!(types, TypeCoverage::Unresolved | TypeCoverage::Map(_))
            }
            Datum::Map {
                view: _,
                target: None,
            }
            | Datum::Text(_)
            | Datum::Scalar {
                go_type: _,
                content: _,
            }
            | Datum::Strings(_)
            | Datum::Slot {
                backing: _,
                index: _,
            } => false,
            // Sequences are copied whole by `deepCopy`'s eager path; keep the member's inputs.
            Datum::Sequence(_) => {
                let region = self.heap.allocate(
                    ObjectData::Opaque {
                        reachable: super::Reach::empty(),
                    },
                    Multiplicity::Singleton,
                );
                return Value {
                    node: Rc::new(ValueNode::Leaf(Leaf {
                        datum: Datum::Unknown(UnknownValue {
                            types: TypeCoverage::Sequence,
                            aliases: super::Reach::objects(BTreeSet::from([region])),
                        }),
                        origin: super::Origin {
                            derivation: None,
                            identity: None,
                            influences: value.inputs(),
                            lost: Some(lost!(flat DeepCopy)),
                            read: None,
                        },
                    })),
                };
            }
        };
        if !map_like {
            return rebind_unknown_aliases_value(copy, value.clone());
        }
        let frozen = FrozenValue::at(Rc::clone(&source.heap), value.clone());
        let child = self.copy_child(
            copy,
            key,
            *arm,
            Base::Copy {
                source: frozen,
                depth: CopyDepth::Deep,
            },
        );
        *arm += 1;
        let map = Value::leaf(Datum::Map {
            view: MapType::Interface,
            target: Some(child),
        });
        match datum {
            Datum::Unknown(UnknownValue {
                types: TypeCoverage::Unresolved,
                aliases: _,
            }) => self.map_or_input(origin.identity.as_ref(), map),
            Datum::Unknown(_)
            | Datum::Map { view: _, target: _ }
            | Datum::Text(_)
            | Datum::Scalar {
                go_type: _,
                content: _,
            }
            | Datum::Sequence(_)
            | Datum::Strings(_)
            | Datum::Slot {
                backing: _,
                index: _,
            } => map,
        }
    }
    fn copy_child(&mut self, copy: &ObjectId, key: &str, arm: u32, base: Base) -> ObjectId {
        let slot_key = (copy.clone(), key.to_owned(), arm);
        let slot = self
            .heap
            .arena
            .copy_children
            .borrow()
            .get(&slot_key)
            .cloned();
        match slot {
            Some(child) if self.heap.version.has_allocated_object(&child) => child,
            slot => {
                let child = self.allocate_copy(slot.as_ref(), base);
                self.heap
                    .arena
                    .copy_children
                    .borrow_mut()
                    .insert(slot_key, child.clone());
                child
            }
        }
    }
}

/// Whether a value is known not to be a map on every arm (Sprig's `merge` aborts on it).
pub(super) fn is_known_nonmap(value: &Value) -> bool {
    let mut budget = 64_usize;
    is_known_nonmap_within(value, &mut budget)
}

fn is_known_nonmap_within(value: &Value, budget: &mut usize) -> bool {
    let Some(next) = budget.checked_sub(1) else {
        return false;
    };
    *budget = next;
    match value.node.as_ref() {
        ValueNode::Select {
            decision: _,
            yes,
            no,
        } => is_known_nonmap_within(yes, budget) && is_known_nonmap_within(no, budget),
        ValueNode::Leaf(Leaf { datum, origin: _ }) => matches!(
            datum,
            Datum::Unknown(UnknownValue {
                types: TypeCoverage::InputNonMap | TypeCoverage::Scalar(_) | TypeCoverage::Sequence,
                aliases: _,
            }) | Datum::Scalar {
                go_type: _,
                content: _,
            } | Datum::Text(_)
                | Datum::Sequence(_)
                | Datum::Strings(_)
        ),
    }
}

/// The map arm of a merge operand: Sprig's `merge` aborts on a non-map, so the arm that is not
/// a map never reaches the merge.
pub(super) fn map_operand(value: &Value) -> Option<Value> {
    match value.node.as_ref() {
        ValueNode::Leaf(Leaf {
            datum: _,
            origin: _,
        }) => Some(value.clone()),
        ValueNode::Select {
            decision: _,
            yes,
            no,
        } => {
            let map = |value: &Value| {
                matches!(
                    value.node.as_ref(),
                    ValueNode::Leaf(Leaf {
                        datum: Datum::Map { view: _, target: _ },
                        origin: _,
                    })
                )
            };
            if map(yes) && is_known_nonmap(no) {
                Some(yes.clone())
            } else if map(no) && is_known_nonmap(yes) {
                Some(no.clone())
            } else {
                None
            }
        }
    }
}

/// The non-nil map arm of a `set` operand: Sprig's `set` aborts on a non-map or nil map, so only
/// a non-nil map arm survives the write.
pub(super) fn writable_map_operand(value: &Value) -> Option<Value> {
    match value.node.as_ref() {
        ValueNode::Leaf(Leaf {
            datum: _,
            origin: _,
        }) => Some(value.clone()),
        ValueNode::Select {
            decision: _,
            yes,
            no,
        } => {
            let writable_map = |value: &Value| {
                matches!(
                    value.node.as_ref(),
                    ValueNode::Leaf(Leaf {
                        datum: Datum::Map {
                            view: _,
                            target: Some(_),
                        },
                        origin: _,
                    })
                )
            };
            let aborts_set = |value: &Value| {
                is_known_nonmap(value)
                    || matches!(
                        value.node.as_ref(),
                        ValueNode::Leaf(Leaf {
                            datum: Datum::Map {
                                view: _,
                                target: None,
                            },
                            origin: _,
                        })
                    )
            };
            if writable_map(yes) && aborts_set(no) {
                Some(yes.clone())
            } else if writable_map(no) && aborts_set(yes) {
                Some(no.clone())
            } else {
                None
            }
        }
    }
}

impl State {
    /// The remainder of a `deepCopy` of a map whose own remainder reads more than its fields.
    pub(super) fn copy_remainder(&self, source: &FrozenValue, remainder: &Remainder) -> Remainder {
        match remainder {
            Remainder::Closed
            | Remainder::Open
            | Remainder::Decoded {
                decoder: _,
                source: _,
            } => remainder.clone(),
            Remainder::Unknown { inputs } => Remainder::Layered(Rc::new(Layers::new(
                Base::Unknown(Rc::clone(inputs), super::Reach::empty()),
                Vec::new(),
            ))),
            Remainder::Input | Remainder::Layered(_) => {
                self.heap.arena.layered.set(true);
                Remainder::Layered(Rc::new(Layers::new(
                    Base::Copy {
                        source: source.clone(),
                        depth: CopyDepth::Deep,
                    },
                    Vec::new(),
                )))
            }
        }
    }
}

pub(super) fn copy_child_entries<'a>(
    children: &'a BTreeMap<(ObjectId, String, u32), ObjectId>,
    target: &'a ObjectId,
) -> impl Iterator<Item = (&'a str, &'a ObjectId)> {
    children
        .range((target.clone(), String::new(), 0)..)
        .take_while(move |((parent, _, _), _)| parent == target)
        .map(|((_, key, _), child)| (key.as_str(), child))
}

impl super::HeapVersion {
    /// A decoded map can claim the whole source only while its reachable copies are unchanged.
    pub(super) fn decoded_copy_unchanged(
        &self,
        root: &ObjectId,
        mut charge: impl FnMut() -> bool,
    ) -> bool {
        charge()
            && self.is_untouched_copy(root, Layers::is_decoded_input)
            && self.decoded_children_unchanged(root, charge)
    }

    /// Whether every allocated map below the decoded map `root` still holds what was decoded.
    fn decoded_children_unchanged(&self, root: &ObjectId, charge: impl FnMut() -> bool) -> bool {
        self.copy_children_unchanged(root, Layers::is_decoded_input, charge)
    }

    /// Returns the original frozen source of `root` when `root` itself and every allocated nested
    /// copy child under it are untouched deep copies with no explicit writes or merges.
    pub(super) fn unchanged_deep_copy_source(
        &self,
        root: &ObjectId,
        mut charge: impl FnMut() -> bool,
    ) -> Option<&FrozenValue> {
        if self.store.has_unknown_write() || !charge() {
            return None;
        }
        let ObjectVersion {
            data:
                ObjectData::Map {
                    fields,
                    remainder: Remainder::Layered(layers),
                },
            multiplicity: Multiplicity::Singleton,
            revision: _,
            strings: _,
        } = self.borrowed_object(root)?
        else {
            return None;
        };
        let source = (fields.is_empty() && layers.merges.is_empty())
            .then(|| layers.deep_source())
            .flatten()?;
        self.deep_copy_children_unchanged(root, charge)
            .then_some(source)
    }

    /// Whether `root` itself and every allocated nested copy child under it are untouched deep
    /// copies with no explicit writes or merges.
    pub(super) fn deep_copy_object_unchanged(
        &self,
        root: &ObjectId,
        charge: impl FnMut() -> bool,
    ) -> bool {
        self.unchanged_deep_copy_source(root, charge).is_some()
    }

    /// Whether `child` is still an untouched deep-copy or decoded-input copy child.
    pub(super) fn copy_child_unchanged(
        &self,
        child: &ObjectId,
        mut charge: impl FnMut() -> bool,
    ) -> bool {
        self.deep_copy_object_unchanged(child, &mut charge)
            || self.decoded_copy_unchanged(child, &mut charge)
    }

    /// Whether every allocated nested copy child under `root` is still an untouched deep copy.
    pub(super) fn deep_copy_children_unchanged(
        &self,
        root: &ObjectId,
        charge: impl FnMut() -> bool,
    ) -> bool {
        self.copy_children_unchanged(root, |layers| layers.deep_source().is_some(), charge)
    }

    /// Whether every allocated nested copy child under `root` is an untouched copy that
    /// `is_copy` accepts.
    fn copy_children_unchanged(
        &self,
        root: &ObjectId,
        is_copy: impl Fn(&Layers) -> bool,
        mut charge: impl FnMut() -> bool,
    ) -> bool {
        let Some(arena) = self.arena.upgrade() else {
            return false;
        };
        // Overflow can replace a slot in the child index with the shared summary object.
        if arena.aggregate_summary.get().is_some() {
            return false;
        }
        let children = arena.copy_children.borrow();
        let mut pending = vec![root];
        while let Some(object) = pending.pop() {
            for (_, child) in copy_child_entries(&children, object) {
                if !charge() {
                    return false;
                }
                if self.has_allocated_object(child) {
                    if !self.is_untouched_copy(child, &is_copy) {
                        return false;
                    }
                    pending.push(child);
                }
            }
        }
        true
    }

    /// Whether `object` is a copy that `is_copy` accepts, with no write or merge of its own.
    fn is_untouched_copy(&self, object: &ObjectId, is_copy: impl Fn(&Layers) -> bool) -> bool {
        matches!(
            self.borrowed_object(object),
            Some(ObjectVersion {
                data: ObjectData::Map { fields, remainder: Remainder::Layered(layers) },
                multiplicity: Multiplicity::Singleton,
                revision: _,
                strings: _,
            }) if fields.is_empty() && layers.merges.is_empty() && is_copy(layers)
        )
    }
}

impl Layers {
    fn is_decoded_input(&self) -> bool {
        self.decoded_input().is_some()
    }

    pub(super) fn has_merges(&self) -> bool {
        !self.merges.is_empty()
    }

    pub(super) fn shallow_source(&self) -> Option<&FrozenValue> {
        if let Base::Copy {
            source,
            depth: CopyDepth::Shallow,
        } = &self.base
            && self.merges.is_empty()
        {
            Some(source)
        } else {
            None
        }
    }

    pub(super) fn deep_source(&self) -> Option<&FrozenValue> {
        if let Base::Copy {
            source,
            depth: CopyDepth::Deep,
        } = &self.base
            && self.merges.is_empty()
        {
            Some(source)
        } else {
            None
        }
    }

    pub(super) fn is_plain_input(&self) -> bool {
        self.merges.is_empty() && matches!(self.base, Base::Input)
    }

    /// Exact guard under which these layers read identically to `Base::Input` with no merges.
    pub(super) fn plain_input_guard(&self) -> Option<Predicate> {
        self.input_untouched_guard(None, 0)
    }

    /// Exact guard under which key `key` of these layers reads identically to `Base::Input`
    /// without any merge layer overwriting or recursively mutating `key`.
    pub(super) fn key_untouched_guard(&self, key: &str) -> Option<Predicate> {
        self.input_untouched_guard(Some(key), 0)
    }

    fn input_untouched_guard(&self, key: Option<&str>, depth: usize) -> Option<Predicate> {
        if depth >= 8 {
            return None;
        }
        let base_guard = match &self.base {
            Base::Input => Predicate::True,
            Base::Select {
                decision,
                yes,
                no,
                unknown_inputs: _,
            } => {
                let [when_true, when_false] = decision.certified_guards()?;
                let yes_guard = yes
                    .input_untouched_guard(key, depth + 1)
                    .map(|g| Predicate::all(vec![when_true.clone(), g]));
                let no_guard = no
                    .input_untouched_guard(key, depth + 1)
                    .map(|g| Predicate::all(vec![when_false.clone(), g]));
                match (yes_guard, no_guard) {
                    (Some(a), Some(b)) => Predicate::Or(vec![a, b]),
                    (Some(g), None) | (None, Some(g)) if g != Predicate::False => g,
                    _ => return None,
                }
            }
            Base::Closed
            | Base::Copy {
                source: _,
                depth: _,
            }
            | Base::DecodedInput(_)
            | Base::DecodedText {
                decoder: _,
                source: _,
            }
            | Base::Unknown(_, _) => return None,
        };
        if self.merges.is_empty() {
            return Some(base_guard);
        }
        let mut guards = Vec::with_capacity(self.merges.len() + 1);
        if base_guard != Predicate::True {
            guards.push(base_guard);
        }
        for layer in &self.merges {
            let mut layer_untouched = Vec::new();
            if let Some(skipped) = layer_skipped_guard(&layer.guard) {
                layer_untouched.push(skipped);
            }
            if let Some(key) = key
                && !layer.explicit.contains(key)
                && let Some(lacks) = frozen_value_lacks_key(&layer.source, key, 0)
            {
                layer_untouched.push(lacks);
            }
            if layer_untouched.is_empty() {
                return None;
            }
            let combined_layer = if layer_untouched.contains(&Predicate::True) {
                Predicate::True
            } else {
                Predicate::Or(layer_untouched)
            };
            if combined_layer != Predicate::True {
                guards.push(combined_layer);
            }
        }
        let combined = Predicate::all(guards);
        (combined != Predicate::False).then_some(combined)
    }

    pub(super) fn decoded_input(&self) -> Option<&ValuesPath> {
        match &self.base {
            Base::DecodedInput(path) => Some(path),
            Base::Closed
            | Base::Input
            | Base::Copy {
                source: _,
                depth: _,
            }
            | Base::DecodedText {
                decoder: _,
                source: _,
            }
            | Base::Unknown(_, _)
            | Base::Select {
                decision: _,
                yes: _,
                no: _,
                unknown_inputs: _,
            } => None,
        }
    }

    /// Whether any branch of `self`'s base reads directly from an owned decoded or deep-copy
    /// region whose unwritten descendants alias the enclosing heap object.
    pub(super) fn has_decoded_or_deep_copy_base(&self) -> bool {
        match &self.base {
            Base::DecodedText {
                decoder: _,
                source: _,
            }
            | Base::DecodedInput(_)
            | Base::Copy {
                source: _,
                depth: CopyDepth::Deep,
            } => true,
            Base::Select {
                decision: _,
                yes,
                no,
                unknown_inputs: _,
            } => yes.has_decoded_or_deep_copy_base() || no.has_decoded_or_deep_copy_base(),
            Base::Closed
            | Base::Input
            | Base::Unknown(_, _)
            | Base::Copy {
                source: _,
                depth: CopyDepth::Shallow,
            } => false,
        }
    }

    /// Whether any branch of `self`'s base reads directly from the object's input subtree.
    pub(super) fn reaches_input_base(&self) -> bool {
        match &self.base {
            Base::Input => true,
            Base::Select {
                decision: _,
                yes,
                no,
                unknown_inputs: _,
            } => yes.reaches_input_base() || no.reaches_input_base(),
            Base::Closed
            | Base::Unknown(_, _)
            | Base::Copy {
                source: _,
                depth: _,
            }
            | Base::DecodedInput(_)
            | Base::DecodedText {
                decoder: _,
                source: _,
            } => false,
        }
    }

    /// The objects and input subtrees a member read at `key` of a layered map at `path` may alias.
    pub(super) fn child_aliases(&self, path: Option<&ValuesPath>, key: &str) -> super::Reach {
        let mut aliases = self.aliases().clone();
        if self.reaches_input_base() {
            let input_reach = match path {
                Some(parent) => {
                    let mut target = parent.clone();
                    if !key.is_empty() {
                        target.push(key);
                    }
                    if target.segments().next().is_some() {
                        super::Reach::bounded(BTreeSet::new(), BTreeSet::from([target]))
                    } else {
                        super::Reach::Top
                    }
                }
                None => super::Reach::Top,
            };
            aliases = aliases.union(&input_reach);
        }
        aliases
    }

    /// Collapses these layers to an unknown base keeping both their alias reach and, when an input
    /// base is present, the input subtree at `path`.
    fn widened_with_input_reach(&self, path: Option<&ValuesPath>) -> Self {
        self.widened(path, self.child_aliases(path, ""))
    }

    /// Collects every input path read by these layers: the base's own region (`path` for an input
    /// base) and each merge source's.
    pub(super) fn collect_source_inputs(
        &self,
        path: Option<&ValuesPath>,
        inputs: &mut BTreeSet<ValuesPath>,
    ) {
        match &self.base {
            Base::Closed => {}
            Base::Unknown(known, _) => inputs.extend(known.iter().cloned()),
            Base::Select {
                decision: _,
                yes,
                no,
                unknown_inputs: _,
            } => {
                yes.collect_source_inputs(path, inputs);
                no.collect_source_inputs(path, inputs);
            }
            Base::Input => inputs.extend(path.cloned()),
            Base::Copy { source, depth: _ } => inputs.extend(source.inputs()),
            Base::DecodedInput(decoded) => {
                inputs.insert(decoded.clone());
            }
            Base::DecodedText { decoder: _, source } => inputs.extend(source.inputs()),
        }
        for layer in &self.merges {
            inputs.extend(layer.source.inputs());
        }
    }

    /// These layers collapsed to an unknown base that keeps every input they read: the base's
    /// own region (`path` for an input base) and each merge source's.
    fn widened(&self, path: Option<&ValuesPath>, aliases: super::Reach) -> Self {
        let mut inputs = BTreeSet::new();
        self.collect_source_inputs(path, &mut inputs);
        Self::new(Base::Unknown(Rc::new(inputs), aliases), Vec::new())
    }

    /// What `fact` proves of every member an unwritten key can read: the base's members and
    /// each merge source's, as they were when the copy or merge read them. `context.path` is the
    /// object's own input path, read by an input base.
    pub(super) fn contents<F: super::json_query::Fact>(
        &self,
        context: &MapContentsContext<'_>,
        depth: usize,
        active: &mut BTreeSet<super::ObjectId>,
        fact: &mut F,
    ) -> F::Output {
        if !fact.charge(depth) {
            return fact.unknown();
        }
        let MapContentsContext {
            target,
            path,
            heap,
            excluded,
            own_fields,
        } = *context;
        let mut combined_excluded = excluded.clone();
        combined_excluded.extend(own_fields.iter().cloned());
        let base = match &self.base {
            Base::Closed => fact.join(Vec::new()),
            Base::Input => match path {
                Some(path) => fact.covered_input(path, false, heap, target, excluded, own_fields),
                None => fact.unknown(),
            },
            Base::DecodedInput(path) => {
                fact.covered_input(path, true, heap, None, excluded, own_fields)
            }
            Base::DecodedText { decoder, source } => fact.decoded_text(*decoder, source, depth),
            Base::Copy {
                source,
                depth: copy_depth,
            } => fact.covered(
                source,
                matches!(copy_depth, CopyDepth::Shallow),
                &combined_excluded,
                depth,
                active,
            ),
            Base::Unknown(_, _) => fact.unknown(),
            Base::Select {
                decision,
                yes,
                no,
                unknown_inputs: _,
            } => {
                let yes = yes.contents(context, depth + 1, active, fact);
                let no = no.contents(context, depth + 1, active, fact);
                fact.select(decision, yes, no)
            }
        };
        let mut results = vec![base];
        for layer in &self.merges {
            if results.last().is_some_and(|result| fact.decisive(result)) {
                break;
            }
            if !fact.charge(depth) {
                return fact.unknown();
            }
            // A layer contributes only on the branch outcomes under which its merge ran.
            let mut contributed =
                fact.covered(&layer.source, true, &combined_excluded, depth, active);
            for (decision, taken) in layer.guard.iter().rev() {
                let none = fact.join(Vec::new());
                contributed = if *taken {
                    fact.select(decision, contributed, none)
                } else {
                    fact.select(decision, none, contributed)
                };
            }
            results.push(contributed);
        }
        fact.join(results)
    }

    /// The inputs an unknown base still depends on.
    pub(super) fn unknown_inputs(&self) -> Option<&Rc<BTreeSet<ValuesPath>>> {
        match &self.base {
            Base::Unknown(inputs, _) => Some(inputs),
            Base::Select {
                decision: _,
                yes: _,
                no: _,
                unknown_inputs,
            } => unknown_inputs.as_ref(),
            Base::Closed
            | Base::Input
            | Base::Copy {
                source: _,
                depth: _,
            }
            | Base::DecodedInput(_)
            | Base::DecodedText {
                decoder: _,
                source: _,
            } => None,
        }
    }

    /// Projects an unallocated descendant `value` through any conditionally or unconditionally
    /// widened base arm across `ancestors` (from shallowest to deepest), returning `None` when no
    /// live arm of any ancestor widens it.
    ///
    /// Walking all layered ancestors in one joint pass shares `enclosing` decisions across levels,
    /// so repeated widening on the same decision across `""`, `a`, `a.b` stays linear instead of
    /// multiplying by the number of ancestors. `wrap_widened` wraps only the widened leaf arms,
    /// leaving unwidened arms untouched.
    pub(super) fn project_widened_ancestors(
        ancestors: &[&Self],
        value: &Value,
        guard: &super::guard::RuntimeGuard,
        enclosing: &mut Vec<(Rc<FrozenTest>, bool)>,
        wrap_widened: &mut dyn FnMut(Value) -> Value,
    ) -> Option<Value> {
        let mut remaining = 64_usize;
        Self::project_widened_ancestors_inner(
            ancestors,
            value,
            guard,
            enclosing,
            wrap_widened,
            &mut remaining,
        )
    }

    fn project_widened_ancestors_inner(
        ancestors: &[&Self],
        value: &Value,
        guard: &super::guard::RuntimeGuard,
        enclosing: &mut Vec<(Rc<FrozenTest>, bool)>,
        wrap_widened: &mut dyn FnMut(Value) -> Value,
        remaining: &mut usize,
    ) -> Option<Value> {
        let (head, tail) = ancestors.split_first()?;
        head.project_widened_layer_inner(tail, value, guard, enclosing, wrap_widened, remaining)
    }

    fn widened_projection_leaf(
        value: &Value,
        extra_inputs: &BTreeSet<ValuesPath>,
        aliases: super::Reach,
        wrap_widened: &mut dyn FnMut(Value) -> Value,
    ) -> Value {
        let mut combined = value.inputs();
        combined.extend(extra_inputs.iter().cloned());
        wrap_widened(Value::with_influences(
            Value::leaf(Datum::Unknown(UnknownValue {
                types: TypeCoverage::Unresolved,
                aliases,
            })),
            combined,
            lost!(flat FieldAccess),
        ))
    }

    fn project_widened_select(
        decision: &Rc<FrozenTest>,
        arms: (&Self, &Self),
        tail: &[&Self],
        value: &Value,
        guard: &super::guard::RuntimeGuard,
        enclosing: &mut Vec<(Rc<FrozenTest>, bool)>,
        ctx: (&mut dyn FnMut(Value) -> Value, &mut usize),
    ) -> Option<Value> {
        let (yes, no) = arms;
        let (wrap_widened, remaining) = ctx;
        let decided = enclosing
            .iter()
            .rev()
            .find_map(|(known, taken)| known.implies_outcome(*taken, decision))
            .or_else(|| guard.implies_test(decision));
        match decided {
            Some(true) => yes.project_widened_layer_inner(
                tail,
                value,
                guard,
                enclosing,
                wrap_widened,
                remaining,
            ),
            Some(false) => no.project_widened_layer_inner(
                tail,
                value,
                guard,
                enclosing,
                wrap_widened,
                remaining,
            ),
            None => {
                enclosing.push((Rc::clone(decision), true));
                let yes_value = yes.project_widened_layer_inner(
                    tail,
                    value,
                    guard,
                    enclosing,
                    wrap_widened,
                    remaining,
                );
                enclosing.pop();
                enclosing.push((Rc::clone(decision), false));
                let no_value = no.project_widened_layer_inner(
                    tail,
                    value,
                    guard,
                    enclosing,
                    wrap_widened,
                    remaining,
                );
                enclosing.pop();
                match (yes_value, no_value) {
                    (None, None) => None,
                    (yes_value, no_value) => Some(Value::select(
                        Rc::clone(decision),
                        yes_value.unwrap_or_else(|| value.clone()),
                        no_value.unwrap_or_else(|| value.clone()),
                    )),
                }
            }
        }
    }

    fn project_widened_layer_inner(
        &self,
        tail: &[&Self],
        value: &Value,
        guard: &super::guard::RuntimeGuard,
        enclosing: &mut Vec<(Rc<FrozenTest>, bool)>,
        wrap_widened: &mut dyn FnMut(Value) -> Value,
        remaining: &mut usize,
    ) -> Option<Value> {
        let Some(unknown_inputs) = self.unknown_inputs() else {
            return Self::project_widened_ancestors_inner(
                tail,
                value,
                guard,
                enclosing,
                wrap_widened,
                remaining,
            );
        };
        if *remaining == 0 {
            return Some(Self::widened_projection_leaf(
                value,
                unknown_inputs,
                self.references(),
                wrap_widened,
            ));
        }
        *remaining -= 1;
        match &self.base {
            Base::Unknown(inputs, reachable) => Some(Self::widened_projection_leaf(
                value,
                inputs,
                reachable.clone(),
                wrap_widened,
            )),
            Base::Select {
                decision,
                yes,
                no,
                unknown_inputs: _,
            } => Self::project_widened_select(
                decision,
                (yes, no),
                tail,
                value,
                guard,
                enclosing,
                (wrap_widened, remaining),
            ),
            Base::Closed
            | Base::Input
            | Base::Copy {
                source: _,
                depth: _,
            }
            | Base::DecodedInput(_)
            | Base::DecodedText {
                decoder: _,
                source: _,
            } => Self::project_widened_ancestors_inner(
                tail,
                value,
                guard,
                enclosing,
                wrap_widened,
                remaining,
            ),
        }
    }

    /// What the unwritten keys may reference: the base's references and every merged source's.
    /// The input maps beneath an input base are the object's own children, reached through it.
    pub(super) fn references(&self) -> super::Reach {
        let base = match &self.base {
            Base::Closed
            | Base::Input
            | Base::DecodedInput(_)
            | Base::DecodedText {
                decoder: _,
                source: _,
            }
            | Base::Copy {
                source: _,
                depth: CopyDepth::Deep,
            } => super::Reach::empty(),
            Base::Copy {
                source,
                depth: CopyDepth::Shallow,
            } => super::heap::values_reach([&source.value]),
            Base::Select {
                decision: _,
                yes,
                no,
                unknown_inputs: _,
            } => yes.references().union(&no.references()),
            Base::Unknown(_, aliases) => aliases.clone(),
        };
        let sources = self
            .merges
            .iter()
            .map(|layer| &layer.source.value)
            .collect::<Vec<_>>();
        base.union(&super::heap::values_reach(sources))
    }

    /// The values this object reads its unwritten keys from.
    pub(super) fn source_values(&self) -> impl Iterator<Item = &Value> {
        let mut values = Vec::new();
        let mut pending = vec![self];
        while let Some(Layers {
            base,
            merges,
            alias_reach: _,
        }) = pending.pop()
        {
            match base {
                Base::Closed | Base::Input | Base::Unknown(_, _) | Base::DecodedInput(_) => {}
                Base::Copy { source, depth: _ } => values.push(&source.value),
                Base::DecodedText { decoder: _, source } => values.push(&source.value),
                Base::Select {
                    decision: _,
                    yes,
                    no,
                    unknown_inputs: _,
                } => pending.extend([yes.as_ref(), no.as_ref()]),
            }
            values.extend(merges.iter().map(|layer| &layer.source.value));
        }
        values.into_iter()
    }
}

impl State {
    /// The object of the input map at `path` when it exists or merge layers reach it.
    pub(super) fn layered_input(&mut self, path: &ValuesPath) -> Option<ObjectId> {
        let existing = self
            .heap
            .arena
            .input_objects
            .borrow()
            .get(path)
            .map(|backing| backing.object.clone());
        if let Some(id) = existing
            && self.heap.version.has_allocated_object(&id)
        {
            return Some(id);
        }
        if !self.heap.arena.layered.get() {
            return None;
        }
        let has_merges = {
            let input_objects = self.heap.arena.input_objects.borrow();
            ancestor_has_merges_in(&self.heap.version, &input_objects, path)
        };
        if !has_merges {
            return None;
        }
        self.derived_input_remainder(path)?;
        Some(self.input_object(path))
    }
}

/// The nearest ancestor of `path` allocated in `heap`, together with the literal keys from `path`
/// up to that ancestor (innermost first).
fn nearest_allocated_ancestor(
    heap: &super::HeapVersion,
    input_objects: &BTreeMap<ValuesPath, super::InputBacking>,
    path: &ValuesPath,
) -> (Option<Rc<ObjectVersion>>, Vec<String>) {
    let mut keys = Vec::new();
    let mut current = path.clone();
    while let Some(parent) = current.parent() {
        let Some(key) = current
            .segments()
            .last()
            .and_then(|segment| segment.literal())
        else {
            return (None, Vec::new());
        };
        keys.push(key.to_owned());
        if let Some(backing) = input_objects.get(&parent)
            && heap.has_allocated_object(&backing.object)
            && let Some(storage) = heap.object(&backing.object)
        {
            return (Some(storage), keys);
        }
        current = parent;
    }
    (None, Vec::new())
}

/// `field` with `own` on the paths that do not write it.
fn or_own_member(field: &Field, own: &Field) -> Field {
    match field {
        Field::Unknown => own.clone(),
        Field::Absent | Field::Present(_) => field.clone(),
        Field::Select { decision, yes, no } => Field::select(
            Rc::clone(decision),
            or_own_member(yes, own),
            or_own_member(no, own),
        ),
    }
}

impl State {
    /// A map as the one source its unwritten keys read and the members written over it.
    ///
    /// A choice between maps is one map whose members carry the choice, and whose other keys read
    /// the choice between their sources. `None` when a write separates those sources, or the
    /// budget runs out.
    pub(super) fn map_view(&mut self, value: &Value, budget: &mut WorkBudget) -> Option<MapFields> {
        if !budget.charge(1) {
            return None;
        }
        if let ValueNode::Select { decision, yes, no } = value.node.as_ref() {
            let implied = self
                .heap
                .arena
                .path_guard(&self.active)
                .implies_test(decision);
            if let Some(taken) = implied {
                return self.map_view(if taken { yes } else { no }, budget);
            }
            let yes = self.map_view(yes, budget)?;
            let no = self.map_view(no, budget)?;
            return self.join_map_views(decision, &yes, &no, budget);
        }
        let mut view = super::operations::map_fields(value, self).unwrap_or_else(|| MapFields {
            fields: BTreeMap::new(),
            remainder: if value.constant() == Some(&helm_schema_core::GuardValue::Null) {
                Remainder::Closed
            } else {
                Remainder::Open
            },
        });
        let reads_one_source = match &view.remainder {
            Remainder::Closed => true,
            Remainder::Layered(layers) => layers.shallow_source().is_some(),
            Remainder::Open
            | Remainder::Input
            | Remainder::Decoded {
                decoder: _,
                source: _,
            }
            | Remainder::Unknown { inputs: _ } => false,
        };
        if !reads_one_source {
            self.name_own_members(value, &mut view);
            view.remainder = shallow_map_remainder(self.heap.freeze(value));
        }
        Some(view)
    }

    /// Names the input member that a field written on some paths only still holds on the others.
    /// The copy no longer tells which input its fields belong to.
    fn name_own_members(&mut self, map: &Value, view: &mut MapFields) {
        let MapFields { fields, remainder } = view;
        // Asking for the target of an input nobody wrote would create its object, on this branch
        // only.
        if !fields.values().any(super::query::field_needs_unknown) {
            return;
        }
        let heap = Rc::clone(&self.heap.version);
        let Some(path) = self
            .map_target(map)
            .and_then(|id| heap.input_paths.get(&id).cloned())
        else {
            return;
        };
        for (key, field) in fields {
            if remainder.own_member(Some(&path), key).is_none()
                || !super::query::field_needs_unknown(field)
            {
                continue;
            }
            let mut query = MemberRead::new(Some(key.as_str()));
            query.slot = InputSlot::PreservePresence;
            let own = self.input_slot(&heap, &path, &mut query);
            *field = bounded_member(or_own_member(field, &own));
        }
    }

    /// A lookup at a key known only as a value: over the keys the map can hold, the choice of the
    /// one equal to it, each answered by `read`; any other key reads as a missing one. The loss
    /// tells a map that may hold a key it does not name from a lookup that ran out of work.
    pub(super) fn at_symbolic_key(
        &mut self,
        map: &Value,
        key: &Value,
        read: impl Fn(&mut Self, &str) -> Value,
    ) -> Result<Value, &'static crate::losses::Lost> {
        let mut budget = WorkBudget::new(MAX_KEY_CHOICES);
        self.member_at_symbolic_key(map, key, read, &mut budget)
            .ok_or_else(|| {
                if budget.is_exhausted() {
                    lost!(ComputedKey, Alternatives)
                } else {
                    lost!(ComputedKey)
                }
            })
    }

    fn member_at_symbolic_key(
        &mut self,
        map: &Value,
        key: &Value,
        read: impl Fn(&mut Self, &str) -> Value,
        budget: &mut WorkBudget,
    ) -> Option<Value> {
        let MapFields { fields, remainder } = self.map_view(map, budget)?;
        if remainder != Remainder::Closed {
            return None;
        }
        let mut missing = String::from("\0");
        while fields.contains_key(&missing) {
            missing.push('\0');
        }
        let missing = read(self, &missing);
        let mut members = Vec::with_capacity(fields.len());
        for name in fields.into_keys().rev() {
            if !budget.charge(1) {
                return None;
            }
            let member = read(self, &name);
            members.push((name, member));
        }
        self.member_equal_to(key, &members, &missing, budget)
    }

    fn member_equal_to(
        &mut self,
        key: &Value,
        members: &[(String, Value)],
        missing: &Value,
        budget: &mut WorkBudget,
    ) -> Option<Value> {
        if let ValueNode::Select { decision, yes, no } = key.node.as_ref() {
            let yes = self.member_equal_to(yes, members, missing, budget)?;
            let no = self.member_equal_to(no, members, missing, budget)?;
            return Some(Value::select(Rc::clone(decision), yes, no));
        }
        let mut result = missing.clone();
        for (name, member) in members {
            if !budget.charge(1) {
                return None;
            }
            let equal = super::invoke::string_equality(self, key, name);
            result = Value::select(self.test(&equal), member.clone(), result);
        }
        Some(result)
    }

    fn join_map_views(
        &mut self,
        decision: &Rc<FrozenTest>,
        yes: &MapFields,
        no: &MapFields,
        budget: &mut WorkBudget,
    ) -> Option<MapFields> {
        let remainder = self.join_sources(decision, &yes.remainder, &no.remainder, budget)?;
        let keys: BTreeSet<String> = yes.fields.keys().chain(no.fields.keys()).cloned().collect();
        let mut fields = BTreeMap::new();
        for key in keys {
            if !budget.charge(1) {
                return None;
            }
            let [yes, no] = [yes, no].map(|view| self.view_member(view, &key));
            fields.insert(
                key,
                bounded_member(Field::select(Rc::clone(decision), yes, no)),
            );
        }
        Some(MapFields { fields, remainder })
    }

    /// What the unwritten keys of a choice between two map views read: the source both copy, or
    /// one copy of the choice between their sources. `None` when no single read holds both.
    fn join_sources(
        &self,
        decision: &Rc<FrozenTest>,
        yes: &Remainder,
        no: &Remainder,
        budget: &mut WorkBudget,
    ) -> Option<Remainder> {
        if let (Remainder::Closed, Remainder::Closed) = (yes, no) {
            return Some(Remainder::Closed);
        }
        let left = self.view_source(yes)?;
        let right = self.view_source(no)?;
        if self.same_slots(&left, &right, budget) {
            return Some(yes.clone());
        }
        let heap = if self.same_slots(
            &left,
            &FrozenValue::at(Rc::clone(&right.heap), left.value.clone()),
            budget,
        ) {
            right.heap
        } else if self.same_slots(
            &right,
            &FrozenValue::at(Rc::clone(&left.heap), right.value.clone()),
            budget,
        ) {
            left.heap
        } else {
            return None;
        };
        let source = Value::select(Rc::clone(decision), left.value, right.value);
        Some(shallow_map_remainder(FrozenValue::at(heap, source)))
    }

    /// The value the unwritten keys of a map view copy: no map where the view names every key.
    fn view_source(&self, remainder: &Remainder) -> Option<FrozenValue> {
        match remainder {
            Remainder::Closed => Some(self.heap.freeze(&Value::leaf(Datum::Map {
                view: super::MapType::Interface,
                target: None,
            }))),
            Remainder::Layered(layers) => layers.shallow_source().cloned(),
            Remainder::Open
            | Remainder::Input
            | Remainder::Decoded {
                decoder: _,
                source: _,
            }
            | Remainder::Unknown { inputs: _ } => None,
        }
    }

    /// The member `view` holds at `key`: the one written, or the slot its source had.
    fn view_member(&mut self, view: &MapFields, key: &str) -> Field {
        let MapFields { fields, remainder } = view;
        if let Some(field) = fields.get(key) {
            return field.clone();
        }
        match remainder {
            Remainder::Closed => Field::Absent,
            Remainder::Layered(layers) => {
                layers.shallow_source().map_or(Field::Unknown, |source| {
                    let mut query = MemberRead::new(Some(key));
                    query.slot = InputSlot::PreservePresence;
                    self.member_of(&source.heap, &source.value, &mut query, 0)
                })
            }
            Remainder::Open
            | Remainder::Input
            | Remainder::Decoded {
                decoder: _,
                source: _,
            }
            | Remainder::Unknown { inputs: _ } => Field::Unknown,
        }
    }

    /// Whether two shallow copies read the same slots: they copy one value, and no write changed
    /// that value's own storage between the two reads.
    fn same_slots(&self, left: &FrozenValue, right: &FrozenValue, budget: &mut WorkBudget) -> bool {
        if super::heap_equality::values(&left.value, &right.value, budget) != Some(true) {
            return false;
        }
        if Rc::ptr_eq(&left.heap, &right.heap) {
            return true;
        }
        // Only a value that names storage can change with a write.
        let written = left.heap.unknown_writes != right.heap.unknown_writes;
        let mut pending = vec![&left.value];
        while let Some(value) = pending.pop() {
            if !budget.charge(1) {
                return false;
            }
            match value.node.as_ref() {
                ValueNode::Select {
                    decision: _,
                    yes,
                    no,
                } => pending.extend([yes, no]),
                ValueNode::Leaf(Leaf { datum, origin }) => {
                    let same = match datum {
                        Datum::Map {
                            view: _,
                            target: Some(id),
                        } => !written && same_storage(&left.heap, &right.heap, id),
                        Datum::Unknown(_) => {
                            !written
                                && origin
                                    .identity
                                    .as_ref()
                                    .is_some_and(|path| self.same_input_slots(left, right, path))
                        }
                        Datum::Map {
                            view: _,
                            target: None,
                        }
                        | Datum::Text(_)
                        | Datum::Scalar {
                            go_type: _,
                            content: _,
                        } => true,
                        Datum::Sequence(_)
                        | Datum::Strings(_)
                        | Datum::Slot {
                            backing: _,
                            index: _,
                        } => false,
                    };
                    if !same {
                        return false;
                    }
                }
            }
        }
        true
    }

    /// Whether the input map at `path` holds the same members at both reads: neither the map nor
    /// an ancestor whose writes it would inherit changed.
    fn same_input_slots(&self, left: &FrozenValue, right: &FrozenValue, path: &ValuesPath) -> bool {
        let inputs = self.heap.arena.input_objects.borrow();
        let mut current = Some(path.clone());
        while let Some(path) = current {
            if let Some(backing) = inputs.get(&path)
                && !same_storage(&left.heap, &right.heap, &backing.object)
            {
                return false;
            }
            current = path.parent();
        }
        true
    }
}

/// Whether no write changed `id` between the two heap versions.
fn same_storage(left: &super::HeapVersion, right: &super::HeapVersion, id: &ObjectId) -> bool {
    match (left.object(id), right.object(id)) {
        (Some(left), Some(right)) => Rc::ptr_eq(&left, &right) || left.revision == right.revision,
        (None, None) => true,
        (Some(_), None) | (None, Some(_)) => false,
    }
}

fn layers_depend_on_key(layers: &Layers) -> bool {
    !layers.merges.is_empty()
        || match &layers.base {
            Base::Input | Base::Unknown(_, _) => false,
            Base::Closed
            | Base::Copy {
                source: _,
                depth: _,
            }
            | Base::DecodedInput(_)
            | Base::DecodedText {
                decoder: _,
                source: _,
            } => true,
            Base::Select {
                decision: _,
                yes,
                no,
                unknown_inputs: _,
            } => layers_depend_on_key(yes) || layers_depend_on_key(no),
        }
}

/// Whether `path`'s nearest allocated ancestor in `heap` carries open merge layers reaching `path`.
pub(super) fn ancestor_has_merges_in(
    heap: &super::HeapVersion,
    input_objects: &BTreeMap<ValuesPath, super::InputBacking>,
    path: &ValuesPath,
) -> bool {
    let (Some(storage), keys) = nearest_allocated_ancestor(heap, input_objects, path) else {
        return false;
    };
    let Some(first_key) = keys.last() else {
        return false;
    };
    matches!(
        &storage.data,
        ObjectData::Map {
            fields,
            remainder: Remainder::Layered(layers),
        } if !fields.contains_key(first_key) && layers_depend_on_key(layers)
    )
}

/// The remainder an unallocated input object at `path` inherits in `heap` when no ancestor
/// carries merge layers (widening and conditional widening bases only).
pub(super) fn input_remainder_without_merges(
    heap: &super::HeapVersion,
    input_objects: &BTreeMap<ValuesPath, super::InputBacking>,
    path: &ValuesPath,
) -> Option<Remainder> {
    let (storage, keys) = nearest_allocated_ancestor(heap, input_objects, path);
    let Some(storage) = storage else {
        return heap.store.epoch_inputs().map(|inputs| Remainder::Unknown {
            inputs: Rc::clone(inputs),
        });
    };
    let first_key = keys.last()?;
    match &storage.data {
        ObjectData::Widened { inputs, reachable } => Some(unknown_members(inputs, reachable)),
        ObjectData::Map { fields, remainder } => {
            if fields.contains_key(first_key) {
                return None;
            }
            match remainder {
                Remainder::Unknown { inputs } => Some(Remainder::Unknown {
                    inputs: Rc::clone(inputs),
                }),
                Remainder::Layered(layers) if !layers_depend_on_key(layers) => match &layers.base {
                    Base::Unknown(_, _)
                    | Base::Select {
                        decision: _,
                        yes: _,
                        no: _,
                        unknown_inputs: _,
                    } => Some(Remainder::Layered(Rc::clone(layers))),
                    Base::Closed
                    | Base::Input
                    | Base::Copy {
                        source: _,
                        depth: _,
                    }
                    | Base::DecodedInput(_)
                    | Base::DecodedText {
                        decoder: _,
                        source: _,
                    } => None,
                },
                Remainder::Layered(_)
                | Remainder::Closed
                | Remainder::Input
                | Remainder::Open
                | Remainder::Decoded {
                    decoder: _,
                    source: _,
                } => None,
            }
        }
        ObjectData::Strings(_) | ObjectData::Opaque { reachable: _ } => None,
    }
}

/// Certified guard under which a guarded merge layer certainly did not execute.
fn layer_skipped_guard(guard: &[(Rc<FrozenTest>, bool)]) -> Option<Predicate> {
    let mut skipped = Vec::new();
    for (decision, taken) in guard {
        let Some([when_true, when_false]) = decision.certified_guards() else {
            continue;
        };
        let opposite = if *taken { when_false } else { when_true };
        if *opposite != Predicate::False {
            skipped.push(opposite.clone());
        }
    }
    if skipped.is_empty() {
        None
    } else if skipped.contains(&Predicate::True) {
        Some(Predicate::True)
    } else {
        Some(Predicate::Or(skipped))
    }
}

fn input_lacks_key_predicate(path: &ValuesPath, key: &str) -> Option<Predicate> {
    if key.is_empty() {
        return None;
    }
    if path.segments().next().is_none() {
        let mut child = ValuesPath::default();
        child.push(key);
        return Some(Predicate::from(Guard::Absent { path: child }));
    }
    Some(
        Predicate::from(Guard::HasKey {
            path: path.clone(),
            key: key.to_owned(),
        })
        .negated(),
    )
}

fn object_lacks_key(heap: &super::HeapVersion, id: &ObjectId, key: &str) -> Option<Predicate> {
    let storage = heap.borrowed_object(id)?;
    let ObjectData::Map { fields, remainder } = &storage.data else {
        return None;
    };
    match fields.get(key) {
        Some(Field::Absent) => return Some(Predicate::True),
        Some(_) => return None,
        None => {}
    }
    match remainder {
        Remainder::Closed => Some(Predicate::True),
        Remainder::Input => heap
            .input_paths
            .get(id)
            .and_then(|path| input_lacks_key_predicate(path, key)),
        Remainder::Layered(layers) => {
            if matches!(layers.base, Base::Closed) && layers.merges.is_empty() {
                return Some(Predicate::True);
            }
            let plain = layers.key_untouched_guard(key)?;
            let path = heap.input_paths.get(id)?;
            let lacks = input_lacks_key_predicate(path, key)?;
            Some(Predicate::all(vec![plain, lacks]))
        }
        Remainder::Open
        | Remainder::Decoded {
            decoder: _,
            source: _,
        }
        | Remainder::Unknown { inputs: _ } => None,
    }
}

fn frozen_value_lacks_key(frozen: &FrozenValue, key: &str, depth: usize) -> Option<Predicate> {
    if depth >= 4 {
        return None;
    }
    match frozen.value.node.as_ref() {
        ValueNode::Select { decision, yes, no } => {
            let [when_true, when_false] = decision.certified_guards()?;
            let yes_frozen = FrozenValue {
                value: yes.clone(),
                heap: Rc::clone(&frozen.heap),
            };
            let no_frozen = FrozenValue {
                value: no.clone(),
                heap: Rc::clone(&frozen.heap),
            };
            let yes_guard = frozen_value_lacks_key(&yes_frozen, key, depth + 1)
                .map(|g| Predicate::all(vec![when_true.clone(), g]));
            let no_guard = frozen_value_lacks_key(&no_frozen, key, depth + 1)
                .map(|g| Predicate::all(vec![when_false.clone(), g]));
            match (yes_guard, no_guard) {
                (Some(a), Some(b)) => Some(Predicate::Or(vec![a, b])),
                (Some(g), None) | (None, Some(g)) if g != Predicate::False => Some(g),
                _ => None,
            }
        }
        ValueNode::Leaf(Leaf { datum, origin }) => match datum {
            Datum::Map {
                view: _,
                target: None,
            }
            | Datum::Text(_)
            | Datum::Scalar {
                go_type: _,
                content: _,
            }
            | Datum::Sequence(_)
            | Datum::Strings(_)
            | Datum::Slot {
                backing: _,
                index: _,
            } => Some(Predicate::True),
            Datum::Map {
                view: _,
                target: Some(id),
            } => object_lacks_key(&frozen.heap, id, key),
            Datum::Unknown(UnknownValue { types, aliases: _ }) => match types {
                TypeCoverage::Scalar(_) | TypeCoverage::Sequence | TypeCoverage::InputNonMap => {
                    Some(Predicate::True)
                }
                TypeCoverage::Unresolved | TypeCoverage::Map(_) => {
                    let path = origin.identity.as_ref()?;
                    let backing = frozen
                        .heap
                        .arena
                        .upgrade()
                        .and_then(|arena| {
                            arena
                                .input_objects
                                .borrow()
                                .get(path)
                                .map(|entry| entry.object.clone())
                        })
                        .filter(|id| frozen.heap.has_allocated_object(id));
                    if let Some(id) = backing {
                        object_lacks_key(&frozen.heap, &id, key)
                    } else {
                        input_lacks_key_predicate(path, key)
                    }
                }
            },
        },
    }
}

/// `field` specialized under `selected == taken`.
fn field_under(field: &Field, selected: &FrozenTest, taken: bool, budget: &mut usize) -> Field {
    let Some(remaining) = budget.checked_sub(1) else {
        return field.clone();
    };
    *budget = remaining;
    match field {
        Field::Absent | Field::Unknown => field.clone(),
        Field::Present(value) => Field::Present(value.under(selected, taken)),
        Field::Select { decision, yes, no } => {
            if let Some(outcome) = selected.implies_outcome(taken, decision) {
                return field_under(if outcome { yes } else { no }, selected, taken, budget);
            }
            Field::select(
                Rc::clone(decision),
                field_under(yes, selected, taken, budget),
                field_under(no, selected, taken, budget),
            )
        }
    }
}

/// Projects `field` onto the branch where every `(decision, taken)` in `guard` holds.
fn restrict_field_by_guard(field: &Field, guard: &[(Rc<FrozenTest>, bool)], depth: usize) -> Field {
    if depth >= 16 {
        return field.clone();
    }
    let Field::Select { decision, yes, no } = field else {
        return field.clone();
    };
    if let Some((_, taken)) = guard.iter().find(|(test, _)| Rc::ptr_eq(test, decision)) {
        return restrict_field_by_guard(if *taken { yes } else { no }, guard, depth + 1);
    }
    let next_yes = restrict_field_by_guard(yes, guard, depth + 1);
    let next_no = restrict_field_by_guard(no, guard, depth + 1);
    Field::Select {
        decision: Rc::clone(decision),
        yes: Rc::new(next_yes),
        no: Rc::new(next_no),
    }
}

/// `merged` where every guard outcome holds, `unmerged` elsewhere.
///
/// Updates matching guard prefixes in place and shares one `Rc<Field>` tail across remaining
/// guard levels so sequential guarded merges stay linear instead of multiplying `Field::Select`
/// nodes.
fn guarded(guard: &[(Rc<FrozenTest>, bool)], merged: Field, unmerged: &Field) -> Field {
    let Some(((decision, taken), rest)) = guard.split_first() else {
        return merged;
    };
    if let Field::Select {
        decision: existing,
        yes,
        no,
    } = unmerged
        && Rc::ptr_eq(existing, decision)
    {
        return if *taken {
            Field::Select {
                decision: Rc::clone(decision),
                yes: Rc::new(guarded(rest, merged, yes)),
                no: Rc::clone(no),
            }
        } else {
            Field::Select {
                decision: Rc::clone(decision),
                yes: Rc::clone(yes),
                no: Rc::new(guarded(rest, merged, no)),
            }
        };
    }
    let shared = Rc::new(unmerged.clone());
    guard.iter().rev().fold(merged, |inner, (decision, taken)| {
        let inner = Rc::new(inner);
        if *taken {
            Field::Select {
                decision: Rc::clone(decision),
                yes: inner,
                no: Rc::clone(&shared),
            }
        } else {
            Field::Select {
                decision: Rc::clone(decision),
                yes: Rc::clone(&shared),
                no: inner,
            }
        }
    })
}

/// The remainder after a join, when both arms resolve unwritten keys through layers over one
/// base: the shared merges stay, and each arm's own merges apply under its branch outcome.
pub(super) fn join_remainders(
    decision: &Rc<FrozenTest>,
    yes: &Remainder,
    no: &Remainder,
    budget: &mut super::work::WorkBudget,
) -> Option<Remainder> {
    let yes = as_layers(yes);
    let no = as_layers(no);
    if !budget.charge(yes.merges.len() + no.merges.len() + 1) {
        return None;
    }
    if !equal_bases(&yes.base, &no.base, budget)? {
        if ![yes.as_ref(), no.as_ref()]
            .iter()
            .any(|arm| matches!(arm.base, Base::Select { .. } | Base::Unknown(_, _)))
        {
            return None;
        }
        return select_layers(decision, yes, no, budget).map(Remainder::Layered);
    }
    let mut shared = 0;
    for (yes, no) in yes.merges.iter().zip(&no.merges) {
        if !equal_merges(yes, no, budget)? {
            break;
        }
        shared += 1;
    }
    let mut merges = yes.merges.get(..shared)?.to_vec();
    for (arm, taken) in [(&yes, true), (&no, false)] {
        for layer in arm.merges.get(shared..)? {
            if !budget.charge(layer.guard.len() + 1) {
                return None;
            }
            let mut layer = layer.clone();
            layer.guard = std::iter::once((Rc::clone(decision), taken))
                .chain(layer.guard.iter().cloned())
                .collect();
            merges.push(layer);
        }
    }
    within_layer_bound(&merges)
        .then(|| Remainder::Layered(Rc::new(Layers::new(yes.base.clone(), merges))))
}

fn as_layers(remainder: &Remainder) -> Rc<Layers> {
    let base = match remainder {
        Remainder::Closed => Base::Closed,
        Remainder::Input => Base::Input,
        Remainder::Layered(layers) => return Rc::clone(layers),
        Remainder::Open => Base::Unknown(Rc::default(), super::Reach::empty()),
        Remainder::Decoded { decoder, source } => Base::DecodedText {
            decoder: *decoder,
            source: Rc::clone(source),
        },
        Remainder::Unknown { inputs } => Base::Unknown(Rc::clone(inputs), super::Reach::Top),
    };
    Rc::new(Layers::new(base, Vec::new()))
}

fn select_layers(
    decision: &Rc<FrozenTest>,
    yes: Rc<Layers>,
    no: Rc<Layers>,
    budget: &mut super::work::WorkBudget,
) -> Option<Rc<Layers>> {
    decision.certified_guards()?;
    let select_arm = |arm: Rc<Layers>, taken| {
        if let Layers {
            base:
                Base::Select {
                    decision: previous,
                    yes,
                    no,
                    unknown_inputs: _,
                },
            merges,
            alias_reach: _,
        } = arm.as_ref()
            && merges.is_empty()
            && Rc::ptr_eq(decision, previous)
        {
            return Rc::clone(if taken { yes } else { no });
        }
        arm
    };
    let yes = select_arm(yes, true);
    let no = select_arm(no, false);
    if Rc::ptr_eq(&yes, &no) {
        return Some(yes);
    }
    let mut pending = vec![yes.as_ref(), no.as_ref()];
    let mut visited = ahash::AHashSet::new();
    let mut alternatives = Vec::new();
    while let Some(
        arm @ Layers {
            base,
            merges,
            alias_reach: _,
        },
    ) = pending.pop()
    {
        if !visited.insert(std::ptr::from_ref(arm)) {
            continue;
        }
        if visited.len() > 8 || !budget.charge(1) || !merges.is_empty() {
            return None;
        }
        match base {
            Base::Select {
                decision: _,
                yes,
                no,
                unknown_inputs: _,
            } => {
                pending.extend([yes.as_ref(), no.as_ref()]);
            }
            Base::Closed | Base::Input | Base::Unknown(_, _) => {
                // Unknown bases share one member shape, even when their inputs and aliases
                // differ. Each arm retains its own metadata.
                let shape = std::mem::discriminant(base);
                if !alternatives.contains(&shape) {
                    if alternatives.len() == 2 {
                        return None;
                    }
                    alternatives.push(shape);
                }
            }
            Base::Copy {
                source: _,
                depth: _,
            }
            | Base::DecodedInput(_)
            | Base::DecodedText {
                decoder: _,
                source: _,
            } => return None,
        }
    }
    let unknown_inputs = match (yes.unknown_inputs(), no.unknown_inputs()) {
        (Some(yes), Some(no)) => Some(super::heap::join_input_sets(yes, no, None, budget)),
        (yes, no) => yes.or(no).cloned(),
    };
    Some(Rc::new(Layers::new(
        Base::Select {
            decision: Rc::clone(decision),
            yes,
            no,
            unknown_inputs,
        },
        Vec::new(),
    )))
}

/// Whether a value is certainly not a map: a write into it aborts the render.
pub(super) fn known_non_map(value: &Value) -> bool {
    let ValueNode::Leaf(Leaf { datum, origin: _ }) = value.node.as_ref() else {
        return false;
    };
    match datum {
        Datum::Unknown(UnknownValue { types, aliases: _ }) => matches!(
            types,
            TypeCoverage::InputNonMap | TypeCoverage::Scalar(_) | TypeCoverage::Sequence
        ),
        Datum::Text(_)
        | Datum::Scalar {
            go_type: _,
            content: _,
        }
        | Datum::Sequence(_)
        | Datum::Strings(_)
        | Datum::Slot {
            backing: _,
            index: _,
        } => true,
        Datum::Map { view: _, target: _ } => false,
    }
}

impl State {
    /// The member `key` of a consumed map value whose unwritten keys read through layers.
    pub(super) fn layered_member(&mut self, value: &Value, key: &str) -> Option<Field> {
        match value.node.as_ref() {
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Map {
                        view: _,
                        target: Some(id),
                    },
                origin: _,
            }) => self.layered_field(&id.clone(), key, &[]),
            ValueNode::Leaf(Leaf { datum: _, origin }) => {
                let path = origin.identity.clone()?;
                let id = self.layered_input(&path)?;
                self.layered_field(&id, key, &[])
            }
            ValueNode::Select {
                decision: _,
                yes: _,
                no: _,
            } => None,
        }
    }

    /// Whether a layered member is present: an input member is present where its key is.
    pub(super) fn layered_presence(&self, field: &Field) -> Value {
        match field {
            Field::Absent => Value::literal(helm_schema_core::GuardValue::Bool(false)),
            Field::Unknown => Value::unknown(),
            Field::Select { decision, yes, no } => Value::select(
                Rc::clone(decision),
                self.layered_presence(yes),
                self.layered_presence(no),
            ),
            Field::Present(value) => self.value_presence(value),
        }
    }

    fn value_presence(&self, value: &Value) -> Value {
        match value.node.as_ref() {
            ValueNode::Select { decision, yes, no } => Value::select(
                Rc::clone(decision),
                self.value_presence(yes),
                self.value_presence(no),
            ),
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Unknown(UnknownValue {
                        types: _,
                        aliases: _,
                    }),
                origin,
            }) if origin.identity.is_some() => {
                let Some(path) = &origin.identity else {
                    return Value::unknown();
                };
                let (Some(parent), Some(key)) = (
                    path.parent(),
                    path.segments().last().and_then(|segment| segment.literal()),
                ) else {
                    return Value::unknown();
                };
                let present = Predicate::from(Guard::HasKey {
                    path: parent,
                    key: key.to_owned(),
                });
                let decision =
                    self.heap
                        .arena
                        .decision(present.clone(), present.negated(), Coverage::Exact);
                Value::select(
                    decision,
                    Value::literal(helm_schema_core::GuardValue::Bool(true)),
                    Value::literal(helm_schema_core::GuardValue::Bool(false)),
                )
            }
            ValueNode::Leaf(Leaf {
                datum: _,
                origin: _,
            }) => Value::literal(helm_schema_core::GuardValue::Bool(true)),
        }
    }
}

impl State {
    /// The truthiness of a map whose unwritten keys read through layers: it is non-empty when
    /// its base or an applied layer is. A merge never removes a key, so a non-empty destination
    /// stays non-empty. A source contributes a key unless empty or, for ordinary merge, all nil.
    /// Where the layers bound it without deciding it, the decision covers the proved subsets.
    pub(super) fn layered_truth(&self, object: &ObjectId) -> Option<Rc<FrozenTest>> {
        let storage = self.heap.version.object(object)?;
        let ObjectData::Map {
            fields,
            remainder: Remainder::Layered(layers),
        } = &storage.data
        else {
            return None;
        };
        if fields
            .values()
            .any(|field| matches!(field, Field::Present(_)))
        {
            return Some(self.constant_test(true));
        }
        // Every other field is a tombstone (`unset`) or undecided. A tombstone masks a key the
        // layers may hold, possibly the last one, so the layers no longer decide emptiness.
        if !fields.is_empty() {
            return None;
        }
        let memo = &self.heap.arena.predicate_memo;
        let mut walk = LayeredTruthWalk {
            predicates: memo,
            budget: MAX_MERGE_WORK,
            exhausted: false,
            memo: AHashMap::new(),
        };
        let Bounds { must, may } = layers_truth(
            layers,
            self.heap.version.input_paths.get(object),
            true,
            0,
            &mut walk,
        )?;
        if walk.exhausted {
            return None;
        }
        let when_true = memo.normalize(must);
        let when_false = memo.normalize(memo.normalize(may).negated());
        if when_true.contains_approximation() || when_false.contains_approximation() {
            return None;
        }
        let coverage = if memo.normalize(Predicate::Or(vec![when_true.clone(), when_false.clone()]))
            == Predicate::True
        {
            Coverage::Exact
        } else if when_true == Predicate::False || when_false == Predicate::False {
            // One proved subset is no better than the generic truth of the map.
            return None;
        } else {
            Coverage::CertifiedPartial
        };
        Some(self.heap.arena.decision(when_true, when_false, coverage))
    }
}

/// Shared work budget and node memo for one [`State::layered_truth`] query.
struct LayeredTruthWalk<'a> {
    predicates: &'a helm_schema_core::PredicateMemo,
    budget: usize,
    exhausted: bool,
    memo: AHashMap<(u64, u64, bool), Option<Bounds>>,
}

impl LayeredTruthWalk<'_> {
    fn charge(&mut self) -> bool {
        if self.exhausted {
            return false;
        }
        let Some(remaining) = self.budget.checked_sub(1) else {
            self.exhausted = true;
            return false;
        };
        self.budget = remaining;
        true
    }
}

/// Bounds on whether a layered map holds a member, or with `include_nil` unset a non-nil one.
/// A merge keeps a non-nil member non-nil unless an overwrite layer writes nil at its key.
fn layers_truth(
    layers: &Layers,
    input_path: Option<&ValuesPath>,
    include_nil: bool,
    depth: usize,
    walk: &mut LayeredTruthWalk<'_>,
) -> Option<Bounds> {
    if depth > MAX_MERGE_DEPTH || !walk.charge() {
        return None;
    }
    let Layers {
        base,
        merges,
        alias_reach: _,
    } = layers;
    let base = match base {
        Base::Closed => Bounds::decided(false),
        Base::Unknown(_, _)
        | Base::DecodedText {
            decoder: _,
            source: _,
        }
        | Base::Select {
            decision: _,
            yes: _,
            no: _,
            unknown_inputs: _,
        } => return None,
        Base::Input => Bounds::exact(input_map_truth(input_path?.clone(), include_nil)),
        Base::Copy { source, depth: _ } => map_truth(source, include_nil, depth + 1, walk)?,
        Base::DecodedInput(path) => Bounds::exact(input_map_truth(path.clone(), include_nil)),
    };
    // Where no later overwrite layer writes nil, an earlier non-nil member stays non-nil.
    let null_free = merges
        .iter()
        .map(|layer| {
            if layer.overwrite {
                null_free(&layer.source)
            } else {
                Some(Predicate::True)
            }
        })
        .collect::<Vec<_>>();
    let survives_from = |from: usize| {
        if include_nil {
            return Some(Predicate::True);
        }
        null_free
            .get(from..)?
            .iter()
            .cloned()
            .collect::<Option<Vec<_>>>()
            .map(Predicate::all)
    };
    let mut must = Vec::new();
    let mut may = vec![base.may];
    if let Some(survives) = survives_from(0) {
        must.push(Predicate::all(vec![base.must, survives]));
    }
    for (
        index,
        MergeLayer {
            source,
            overwrite,
            explicit,
            guard,
        },
    ) in merges.iter().enumerate()
    {
        if walk.exhausted {
            return None;
        }
        let (mut must_applies, mut may_applies, exact_guard) =
            layer_guard_bounds(guard, explicit.is_empty());
        if let Some(contributes) = map_truth(source, *overwrite && include_nil, depth + 1, walk) {
            may_applies.push(contributes.may);
            if exact_guard && let Some(survives) = survives_from(index + 1) {
                must_applies.extend([contributes.must, survives]);
                must.push(Predicate::all(must_applies));
            }
        }
        if walk.exhausted {
            return None;
        }
        may.push(Predicate::all(may_applies));
    }
    Some(Bounds {
        must: walk.predicates.normalize(Predicate::Or(must)),
        may: walk.predicates.normalize(Predicate::Or(may)),
    })
}

/// Lower/upper guard conjuncts for one merge layer and whether the layer has no uncertified guard
/// or explicit-key overrides.
fn layer_guard_bounds(
    guard: &Outcomes,
    no_explicit: bool,
) -> (Vec<Predicate>, Vec<Predicate>, bool) {
    let mut must_applies = Vec::new();
    let mut may_applies = Vec::new();
    let mut exact_guard = no_explicit;
    for (decision, taken) in guard.iter() {
        if let Some([when_true, when_false]) = decision.certified_guards() {
            let (holds, absent) = if *taken {
                (when_true, when_false)
            } else {
                (when_false, when_true)
            };
            if *holds == Predicate::False {
                exact_guard = false;
            } else {
                must_applies.push(holds.clone());
            }
            if *absent != Predicate::False {
                may_applies.push(absent.negated());
            }
        } else {
            exact_guard = false;
        }
    }
    (must_applies, may_applies, exact_guard)
}

/// Collects every key that frozen maps may hold under `guard`. Each step fails where a map lists no
/// keys, naming the branch outcome that map stands behind, if it does.
pub(super) struct KeyRead<'a> {
    pub(super) guard: &'a super::guard::RuntimeGuard,
    pub(super) budget: &'a mut WorkBudget,
    pub(super) keys: BTreeSet<String>,
}

impl KeyRead<'_> {
    pub(super) fn map(
        &mut self,
        map: &FrozenValue,
        behind: Option<&DecisionEdge>,
    ) -> Result<(), Option<DecisionEdge>> {
        if !self.budget.charge(1) {
            return Err(None);
        }
        let ValueNode::Leaf(Leaf {
            datum: Datum::Map { view: _, target },
            origin: _,
        }) = map.value.node.as_ref()
        else {
            return Err(behind.cloned());
        };
        let Some(id) = target else {
            return Ok(());
        };
        let Some(ObjectVersion {
            revision: _,
            multiplicity: _,
            data: ObjectData::Map { fields, remainder },
            strings: _,
        }) = map.heap.borrowed_object(id)
        else {
            return Err(behind.cloned());
        };
        self.keys.extend(fields.keys().cloned());
        match remainder {
            Remainder::Closed => Ok(()),
            Remainder::Layered(layers) => self.layers(layers, behind),
            Remainder::Open
            | Remainder::Input
            | Remainder::Decoded {
                decoder: _,
                source: _,
            }
            | Remainder::Unknown { inputs: _ } => Err(behind.cloned()),
        }
    }

    fn layers(
        &mut self,
        layers: &Layers,
        behind: Option<&DecisionEdge>,
    ) -> Result<(), Option<DecisionEdge>> {
        match &layers.base {
            Base::Closed => {}
            Base::Copy { source, depth: _ } => self.map(source, behind)?,
            Base::Select {
                decision,
                yes,
                no,
                unknown_inputs: _,
            } => {
                for (arm, taken) in [(yes, true), (no, false)] {
                    let outcome = [(Rc::clone(decision), taken)];
                    if !self.is_ruled_out(&outcome) {
                        self.layers(arm, self.open_edge(&outcome).as_ref().or(behind))?;
                    }
                }
            }
            Base::Input
            | Base::Unknown(_, _)
            | Base::DecodedInput(_)
            | Base::DecodedText {
                decoder: _,
                source: _,
            } => return Err(behind.cloned()),
        }
        for layer in &layers.merges {
            if !self.is_ruled_out(&layer.guard) {
                let edge = self.open_edge(&layer.guard);
                self.map(&layer.source, edge.as_ref().or(behind))?;
            }
        }
        Ok(())
    }

    fn is_ruled_out(&self, outcomes: &[(Rc<FrozenTest>, bool)]) -> bool {
        outcomes
            .iter()
            .any(|(test, taken)| self.guard.implies_test(test) == Some(!taken))
    }

    fn open_edge(&self, outcomes: &[(Rc<FrozenTest>, bool)]) -> Option<DecisionEdge> {
        let (test, taken) = outcomes
            .iter()
            .find(|(test, _)| self.guard.implies_test(test).is_none())?;
        Some(DecisionEdge {
            test: Rc::clone(test),
            taken: *taken,
        })
    }
}

/// Bounds on whether a merge source or copied map holds a member (with `include_nil` unset, a
/// non-nil one), when it is a plain input, a nil map, a written map or itself a layered map.
fn map_truth(
    source: &FrozenValue,
    include_nil: bool,
    depth: usize,
    walk: &mut LayeredTruthWalk<'_>,
) -> Option<Bounds> {
    if !walk.charge() {
        return None;
    }
    if let Some(plain) = plain_input(source) {
        return Some(match plain {
            PlainMap::Empty => Bounds::decided(false),
            PlainMap::Input(path) => Bounds::exact(input_map_truth(path, include_nil)),
        });
    }
    let id = source_object(source)?;
    let key = (source.heap.id.ordinal, id.ordinal, include_nil);
    if let Some(cached) = walk.memo.get(&key) {
        return cached.clone();
    }
    let storage = source.heap.borrowed_object(&id)?;
    let ObjectData::Map { fields, remainder } = &storage.data else {
        return None;
    };
    let unwritten = match remainder {
        Remainder::Closed => Some(Bounds::decided(false)),
        Remainder::Layered(layers) => layers_truth(
            layers,
            source.heap.input_paths.get(&id),
            include_nil,
            depth,
            walk,
        ),
        Remainder::Input
        | Remainder::Open
        | Remainder::Decoded {
            decoder: _,
            source: _,
        }
        | Remainder::Unknown { inputs: _ } => None,
    };
    let bounds = if fields.is_empty() {
        unwritten
    } else {
        // A written key may hide the only member the other keys hold.
        let mut parts = vec![Bounds {
            must: Predicate::False,
            may: unwritten.map_or(Predicate::True, |Bounds { must: _, may }| may),
        }];
        for field in fields.values() {
            parts.push(field_truth(field, &source.heap, include_nil, depth, walk)?);
        }
        Some(Bounds::any(parts))
    };
    if !walk.exhausted {
        walk.memo.insert(key, bounds.clone());
    }
    bounds
}

/// Bounds on whether a written field holds a member, or with `include_nil` unset a non-nil one.
fn field_truth(
    field: &Field,
    heap: &Rc<super::HeapVersion>,
    include_nil: bool,
    depth: usize,
    walk: &mut LayeredTruthWalk<'_>,
) -> Option<Bounds> {
    if depth > MAX_MERGE_DEPTH || !walk.charge() {
        return None;
    }
    Some(match field {
        Field::Absent => Bounds::decided(false),
        Field::Unknown => Bounds::unknown(),
        Field::Present(_) if include_nil => Bounds::decided(true),
        Field::Present(value) => {
            let value = FrozenValue::at(Rc::clone(heap), value.clone());
            non_nil(&value, depth + 1, walk)?
        }
        Field::Select { decision, yes, no } => {
            let yes = field_truth(yes, heap, include_nil, depth + 1, walk)?;
            let no = field_truth(no, heap, include_nil, depth + 1, walk)?;
            Bounds::choose(decision, yes, no)
        }
    })
}

fn non_nil(value: &FrozenValue, depth: usize, walk: &mut LayeredTruthWalk<'_>) -> Option<Bounds> {
    if depth > MAX_MERGE_DEPTH || !walk.charge() {
        return None;
    }
    let ValueNode::Select { decision, yes, no } = value.value.node.as_ref() else {
        let nil = super::text::quote_nil_condition(value);
        return Some(nil.map_or_else(Bounds::unknown, |nil| !Bounds::exact(nil)));
    };
    let mut arm = |arm: &Value| {
        let arm = FrozenValue::at(Rc::clone(&value.heap), arm.clone());
        non_nil(&arm, depth + 1, walk)
    };
    let yes = arm(yes)?;
    let no = arm(no)?;
    Some(Bounds::choose(decision, yes, no))
}

/// Where the merge source `source` holds no nil member, when it is a plain input or a nil map.
fn null_free(source: &FrozenValue) -> Option<Predicate> {
    let PlainMap::Input(path) = plain_input(source)? else {
        return Some(Predicate::True);
    };
    Some(Predicate::Or(vec![
        Predicate::from(Guard::TypeIs {
            path: path.clone(),
            schema_type: "object".to_owned(),
        })
        .negated(),
        Predicate::from(Guard::MatchesValue {
            path,
            pattern: helm_schema_core::ValuePattern::Object {
                keys: Box::new(helm_schema_core::ValuePattern::Any),
                values: Box::new(helm_schema_core::ValuePattern::Not(Box::new(
                    helm_schema_core::ValuePattern::Null,
                ))),
            }
            .into(),
        }),
    ]))
}

/// The object a merge source or copied map reads, when it is allocated at the source's heap.
fn source_object(source: &FrozenValue) -> Option<ObjectId> {
    let ValueNode::Leaf(Leaf { datum, origin }) = source.value.node.as_ref() else {
        return None;
    };
    match datum {
        Datum::Map {
            target: Some(id),
            view: _,
        } => Some(id.clone()),
        Datum::Unknown(UnknownValue {
            types: TypeCoverage::Unresolved | TypeCoverage::Map(_),
            aliases: _,
        }) => {
            let path = origin.identity.as_ref()?;
            let arena = source.heap.arena.upgrade()?;
            let backing = arena.input_objects.borrow().get(path)?.object.clone();
            source
                .heap
                .has_allocated_object(&backing)
                .then_some(backing)
        }
        _ => None,
    }
}

/// A merge source or copied map that holds nothing or reads one input map unchanged.
enum PlainMap {
    Empty,
    Input(ValuesPath),
}

/// What a merge source or copied map reads, when it is no layered or written map.
fn plain_input(source: &FrozenValue) -> Option<PlainMap> {
    if let Some(id) = source_object(source) {
        let storage = source.heap.borrowed_object(&id)?;
        let ObjectData::Map { fields, remainder } = &storage.data else {
            return None;
        };
        if !fields.is_empty() {
            return None;
        }
        return match remainder {
            Remainder::Closed => Some(PlainMap::Empty),
            Remainder::Input => Some(PlainMap::Input(source.heap.input_paths.get(&id)?.clone())),
            _ => None,
        };
    }
    match source.value.node.as_ref() {
        ValueNode::Leaf(Leaf {
            datum: Datum::Map {
                target: None,
                view: _,
            },
            origin: _,
        }) => Some(PlainMap::Empty),
        ValueNode::Leaf(Leaf {
            datum:
                Datum::Unknown(UnknownValue {
                    types: TypeCoverage::Unresolved | TypeCoverage::Map(_),
                    aliases: _,
                }),
            origin,
        }) => Some(PlainMap::Input(origin.identity.clone()?)),
        _ => None,
    }
}

/// Whether the input map at `path` holds a member, or with `include_nil` unset a non-nil one.
fn input_map_truth(path: ValuesPath, include_nil: bool) -> Predicate {
    let nonempty = Predicate::from(Guard::Truthy { path: path.clone() });
    if include_nil {
        return nonempty;
    }
    let all_nil = Predicate::from(Guard::MatchesValue {
        path,
        pattern: helm_schema_core::ValuePattern::Object {
            keys: Box::new(helm_schema_core::ValuePattern::Any),
            values: Box::new(helm_schema_core::ValuePattern::Null),
        }
        .into(),
    });
    Predicate::all(vec![nonempty, all_nil.negated()])
}

/// A member as a value: absent is no member, an unknown member reads unknown at every key, and
/// alternative members keep their decisions (a missing arm reads as Go's invalid value).
fn field_as_value(field: Field) -> Option<Value> {
    field_as_value_with_unknown(field, &Value::unknown())
}

fn field_as_value_with_unknown(field: Field, unknown: &Value) -> Option<Value> {
    match field {
        Field::Absent => None,
        Field::Present(value) => Some(value),
        Field::Unknown => Some(unknown.clone()),
        Field::Select { decision, yes, no } => Some(Value::select(
            decision,
            field_as_value_with_unknown(yes.as_ref().clone(), unknown)
                .unwrap_or_else(Value::invalid),
            field_as_value_with_unknown(no.as_ref().clone(), unknown)
                .unwrap_or_else(Value::invalid),
        )),
    }
}

/// The member at a wildcard key where two maps merged (`merge.go:118-132` recurses into the
/// destination): a map whose members are not read here, no layer's own member.
fn merged_map_member() -> Value {
    Value::leaf(Datum::Unknown(UnknownValue {
        types: TypeCoverage::Map(MapType::Interface),
        aliases: super::Reach::Top,
    }))
}

/// Alternatives one merged member keeps; past it the member reads unknown (ADR 0072 §10).
const MAX_MEMBER_ALTERNATIVES: usize = 64;

/// A merged member within its alternative bound, or unknown with the widening counted.
fn bounded_member(field: Field) -> Field {
    let mut remaining = MAX_MEMBER_ALTERNATIVES;
    if field_fits(&field, &mut remaining) {
        return field;
    }
    let _bound =
        tracing::debug_span!(target: "helm_schema_ir::counters", "merge_member_bound").entered();
    Field::Unknown
}

fn field_fits(field: &Field, remaining: &mut usize) -> bool {
    match field {
        Field::Absent | Field::Unknown => take_one(remaining),
        Field::Present(value) => value_fits(value, remaining),
        Field::Select {
            decision: _,
            yes,
            no,
        } => field_fits(yes, remaining) && field_fits(no, remaining),
    }
}

fn value_fits(value: &Value, remaining: &mut usize) -> bool {
    match value.node.as_ref() {
        ValueNode::Leaf(Leaf {
            datum: _,
            origin: _,
        }) => take_one(remaining),
        ValueNode::Select {
            decision: _,
            yes,
            no,
        } => value_fits(yes, remaining) && value_fits(no, remaining),
    }
}

fn take_one(remaining: &mut usize) -> bool {
    if let Some(left) = remaining.checked_sub(1) {
        *remaining = left;
        true
    } else {
        false
    }
}

impl Layers {
    /// The objects and input subtrees a layered remainder's unknown keys may alias: the objects
    /// and input prefixes its merge sources and collapsed bases reach.
    pub(super) fn aliases(&self) -> &super::Reach {
        self.alias_reach.get_or_init(|| {
            self.collect_aliases().map_or(super::Reach::Top, |reach| {
                super::Reach::Bounded(Rc::new(reach))
            })
        })
    }

    fn collect_base_aliases(
        base: &Base,
        objects: &mut BTreeSet<ObjectId>,
        prefixes: &mut BTreeSet<ValuesPath>,
    ) -> Option<()> {
        match base {
            Base::Closed
            | Base::Input
            | Base::Copy {
                source: _,
                depth: _,
            }
            | Base::DecodedInput(_)
            | Base::DecodedText {
                decoder: _,
                source: _,
            } => {}
            Base::Select {
                decision: _,
                yes,
                no,
                unknown_inputs: _,
            } => {
                for arm in [yes, no] {
                    let super::Reach::Bounded(aliases) = arm.aliases() else {
                        return None;
                    };
                    objects.extend(aliases.objects.iter().cloned());
                    prefixes.extend(aliases.inputs.iter().cloned());
                }
            }
            Base::Unknown(_, aliases) => match aliases {
                super::Reach::Top => return None,
                super::Reach::Bounded(reach) => {
                    objects.extend(reach.objects.iter().cloned());
                    prefixes.extend(reach.inputs.iter().cloned());
                }
            },
        }
        Some(())
    }

    fn collect_aliases(&self) -> Option<super::ReachSet> {
        let mut objects = BTreeSet::new();
        let mut prefixes = BTreeSet::new();
        let Layers {
            base,
            merges,
            alias_reach: _,
        } = self;
        Self::collect_base_aliases(base, &mut objects, &mut prefixes)?;
        let mut pending: Vec<&Value> = merges.iter().map(|layer| &layer.source.value).collect();
        if let Base::Copy {
            source,
            depth: CopyDepth::Shallow,
        } = base
        {
            pending.push(&source.value);
        }
        while let Some(value) = pending.pop() {
            match value.node.as_ref() {
                ValueNode::Select {
                    decision: _,
                    yes,
                    no,
                } => pending.extend([yes, no]),
                ValueNode::Leaf(Leaf { datum, origin }) => match datum {
                    Datum::Map {
                        view: _,
                        target: Some(id),
                    } => {
                        objects.insert(id.clone());
                    }
                    Datum::Unknown(UnknownValue { types, aliases }) => {
                        if matches!(types, TypeCoverage::Scalar(_)) {
                            continue;
                        }
                        if let Some(path) = &origin.identity {
                            let prefix = super::heap::literal_prefix(path);
                            prefix.segments().next()?;
                            prefixes.insert(prefix);
                        } else {
                            match aliases {
                                super::Reach::Top => return None,
                                super::Reach::Bounded(reach) => {
                                    objects.extend(reach.objects.iter().cloned());
                                    prefixes.extend(reach.inputs.iter().cloned());
                                }
                            }
                        }
                    }
                    Datum::Sequence(sequence) => {
                        let items = sequence.items()?;
                        pending.extend(items);
                    }
                    Datum::Map {
                        view: _,
                        target: None,
                    }
                    | Datum::Text(_)
                    | Datum::Scalar {
                        go_type: _,
                        content: _,
                    }
                    | Datum::Strings(_)
                    | Datum::Slot {
                        backing: _,
                        index: _,
                    } => {}
                },
            }
        }
        Some(super::ReachSet {
            objects,
            inputs: super::heap::minimal_prefixes(prefixes)?,
        })
    }
}

pub(super) fn equal_remainders(
    yes: &Remainder,
    no: &Remainder,
    budget: &mut super::work::WorkBudget,
) -> Option<bool> {
    if !budget.charge(1) {
        return None;
    }
    Some(match yes {
        Remainder::Closed => matches!(no, Remainder::Closed),
        Remainder::Input => matches!(no, Remainder::Input),
        Remainder::Open => matches!(no, Remainder::Open),
        Remainder::Decoded { decoder, source } => {
            let Remainder::Decoded {
                decoder: other_decoder,
                source: other_source,
            } = no
            else {
                return Some(false);
            };
            decoder == other_decoder
                && (Rc::ptr_eq(source, other_source)
                    || super::heap_equality::frozen(source, other_source, budget)?)
        }
        Remainder::Unknown { inputs: yes } => {
            let Remainder::Unknown { inputs: no } = no else {
                return Some(false);
            };
            if !budget.charge(yes.len() + no.len()) {
                return None;
            }
            yes == no
        }
        Remainder::Layered(yes) => {
            let Remainder::Layered(no) = no else {
                return Some(false);
            };
            if Rc::ptr_eq(yes, no) {
                return Some(true);
            }
            let Layers {
                base,
                merges,
                alias_reach: _,
            } = yes.as_ref();
            let Layers {
                base: other_base,
                merges: other_merges,
                alias_reach: _,
            } = no.as_ref();
            if merges.len() != other_merges.len() || !equal_bases(base, other_base, budget)? {
                return Some(false);
            }
            for (yes, no) in merges.iter().zip(other_merges) {
                if !equal_merges(yes, no, budget)? {
                    return Some(false);
                }
            }
            true
        }
    })
}

fn equal_bases(yes: &Base, no: &Base, budget: &mut super::work::WorkBudget) -> Option<bool> {
    if !budget.charge(1) {
        return None;
    }
    Some(match yes {
        Base::Closed => matches!(no, Base::Closed),
        Base::Input => matches!(no, Base::Input),
        Base::Copy { source: yes, depth } => {
            let Base::Copy {
                source: no,
                depth: other_depth,
            } = no
            else {
                return Some(false);
            };
            depth == other_depth && super::heap_equality::frozen(yes, no, budget)?
        }
        Base::DecodedInput(path) => matches!(no, Base::DecodedInput(other) if path == other),
        Base::DecodedText { decoder, source } => {
            let Base::DecodedText {
                decoder: other_decoder,
                source: other_source,
            } = no
            else {
                return Some(false);
            };
            decoder == other_decoder
                && (Rc::ptr_eq(source, other_source)
                    || super::heap_equality::frozen(source, other_source, budget)?)
        }
        Base::Select {
            decision,
            yes,
            no: other,
            unknown_inputs: _,
        } => {
            let Base::Select {
                decision: other_decision,
                yes: other_yes,
                no,
                unknown_inputs: _,
            } = no
            else {
                return Some(false);
            };
            Rc::ptr_eq(decision, other_decision)
                && Rc::ptr_eq(yes, other_yes)
                && Rc::ptr_eq(other, no)
        }
        Base::Unknown(yes_inputs, yes_aliases) => {
            let Base::Unknown(no_inputs, no_aliases) = no else {
                return Some(false);
            };
            if !budget.charge(
                yes_inputs.len()
                    + no_inputs.len()
                    + super::heap_equality::reach_work(yes_aliases)
                    + super::heap_equality::reach_work(no_aliases),
            ) {
                return None;
            }
            yes_inputs == no_inputs && yes_aliases == no_aliases
        }
    })
}

fn equal_merges(
    yes: &MergeLayer,
    no: &MergeLayer,
    budget: &mut super::work::WorkBudget,
) -> Option<bool> {
    let MergeLayer {
        source,
        overwrite,
        explicit,
        guard,
    } = yes;
    let MergeLayer {
        source: other_source,
        overwrite: other_overwrite,
        explicit: other_explicit,
        guard: other_guard,
    } = no;
    if !budget.charge(explicit.len() + other_explicit.len() + guard.len() + other_guard.len() + 1) {
        return None;
    }
    Some(
        overwrite == other_overwrite
            && explicit == other_explicit
            && guard == other_guard
            && super::heap_equality::frozen(source, other_source, budget)?,
    )
}

fn record_nested_unknown(
    slot: &mut Option<(super::ReachSet, bool)>,
    reach: &super::ReachSet,
    replace_anon: bool,
) {
    let (acc, flag) = slot.get_or_insert_with(|| (super::ReachSet::default(), false));
    extend_reach_set(acc, reach);
    *flag |= replace_anon;
}

fn extend_reach_set(target: &mut super::ReachSet, added: &super::ReachSet) {
    target.objects.extend(added.objects.iter().cloned());
    target.inputs.extend(added.inputs.iter().cloned());
}

fn minimize_reach_set(mut reach: super::ReachSet) -> Option<super::ReachSet> {
    if reach.inputs.len() > 16 {
        reach.inputs = super::heap::minimal_prefixes(reach.inputs)?;
    }
    Some(reach)
}

fn rebind_unknown_aliases_field(copy: &ObjectId, field: Field) -> Field {
    match field {
        Field::Absent | Field::Unknown => field,
        Field::Present(value) => Field::Present(rebind_unknown_aliases_value(copy, value)),
        Field::Select { decision, yes, no } => Field::select(
            decision,
            rebind_unknown_aliases_field(copy, yes.as_ref().clone()),
            rebind_unknown_aliases_field(copy, no.as_ref().clone()),
        ),
    }
}

fn rebind_unknown_aliases_value(copy: &ObjectId, value: Value) -> Value {
    match value.node.as_ref() {
        ValueNode::Select { decision, yes, no } => Value::select(
            Rc::clone(decision),
            rebind_unknown_aliases_value(copy, yes.clone()),
            rebind_unknown_aliases_value(copy, no.clone()),
        ),
        ValueNode::Leaf(Leaf {
            datum: Datum::Unknown(UnknownValue { types, aliases }),
            origin,
        }) if origin.identity.is_none()
            && !aliases.is_empty()
            && !matches!(types, TypeCoverage::Scalar(_) | TypeCoverage::InputNonMap) =>
        {
            Value {
                node: Rc::new(ValueNode::Leaf(Leaf {
                    datum: Datum::Unknown(UnknownValue {
                        types: types.clone(),
                        aliases: super::Reach::objects(BTreeSet::from([copy.clone()])),
                    }),
                    origin: origin.clone(),
                })),
            }
        }
        ValueNode::Leaf(Leaf {
            datum: _,
            origin: _,
        }) => value,
    }
}

fn field_contains_unknown(field: &Field) -> bool {
    match field {
        Field::Unknown => true,
        Field::Absent | Field::Present(_) => false,
        Field::Select {
            decision: _,
            yes,
            no,
        } => field_contains_unknown(yes) || field_contains_unknown(no),
    }
}

fn frozen_has_decoded_descendants(frozen: &FrozenValue, depth: usize) -> bool {
    if depth > MAX_MERGE_DEPTH {
        return true;
    }
    let mut pending = vec![&frozen.value];
    let mut steps = 0_usize;
    while let Some(value) = pending.pop() {
        steps += 1;
        if steps > 64 {
            return true;
        }
        match value.node.as_ref() {
            ValueNode::Select {
                decision: _,
                yes,
                no,
            } => pending.extend([yes, no]),
            ValueNode::Leaf(Leaf { datum, origin }) => match datum {
                Datum::Map {
                    view: _,
                    target: Some(src_id),
                } => {
                    let Some(storage) = frozen.heap.object(src_id) else {
                        return true;
                    };
                    match &storage.data {
                        ObjectData::Widened {
                            inputs: _,
                            reachable: _,
                        }
                        | ObjectData::Opaque { reachable: _ } => return true,
                        ObjectData::Strings(_) => {}
                        ObjectData::Map { fields, remainder } => {
                            if remainder_has_decoded_descendants(remainder, depth + 1) {
                                return true;
                            }
                            for field in fields.values() {
                                if field_has_decoded_descendants(&frozen.heap, field, depth + 1) {
                                    return true;
                                }
                            }
                        }
                    }
                }
                Datum::Unknown(UnknownValue { types, aliases }) => {
                    if matches!(types, TypeCoverage::Scalar(_) | TypeCoverage::InputNonMap) {
                        continue;
                    }
                    if origin.identity.is_none() && !aliases.is_empty() {
                        return true;
                    }
                }
                Datum::Sequence(sequence) => {
                    let Some(items) = sequence.items() else {
                        return true;
                    };
                    pending.extend(items);
                }
                Datum::Map {
                    view: _,
                    target: None,
                }
                | Datum::Text(_)
                | Datum::Scalar {
                    go_type: _,
                    content: _,
                }
                | Datum::Strings(_)
                | Datum::Slot {
                    backing: _,
                    index: _,
                } => {}
            },
        }
    }
    false
}

fn field_has_decoded_descendants(
    heap: &Rc<super::HeapVersion>,
    field: &Field,
    depth: usize,
) -> bool {
    if depth > MAX_MERGE_DEPTH {
        return true;
    }
    match field {
        Field::Absent => false,
        Field::Unknown => true,
        Field::Present(value) => {
            frozen_has_decoded_descendants(&FrozenValue::at(Rc::clone(heap), value.clone()), depth)
        }
        Field::Select {
            decision: _,
            yes,
            no,
        } => {
            field_has_decoded_descendants(heap, yes, depth + 1)
                || field_has_decoded_descendants(heap, no, depth + 1)
        }
    }
}

fn remainder_has_decoded_descendants(remainder: &Remainder, depth: usize) -> bool {
    if depth > MAX_MERGE_DEPTH {
        return true;
    }
    match remainder {
        Remainder::Closed | Remainder::Input => false,
        Remainder::Decoded {
            decoder: _,
            source: _,
        }
        | Remainder::Open
        | Remainder::Unknown { inputs: _ } => true,
        Remainder::Layered(layers) => layers_has_decoded_descendants(layers, depth + 1),
    }
}

fn layers_has_decoded_descendants(layers: &Layers, depth: usize) -> bool {
    if depth > MAX_MERGE_DEPTH {
        return true;
    }
    let base_has = match &layers.base {
        Base::Closed | Base::Input | Base::DecodedInput(_) => false,
        Base::DecodedText {
            decoder: _,
            source: _,
        }
        | Base::Unknown(_, _) => true,
        Base::Copy { source, depth: _ } => frozen_has_decoded_descendants(source, depth + 1),
        Base::Select {
            decision: _,
            yes,
            no,
            unknown_inputs: _,
        } => {
            layers_has_decoded_descendants(yes, depth + 1)
                || layers_has_decoded_descendants(no, depth + 1)
        }
    };
    base_has
        || layers
            .merges
            .iter()
            .any(|layer| frozen_has_decoded_descendants(&layer.source, depth + 1))
}

fn remainder_accepts_nested_layer(remainder: &Remainder) -> bool {
    match remainder {
        Remainder::Decoded {
            decoder: _,
            source: _,
        } => true,
        Remainder::Layered(layers) => {
            layers.has_decoded_or_deep_copy_base() && layers_accepts_nested_layer(layers)
        }
        Remainder::Closed
        | Remainder::Input
        | Remainder::Open
        | Remainder::Unknown { inputs: _ } => false,
    }
}

fn layers_accepts_nested_layer(layers: &Layers) -> bool {
    match &layers.base {
        Base::DecodedText {
            decoder: _,
            source: _,
        }
        | Base::Closed
        | Base::Unknown(_, _) => true,
        Base::Select {
            decision: _,
            yes,
            no,
            unknown_inputs: _,
        } => layers_accepts_nested_layer(yes) && layers_accepts_nested_layer(no),
        Base::Input
        | Base::DecodedInput(_)
        | Base::Copy {
            source: _,
            depth: _,
        } => false,
    }
}

fn is_opaque_decision(decision: &super::FrozenTest) -> bool {
    decision.runtime.is_none()
        && decision.coverage != super::Coverage::Exact
        && decision.when_true == Predicate::False
        && decision.when_false == Predicate::False
}

fn is_opaque_unresolved(value: &Value, budget: &mut usize) -> bool {
    let Some(next) = budget.checked_sub(1) else {
        return false;
    };
    *budget = next;
    match value.node.as_ref() {
        ValueNode::Leaf(Leaf {
            datum:
                Datum::Unknown(UnknownValue {
                    types: TypeCoverage::Unresolved,
                    aliases: _,
                }),
            origin,
        }) => origin.identity.is_none(),
        ValueNode::Select { decision, yes, no } => {
            is_opaque_decision(decision)
                && is_opaque_unresolved(yes, budget)
                && is_opaque_unresolved(no, budget)
        }
        ValueNode::Leaf(_) => false,
    }
}

fn opaque_optional_select_value<'a>(
    decision: &super::FrozenTest,
    yes: &'a Field,
    no: &'a Field,
) -> Option<&'a Value> {
    if !is_opaque_decision(decision) {
        return None;
    }
    let ((Field::Absent, Field::Present(value)) | (Field::Present(value), Field::Absent)) =
        (yes, no)
    else {
        return None;
    };
    is_opaque_unresolved(value, &mut 16).then_some(value)
}

fn opaque_optional_unresolved(field: &Field) -> Option<&Value> {
    let Field::Select { decision, yes, no } = field else {
        return None;
    };
    opaque_optional_select_value(decision, yes, no)
}

fn collect_field_values(
    field: &Field,
    out: &mut Vec<Value>,
    seen_fields: &mut ahash::AHashSet<*const Field>,
    seen_values: &mut ahash::AHashSet<*const ValueNode>,
    budget: &mut usize,
) -> bool {
    if !seen_fields.insert(std::ptr::from_ref(field)) {
        return true;
    }
    let Some(next) = budget.checked_sub(1) else {
        return false;
    };
    *budget = next;
    match field {
        Field::Absent => true,
        Field::Unknown => false,
        Field::Present(value) => {
            if seen_values.insert(Rc::as_ptr(&value.node)) {
                out.push(value.clone());
            }
            true
        }
        Field::Select {
            decision: _,
            yes,
            no,
        } => {
            collect_field_values(yes, out, seen_fields, seen_values, budget)
                && collect_field_values(no, out, seen_fields, seen_values, budget)
        }
    }
}

fn replace_unknown_fields(
    field: &Field,
    replacement: Option<&Value>,
    replace_anon: bool,
    extra_influences: &BTreeSet<ValuesPath>,
) -> Field {
    let mut fields = ahash::AHashMap::new();
    let mut values = ahash::AHashMap::new();
    replace_unknown_fields_memo(
        field,
        replacement,
        replace_anon,
        extra_influences,
        &mut fields,
        &mut values,
    )
}

fn replace_unknown_fields_memo(
    field: &Field,
    replacement: Option<&Value>,
    replace_anon: bool,
    extra_influences: &BTreeSet<ValuesPath>,
    fields: &mut ahash::AHashMap<usize, Field>,
    values: &mut ahash::AHashMap<usize, Value>,
) -> Field {
    match field {
        Field::Unknown => replacement.map_or(Field::Unknown, |value| Field::Present(value.clone())),
        Field::Absent => Field::Absent,
        Field::Present(value) if replace_anon || !extra_influences.is_empty() => {
            Field::Present(replace_anon_unknown_values_memo(
                value,
                replace_anon.then_some(replacement).flatten(),
                extra_influences,
                values,
            ))
        }
        Field::Present(value) => Field::Present(value.clone()),
        Field::Select { decision, yes, no } => {
            let yes_addr = Rc::as_ptr(yes).addr();
            let yes = if let Some(cached) = fields.get(&yes_addr) {
                cached.clone()
            } else {
                let mapped = replace_unknown_fields_memo(
                    yes,
                    replacement,
                    replace_anon,
                    extra_influences,
                    fields,
                    values,
                );
                fields.insert(yes_addr, mapped.clone());
                mapped
            };
            let no_addr = Rc::as_ptr(no).addr();
            let no = if let Some(cached) = fields.get(&no_addr) {
                cached.clone()
            } else {
                let mapped = replace_unknown_fields_memo(
                    no,
                    replacement,
                    replace_anon,
                    extra_influences,
                    fields,
                    values,
                );
                fields.insert(no_addr, mapped.clone());
                mapped
            };
            Field::select(Rc::clone(decision), yes, no)
        }
    }
}

fn replace_anon_unknown_values_memo(
    value: &Value,
    replacement: Option<&Value>,
    extra_influences: &BTreeSet<ValuesPath>,
    memo: &mut ahash::AHashMap<usize, Value>,
) -> Value {
    let addr = Rc::as_ptr(&value.node).addr();
    if let Some(cached) = memo.get(&addr) {
        return cached.clone();
    }
    let mapped = match value.node.as_ref() {
        ValueNode::Select { decision, yes, no } => Value::select(
            Rc::clone(decision),
            replace_anon_unknown_values_memo(yes, replacement, extra_influences, memo),
            replace_anon_unknown_values_memo(no, replacement, extra_influences, memo),
        ),
        ValueNode::Leaf(Leaf {
            datum:
                Datum::Unknown(UnknownValue {
                    types: TypeCoverage::Unresolved | TypeCoverage::Map(_),
                    aliases: _,
                }),
            origin,
        }) if origin.identity.is_none() => match replacement {
            Some(replacement) => replacement.clone(),
            None => value
                .clone()
                .with_influences(extra_influences.clone(), lost!(flat Merge)),
        },
        ValueNode::Leaf(_) => value.clone(),
    };
    memo.insert(addr, mapped.clone());
    mapped
}

/// Whether `value` is provably a non-empty non-map in Go/mergo (so non-overwrite `merge` keeps it
/// even when the source entry is unknown).
fn known_nonempty_nonmap(value: &Value) -> bool {
    match value.node.as_ref() {
        ValueNode::Leaf(Leaf { datum, origin: _ }) => match datum {
            Datum::Scalar {
                go_type: super::ScalarType::Bool,
                content:
                    Some(super::scalar_value::ScalarContent::Literal(
                        helm_schema_core::GuardValue::Bool(true),
                    )),
            } => true,
            Datum::Scalar {
                go_type:
                    super::ScalarType::Int
                    | super::ScalarType::Int64
                    | super::ScalarType::Uint8
                    | super::ScalarType::Uint64,
                content:
                    Some(super::scalar_value::ScalarContent::Literal(
                        helm_schema_core::GuardValue::Int(number),
                    )),
            } => *number != 0,
            Datum::Scalar {
                go_type: super::ScalarType::String,
                content:
                    Some(super::scalar_value::ScalarContent::Literal(
                        helm_schema_core::GuardValue::String(text),
                    )),
            } => !text.is_empty(),
            Datum::Text(text) => text.exact_text().is_some_and(|text| !text.is_empty()),
            Datum::Sequence(sequence) => sequence.length > 0,
            Datum::Strings(slice) => slice.length > 0,
            Datum::Scalar { .. } | Datum::Map { .. } | Datum::Slot { .. } | Datum::Unknown(_) => {
                false
            }
        },
        ValueNode::Select { .. } => false,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct FieldMemoKey {
    tag: u8,
    addr: usize,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct MergeMemoKey {
    destination: FieldMemoKey,
    source: FieldMemoKey,
}

fn field_memo_key(field: &Field) -> FieldMemoKey {
    let (tag, addr) = match field {
        Field::Absent => (0, 0),
        Field::Unknown => (1, 0),
        Field::Present(value) => (2, Rc::as_ptr(&value.node).addr()),
        Field::Select {
            decision: _,
            yes: _,
            no: _,
        } => (3, std::ptr::from_ref(field).addr()),
    };
    FieldMemoKey { tag, addr }
}

/// Whether `data` can lazily allocate `copy_children` entries in the arena.
pub(super) fn has_lazy_copy_children(data: &ObjectData) -> bool {
    matches!(
        data,
        ObjectData::Map {
            fields: _,
            remainder: Remainder::Layered(layers),
        } if layers.has_decoded_or_deep_copy_base()
    )
}

/// Compares `copy_children` of `parent` across `left` and `right`.
///
/// Returns `false` if `aggregate_summary` may have collapsed a lazy child or if a child allocated
/// in only one heap was modified; otherwise queues children allocated in both heaps onto
/// `pending`.
pub(super) fn compare_copy_children(
    parent: &ObjectId,
    has_lazy_children: bool,
    heaps: (&super::HeapVersion, &super::HeapVersion),
    walk: (&mut BTreeSet<ObjectId>, &mut Vec<ObjectId>),
    mut charge: impl FnMut() -> bool,
) -> bool {
    let (left, right) = heaps;
    let (seen, pending) = walk;
    let Some(arena) = left.arena.upgrade() else {
        return false;
    };
    if has_lazy_children && arena.aggregate_summary.get().is_some() {
        return false;
    }
    let mut both = Vec::new();
    let mut only_left = Vec::new();
    let mut only_right = Vec::new();
    {
        let children = arena.copy_children.borrow();
        for (_, child) in copy_child_entries(&children, parent) {
            if !charge() {
                return false;
            }
            match (
                left.has_allocated_object(child),
                right.has_allocated_object(child),
            ) {
                (true, true) => both.push(child.clone()),
                (true, false) => only_left.push(child.clone()),
                (false, true) => only_right.push(child.clone()),
                (false, false) => {}
            }
        }
    }
    for child in only_left {
        if !left.copy_child_unchanged(&child, &mut charge) {
            return false;
        }
    }
    for child in only_right {
        if !right.copy_child_unchanged(&child, &mut charge) {
            return false;
        }
    }
    for child in both {
        if seen.insert(child.clone()) {
            pending.push(child);
        }
    }
    true
}

/// Queues every copy child of `parent` allocated in `heap` onto `pending`.
pub(super) fn push_allocated_copy_children(
    parent: &ObjectId,
    parent_data: &ObjectData,
    heap: &super::HeapVersion,
    walk: (&mut BTreeSet<ObjectId>, &mut Vec<ObjectId>),
    mut charge: impl FnMut() -> bool,
) -> bool {
    let (seen, pending) = walk;
    let Some(arena) = heap.arena.upgrade() else {
        return false;
    };
    if has_lazy_copy_children(parent_data) && arena.aggregate_summary.get().is_some() {
        return false;
    }
    let children = arena.copy_children.borrow();
    for (_, child) in copy_child_entries(&children, parent) {
        if !charge() {
            return false;
        }
        if heap.has_allocated_object(child) && seen.insert(child.clone()) {
            pending.push(child.clone());
        }
    }
    true
}

fn reach_revisions_match(
    initial: &super::Reach,
    left: &super::HeapVersion,
    right: &super::HeapVersion,
) -> bool {
    if std::ptr::eq(left, right) {
        return true;
    }
    if left.unknown_writes != right.unknown_writes
        || left.unbounded_writes != right.unbounded_writes
    {
        return false;
    }
    let super::Reach::Bounded(initial) = initial else {
        return false;
    };
    if !initial.inputs.is_empty() {
        return false;
    }
    let mut seen: BTreeSet<ObjectId> = initial.objects.iter().cloned().collect();
    let mut pending: Vec<ObjectId> = initial.objects.iter().cloned().collect();
    let mut budget = 16_usize;
    while let Some(id) = pending.pop() {
        let Some(next) = budget.checked_sub(1) else {
            return false;
        };
        budget = next;
        let (Some(left_obj), Some(right_obj)) =
            (left.borrowed_object(&id), right.borrowed_object(&id))
        else {
            return false;
        };
        if left_obj.revision != right_obj.revision {
            return false;
        }
        if !compare_copy_children(
            &id,
            has_lazy_copy_children(&left_obj.data),
            (left, right),
            (&mut seen, &mut pending),
            || {
                let Some(next_budget) = budget.checked_sub(1) else {
                    return false;
                };
                budget = next_budget;
                true
            },
        ) {
            return false;
        }
        let super::Reach::Bounded(child_reach) = super::heap::data_reach(&left_obj.data) else {
            return false;
        };
        if !child_reach.inputs.is_empty() {
            return false;
        }
        for next_id in &child_reach.objects {
            if seen.insert(next_id.clone()) {
                pending.push(next_id.clone());
            }
        }
    }
    true
}

/// Whether `existing` already covers a nested-sequence `MergeLayer` (pushed by
/// `widen_anonymous_nested_value`) under at least as general a branch guard and with identical
/// frozen reach revisions.
fn nested_sequence_layer_covered(existing: &MergeLayer, incoming: &MergeLayer) -> bool {
    fn single_item(layer: &MergeLayer) -> Option<&Value> {
        let ValueNode::Leaf(Leaf {
            datum: Datum::Sequence(sequence),
            origin: _,
        }) = layer.source.value.node.as_ref()
        else {
            return None;
        };
        match sequence.items()? {
            [item] => Some(item),
            _ => None,
        }
    }
    if existing.overwrite != incoming.overwrite
        || !existing.explicit.is_empty()
        || !incoming.explicit.is_empty()
    {
        return false;
    }
    let guard_subsumes = existing.guard.iter().all(|(decision, taken)| {
        incoming
            .guard
            .iter()
            .any(|(other, other_taken)| Rc::ptr_eq(decision, other) && taken == other_taken)
    });
    if !guard_subsumes {
        return false;
    }
    let (Some(left), Some(right)) = (single_item(existing), single_item(incoming)) else {
        return false;
    };
    let same_value = Rc::ptr_eq(&left.node, &right.node)
        || matches!(
            (left.node.as_ref(), right.node.as_ref()),
            (
                ValueNode::Leaf(Leaf {
                    datum: Datum::Unknown(UnknownValue {
                        types: left_types,
                        aliases: left_aliases,
                    }),
                    origin: left_origin,
                }),
                ValueNode::Leaf(Leaf {
                    datum: Datum::Unknown(UnknownValue {
                        types: right_types,
                        aliases: right_aliases,
                    }),
                    origin: right_origin,
                }),
            ) if left_types == right_types
                && left_aliases == right_aliases
                && left_origin.identity == right_origin.identity
                && left_origin.influences == right_origin.influences
                && matches!(
                    (
                        left_origin.derivation.as_deref(),
                        right_origin.derivation.as_deref()
                    ),
                    (
                        Some(super::relationship::Derivation {
                            operation: super::relationship::ValueOperation::DecodedMember(left_dec),
                            source: left_source,
                        }),
                        Some(super::relationship::Derivation {
                            operation: super::relationship::ValueOperation::DecodedMember(right_dec),
                            source: right_source,
                        }),
                    ) if left_dec == right_dec
                        && Rc::ptr_eq(&left_source.value.node, &right_source.value.node)
                        && Rc::ptr_eq(&left_source.heap, &right_source.heap)
                )
        );
    if !same_value {
        return false;
    }
    let reach = super::heap::values_reach(std::iter::once(left));
    reach_revisions_match(&reach, &existing.source.heap, &incoming.source.heap)
}

#[cfg(test)]
#[path = "../tests/runtime_layers.rs"]
mod tests;
