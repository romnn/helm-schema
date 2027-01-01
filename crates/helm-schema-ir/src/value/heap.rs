use std::cell::RefCell;
use std::collections::{BTreeSet, VecDeque};
use std::hash::{Hash, Hasher};

use ahash::{AHashMap, AHashSet};
use helm_schema_core::ValuesPath;
use std::rc::Rc;

use super::{
    Arena, Datum, Field, FrozenTest, FrozenValue, Heap, HeapUpdate, HeapVersion, Leaf, MapType,
    Multiplicity, ObjectData, ObjectId, ObjectVersion, Remainder, SnapshotId, Value, ValueNode,
};
use crate::losses::lost;

impl Arena {
    pub(super) fn object(&self) -> ObjectId {
        let ordinal = self.next_object.get();
        self.next_object.set(ordinal + 1);
        ObjectId { ordinal }
    }

    pub(super) fn snapshot(&self) -> SnapshotId {
        let ordinal = self.next_snapshot.get();
        self.next_snapshot.set(ordinal + 1);
        SnapshotId { ordinal }
    }
}

impl Multiplicity {
    pub(super) fn join(self, other: Self) -> Self {
        match (self, other) {
            (Self::Singleton, Self::Singleton) => Self::Singleton,
            (Self::Summary, Self::Singleton | Self::Summary) | (Self::Singleton, Self::Summary) => {
                Self::Summary
            }
        }
    }
}

impl Heap {
    /// A heap whose session normalizes predicates through `predicate_memo`.
    pub(super) fn with_predicate_memo(predicate_memo: Rc<helm_schema_core::PredicateMemo>) -> Self {
        let arena = Rc::new(Arena {
            predicate_memo,
            ..Arena::default()
        });
        let id = arena.snapshot();
        let input_paths = Rc::clone(&arena.input_paths.borrow());
        Self {
            version: Rc::new(HeapVersion {
                live_versions: super::heap_snapshot::track_version(&arena.live_versions),
                id,
                store: super::heap_store::Store::default(),
                arena: Rc::downgrade(&arena),
                input_paths,
                unknown_writes: 0,
                unbounded_writes: 0,
            }),
            arena,
        }
    }

    #[tracing::instrument(skip_all)]
    pub(super) fn fork(&self) -> Self {
        Self {
            version: Rc::clone(&self.version),
            arena: Rc::clone(&self.arena),
        }
    }

    #[tracing::instrument(skip_all)]
    pub(super) fn allocate(&mut self, data: ObjectData, multiplicity: Multiplicity) -> ObjectId {
        self.allocate_at(None, data, multiplicity)
    }

    pub(super) fn allocate_at(
        &mut self,
        occurrence: Option<&ObjectId>,
        data: ObjectData,
        multiplicity: Multiplicity,
    ) -> ObjectId {
        let lost = match &data {
            ObjectData::Map {
                fields,
                remainder: _,
            } if fields.len() > 128 => Some(lost!(HeapBound, ObjectFields)),
            ObjectData::Strings(slots) if slots.len() > 128 => Some(lost!(HeapBound, StringSlots)),
            ObjectData::Map {
                fields: _,
                remainder: _,
            }
            | ObjectData::Strings(_)
            | ObjectData::Opaque { reachable: _ }
            | ObjectData::Widened {
                inputs: _,
                reachable: _,
            } => None,
        };
        let data = if let Some(lost) = lost {
            let reason = lost.reason;
            tracing::debug!(?reason, "widen object");
            tracing::debug_span!(target: "helm_schema_ir::counters::heap_store", "object_widened", reason = ?reason).in_scope(|| {});
            let inputs = self.data_inputs(&data);
            crate::losses::record(lost, &inputs);
            ObjectData::Widened {
                inputs: Rc::new(inputs),
                reachable: data_reach(&data),
            }
        } else {
            data
        };
        let classes = self
            .version
            .object_count()
            .saturating_sub(self.arena.instance_object_base.get());
        let existing = occurrence.is_some_and(|id| self.version.has_allocated_object(id));
        if !existing && classes >= 4096 {
            tracing::debug!(reason = ?super::BoundReason::ObjectClasses, "widen allocation");
            let ordinal = if let Some(ordinal) = self.arena.aggregate_summary.get() {
                ordinal
            } else {
                let ordinal = self.arena.next_object.get();
                self.arena.next_object.set(ordinal + 1);
                self.arena.aggregate_summary.set(Some(ordinal));
                ordinal
            };
            let id = ObjectId { ordinal };
            let mut inputs = self.data_inputs(&data);
            let mut reachable = data_reach(&data);
            if let Some(ObjectVersion {
                data:
                    ObjectData::Widened {
                        inputs: old,
                        reachable: old_reachable,
                    },
                ..
            }) = self.version.object(&id).as_deref()
            {
                inputs.extend(old.iter().cloned());
                reachable = reachable.union(old_reachable);
            }
            crate::losses::record(lost!(HeapBound, ObjectClasses), &inputs);
            self.install(
                id.clone(),
                ObjectVersion {
                    revision: self.arena.snapshot(),
                    multiplicity: Multiplicity::Summary,
                    data: ObjectData::Widened {
                        inputs: Rc::new(inputs),
                        reachable,
                    },
                    strings: None,
                },
            );
            return id;
        }
        let id = occurrence.cloned().unwrap_or_else(|| self.arena.object());
        self.install(
            id.clone(),
            ObjectVersion {
                revision: self.arena.snapshot(),
                multiplicity,
                data,
                strings: None,
            },
        );
        id
    }

    pub(super) fn map(&mut self, remainder: Remainder) -> Value {
        let target = self.allocate(
            ObjectData::Map {
                fields: Rc::default(),
                remainder,
            },
            Multiplicity::Singleton,
        );
        Value::leaf(Datum::Map {
            view: MapType::Interface,
            target: Some(target),
        })
    }

    fn advance(&mut self, node: &HeapUpdate) {
        let id = self.arena.snapshot();
        let store = super::heap_store::Store::advance(&self.version, node, id, &self.arena);
        let unknown_writes = match node {
            HeapUpdate::UnknownWrite { .. } | HeapUpdate::Widen { .. } => {
                self.version.unknown_writes.saturating_add(1)
            }
            HeapUpdate::Join {
                decision: _,
                yes,
                no,
            } => yes.unknown_writes.max(no.unknown_writes),
            HeapUpdate::Install { .. }
            | HeapUpdate::Write { .. }
            | HeapUpdate::WriteSlot { .. } => self.version.unknown_writes,
        };
        let unbounded_writes = match node {
            HeapUpdate::UnknownWrite { inputs: _ } => id.ordinal,
            HeapUpdate::Join {
                decision: _,
                yes,
                no,
            } => {
                if yes.unbounded_writes == no.unbounded_writes {
                    yes.unbounded_writes
                } else {
                    id.ordinal
                }
            }
            HeapUpdate::Widen {
                objects: _,
                reachable: _,
                inputs: _,
            }
            | HeapUpdate::Install {
                object: _,
                storage: _,
            }
            | HeapUpdate::Write {
                object: _,
                key: _,
                field: _,
            }
            | HeapUpdate::WriteSlot {
                object: _,
                index: _,
                value: _,
            } => self.version.unbounded_writes,
        };
        self.version = Rc::new(HeapVersion {
            live_versions: super::heap_snapshot::track_version(&self.arena.live_versions),
            id,
            store,
            arena: Rc::downgrade(&self.arena),
            input_paths: Rc::clone(&self.arena.input_paths.borrow()),
            unknown_writes,
            unbounded_writes,
        });
    }

    pub(super) fn note_unknown_write(&mut self) {
        let id = self.arena.snapshot();
        self.version = Rc::new(HeapVersion {
            live_versions: super::heap_snapshot::track_version(&self.arena.live_versions),
            id,
            store: self.version.store.clone(),
            arena: Rc::downgrade(&self.arena),
            input_paths: Rc::clone(&self.arena.input_paths.borrow()),
            unknown_writes: self.version.unknown_writes.saturating_add(1),
            unbounded_writes: self.version.unbounded_writes,
        });
    }

    pub(super) fn note_unbounded_write(&mut self) {
        let id = self.arena.snapshot();
        self.version = Rc::new(HeapVersion {
            live_versions: super::heap_snapshot::track_version(&self.arena.live_versions),
            id,
            store: self.version.store.clone(),
            arena: Rc::downgrade(&self.arena),
            input_paths: Rc::clone(&self.arena.input_paths.borrow()),
            unknown_writes: self.version.unknown_writes.saturating_add(1),
            unbounded_writes: id.ordinal,
        });
    }

    pub(super) fn empty_snapshot(&self) -> Rc<HeapVersion> {
        Rc::clone(self.arena.empty_snapshot.get_or_init(|| {
            let id = self.arena.snapshot();
            Rc::new(HeapVersion {
                live_versions: super::heap_snapshot::track_version(&self.arena.live_versions),
                id,
                store: super::heap_store::Store::default(),
                arena: Rc::downgrade(&self.arena),
                input_paths: Rc::clone(&self.arena.input_paths.borrow()),
                unknown_writes: 0,
                unbounded_writes: 0,
            })
        }))
    }

    pub(super) fn register_input(&mut self, object: ObjectId, path: ValuesPath) {
        let mut paths = self.arena.input_paths.borrow_mut();
        if paths.get(&object) != Some(&path) {
            Rc::make_mut(&mut paths).insert(object, path);
        }
        drop(paths);
        self.refresh_input_paths();
    }

    fn refresh_input_paths(&mut self) {
        self.version = self.input_snapshot();
    }

    fn input_snapshot(&self) -> Rc<HeapVersion> {
        let paths = Rc::clone(&self.arena.input_paths.borrow());
        if Rc::ptr_eq(&paths, &self.version.input_paths) {
            return Rc::clone(&self.version);
        }
        let id = self.arena.snapshot();
        Rc::new(HeapVersion {
            live_versions: super::heap_snapshot::track_version(&self.arena.live_versions),
            id,
            store: self.version.store.clone(),
            arena: Rc::downgrade(&self.arena),
            input_paths: paths,
            unknown_writes: self.version.unknown_writes,
            unbounded_writes: self.version.unbounded_writes,
        })
    }

    pub(super) fn install(&mut self, id: ObjectId, object: ObjectVersion) {
        let has_widened_remainder = match &object.data {
            ObjectData::Widened {
                inputs: _,
                reachable: _,
            }
            | ObjectData::Map {
                fields: _,
                remainder: Remainder::Unknown { inputs: _ },
            } => true,
            ObjectData::Map {
                fields: _,
                remainder: Remainder::Layered(layers),
            } => layers.unknown_inputs().is_some(),
            ObjectData::Map {
                fields: _,
                remainder:
                    Remainder::Closed
                    | Remainder::Input
                    | Remainder::Open
                    | Remainder::Decoded {
                        decoder: _,
                        source: _,
                    },
            }
            | ObjectData::Strings(_)
            | ObjectData::Opaque { reachable: _ } => false,
        };
        if has_widened_remainder && self.version.input_paths.get(&id).is_some() {
            self.arena.widened_input.set(true);
        }
        self.advance(&HeapUpdate::Install {
            object: id,
            storage: Rc::new(object),
        });
    }

    /// Keeps with the object what holds of every string it now keeps.
    pub(super) fn state_strings(
        &mut self,
        id: &ObjectId,
        strings: super::string_contents::StringContents,
    ) {
        if let Some(object) = self.version.object(id) {
            let mut storage = object.as_ref().clone();
            storage.revision = self.arena.snapshot();
            storage.strings = Some(Rc::new(strings));
            self.install(id.clone(), storage);
        }
    }

    pub(super) fn write(&mut self, id: &ObjectId, key: &str, value: Field) -> bool {
        let Some(object) = self.version.object(id) else {
            return false;
        };
        if !matches!(
            object.data,
            ObjectData::Map {
                fields: _,
                remainder: _
            } | ObjectData::Widened {
                inputs: _,
                reachable: _,
            }
        ) {
            return false;
        }
        let field = match object.multiplicity {
            Multiplicity::Singleton => value,
            Multiplicity::Summary => {
                let decision = self.arena.decision(
                    helm_schema_core::Predicate::False,
                    helm_schema_core::Predicate::False,
                    super::Coverage::Partial,
                );
                let mut budget = super::work::WorkBudget::new(super::work::OBJECT_WORK);
                let previous = self.version.field(id, key);
                let selected = field_join_fits(&value, &previous, &mut budget)
                    .then(|| {
                        super::heap_select::field(&decision, value.clone(), previous, &mut budget)
                    })
                    .flatten();
                let Some(field) = selected else {
                    let added = ObjectData::Map {
                        fields: Rc::new(super::ObjectFields::from_iter([(key.to_owned(), value)])),
                        remainder: Remainder::Closed,
                    };
                    self.widen_written_object(id, &object, &added);
                    return true;
                };
                field
            }
        };
        self.advance(&HeapUpdate::Write {
            object: id.clone(),
            key: key.to_owned(),
            field,
        });
        true
    }

    pub(super) fn write_slot(&mut self, id: &ObjectId, index: usize, value: Value) -> bool {
        let Some(object) = self.version.object(id) else {
            return false;
        };
        let ObjectData::Strings(slots) = &object.data else {
            return false;
        };
        let Some(slot) = slots.get(index) else {
            return false;
        };
        let value = match object.multiplicity {
            Multiplicity::Singleton => value,
            Multiplicity::Summary => {
                let decision = self.arena.decision(
                    helm_schema_core::Predicate::False,
                    helm_schema_core::Predicate::False,
                    super::Coverage::Partial,
                );
                let mut budget = super::work::WorkBudget::new(super::work::OBJECT_WORK);
                let selected =
                    super::heap_select::value_join_fits_with_budget(&value, slot, &mut budget)
                        .then(|| super::heap_select::value(&decision, &value, slot, &mut budget))
                        .flatten();
                let Some(selected) = selected else {
                    self.widen_written_object(id, &object, &ObjectData::Strings(vec![value]));
                    return true;
                };
                selected
            }
        };
        self.advance(&HeapUpdate::WriteSlot {
            object: id.clone(),
            index,
            value,
        });
        true
    }

    pub(super) fn unknown_write(&mut self, inputs: Rc<BTreeSet<ValuesPath>>) {
        self.advance(&HeapUpdate::UnknownWrite { inputs });
    }

    pub(super) fn widen(
        &mut self,
        objects: BTreeSet<ObjectId>,
        reachable: super::Reach,
        inputs: Rc<BTreeSet<ValuesPath>>,
    ) {
        if !objects
            .iter()
            .any(|object| self.version.has_allocated_object(object))
        {
            return;
        }
        if objects
            .iter()
            .any(|object| self.version.input_paths.get(object).is_some())
        {
            self.arena.widened_input.set(true);
        }
        self.advance(&HeapUpdate::Widen {
            objects,
            reachable,
            inputs,
        });
    }

    fn widen_written_object(
        &mut self,
        id: &ObjectId,
        previous: &ObjectVersion,
        added: &ObjectData,
    ) {
        let mut inputs = self.data_inputs(&previous.data);
        inputs.extend(self.data_inputs(added));
        let reachable = data_reach(&previous.data).union(&data_reach(added));
        tracing::debug_span!(target: "helm_schema_ir::counters::heap_store", "object_widened", reason = "summary_write_bound", object = id.ordinal).in_scope(|| {});
        self.install(
            id.clone(),
            ObjectVersion {
                revision: self.arena.snapshot(),
                multiplicity: previous.multiplicity,
                data: ObjectData::Widened {
                    inputs: Rc::new(inputs),
                    reachable,
                },
                strings: None,
            },
        );
    }

    #[tracing::instrument(skip_all)]
    pub(super) fn freeze(&self, value: &Value) -> FrozenValue {
        let value = self.version.consume(value);
        let heap = if value.depends_on_heap() {
            self.input_snapshot()
        } else {
            self.empty_snapshot()
        };
        FrozenValue::at(heap, value)
    }
}

impl FrozenValue {
    /// Printing a string leaves its bytes unchanged. The snapshot can only
    /// be released if the string no longer refers to mutable storage.
    pub(super) fn immutable_string(&self) -> Option<&Value> {
        (self.go_type() == super::kinds::GoType::String && !self.value.depends_on_heap())
            .then_some(&self.value)
    }

    pub(super) fn at(heap: Rc<HeapVersion>, value: Value) -> Self {
        Self { heap, value }
    }

    pub(super) fn map_at(heap: &Rc<HeapVersion>, object: &ObjectId) -> Self {
        Self::at(
            Rc::clone(heap),
            Value::leaf(Datum::Map {
                view: MapType::Interface,
                target: Some(object.clone()),
            }),
        )
    }
}

impl Value {
    fn depends_on_heap(&self) -> bool {
        let mut pending = Vec::new();
        let mut next = Some(self);
        let mut seen = AHashSet::new();
        while let Some(value) = next.take().or_else(|| pending.pop()) {
            match value.node.as_ref() {
                ValueNode::Select {
                    decision: _,
                    yes,
                    no,
                } => {
                    if seen.insert(Rc::as_ptr(&value.node)) {
                        next = Some(yes);
                        pending.push(no);
                    }
                }
                ValueNode::Leaf(Leaf { datum, origin }) => {
                    if matches!(
                        origin.derivation.as_deref().map(|d| &d.operation),
                        Some(
                            super::relationship::ValueOperation::Summarized(_)
                                | super::relationship::ValueOperation::SequenceParts(_)
                                | super::relationship::ValueOperation::MergedParts { .. }
                                | super::relationship::ValueOperation::JoinedParts { .. }
                        )
                    ) {
                        return true;
                    }
                    match datum {
                        Datum::Text(_)
                        | Datum::Scalar {
                            go_type: _,
                            content: _,
                        }
                        | Datum::Map {
                            view: _,
                            target: None,
                        } => {}
                        Datum::Sequence(super::InterfaceSequence {
                            storage,
                            start: _,
                            length: _,
                            capacity: _,
                        }) => {
                            if let Some(storage) = storage
                                && seen.insert(Rc::as_ptr(&value.node))
                            {
                                pending.extend(storage.iter());
                            }
                        }
                        Datum::Unknown(super::UnknownValue { types: _, aliases }) => {
                            match aliases {
                                super::Reach::Bounded(reach) if reach.is_empty() => {}
                                super::Reach::Bounded(_) | super::Reach::Top => return true,
                            }
                        }
                        Datum::Map {
                            view: _,
                            target: Some(_),
                        }
                        | Datum::Strings(_)
                        | Datum::Slot {
                            backing: _,
                            index: _,
                        } => return true,
                    }
                }
            }
        }
        false
    }
}

impl HeapVersion {
    pub(super) fn field(&self, id: &ObjectId, key: &str) -> Field {
        match self.object(id).as_deref() {
            Some(ObjectVersion {
                revision: _,
                multiplicity: _,
                data: ObjectData::Map { fields, remainder },
                strings: _,
            }) => fields
                .get(key)
                .cloned()
                .unwrap_or_else(|| remainder.missing()),
            Some(ObjectVersion {
                revision: _,
                multiplicity: _,
                data:
                    ObjectData::Strings(_)
                    | ObjectData::Opaque { reachable: _ }
                    | ObjectData::Widened {
                        inputs: _,
                        reachable: _,
                    },
                strings: _,
            })
            | None => Field::Unknown,
        }
    }
}

impl Remainder {
    /// The input member that supplies a key outside the explicit fields.
    pub(super) fn own_member(&self, path: Option<&ValuesPath>, key: &str) -> Option<ValuesPath> {
        if *self != Self::Input || key.is_empty() {
            return None;
        }
        let mut member = path?.clone();
        member.push(key);
        Some(member)
    }

    pub(super) fn missing(&self) -> Field {
        match self {
            Self::Closed => Field::Absent,
            Self::Open
            | Self::Decoded {
                decoder: _,
                source: _,
            }
            | Self::Input
            | Self::Unknown { inputs: _ }
            | Self::Layered(_) => Field::Unknown,
        }
    }
}

impl Heap {
    #[tracing::instrument(skip_all)]
    pub(super) fn join(
        &mut self,
        decision: &Rc<FrozenTest>,
        yes: &Self,
        no: &Self,
    ) -> Result<(), JoinError> {
        if !Rc::ptr_eq(&self.arena, &yes.arena) || !Rc::ptr_eq(&self.arena, &no.arena) {
            return Err(JoinError::DifferentSessions);
        }
        if Rc::ptr_eq(&yes.version, &no.version) {
            self.version = Rc::clone(&yes.version);
        } else {
            self.advance(&HeapUpdate::Join {
                decision: Rc::clone(decision),
                yes: Rc::clone(&yes.version),
                no: Rc::clone(&no.version),
            });
        }
        self.refresh_input_paths();
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum JoinError {
    #[error("cannot join heaps from different sessions")]
    DifferentSessions,
    #[error("object storage changed across a fork")]
    StorageChanged,
}

#[derive(Clone)]
struct InputPair {
    yes: Rc<BTreeSet<ValuesPath>>,
    no: Rc<BTreeSet<ValuesPath>>,
}

impl PartialEq for InputPair {
    fn eq(&self, other: &Self) -> bool {
        let Self { yes, no } = self;
        let Self {
            yes: other_yes,
            no: other_no,
        } = other;
        Rc::ptr_eq(yes, other_yes) && Rc::ptr_eq(no, other_no)
    }
}

impl Eq for InputPair {}

impl Hash for InputPair {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let Self { yes, no } = self;
        Rc::as_ptr(yes).hash(state);
        Rc::as_ptr(no).hash(state);
    }
}

#[derive(Default)]
pub(super) struct InputUnions {
    entries: AHashMap<InputPair, std::rc::Weak<BTreeSet<ValuesPath>>>,
    order: VecDeque<InputPair>,
    payload: usize,
}

impl std::fmt::Debug for InputUnions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("InputUnions")
            .field("entries", &self.entries.len())
            .field("payload", &self.payload)
            .finish_non_exhaustive()
    }
}

impl InputUnions {
    fn union(
        &mut self,
        yes: &Rc<BTreeSet<ValuesPath>>,
        no: &Rc<BTreeSet<ValuesPath>>,
    ) -> Rc<BTreeSet<ValuesPath>> {
        let key = InputPair {
            yes: Rc::clone(yes),
            no: Rc::clone(no),
        };
        if let Some(entry) = self.entries.get_mut(&key) {
            if let Some(value) = entry.upgrade() {
                return value;
            }
            let value = union_inputs(yes, no);
            *entry = Rc::downgrade(&value);
            return value;
        }
        let weight = yes.len() + no.len();
        let value = union_inputs(yes, no);
        if weight <= 262_144 {
            while self.entries.len() >= 4096 || self.payload + weight > 262_144 {
                let Some(key) = self.order.pop_front() else {
                    break;
                };
                self.entries.remove(&key);
                self.payload -= key.yes.len() + key.no.len();
            }
            self.payload += weight;
            self.entries.insert(key.clone(), Rc::downgrade(&value));
            self.order.push_back(key);
        }
        value
    }
}

pub(super) fn join_data(
    join: &mut super::heap_select::MemberJoin<'_>,
    object: &ObjectId,
    input_path: Option<&ValuesPath>,
    yes: &ObjectData,
    no: &ObjectData,
    budget: &mut super::work::WorkBudget,
) -> Result<ObjectData, JoinError> {
    let decision = join.decision;
    match (yes, no) {
        (
            ObjectData::Map {
                fields: yes,
                remainder: yes_remainder,
            },
            ObjectData::Map {
                fields: no,
                remainder: no_remainder,
            },
        ) => Ok(join_map_data(
            join,
            object,
            input_path,
            yes,
            yes_remainder.clone(),
            no,
            no_remainder.clone(),
            budget,
        )),
        (ObjectData::Strings(yes), ObjectData::Strings(no)) if yes.len() == no.len() => {
            Ok(join_slots(decision, yes, no, budget))
        }
        (
            ObjectData::Widened {
                inputs: yes,
                reachable: yes_reachable,
            },
            ObjectData::Widened {
                inputs: no,
                reachable: no_reachable,
            },
        ) => Ok(ObjectData::Widened {
            inputs: join_input_sets(yes, no, Some(&join.arena.input_unions), budget),
            reachable: yes_reachable.union(no_reachable),
        }),
        (ObjectData::Widened { inputs, reachable }, ObjectData::Map { fields, remainder })
        | (ObjectData::Map { fields, remainder }, ObjectData::Widened { inputs, reachable }) => {
            if decision.certified_guards().is_none() {
                Ok(ObjectData::Widened {
                    inputs: Rc::clone(inputs),
                    reachable: reachable.union(&map_reach(fields, remainder)),
                })
            } else {
                let empty = Rc::default();
                let unknown = super::layers::unknown_members(inputs, reachable);
                let (yes_fields, yes_rem, no_fields, no_rem) = if matches!(
                    yes,
                    ObjectData::Widened {
                        inputs: _,
                        reachable: _
                    }
                ) {
                    (&empty, unknown, fields, remainder.clone())
                } else {
                    (fields, remainder.clone(), &empty, unknown)
                };
                Ok(join_map_data(
                    join, object, input_path, yes_fields, yes_rem, no_fields, no_rem, budget,
                ))
            }
        }
        // Other storage widened on one arm stays widened: its unknown contents may still
        // reference what either arm references.
        (
            ObjectData::Widened { inputs, reachable },
            other @ (ObjectData::Strings(_) | ObjectData::Opaque { reachable: _ }),
        )
        | (
            other @ (ObjectData::Strings(_) | ObjectData::Opaque { reachable: _ }),
            ObjectData::Widened { inputs, reachable },
        ) => Ok(ObjectData::Widened {
            inputs: Rc::clone(inputs),
            reachable: reachable.union(&data_reach(other)),
        }),
        (ObjectData::Opaque { reachable: yes }, ObjectData::Opaque { reachable: no }) => {
            Ok(join_opaque(yes, no, budget))
        }
        (
            ObjectData::Opaque { reachable: _ } | ObjectData::Strings(_),
            ObjectData::Map {
                fields: _,
                remainder: _,
            }
            | ObjectData::Strings(_),
        )
        | (
            ObjectData::Map {
                fields: _,
                remainder: _,
            },
            ObjectData::Opaque { reachable: _ } | ObjectData::Strings(_),
        )
        | (ObjectData::Strings(_), ObjectData::Opaque { reachable: _ }) => {
            Err(JoinError::StorageChanged)
        }
    }
}

fn join_opaque(
    yes: &super::Reach,
    no: &super::Reach,
    budget: &mut super::work::WorkBudget,
) -> ObjectData {
    if !budget.charge(super::heap_equality::reach_work(yes) + super::heap_equality::reach_work(no))
    {
        return ObjectData::Widened {
            inputs: Rc::default(),
            reachable: yes.union(no),
        };
    }
    let reachable = yes.union(no);
    ObjectData::Opaque { reachable }
}

fn join_slots(
    decision: &Rc<FrozenTest>,
    yes: &[Value],
    no: &[Value],
    budget: &mut super::work::WorkBudget,
) -> ObjectData {
    if yes
        .iter()
        .zip(no)
        .any(|(yes, no)| !super::heap_select::value_join_fits_with_budget(yes, no, budget))
    {
        return ObjectData::Widened {
            inputs: Rc::default(),
            reachable: slots_reach(yes).union(&slots_reach(no)),
        };
    }
    let Some(slots) = yes
        .iter()
        .zip(no)
        .map(|(yes, no)| super::heap_select::value(decision, yes, no, budget))
        .collect::<Option<Vec<_>>>()
    else {
        return ObjectData::Widened {
            inputs: Rc::default(),
            reachable: slots_reach(yes).union(&slots_reach(no)),
        };
    };
    ObjectData::Strings(slots)
}

pub(super) fn join_input_sets(
    yes: &Rc<BTreeSet<ValuesPath>>,
    no: &Rc<BTreeSet<ValuesPath>>,
    input_unions: Option<&RefCell<InputUnions>>,
    budget: &mut super::work::WorkBudget,
) -> Rc<BTreeSet<ValuesPath>> {
    if !budget.charge(yes.len() + no.len()) {
        return Rc::new(BTreeSet::from([ValuesPath::default()]));
    }
    if Rc::ptr_eq(yes, no) {
        return Rc::clone(yes);
    }
    if let Some(input_unions) = input_unions {
        input_unions.borrow_mut().union(yes, no)
    } else {
        union_inputs(yes, no)
    }
}

fn union_inputs(
    yes: &Rc<BTreeSet<ValuesPath>>,
    no: &Rc<BTreeSet<ValuesPath>>,
) -> Rc<BTreeSet<ValuesPath>> {
    if no.is_subset(yes) {
        Rc::clone(yes)
    } else if yes.is_subset(no) {
        Rc::clone(no)
    } else {
        Rc::new(yes.union(no).cloned().collect())
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "joining two map storages carries join context, object id, input path, both sides, and budget"
)]
fn join_map_data(
    join: &mut super::heap_select::MemberJoin<'_>,
    object: &ObjectId,
    input_path: Option<&ValuesPath>,
    yes: &Rc<super::ObjectFields>,
    yes_remainder: Remainder,
    no: &Rc<super::ObjectFields>,
    no_remainder: Remainder,
    budget: &mut super::work::WorkBudget,
) -> ObjectData {
    let mut fields = Rc::clone(yes);
    let mut yes = yes.iter().peekable();
    let mut no = no.iter().peekable();
    let members = std::iter::from_fn(|| match (yes.peek(), no.peek()) {
        (Some((yes_key, _)), Some((no_key, _))) => match yes_key.cmp(no_key) {
            std::cmp::Ordering::Less => yes.next().map(|(key, field)| (key, Some(field), None)),
            std::cmp::Ordering::Greater => no.next().map(|(key, field)| (key, None, Some(field))),
            std::cmp::Ordering::Equal => yes
                .next()
                .zip(no.next())
                .map(|((key, yes_field), (_, no_field))| (key, Some(yes_field), Some(no_field))),
        },
        (Some(_), None) => yes.next().map(|(key, field)| (key, Some(field), None)),
        (None, Some(_)) => no.next().map(|(key, field)| (key, None, Some(field))),
        (None, None) => None,
    });
    for (key, existing, alternate) in members {
        let yes_field = existing.cloned().unwrap_or_else(|| {
            join.inherited(true, object, &yes_remainder, input_path, key, budget)
        });
        let no_field = alternate.cloned().unwrap_or_else(|| {
            join.inherited(false, object, &no_remainder, input_path, key, budget)
        });
        let field = join.member(&yes_field, &no_field).unwrap_or_else(|| {
            widened_join_member(
                join,
                object,
                [&yes_field, &no_field],
                [&yes_remainder, &no_remainder],
                input_path,
                key,
            )
        });
        if existing.is_none_or(|field_before| !field_before.shares_storage(&field)) {
            Rc::make_mut(&mut fields).insert(key.clone(), field);
        }
    }
    let decision = join.decision;
    let remainder = match (yes_remainder, no_remainder) {
        (Remainder::Unknown { inputs: yes }, Remainder::Unknown { inputs: no }) => {
            let inputs = join_input_sets(&yes, &no, None, budget);
            if let Some(lost) =
                crate::losses::region_cause(&yes).or_else(|| crate::losses::region_cause(&no))
            {
                crate::losses::note_region(&inputs, lost);
            }
            Remainder::Unknown { inputs }
        }
        (
            Remainder::Decoded {
                decoder: yes_decoder,
                source: yes_source,
            },
            Remainder::Decoded {
                decoder: no_decoder,
                source: no_source,
            },
        ) if yes_decoder == no_decoder && Rc::ptr_eq(&yes_source, &no_source) => {
            Remainder::Decoded {
                decoder: yes_decoder,
                source: yes_source,
            }
        }
        (
            yes @ (Remainder::Layered(_)
            | Remainder::Unknown { inputs: _ }
            | Remainder::Decoded {
                decoder: _,
                source: _,
            }),
            no,
        )
        | (
            yes,
            no @ (Remainder::Layered(_)
            | Remainder::Unknown { inputs: _ }
            | Remainder::Decoded {
                decoder: _,
                source: _,
            }),
        ) => super::layers::join_remainders(join.arena, decision, &yes, &no, budget)
            .unwrap_or_else(|| super::layers::covering_remainder(&yes, &no, input_path)),
        (Remainder::Closed, Remainder::Closed) => Remainder::Closed,
        (Remainder::Input, Remainder::Input) => Remainder::Input,
        (Remainder::Open, Remainder::Open | Remainder::Closed | Remainder::Input)
        | (Remainder::Closed | Remainder::Input, Remainder::Open)
        | (Remainder::Input, Remainder::Closed)
        | (Remainder::Closed, Remainder::Input) => Remainder::Open,
    };
    ObjectData::Map { fields, remainder }
}

impl Heap {
    pub(super) fn data_inputs(&self, data: &ObjectData) -> BTreeSet<ValuesPath> {
        super::heap_snapshot::data_inputs(&self.version, data)
    }
}

pub(super) fn decoded_member_value(
    aliases: super::Reach,
    decoder: super::relationship::Decoder,
    source: &super::FrozenValue,
) -> Value {
    Value::with_influences(
        Value::leaf(Datum::Unknown(super::UnknownValue {
            types: super::TypeCoverage::Unresolved,
            aliases,
        })),
        source.inputs(),
        lost!(flat Decode),
    )
    .derived(
        source.clone(),
        super::relationship::ValueOperation::DecodedMember(decoder),
    )
}

pub(super) fn decoded_missing_field(
    owner: &ObjectId,
    decoder: super::relationship::Decoder,
    source: &Rc<super::FrozenValue>,
    arena: &Arena,
) -> Field {
    let aliases = super::Reach::objects(BTreeSet::from([owner.clone()]));
    decoded_missing_field_with_aliases(aliases, decoder, source, arena)
}

pub(super) fn decoded_missing_field_with_aliases(
    aliases: super::Reach,
    decoder: super::relationship::Decoder,
    source: &Rc<super::FrozenValue>,
    arena: &Arena,
) -> Field {
    let member = decoded_member_value(aliases, decoder, source);
    let decision = arena.decision(
        helm_schema_core::Predicate::False,
        helm_schema_core::Predicate::False,
        super::Coverage::Partial,
    );
    Field::select(decision, Field::Absent, Field::Present(member))
}

fn collect_field_leaves<'a>(
    field: &'a Field,
    seen_value_ptrs: &mut AHashSet<*const ValueNode>,
    values: &mut Vec<&'a Value>,
    may_be_absent: &mut bool,
) -> bool {
    let mut pending = vec![field];
    let mut seen = AHashSet::new();
    let mut unknown = false;
    while let Some(field) = pending.pop() {
        if !seen.insert(std::ptr::from_ref(field)) {
            continue;
        }
        match field {
            Field::Absent => *may_be_absent = true,
            Field::Unknown => unknown = true,
            Field::Present(value) => {
                let mut pending_values = vec![value];
                while let Some(node_value) = pending_values.pop() {
                    if !seen_value_ptrs.insert(Rc::as_ptr(&node_value.node)) {
                        continue;
                    }
                    match node_value.node.as_ref() {
                        ValueNode::Select {
                            decision: _,
                            yes,
                            no,
                        } => pending_values.extend([yes, no]),
                        ValueNode::Leaf(_) => values.push(node_value),
                    }
                }
            }
            Field::Select {
                decision: _,
                yes,
                no,
            } => pending.extend([yes.as_ref(), no.as_ref()]),
        }
    }
    unknown
}

/// A prior unlayered union contributes its leaves once.
///
/// Bounded aliases keep the same write-epoch check when flattened into a union at the same
/// `unknown_writes` epoch, because the enclosing union already inherits their `aliases` reach
/// and re-checks each part at the read heap.
fn joined_scalar_parts(value: &Value, epoch: Option<u64>) -> Option<&[Value]> {
    let ValueNode::Leaf(Leaf {
        datum: Datum::Unknown(super::UnknownValue { types: _, aliases }),
        origin,
    }) = value.node.as_ref()
    else {
        return None;
    };
    let previous = origin.derivation.as_ref()?;
    let super::relationship::ValueOperation::JoinedParts {
        join_id: _,
        unknown_writes,
        input_path: _,
        layers,
    } = &previous.operation
    else {
        return None;
    };
    if !layers.is_empty() {
        return None;
    }
    let same_epoch_bounded =
        matches!(aliases, super::Reach::Bounded(_)) && Some(*unknown_writes) == epoch;
    if !aliases.is_empty() && !same_epoch_bounded {
        return None;
    }
    previous
        .source
        .heap
        .collection(&previous.source.value)?
        .items()
}

fn dedup_joined_values(
    values: &[&Value],
    remainder_values: &[Value],
    any_unknown: bool,
    epoch: Option<u64>,
) -> (Vec<Value>, bool) {
    let mut unique_ptrs = AHashSet::new();
    let mut unique_decoded = AHashSet::new();
    let mut unique_inputs = AHashSet::new();
    let mut unique_scalars = AHashSet::new();
    let mut unique_values = Vec::new();
    let mut parts_bounded = !any_unknown;
    let mut pending: Vec<_> = values
        .iter()
        .copied()
        .chain(remainder_values)
        .rev()
        .collect();
    while let Some(value) = pending.pop() {
        if !unique_ptrs.insert(Rc::as_ptr(&value.node)) {
            continue;
        }
        if let Some(items) = joined_scalar_parts(value, epoch) {
            pending.extend(items.iter().rev());
            continue;
        }
        match value.node.as_ref() {
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Unknown(super::UnknownValue {
                        types,
                        aliases: super::Reach::Bounded(reach),
                    }),
                origin,
            }) if origin.identity.is_none()
                && reach.inputs.is_empty()
                && let Some(derivation) = &origin.derivation
                && let super::relationship::ValueOperation::DecodedMember(decoder) =
                    derivation.operation =>
            {
                if !unique_decoded.insert((
                    types.clone(),
                    decoder,
                    Rc::as_ptr(&derivation.source.heap),
                    Rc::as_ptr(&derivation.source.value.node),
                    reach.objects.clone(),
                )) {
                    continue;
                }
            }
            ValueNode::Leaf(Leaf {
                datum: Datum::Unknown(super::UnknownValue { types, aliases }),
                origin,
            }) if origin.derivation.is_none()
                && let Some(path) = &origin.identity =>
            {
                let reach = match aliases {
                    super::Reach::Bounded(reach) => {
                        Some((reach.objects.clone(), reach.inputs.clone()))
                    }
                    super::Reach::Top => None,
                };
                if !unique_inputs.insert((
                    types.clone(),
                    path.clone(),
                    origin.lost.is_none(),
                    reach,
                )) {
                    continue;
                }
            }
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Scalar {
                        go_type,
                        content: Some(content),
                    },
                origin,
            }) if origin.identity.is_none()
                && origin.derivation.is_none()
                && matches!(
                    content,
                    super::scalar_value::ScalarContent::Literal(_)
                        | super::scalar_value::ScalarContent::StringDomain { .. }
                ) =>
            {
                if !unique_scalars.insert((*go_type, content)) {
                    continue;
                }
            }
            _ => {}
        }
        if unique_values.len() >= 64 {
            parts_bounded = false;
            break;
        }
        unique_values.push(value.clone());
    }
    (unique_values, parts_bounded)
}

struct JoinedMemberAcc {
    inputs: BTreeSet<ValuesPath>,
    aliases: super::Reach,
    any_unknown: bool,
    remainder_values: Vec<Value>,
    joined_layers: Vec<(
        super::relationship::HeapHandle,
        super::relationship::LayersHandle,
    )>,
}

fn collect_unknown_remainder(
    object: &ObjectId,
    remainder: &Remainder,
    branch_heap: Option<&Rc<super::HeapVersion>>,
    input_path: Option<&ValuesPath>,
    key: &str,
    acc: &mut JoinedMemberAcc,
) {
    match remainder {
        Remainder::Layered(layers) => {
            layers.collect_source_inputs(None, &mut acc.inputs);
            acc.aliases = acc.aliases.union(&layers.references());
            if layers.has_decoded_or_deep_copy_base() {
                acc.aliases = acc
                    .aliases
                    .union(&super::Reach::objects(BTreeSet::from([object.clone()])));
            }
            if layers.reaches_input_base() {
                let mut path = input_path.cloned().unwrap_or_default();
                if input_path.is_some() {
                    path.push(key);
                }
                acc.aliases = acc.aliases.union(&super::Reach::bounded(
                    BTreeSet::new(),
                    BTreeSet::from([path.clone()]),
                ));
                acc.inputs.insert(path);
            }
            if let Some(heap) = branch_heap {
                let entry = (
                    super::relationship::HeapHandle(Rc::clone(heap)),
                    super::relationship::LayersHandle(Rc::clone(layers)),
                );
                if !acc.joined_layers.contains(&entry) {
                    acc.joined_layers.push(entry);
                }
            } else {
                acc.any_unknown = true;
            }
        }
        Remainder::Unknown { inputs: known } => {
            acc.any_unknown = true;
            acc.inputs.extend(known.iter().cloned());
            acc.aliases = super::Reach::Top;
        }
        Remainder::Input => {
            if let Some(path) = remainder.own_member(input_path, key) {
                let prefix = literal_prefix(&path);
                if prefix.segments().next().is_some() {
                    acc.aliases = acc.aliases.union(&super::Reach::bounded(
                        BTreeSet::new(),
                        BTreeSet::from([prefix]),
                    ));
                } else {
                    acc.aliases = super::Reach::Top;
                }
                acc.inputs.insert(path.clone());
                acc.remainder_values.push(Value::input(path));
            } else {
                acc.any_unknown = true;
                let mut path = input_path.cloned().unwrap_or_default();
                if input_path.is_some() {
                    path.push(key);
                }
                acc.aliases = acc.aliases.union(&super::Reach::bounded(
                    BTreeSet::new(),
                    BTreeSet::from([path.clone()]),
                ));
                acc.inputs.insert(path);
            }
        }
        Remainder::Decoded { decoder, source } => {
            acc.inputs.extend(source.inputs());
            let owner_reach = super::Reach::objects(BTreeSet::from([object.clone()]));
            acc.aliases = acc.aliases.union(&owner_reach);
            let member = decoded_member_value(owner_reach, *decoder, source);
            acc.remainder_values.push(member);
        }
        Remainder::Closed => {}
        Remainder::Open => {
            acc.any_unknown = true;
        }
    }
}

fn widened_join_member(
    join: &super::heap_select::MemberJoin<'_>,
    object: &ObjectId,
    fields: [&Field; 2],
    remainders: [&Remainder; 2],
    input_path: Option<&ValuesPath>,
    key: &str,
) -> Field {
    let arena = join.arena;
    let mut acc = JoinedMemberAcc {
        inputs: BTreeSet::new(),
        aliases: super::Reach::empty(),
        any_unknown: false,
        remainder_values: Vec::new(),
        joined_layers: Vec::new(),
    };
    let mut may_be_absent = false;
    let mut values = Vec::new();
    let mut seen_value_ptrs = AHashSet::new();
    let branch_heaps = [join.yes_heap.as_ref(), join.no_heap.as_ref()];
    for ((field, remainder), branch_heap) in fields.into_iter().zip(remainders).zip(branch_heaps) {
        let unknown =
            collect_field_leaves(field, &mut seen_value_ptrs, &mut values, &mut may_be_absent);
        if unknown {
            may_be_absent = true;
            collect_unknown_remainder(object, remainder, branch_heap, input_path, key, &mut acc);
        }
    }
    acc.aliases = acc.aliases.union(&values_reach(values.iter().copied()));
    let (unique_values, parts_bounded) = dedup_joined_values(
        &values,
        &acc.remainder_values,
        acc.any_unknown,
        join.joined_unknown_writes,
    );
    acc.inputs
        .extend(values.into_iter().flat_map(Value::inputs));
    let operation = parts_bounded
        .then(|| join.join_id.zip(join.joined_unknown_writes))
        .flatten()
        .map(
            |(join_id, unknown_writes)| super::relationship::ValueOperation::JoinedParts {
                join_id,
                unknown_writes,
                input_path: input_path.cloned(),
                layers: acc.joined_layers,
            },
        );
    MemberUnion {
        parts: unique_values,
        aliases: acc.aliases,
        inputs: acc.inputs,
        may_be_absent,
        origin: join.yes_heap.as_ref().zip(operation),
    }
    .field(arena)
}

/// What a key reads whose choice among several values is too large to keep.
struct MemberUnion<'a> {
    parts: Vec<Value>,
    aliases: super::Reach,
    inputs: BTreeSet<ValuesPath>,
    may_be_absent: bool,
    /// Where the parts and nothing else can stand there: the heap that holds them, and how they
    /// came together.
    origin: Option<(&'a Rc<HeapVersion>, super::relationship::ValueOperation)>,
}

impl MemberUnion<'_> {
    fn field(self, arena: &Arena) -> Field {
        use helm_schema_core::Predicate;

        let Self {
            parts,
            aliases,
            inputs,
            may_be_absent,
            origin,
        } = self;
        let layered = |operation: &super::relationship::ValueOperation| {
            matches!(operation, super::relationship::ValueOperation::JoinedParts { layers, .. }
                if !layers.is_empty())
        };
        let strings = !parts.is_empty()
            && origin
                .as_ref()
                .is_some_and(|(_, operation)| !layered(operation))
            && parts.iter().all(|part| {
                let mut remaining = super::MAX_SCALAR_DISPATCH_STATES;
                super::query::runtime_type(part, &mut remaining) == super::kinds::GoType::String
            });
        let types = if strings {
            super::TypeCoverage::Scalar(super::ScalarType::String)
        } else {
            super::TypeCoverage::Unresolved
        };
        let mut present = Value::with_influences(
            Value::leaf(Datum::Unknown(super::UnknownValue { types, aliases })),
            inputs,
            lost!(flat HeapJoin),
        );
        if let Some((heap, operation)) = origin
            && (!parts.is_empty() || layered(&operation))
        {
            let source = super::FrozenValue::at(Rc::clone(heap), Value::sequence(parts));
            present = present.derived_with_inputs(source, operation, BTreeSet::new());
        }
        if !may_be_absent {
            return Field::Present(present);
        }
        Field::Select {
            decision: arena.decision(Predicate::False, Predicate::False, super::Coverage::Partial),
            yes: Rc::new(Field::Present(present)),
            no: Rc::new(Field::Absent),
        }
    }
}

/// One of the alternatives of `field`, as `heap` holds them, without the choice among them.
pub(super) fn member_union(field: &Field, heap: &Rc<HeapVersion>, arena: &Arena) -> Field {
    let (mut values, mut may_be_absent) = (Vec::new(), false);
    let unknown =
        collect_field_leaves(field, &mut AHashSet::new(), &mut values, &mut may_be_absent);
    let (parts, bounded) = dedup_joined_values(&values, &[], unknown, Some(heap.unknown_writes));
    if !bounded {
        return Field::Unknown;
    }
    MemberUnion {
        parts,
        aliases: values_reach(values.iter().copied()),
        inputs: values.into_iter().flat_map(Value::inputs).collect(),
        may_be_absent,
        origin: Some((
            heap,
            super::relationship::ValueOperation::JoinedParts {
                join_id: heap.id,
                unknown_writes: heap.unknown_writes,
                input_path: None,
                layers: Vec::new(),
            },
        )),
    }
    .field(arena)
}

fn field_join_fits(yes: &Field, no: &Field, budget: &mut super::work::WorkBudget) -> bool {
    if let (Field::Present(yes), Field::Present(no)) = (yes, no)
        && Rc::ptr_eq(&yes.node, &no.node)
    {
        return true;
    }
    let mut pending = vec![yes, no];
    let mut leaves = 0;
    while let Some(field) = pending.pop() {
        if !budget.charge(4) {
            return false;
        }
        match field {
            Field::Absent | Field::Unknown => {
                leaves += 1;
                if leaves > 128 {
                    return false;
                }
            }
            Field::Select {
                decision: _,
                yes,
                no,
            } => {
                pending.push(yes);
                pending.push(no);
            }
            Field::Present(value) => {
                let mut values = vec![value];
                while let Some(value) = values.pop() {
                    if !budget.charge(4) {
                        return false;
                    }
                    match value.node.as_ref() {
                        ValueNode::Leaf(Leaf {
                            datum: _,
                            origin: _,
                        }) => {
                            leaves += 1;
                            if leaves > 128 {
                                return false;
                            }
                        }
                        ValueNode::Select {
                            decision: _,
                            yes,
                            no,
                        } => {
                            values.push(yes);
                            values.push(no);
                        }
                    }
                }
            }
        }
    }
    true
}

impl std::fmt::Debug for HeapVersion {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HeapVersion")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

/// Maximum distinct input-subtree prefixes kept in a bounded reach before widening to `Top`.
const MAX_REACH_INPUT_PREFIXES: usize = 16;

/// Longest literal prefix of `path`, stopping before any wildcard segment.
pub(super) fn literal_prefix(path: &ValuesPath) -> ValuesPath {
    let mut prefix = ValuesPath::default();
    for segment in path.segments() {
        let Some(key) = segment.literal() else {
            break;
        };
        prefix.push(key.to_owned());
    }
    prefix
}

/// Whether `path` lies inside any prefix in `prefixes`.
pub(super) fn prefix_covered(prefixes: &BTreeSet<ValuesPath>, path: &ValuesPath) -> bool {
    prefixes
        .iter()
        .any(|prefix| path == prefix || path.is_descendant_of(prefix))
}

pub(super) fn minimal_prefixes(raw: BTreeSet<ValuesPath>) -> Option<BTreeSet<ValuesPath>> {
    let mut minimal = BTreeSet::new();
    for path in raw {
        // The root values path covers every input subtree, so keeping it bounded adds no isolation.
        path.segments().next()?;
        if prefix_covered(&minimal, &path) {
            continue;
        }
        minimal.retain(|existing| !existing.is_descendant_of(&path));
        minimal.insert(path);
        if minimal.len() > MAX_REACH_INPUT_PREFIXES {
            return None;
        }
    }
    Some(minimal)
}

impl super::ReachSet {
    pub(super) fn is_empty(&self) -> bool {
        let Self { objects, inputs } = self;
        objects.is_empty() && inputs.is_empty()
    }
}

impl super::Reach {
    /// A bounded reach referencing no heap object and no input subtree.
    pub(super) fn empty() -> Self {
        Self::Bounded(Rc::default())
    }

    /// A bounded reach over heap objects with no input-subtree prefixes.
    pub(super) fn objects(objects: BTreeSet<ObjectId>) -> Self {
        Self::Bounded(Rc::new(super::ReachSet {
            objects,
            inputs: BTreeSet::new(),
        }))
    }

    /// A bounded reach over heap objects and input-subtree prefixes, widening to `Top`
    /// if the minimized prefix set exceeds the local prefix bound.
    pub(super) fn bounded(objects: BTreeSet<ObjectId>, inputs: BTreeSet<ValuesPath>) -> Self {
        if objects.is_empty() && inputs.is_empty() {
            return Self::empty();
        }
        let Some(inputs) = minimal_prefixes(inputs) else {
            return Self::Top;
        };
        Self::Bounded(Rc::new(super::ReachSet { objects, inputs }))
    }

    pub(super) fn is_empty(&self) -> bool {
        match self {
            Self::Bounded(reach) => reach.is_empty(),
            Self::Top => false,
        }
    }

    /// What either reach may reference.
    pub(super) fn union(&self, other: &Self) -> Self {
        match (self, other) {
            (Self::Bounded(left), Self::Bounded(right)) => {
                if Rc::ptr_eq(left, right)
                    || (right.objects.is_subset(&left.objects)
                        && right
                            .inputs
                            .iter()
                            .all(|prefix| prefix_covered(&left.inputs, prefix)))
                {
                    self.clone()
                } else if left.objects.is_subset(&right.objects)
                    && left
                        .inputs
                        .iter()
                        .all(|prefix| prefix_covered(&right.inputs, prefix))
                {
                    other.clone()
                } else {
                    let objects = left.objects.union(&right.objects).cloned().collect();
                    let inputs = left.inputs.union(&right.inputs).cloned().collect();
                    Self::bounded(objects, inputs)
                }
            }
            (Self::Top, Self::Bounded(_) | Self::Top) | (Self::Bounded(_), Self::Top) => Self::Top,
        }
    }
}

/// Records the objects and input-subtree prefixes `value` references directly and queues the
/// values it holds; returns false when an unknown part may reference objects nothing records.
pub(super) fn value_references(
    value: &Value,
    pending: &mut impl Extend<Value>,
    targets: &mut impl Extend<ObjectId>,
    inputs: &mut impl Extend<ValuesPath>,
) -> bool {
    match value.node.as_ref() {
        super::ValueNode::Select {
            decision: _,
            yes,
            no,
        } => {
            pending.extend([yes.clone(), no.clone()]);
        }
        super::ValueNode::Leaf(super::Leaf { datum, origin }) => match datum {
            super::Datum::Text(_)
            | super::Datum::Scalar {
                go_type: _,
                content: _,
            }
            | super::Datum::Map {
                view: _,
                target: None,
            } => {}
            super::Datum::Map {
                view: _,
                target: Some(id),
            }
            | super::Datum::Slot {
                backing: id,
                index: _,
            } => {
                targets.extend([id.clone()]);
            }
            super::Datum::Strings(slice) => {
                targets.extend([slice.backing.clone()]);
            }
            super::Datum::Sequence(sequence) => pending.extend(
                sequence
                    .storage
                    .iter()
                    .flat_map(|items| items.iter().cloned()),
            ),
            super::Datum::Unknown(super::UnknownValue { types, aliases }) => {
                if matches!(types, super::TypeCoverage::Scalar(_)) {
                    return true;
                }
                match aliases {
                    super::Reach::Bounded(reach) => {
                        targets.extend(reach.objects.iter().cloned());
                        inputs.extend(reach.inputs.iter().cloned());
                    }
                    super::Reach::Top => {
                        if origin.derivation.is_none()
                            && let Some(path) = &origin.identity
                        {
                            let prefix = literal_prefix(path);
                            if prefix.segments().next().is_none() {
                                return false;
                            }
                            inputs.extend([prefix]);
                        } else {
                            return false;
                        }
                    }
                }
            }
        },
    }
    true
}

fn flush_sole_reach(
    sole_reach: &mut Option<Rc<super::ReachSet>>,
    targets: &mut BTreeSet<ObjectId>,
    inputs: &mut BTreeSet<ValuesPath>,
) {
    if let Some(first_reach) = sole_reach.take() {
        targets.extend(first_reach.objects.iter().cloned());
        inputs.extend(first_reach.inputs.iter().cloned());
    }
}

/// The objects and input subtrees the values in `values` may reference.
pub(super) fn values_reach<'a>(values: impl IntoIterator<Item = &'a Value>) -> super::Reach {
    let mut iter = values.into_iter();
    let Some(first) = iter.next() else {
        return super::Reach::empty();
    };
    let second = iter.next();
    if second.is_none()
        && let Some(fast) = single_value_reach_fast(first)
    {
        return fast;
    }
    let mut pending: Vec<&'a Value> = Vec::new();
    pending.push(first);
    if let Some(second) = second {
        pending.push(second);
        pending.extend(iter);
    }
    let mut targets = BTreeSet::new();
    let mut inputs = BTreeSet::new();
    let mut seen = AHashSet::new();
    let mut seen_reach_sets = AHashSet::new();
    let mut sole_reach: Option<Rc<super::ReachSet>> = None;
    let mut has_direct_entries = false;
    while let Some(value) = pending.pop() {
        if !seen.insert(Rc::as_ptr(&value.node)) {
            continue;
        }
        match value.node.as_ref() {
            super::ValueNode::Select {
                decision: _,
                yes,
                no,
            } => pending.extend([yes, no]),
            super::ValueNode::Leaf(super::Leaf { datum, origin }) => match datum {
                super::Datum::Text(_)
                | super::Datum::Scalar { .. }
                | super::Datum::Map { target: None, .. } => {}
                super::Datum::Map {
                    target: Some(id), ..
                }
                | super::Datum::Slot { backing: id, .. } => {
                    flush_sole_reach(&mut sole_reach, &mut targets, &mut inputs);
                    targets.insert(id.clone());
                    has_direct_entries = true;
                }
                super::Datum::Strings(slice) => {
                    flush_sole_reach(&mut sole_reach, &mut targets, &mut inputs);
                    targets.insert(slice.backing.clone());
                    has_direct_entries = true;
                }
                super::Datum::Sequence(sequence) => {
                    pending.extend(sequence.storage.iter().flat_map(|items| items.iter()));
                }
                super::Datum::Unknown(super::UnknownValue { types, aliases }) => {
                    if matches!(types, super::TypeCoverage::Scalar(_)) {
                        continue;
                    }
                    match aliases {
                        super::Reach::Bounded(reach) => {
                            if !seen_reach_sets.insert(Rc::as_ptr(reach)) {
                                continue;
                            }
                            if !has_direct_entries
                                && sole_reach.is_none()
                                && targets.is_empty()
                                && inputs.is_empty()
                            {
                                sole_reach = Some(Rc::clone(reach));
                            } else {
                                flush_sole_reach(&mut sole_reach, &mut targets, &mut inputs);
                                targets.extend(reach.objects.iter().cloned());
                                inputs.extend(reach.inputs.iter().cloned());
                                has_direct_entries = true;
                            }
                        }
                        super::Reach::Top => {
                            let Some(path) = origin
                                .identity
                                .as_ref()
                                .filter(|_| origin.derivation.is_none())
                            else {
                                return super::Reach::Top;
                            };
                            let prefix = literal_prefix(path);
                            if prefix.segments().next().is_none() {
                                return super::Reach::Top;
                            }
                            flush_sole_reach(&mut sole_reach, &mut targets, &mut inputs);
                            inputs.insert(prefix);
                            has_direct_entries = true;
                        }
                    }
                }
            },
        }
    }
    if let Some(reach) = sole_reach {
        return super::Reach::Bounded(reach);
    }
    super::Reach::bounded(targets, inputs)
}

fn single_value_reach_fast(value: &Value) -> Option<super::Reach> {
    let super::ValueNode::Leaf(super::Leaf { datum, origin }) = value.node.as_ref() else {
        return None;
    };
    match datum {
        super::Datum::Text(_)
        | super::Datum::Scalar {
            go_type: _,
            content: _,
        }
        | super::Datum::Map {
            view: _,
            target: None,
        } => Some(super::Reach::empty()),
        super::Datum::Map {
            view: _,
            target: Some(id),
        }
        | super::Datum::Slot {
            backing: id,
            index: _,
        } => Some(super::Reach::objects(BTreeSet::from([id.clone()]))),
        super::Datum::Strings(slice) => Some(super::Reach::objects(BTreeSet::from([slice
            .backing
            .clone()]))),
        super::Datum::Sequence(_) => None,
        super::Datum::Unknown(super::UnknownValue { types, aliases }) => {
            if matches!(types, super::TypeCoverage::Scalar(_)) {
                return Some(super::Reach::empty());
            }
            match aliases {
                super::Reach::Bounded(reach) => Some(super::Reach::Bounded(Rc::clone(reach))),
                super::Reach::Top => {
                    if origin.derivation.is_none()
                        && let Some(path) = &origin.identity
                    {
                        let prefix = literal_prefix(path);
                        if prefix.segments().next().is_none() {
                            return Some(super::Reach::Top);
                        }
                        Some(super::Reach::bounded(
                            BTreeSet::new(),
                            BTreeSet::from([prefix]),
                        ))
                    } else {
                        Some(super::Reach::Top)
                    }
                }
            }
        }
    }
}

fn slots_reach(slots: &[Value]) -> super::Reach {
    values_reach(slots)
}

fn map_reach(fields: &super::ObjectFields, remainder: &Remainder) -> super::Reach {
    let unwritten = match remainder {
        // Unwritten keys hold the input map's own members, reached through it.
        Remainder::Closed
        | Remainder::Open
        | Remainder::Decoded {
            decoder: _,
            source: _,
        }
        | Remainder::Input => super::Reach::empty(),
        Remainder::Layered(layers) => layers.references(),
        Remainder::Unknown { inputs: _ } => return super::Reach::Top,
    };
    if unwritten == super::Reach::Top {
        return super::Reach::Top;
    }
    let mut values = Vec::new();
    let mut pending: Vec<&Field> = Vec::new();
    for field in fields.values() {
        match field {
            Field::Absent | Field::Unknown => {}
            Field::Present(value) => values.push(value),
            Field::Select { .. } => pending.push(field),
        }
    }
    if !pending.is_empty() {
        let mut seen = AHashSet::new();
        while let Some(field) = pending.pop() {
            if !seen.insert(std::ptr::from_ref(field)) {
                continue;
            }
            match field {
                Field::Absent | Field::Unknown => {}
                Field::Present(value) => values.push(value),
                Field::Select {
                    decision: _,
                    yes,
                    no,
                } => pending.extend([yes.as_ref(), no.as_ref()]),
            }
        }
    }
    if values.is_empty() {
        return unwritten;
    }
    values_reach(values).union(&unwritten)
}

/// The objects the contents of `data` may reference: what a summary of them keeps.
pub(super) fn data_reach(data: &ObjectData) -> super::Reach {
    match data {
        ObjectData::Map { fields, remainder } => map_reach(fields, remainder),
        ObjectData::Strings(slots) => slots_reach(slots),
        ObjectData::Opaque { reachable }
        | ObjectData::Widened {
            inputs: _,
            reachable,
        } => reachable.clone(),
    }
}

/// A member of these values: reached through them, it references only what they may.
pub(super) fn unknown_member<'a>(
    values: impl IntoIterator<Item = &'a Value>,
    inputs: BTreeSet<ValuesPath>,
    lost: &'static crate::losses::Lost,
) -> Value {
    Value::with_influences(
        Value::leaf(super::Datum::Unknown(super::UnknownValue {
            types: super::TypeCoverage::Unresolved,
            aliases: values_reach(values),
        })),
        inputs,
        lost,
    )
}
