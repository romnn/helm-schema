//! Eager transfers of object contents into immutable store roots.

use std::collections::BTreeSet;
use std::rc::Rc;

use ahash::AHashMap;
use helm_schema_core::ValuesPath;

use super::heap_store::Store;
use super::work::WorkBudget;
use super::{
    Arena, FrozenValue, HeapUpdate, HeapVersion, Multiplicity, ObjectData, ObjectId, ObjectVersion,
    Remainder, SnapshotId,
};

impl Store {
    pub(super) fn advance(
        parent: &Rc<HeapVersion>,
        node: &HeapUpdate,
        id: SnapshotId,
        arena: &Arena,
    ) -> Self {
        match node {
            HeapUpdate::Install { object, storage } => {
                let mut store = parent.store.clone();
                store.install(object, Rc::clone(storage));
                store
            }
            HeapUpdate::Write { object, key, field } => write_field(parent, object, key, field, id),
            HeapUpdate::WriteSlot {
                object,
                index,
                value,
            } => {
                let mut store = parent.store.clone();
                if let Some(previous) = store.object(object) {
                    let mut storage = previous.as_ref().clone();
                    storage.revision = id;
                    storage.strings = None;
                    if let ObjectData::Strings(slots) = &mut storage.data
                        && let Some(slot) = slots.get_mut(*index)
                    {
                        *slot = value.clone();
                    }
                    store.install(object, Rc::new(storage));
                }
                store
            }
            HeapUpdate::UnknownWrite { inputs } => {
                let mut store = parent.store.clone();
                store.invalidate(id, inputs);
                store
            }
            HeapUpdate::Widen {
                objects,
                reachable,
                inputs,
            } => {
                let mut store = parent.store.clone();
                let storage = |multiplicity| {
                    Rc::new(ObjectVersion {
                        revision: id,
                        multiplicity,
                        data: ObjectData::Widened {
                            inputs: Rc::clone(inputs),
                            reachable: reachable.clone(),
                        },
                        strings: None,
                    })
                };
                let singleton = storage(Multiplicity::Singleton);
                let summary = storage(Multiplicity::Summary);
                for object in objects {
                    store.widen(object, |multiplicity| match multiplicity {
                        Multiplicity::Singleton => Rc::clone(&singleton),
                        Multiplicity::Summary => Rc::clone(&summary),
                    });
                }
                store
            }
            HeapUpdate::Join { decision, yes, no } => join_branches(arena, decision, id, yes, no),
        }
    }
}

fn join_branches(
    arena: &Arena,
    decision: &Rc<super::FrozenTest>,
    id: SnapshotId,
    yes: &Rc<HeapVersion>,
    no: &Rc<HeapVersion>,
) -> Store {
    let paths = arena.input_paths.borrow();
    let input_objects = arena.input_objects.borrow();
    let mut members = super::heap_select::MemberJoin::with_heaps(arena, decision, id, yes, no);
    let mut widened = AHashMap::new();
    let join = |object: &ObjectId,
                left: Option<Rc<ObjectVersion>>,
                right: Option<Rc<ObjectVersion>>,
                members: &mut super::heap_select::MemberJoin<'_>,
                widened: &mut AHashMap<WidenedPair, Rc<ObjectVersion>>| {
        let mut budget = WorkBudget::new(super::work::OBJECT_WORK);
        join_object(
            &JoinObject {
                id,
                arena,
                paths: &paths,
                input_objects: &input_objects,
                yes,
                no,
                object,
            },
            left,
            right,
            &mut budget,
            members,
            widened,
        )
    };
    let mut joined = Store::join(&yes.store, &no.store, |object, left, right| {
        join(object, left, right, &mut members, &mut widened)
    });
    for object in members.named_copies(yes, no) {
        if joined.multiplicity(&object).is_none()
            && let Some(storage) = join(&object, None, None, &mut members, &mut widened)
        {
            joined.install(&object, storage);
        }
    }
    joined
}

fn write_field(
    parent: &Rc<HeapVersion>,
    object: &ObjectId,
    key: &str,
    field: &super::Field,
    id: SnapshotId,
) -> Store {
    let mut store = parent.store.clone();
    if let Some(previous) = store.object(object) {
        let mut storage = previous.as_ref().clone();
        storage.revision = id;
        // Removing a key adds no string.
        if *field != super::Field::Absent {
            storage.strings = None;
        }
        match &mut storage.data {
            ObjectData::Map {
                fields,
                remainder: _,
            } => {
                Rc::make_mut(fields).insert(key.to_owned(), field.clone());
                if fields.len() > 128 {
                    tracing::debug_span!(target: "helm_schema_ir::counters::heap_store", "object_widened", reason = "field_count").in_scope(|| {});
                    storage.data = ObjectData::Widened {
                        inputs: Rc::new(super::heap_snapshot::data_inputs(parent, &storage.data)),
                        reachable: super::heap::data_reach(&storage.data),
                    };
                }
            }
            ObjectData::Widened { inputs, reachable } => {
                storage.data = ObjectData::Map {
                    fields: Rc::new(super::ObjectFields::from_iter([(
                        key.to_owned(),
                        field.clone(),
                    )])),
                    remainder: super::layers::unknown_members(inputs, reachable),
                };
            }
            ObjectData::Strings(_) | ObjectData::Opaque { reachable: _ } => {}
        }
        store.install(object, Rc::new(storage));
    }
    store
}

struct JoinObject<'join> {
    id: SnapshotId,
    arena: &'join Arena,
    paths: &'join super::input_paths::InputPaths,
    input_objects: &'join std::collections::BTreeMap<ValuesPath, super::InputBacking>,
    yes: &'join Rc<HeapVersion>,
    no: &'join Rc<HeapVersion>,
    object: &'join ObjectId,
}

#[derive(PartialEq, Eq, Hash)]
struct WidenedPair {
    yes: *const ObjectVersion,
    no: *const ObjectVersion,
}

impl JoinObject<'_> {
    fn shared_widening(
        &self,
        yes: Option<&Rc<ObjectVersion>>,
        no: Option<&Rc<ObjectVersion>>,
    ) -> Option<WidenedPair> {
        let (yes, no) = yes.zip(no)?;
        for storage in [yes, no] {
            if !matches!(
                storage.data,
                ObjectData::Widened {
                    inputs: _,
                    reachable: _,
                }
            ) {
                return None;
            }
        }
        // A registered input adds its own path to the widened storage.
        self.paths
            .get(self.object)
            .is_none()
            .then_some(WidenedPair {
                yes: Rc::as_ptr(yes),
                no: Rc::as_ptr(no),
            })
    }
}

fn join_object(
    context: &JoinObject<'_>,
    yes_object: Option<Rc<ObjectVersion>>,
    no_object: Option<Rc<ObjectVersion>>,
    budget: &mut WorkBudget,
    members: &mut super::heap_select::MemberJoin<'_>,
    widened: &mut AHashMap<WidenedPair, Rc<ObjectVersion>>,
) -> Option<Rc<ObjectVersion>> {
    let JoinObject {
        id,
        arena,
        paths,
        input_objects,
        yes,
        no,
        object,
    } = *context;
    // Equality and construction share this object's allowance, before any deep comparison.
    if let Some((yes, no)) = yes_object.as_ref().zip(no_object.as_ref())
        && (Rc::ptr_eq(yes, no) || super::heap_equality::objects(yes, no, budget) == Some(true))
    {
        return yes_object;
    }
    let pair = context.shared_widening(yes_object.as_ref(), no_object.as_ref());
    if let Some(storage) = pair.as_ref().and_then(|pair| widened.get(pair)) {
        return Some(Rc::clone(storage));
    }
    // A map only one branch named holds on the other what its ancestors hold there.
    let unnamed = |branch: &Rc<HeapVersion>| {
        let Some(path) = paths.get(object) else {
            return super::State::copied_at(branch, object);
        };
        let remainder = super::layers::input_remainder_without_merges(branch, input_objects, path)
            .unwrap_or(Remainder::Input);
        Some(Rc::new(ObjectVersion {
            revision: id,
            multiplicity: Multiplicity::Singleton,
            data: ObjectData::Map {
                fields: Rc::default(),
                remainder,
            },
            strings: None,
        }))
    };
    let yes_object = yes_object.or_else(|| unnamed(yes));
    let no_object = no_object.or_else(|| unnamed(no));
    match (yes_object, no_object) {
        (Some(yes_object), Some(no_object)) => {
            tracing::debug_span!(target: "helm_schema_ir::counters::heap_store", "heap_join_objects")
                .in_scope(|| {});
            let mut data = super::heap::join_data(
                members,
                object,
                paths.get(object),
                &yes_object.data,
                &no_object.data,
                budget,
            )
            .unwrap_or_else(|_| ObjectData::Widened {
                inputs: Rc::new(BTreeSet::from([ValuesPath::default()])),
                reachable: super::heap::data_reach(&yes_object.data)
                    .union(&super::heap::data_reach(&no_object.data)),
            });
            if budget.is_exhausted()
                && !matches!(
                    data,
                    ObjectData::Map {
                        fields: _,
                        remainder: _
                    }
                )
            {
                data = ObjectData::Widened {
                    inputs: Rc::new(BTreeSet::from([ValuesPath::default()])),
                    reachable: super::heap::data_reach(&yes_object.data)
                        .union(&super::heap::data_reach(&no_object.data)),
                };
            }
            if let ObjectData::Widened {
                inputs,
                reachable: _,
            } = &mut data
            {
                record_widened_inputs(context, inputs, &yes_object, &no_object, budget);
                tracing::debug_span!(target: "helm_schema_ir::counters::heap_store", "object_widened", reason = if budget.is_exhausted() { "object_work" } else { "join_shape" }).in_scope(|| {});
            }
            record_joined_flags(arena, paths, object, &data);
            let strings = members.strings(object, &yes_object, &no_object);
            let storage = Rc::new(ObjectVersion {
                revision: id,
                multiplicity: yes_object.multiplicity.join(no_object.multiplicity),
                data,
                strings,
            });
            if let Some(pair) = pair
                && widened.len() < 1024
            {
                widened.insert(pair, Rc::clone(&storage));
            }
            Some(storage)
        }
        (Some(storage), None) | (None, Some(storage)) => Some(storage),
        (None, None) => None,
    }
}

fn record_joined_flags(
    arena: &Arena,
    paths: &super::input_paths::InputPaths,
    object: &ObjectId,
    data: &ObjectData,
) {
    if matches!(
        data,
        ObjectData::Map {
            fields: _,
            remainder: Remainder::Layered(_),
        }
    ) {
        arena.layered.set(true);
    }
    let has_widened_remainder = match data {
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
    if has_widened_remainder && paths.get(object).is_some() {
        arena.widened_input.set(true);
    }
}

fn record_widened_inputs(
    context: &JoinObject<'_>,
    inputs: &mut Rc<BTreeSet<ValuesPath>>,
    yes_object: &Rc<ObjectVersion>,
    no_object: &Rc<ObjectVersion>,
    budget: &WorkBudget,
) {
    // Inventory runs only after widening. An oversized alias graph uses the document region.
    let root = ValuesPath::default();
    let mut inventory = WorkBudget::new(budget.remaining.min(1024));
    for (branch, storage) in [(context.yes, yes_object), (context.no, no_object)] {
        if inputs.contains(&root) {
            break;
        }
        if !matches!(
            storage.data,
            ObjectData::Widened {
                inputs: _,
                reachable: _
            }
        ) {
            let added = FrozenValue::object_inputs(branch, context.object, storage, &mut inventory);
            if !added.is_subset(inputs) {
                Rc::make_mut(inputs).extend(added);
            }
        }
    }
    if let Some(path) = context.paths.get(context.object)
        && !inputs.contains(path)
    {
        Rc::make_mut(inputs).insert(path.clone());
    }
}

#[cfg(test)]
#[path = "../tests/runtime_heap_transfer_work.rs"]
mod tests;
