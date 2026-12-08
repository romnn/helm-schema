//! Maps built over open key sets, read key by key (ADR 0072 §1).
//!
//! Sprig's `merge` and `mergeOverwrite` run dario.cat/mergo v1.0.1 (`merge.go:58-166`): they
//! mutate the destination in place, recurse into a nested map both sides hold, and assign a
//! source member by reference where the destination lacks a non-empty one. `deepCopy` separates
//! every nested map, while `omit` shares the retained nested maps. When a key set is open, the object keeps its
//! sources as layers and resolves each key when it is read. A nested map receives its share of the layers
//! when it is first used as an object, so an alias taken before the merge sees the merge.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use ahash::AHashMap;
use helm_schema_core::{Guard, Predicate, ValuesPath};

use super::{
    Coverage, Datum, Field, FrozenTest, FrozenValue, Leaf, MapType, Multiplicity, ObjectData,
    ObjectId, ObjectVersion, Remainder, State, TypeCoverage, UnknownValue, Value, ValueNode,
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
    remaining: usize,
}

impl Default for NestedMergeWork {
    fn default() -> Self {
        Self {
            widened_unknown: false,
            widened_anon: ahash::AHashSet::new(),
            noop_fields: ahash::AHashSet::new(),
            noop_values: ahash::AHashSet::new(),
            remaining: MAX_NESTED_MERGE_WORK,
        }
    }
}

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
            | Base::DecodedInput(_) => false,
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
        Remainder::Closed | Remainder::Input | Remainder::Open => false,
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

struct MemberRead<'key> {
    key: Option<&'key str>,
    work: super::work::WorkBudget,
    answers: AHashMap<(MemberVisit, InputSlot), Field>,
    slot: InputSlot,
    active: Option<super::guard::RuntimeGuard>,
}

impl<'key> MemberRead<'key> {
    fn new(key: Option<&'key str>) -> Self {
        Self {
            key,
            work: super::work::WorkBudget::new(64),
            answers: AHashMap::new(),
            slot: InputSlot::SymbolicValue,
            active: None,
        }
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

    fn visit(&mut self, visit: MemberVisit, resolve: impl FnOnce(&mut Self) -> Field) -> Field {
        let visit = (visit, self.slot);
        if let Some(field) = self.answers.get(&visit) {
            return field.clone();
        }
        if !self.work.charge(1) {
            return Field::Unknown;
        }
        self.answers.insert(visit, Field::Unknown);
        let field = resolve(self);
        self.answers.insert(visit, field.clone());
        field
    }
}

impl State {
    /// The field `key` of `object` when its remainder is layered and the key is unwritten.
    pub(super) fn layered_field(&mut self, object: &ObjectId, key: &str) -> Option<Field> {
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
        let field = self.resolve_layers(object, path.as_ref(), layers, key);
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
            Base::Input => path.map_or(Field::Unknown, |path| self.input_slot(heap, path, query)),
            Base::Copy {
                source,
                depth: copy_depth,
            } => self.copied_slot(object, source, *copy_depth, query, depth + 1),
            Base::DecodedInput(path) => query.key.map_or(Field::Unknown, |key| {
                self.decoded_input_field(object, path, key)
            }),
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
                None => Field::select(
                    Rc::clone(decision),
                    self.resolve_layers_at(object, heap, path, yes, query, depth + 1),
                    self.resolve_layers_at(object, heap, path, no, query, depth + 1),
                ),
            },
        }
    }

    fn resolve_layers(
        &mut self,
        object: &ObjectId,
        path: Option<&ValuesPath>,
        layers: &Layers,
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
        layers: &Layers,
        query: &mut MemberRead<'_>,
        depth: usize,
    ) -> Field {
        if depth > MAX_MERGE_DEPTH {
            return Field::Unknown;
        }
        let visit = MemberVisit::Layers {
            object: object.ordinal,
            read_version: heap.id.ordinal,
            choice: std::ptr::from_ref(layers),
        };
        query.visit(visit, |query| {
            let key = query.key;
            let Layers {
                base,
                merges,
                alias_reach: _,
            } = layers;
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
                let member = self.member_of(&source.heap, &source.value, query, depth + 1);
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
    fn member_at(&mut self, frozen: &FrozenValue, key: &str) -> Field {
        self.member_of(
            &frozen.heap,
            &frozen.value,
            &mut MemberRead::new(Some(key)),
            0,
        )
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
                    member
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
        let mut child = path.clone();
        let Some(key) = query.key else {
            if path
                .segments()
                .any(helm_schema_core::Segment::is_each_member)
                || !heap.input_children_pristine(path, || query.work.charge(1))
            {
                return Field::Unknown;
            }
            child.push_each_member();
            return Field::Present(Value::input(child));
        };
        child.push(key);
        match query.slot {
            InputSlot::SymbolicValue => Field::Present(Value::input(child)),
            InputSlot::PreservePresence => {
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
                |query| {
                    Field::select(
                        Rc::clone(decision),
                        self.member_of(heap, yes, query, depth + 1),
                        self.member_of(heap, no, query, depth + 1),
                    )
                },
            ),
            ValueNode::Leaf(Leaf { datum, origin }) => match datum {
                Datum::Map {
                    view: _,
                    target: Some(id),
                } => self.object_member_at(heap, id, query, depth),
                Datum::Unknown(UnknownValue { types, aliases: _ }) => {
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
        destination: Field,
        source: Field,
        overwrite: bool,
        payload: bool,
    ) -> Field {
        let mut budget = MAX_MERGE_WORK;
        let field = self.merge_within(destination, source, overwrite, payload, &mut budget);
        if budget == 0 {
            let _bound =
                tracing::debug_span!(target: "helm_schema_ir::counters", "merge_field_bound")
                    .entered();
        }
        field
    }

    fn merge_within(
        &self,
        destination: Field,
        source: Field,
        overwrite: bool,
        payload: bool,
        budget: &mut usize,
    ) -> Field {
        let Some(remaining) = budget.checked_sub(1) else {
            return Field::Unknown;
        };
        *budget = remaining;
        match (destination, source) {
            (destination, Field::Absent) => destination,
            (destination, Field::Select { decision, yes, no }) => Field::select(
                decision,
                self.merge_within(
                    destination.clone(),
                    yes.as_ref().clone(),
                    overwrite,
                    payload,
                    budget,
                ),
                self.merge_within(destination, no.as_ref().clone(), overwrite, payload, budget),
            ),
            (Field::Select { decision, yes, no }, source) => Field::select(
                decision,
                self.merge_within(
                    yes.as_ref().clone(),
                    source.clone(),
                    overwrite,
                    payload,
                    budget,
                ),
                self.merge_within(no.as_ref().clone(), source, overwrite, payload, budget),
            ),
            (Field::Present(value), Field::Unknown)
                if !overwrite && known_nonempty_nonmap(&value) =>
            {
                Field::Present(value)
            }
            (Field::Unknown, Field::Unknown | Field::Present(_))
            | (Field::Absent | Field::Present(_), Field::Unknown) => Field::Unknown,
            (destination, Field::Present(source)) => {
                if let ValueNode::Select { decision, yes, no } = source.node.as_ref() {
                    return Field::select(
                        Rc::clone(decision),
                        self.merge_within(
                            destination.clone(),
                            Field::Present(yes.clone()),
                            overwrite,
                            payload,
                            budget,
                        ),
                        self.merge_within(
                            destination,
                            Field::Present(no.clone()),
                            overwrite,
                            payload,
                            budget,
                        ),
                    );
                }
                if let Field::Present(value) = &destination
                    && let ValueNode::Select { decision, yes, no } = value.node.as_ref()
                {
                    return Field::select(
                        Rc::clone(decision),
                        self.merge_within(
                            Field::Present(yes.clone()),
                            Field::Present(source.clone()),
                            overwrite,
                            payload,
                            budget,
                        ),
                        self.merge_within(
                            Field::Present(no.clone()),
                            Field::Present(source),
                            overwrite,
                            payload,
                            budget,
                        ),
                    );
                }
                self.merge_leaf(destination, &source, overwrite, payload)
            }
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
                Field::select(self.absent_test(source), kept, assigned)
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
                self.absent_test(source)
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
        let recursive = if payload {
            Field::Unknown
        } else {
            Field::Present(dst_map)
        };
        let merged = Field::select(
            dst_is_map,
            Field::select(src_is_map, recursive, map_src_nonmap),
            nonmap_replacement,
        );
        let skipped = if overwrite {
            self.absent_test(source)
        } else {
            self.nil_test(source)
        };
        Field::select(skipped, kept, merged)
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
            return self.merge_field(field, member.clone(), overwrite, payload);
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
            return self.merge_field(field, member.clone(), overwrite, payload);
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
                (
                    _,
                    TypeCoverage::Unresolved
                    | TypeCoverage::Map(_)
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

    /// Whether a source member is absent: its key is not in the source map.
    fn absent_test(&self, value: &Value) -> Rc<FrozenTest> {
        let ValueNode::Leaf(Leaf { datum, origin }) = value.node.as_ref() else {
            return self.unknown_test();
        };
        match datum {
            Datum::Scalar {
                go_type: super::ScalarType::Invalid,
                content: _,
            } => self.constant_test(true),
            Datum::Unknown(UnknownValue {
                types: _,
                aliases: _,
            }) => origin.identity.as_ref().map_or_else(
                || self.unknown_test(),
                |path| {
                    let absent = Predicate::from(Guard::Absent { path: path.clone() });
                    self.heap
                        .arena
                        .decision(absent.clone(), absent.negated(), Coverage::Exact)
                },
            ),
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

    fn constant_test(&self, value: bool) -> Rc<FrozenTest> {
        let (when_true, when_false) = if value {
            (Predicate::True, Predicate::False)
        } else {
            (Predicate::False, Predicate::True)
        };
        self.heap
            .arena
            .decision(when_true, when_false, Coverage::Exact)
    }

    fn unknown_test(&self) -> Rc<FrozenTest> {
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
                    if depth >= MAX_MERGE_DEPTH || guard.len() >= 6 {
                        return false;
                    }
                    let mut branch = |arm: &Value, taken: bool| -> bool {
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
                            depth + 1,
                            &arm_guard,
                        )
                    };
                    if yes_nonmap {
                        return branch(no, false);
                    }
                    if no_nonmap {
                        return branch(yes, true);
                    }
                    return branch(yes, true) && branch(no, false);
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
        let mut writes = Vec::new();
        // Mergo walks source keys in Go's random map order; when two of them recurse into one
        // shared nested map, the result depends on that order, so it is not represented.
        let mut nested = BTreeSet::new();
        for key in &explicit {
            let destination =
                self.merge_destination_field(target, path.as_ref(), fields, remainder, key);
            let member = self.member_at(&frozen, key);
            if matches!(member, Field::Absent) {
                continue;
            }
            let Some(merged) = self.merge_explicit_key(
                target,
                path.as_ref(),
                key,
                &destination,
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
        true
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
            guard,
            (nested, &mut key_nested),
            &mut nested_unknown,
            &mut nested_work,
        )
        .ok()?;
        nested.extend(key_nested);
        let merged = self.merge_field(destination.clone(), member.clone(), overwrite, false);
        Some(if let Some((aliases, replace_anon)) = nested_unknown {
            let unknown_value = self.unknown_nested_value(&aliases, member, path, key);
            replace_unknown_fields(&merged, &unknown_value, replace_anon)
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
        guard: &Outcomes,
        nested: (&BTreeSet<ObjectId>, &mut BTreeSet<ObjectId>),
        unknown: &mut Option<(super::ReachSet, bool)>,
        work: &mut NestedMergeWork,
    ) -> Result<bool, ()> {
        let (earlier_nested, key_nested) = nested;
        let Field::Present(source) = source else {
            return Ok(false);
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
            Field::Unknown => {
                if work.widened_unknown {
                    return Ok(false);
                }
                let Some(reach) = self.key_aliases_of_map(&self.heap.version, parent, key, 0)
                else {
                    return Err(());
                };
                if !super::operations::widen_key_aliases(&reach, source, self, lost!(flat Merge)) {
                    return Err(());
                }
                record_nested_unknown(unknown, &reach, false);
                work.widened_unknown = true;
                Ok(false)
            }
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
                        guard,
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
                        &arm_guard,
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
                guard,
                (earlier_nested, key_nested),
                unknown,
                work,
            ),
        }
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
        guard: &Outcomes,
        nested: (&BTreeSet<ObjectId>, &mut BTreeSet<ObjectId>),
        unknown: &mut Option<(super::ReachSet, bool)>,
        work: &mut NestedMergeWork,
    ) -> Result<bool, ()> {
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
                    guard,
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
                    &arm_guard,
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
                destination,
                node_addr,
                value_key,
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
        destination: &Value,
        node_addr: usize,
        value_key: (usize, GuardKey),
        source: &Value,
        unknown: &mut Option<(super::ReachSet, bool)>,
        work: &mut NestedMergeWork,
    ) -> Result<bool, ()> {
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
        Value::with_influences(
            Value::leaf(Datum::Unknown(UnknownValue {
                types: TypeCoverage::Unresolved,
                aliases,
            })),
            influences,
            lost!(flat Merge),
        )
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
            Base::Closed
            | Base::DecodedInput(_)
            | Base::Copy {
                source: _,
                depth: CopyDepth::Deep,
            } => {}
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
            Remainder::Unknown { inputs } => Layers::new(
                Base::Unknown(Rc::clone(inputs), super::Reach::Top),
                vec![layer.clone()],
            ),
        };
        let mut storage = storage.as_ref().clone();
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
            Remainder::Closed | Remainder::Input | Remainder::Open => None,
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
                                | Base::DecodedInput(_) => None,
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
                    Remainder::Closed | Remainder::Input | Remainder::Open => None,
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

    fn allocate_copy(&mut self, slot: Option<&ObjectId>, base: Base) -> ObjectId {
        let storage = ObjectVersion {
            revision: self.heap.arena.snapshot(),
            multiplicity: Multiplicity::Singleton,
            data: ObjectData::Map {
                fields: Rc::default(),
                remainder: Remainder::Layered(Rc::new(Layers::new(base, Vec::new()))),
            },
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
            return value.clone();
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

impl State {
    /// The remainder of a `deepCopy` of a map whose own remainder reads more than its fields.
    pub(super) fn copy_remainder(&self, source: &FrozenValue, remainder: &Remainder) -> Remainder {
        match remainder {
            Remainder::Closed | Remainder::Open => remainder.clone(),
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

fn copy_child_entries<'a>(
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
            if !charge()
                || !matches!(
                    self.borrowed_object(object),
                    Some(ObjectVersion {
                        data: ObjectData::Map { fields, remainder: Remainder::Layered(layers) },
                        multiplicity: Multiplicity::Singleton,
                        revision: _,
                    }) if fields.is_empty()
                        && layers.decoded_input().is_some()
                        && layers.merges.is_empty()
                )
            {
                return false;
            }
            for (_, child) in copy_child_entries(&children, object) {
                if !charge() {
                    return false;
                }
                if self.has_allocated_object(child) {
                    pending.push(child);
                }
            }
        }
        true
    }
    /// Whether every allocated nested copy child under `root` is still an untouched deep copy.
    pub(super) fn deep_copy_children_unchanged(
        &self,
        root: &ObjectId,
        mut charge: impl FnMut() -> bool,
    ) -> bool {
        let Some(arena) = self.arena.upgrade() else {
            return false;
        };
        if arena.aggregate_summary.get().is_some() {
            return false;
        }
        let children = arena.copy_children.borrow();
        let mut pending = Vec::new();
        for (_, child) in copy_child_entries(&children, root) {
            if !charge() {
                return false;
            }
            if self.has_allocated_object(child) {
                pending.push(child);
            }
        }
        while let Some(object) = pending.pop() {
            if !charge()
                || !matches!(
                    self.borrowed_object(object),
                    Some(ObjectVersion {
                        data: ObjectData::Map { fields, remainder: Remainder::Layered(layers) },
                        multiplicity: Multiplicity::Singleton,
                        revision: _,
                    }) if fields.is_empty()
                        && layers.deep_source().is_some()
                        && layers.merges.is_empty()
                )
            {
                return false;
            }
            for (_, child) in copy_child_entries(&children, object) {
                if !charge() {
                    return false;
                }
                if self.has_allocated_object(child) {
                    pending.push(child);
                }
            }
        }
        true
    }
}

impl Layers {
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
            | Base::Unknown(_, _)
            | Base::Select {
                decision: _,
                yes: _,
                no: _,
                unknown_inputs: _,
            } => None,
        }
    }

    /// Whether any branch of `self`'s base reads directly from the object's input subtree.
    fn reaches_input_base(&self) -> bool {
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
            | Base::DecodedInput(_) => false,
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

    /// These layers collapsed to an unknown base that keeps every input they read: the base's
    /// own region (`path` for an input base) and each merge source's.
    fn widened(&self, path: Option<&ValuesPath>, aliases: super::Reach) -> Self {
        let mut inputs = BTreeSet::new();
        match &self.base {
            Base::Closed => {}
            Base::Unknown(known, _) => inputs.extend(known.iter().cloned()),
            Base::Select {
                decision: _,
                yes,
                no,
                unknown_inputs: _,
            } => {
                for arm in [yes, no] {
                    if let Base::Unknown(known, _) = arm.widened(path, super::Reach::empty()).base {
                        inputs.extend(known.iter().cloned());
                    }
                }
            }
            Base::Input => inputs.extend(path.cloned()),
            Base::Copy { source, depth: _ } => inputs.extend(source.inputs()),
            Base::DecodedInput(path) => {
                inputs.insert(path.clone());
            }
        }
        for layer in &self.merges {
            inputs.extend(layer.source.inputs());
        }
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
                Some(path) => fact.covered_input(path, false, heap, excluded, own_fields),
                None => fact.unknown(),
            },
            Base::DecodedInput(path) => fact.covered_input(path, true, heap, excluded, own_fields),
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
            | Base::DecodedInput(_) => None,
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
            | Base::DecodedInput(_) => Self::project_widened_ancestors_inner(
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

fn layers_depend_on_key(layers: &Layers) -> bool {
    !layers.merges.is_empty()
        || match &layers.base {
            Base::Input | Base::Unknown(_, _) => false,
            Base::Closed
            | Base::Copy {
                source: _,
                depth: _,
            }
            | Base::DecodedInput(_) => true,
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
                    | Base::DecodedInput(_) => None,
                },
                Remainder::Layered(_) | Remainder::Closed | Remainder::Input | Remainder::Open => {
                    None
                }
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
        Remainder::Open | Remainder::Unknown { inputs: _ } => None,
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

/// `merged` where every guard outcome holds, `unmerged` elsewhere.
fn guarded(guard: &[(Rc<FrozenTest>, bool)], merged: Field, unmerged: &Field) -> Field {
    guard.iter().rev().fold(merged, |inner, (decision, taken)| {
        if *taken {
            Field::select(Rc::clone(decision), inner, unmerged.clone())
        } else {
            Field::select(Rc::clone(decision), unmerged.clone(), inner)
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
            | Base::DecodedInput(_) => return None,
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
            }) => self.layered_field(&id.clone(), key),
            ValueNode::Leaf(Leaf { datum: _, origin }) => {
                let path = origin.identity.clone()?;
                let id = self.layered_input(&path)?;
                self.layered_field(&id, key)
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
        let Layers {
            base,
            merges,
            alias_reach: _,
        } = layers.as_ref();
        let base = match base {
            Base::Closed => Predicate::False,
            Base::Unknown(_, _)
            | Base::Select {
                decision: _,
                yes: _,
                no: _,
                unknown_inputs: _,
            } => return None,
            Base::Input => Predicate::from(Guard::Truthy {
                path: self.heap.version.input_paths.get(object)?.clone(),
            }),
            Base::Copy { source, depth: _ } => map_truth(source, true)?,
            Base::DecodedInput(path) => Predicate::from(Guard::Truthy { path: path.clone() }),
        };
        let mut must_nonempty = vec![base.clone()];
        let mut may_nonempty = vec![base];
        for MergeLayer {
            source,
            overwrite,
            explicit,
            guard,
        } in merges
        {
            let mut must_applies = Vec::new();
            let mut may_applies = Vec::new();
            let mut exact_guard = explicit.is_empty();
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
            if let Some(source_truth) = map_truth(source, *overwrite) {
                may_applies.push(source_truth.clone());
                if exact_guard {
                    must_applies.push(source_truth);
                    must_nonempty.push(Predicate::all(must_applies));
                }
            }
            may_nonempty.push(Predicate::all(may_applies));
        }
        let memo = &self.heap.arena.predicate_memo;
        let when_true = memo.normalize(Predicate::Or(must_nonempty));
        let may = memo.normalize(Predicate::Or(may_nonempty));
        let when_false = memo.normalize(may.negated());
        if when_true.contains_approximation()
            || when_false.contains_approximation()
            || memo.normalize(Predicate::Or(vec![when_true.clone(), when_false.clone()]))
                != Predicate::True
        {
            return None;
        }
        Some(
            self.heap
                .arena
                .decision(when_true, when_false, Coverage::Exact),
        )
    }
}

/// The truthiness of a merge source or copied map, when it is a plain input or a nil map.
fn map_truth(source: &FrozenValue, include_nil: bool) -> Option<Predicate> {
    let input_map = |id| {
        let storage = source.heap.borrowed_object(id)?;
        let ObjectData::Map { fields, remainder } = &storage.data else {
            return None;
        };
        if !fields.is_empty() {
            return None;
        }
        match remainder {
            Remainder::Closed => Some(None),
            Remainder::Input => Some(Some(source.heap.input_paths.get(id)?.clone())),
            _ => None,
        }
    };
    let path = match source.value.node.as_ref() {
        ValueNode::Leaf(Leaf {
            datum: Datum::Map {
                target: None,
                view: _,
            },
            origin: _,
        }) => return Some(Predicate::False),
        ValueNode::Leaf(Leaf {
            datum:
                Datum::Map {
                    target: Some(id),
                    view: _,
                },
            origin: _,
        }) => input_map(id)?,
        ValueNode::Leaf(Leaf {
            datum:
                Datum::Unknown(UnknownValue {
                    types: TypeCoverage::Unresolved | TypeCoverage::Map(_),
                    aliases: _,
                }),
            origin,
        }) => {
            let path = origin.identity.as_ref()?;
            let arena = source.heap.arena.upgrade()?;
            let inputs = arena.input_objects.borrow();
            match inputs.get(path) {
                Some(backing) if source.heap.has_allocated_object(&backing.object) => {
                    input_map(&backing.object)?
                }
                _ => Some(path.clone()),
            }
        }
        _ => return None,
    };
    let Some(path) = path else {
        return Some(Predicate::False);
    };
    let nonempty = Predicate::from(Guard::Truthy { path: path.clone() });
    if include_nil {
        return Some(nonempty);
    }
    let all_nil = Predicate::from(Guard::MatchesValue {
        path,
        pattern: helm_schema_core::ValuePattern::Object {
            keys: Box::new(helm_schema_core::ValuePattern::Any),
            values: Box::new(helm_schema_core::ValuePattern::Null),
        }
        .into(),
    });
    Some(Predicate::all(vec![nonempty, all_nil.negated()]))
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

    fn collect_aliases(&self) -> Option<super::ReachSet> {
        let mut objects = BTreeSet::new();
        let mut prefixes = BTreeSet::new();
        let Layers {
            base,
            merges,
            alias_reach: _,
        } = self;
        match base {
            Base::Closed
            | Base::Input
            | Base::Copy {
                source: _,
                depth: _,
            }
            | Base::DecodedInput(_) => {}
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

fn replace_unknown_fields(field: &Field, replacement: &Value, replace_anon: bool) -> Field {
    let mut fields = ahash::AHashMap::new();
    let mut values = ahash::AHashMap::new();
    replace_unknown_fields_memo(field, replacement, replace_anon, &mut fields, &mut values)
}

fn replace_unknown_fields_memo(
    field: &Field,
    replacement: &Value,
    replace_anon: bool,
    fields: &mut ahash::AHashMap<usize, Field>,
    values: &mut ahash::AHashMap<usize, Value>,
) -> Field {
    match field {
        Field::Unknown => Field::Present(replacement.clone()),
        Field::Absent => Field::Absent,
        Field::Present(value) if replace_anon => {
            Field::Present(replace_anon_unknown_values_memo(value, replacement, values))
        }
        Field::Present(value) => Field::Present(value.clone()),
        Field::Select { decision, yes, no } => {
            let yes_addr = Rc::as_ptr(yes).addr();
            let yes = if let Some(cached) = fields.get(&yes_addr) {
                cached.clone()
            } else {
                let mapped =
                    replace_unknown_fields_memo(yes, replacement, replace_anon, fields, values);
                fields.insert(yes_addr, mapped.clone());
                mapped
            };
            let no_addr = Rc::as_ptr(no).addr();
            let no = if let Some(cached) = fields.get(&no_addr) {
                cached.clone()
            } else {
                let mapped =
                    replace_unknown_fields_memo(no, replacement, replace_anon, fields, values);
                fields.insert(no_addr, mapped.clone());
                mapped
            };
            Field::select(Rc::clone(decision), yes, no)
        }
    }
}

fn replace_anon_unknown_values_memo(
    value: &Value,
    replacement: &Value,
    memo: &mut ahash::AHashMap<usize, Value>,
) -> Value {
    let addr = Rc::as_ptr(&value.node).addr();
    if let Some(cached) = memo.get(&addr) {
        return cached.clone();
    }
    let mapped = match value.node.as_ref() {
        ValueNode::Select { decision, yes, no } => Value::select(
            Rc::clone(decision),
            replace_anon_unknown_values_memo(yes, replacement, memo),
            replace_anon_unknown_values_memo(no, replacement, memo),
        ),
        ValueNode::Leaf(Leaf {
            datum:
                Datum::Unknown(UnknownValue {
                    types: TypeCoverage::Unresolved | TypeCoverage::Map(_),
                    aliases: _,
                }),
            origin,
        }) if origin.identity.is_none() => replacement.clone(),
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
