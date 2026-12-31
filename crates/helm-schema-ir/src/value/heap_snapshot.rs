//! Frozen-root reads and live-slot consumption over persistent object contents.

use super::work::WorkBudget;
use super::{Field, HeapVersion, ObjectData, ObjectId, ObjectVersion, Remainder};
use crate::losses::lost;
use ahash::AHashMap;
use helm_schema_core::{Segment, ValuesPath};
use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::rc::Rc;

const MAX_VALUE_WORK: usize = 65_536;

#[derive(Default)]
struct DropQueue {
    active: bool,
    pending: Vec<super::heap_store::Store>,
}

thread_local! {
    static DROPPING: RefCell<DropQueue> = RefCell::default();
}

pub(super) fn track_version(live: &Rc<Cell<usize>>) -> Rc<Cell<usize>> {
    live.set(live.get() + 1);
    tracing::debug_span!(target: "helm_schema_ir::counters::heap_store", "heap_versions_live", count = live.get()).in_scope(|| {});
    Rc::clone(live)
}

impl Drop for HeapVersion {
    fn drop(&mut self) {
        self.live_versions.set(self.live_versions.get() - 1);
        tracing::debug_span!(target: "helm_schema_ir::counters::heap_store", "heap_versions_live", count = self.live_versions.get()).in_scope(|| {});
        if self.store.len() == 0 {
            return;
        }
        // Frozen values can form long acyclic snapshot chains; reclaim them without recursion.
        let drain = DROPPING.with(|queue| {
            let mut queue = queue.borrow_mut();
            queue.pending.push(std::mem::take(&mut self.store));
            let drain = !queue.active;
            queue.active = true;
            drain
        });
        if drain {
            while let Some(store) = DROPPING.with(|queue| queue.borrow_mut().pending.pop()) {
                drop(store);
            }
            // No root or queue allocation survives the synchronous reclamation.
            DROPPING.with(|queue| *queue.borrow_mut() = DropQueue::default());
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum MemberRead {
    /// The last segment of the path, read from the object the segments before it name.
    Slot,
    Contents,
}

/// How writes in a heap version overlap a concrete input path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum InputWriteScope {
    /// Only map mutations on the path itself (`PathOverlap::Same` with `ObjectData::Map`):
    /// any non-object value at `path` (scalars and arrays) is unaffected.
    SameMapOnly,
    /// Only map mutations on `path` or descendants of `path` (no ancestor/unknown writes):
    /// any scalar value at `path` is unaffected, while objects and arrays may be mutated.
    SameOrDescendantMapOnly,
    /// Ancestor, non-map, or unknown writes may affect `path`.
    Other,
}

enum PathOverlap<'a> {
    Disjoint,
    Same {
        literal_prefix: bool,
    },
    Descendant {
        literal_prefix: bool,
        child: Option<&'a str>,
    },
    Ancestor {
        literal_prefix: bool,
    },
}

fn classify_path_overlap<'a>(original: &'a ValuesPath, path: &ValuesPath) -> PathOverlap<'a> {
    let mut orig_iter = original.segments();
    let mut path_iter = path.segments();
    let mut literal_prefix = true;
    loop {
        match (orig_iter.next(), path_iter.next()) {
            (Some(orig), Some(read)) => match (orig.literal(), read.literal()) {
                (Some(left), Some(right)) => {
                    if left != right {
                        return PathOverlap::Disjoint;
                    }
                }
                _ => literal_prefix = false,
            },
            (None, None) => return PathOverlap::Same { literal_prefix },
            (Some(next_seg), None) => {
                return PathOverlap::Descendant {
                    literal_prefix,
                    child: next_seg.literal(),
                };
            }
            (None, Some(_)) => return PathOverlap::Ancestor { literal_prefix },
        }
    }
}

fn original_path_writes_members(
    original: &ValuesPath,
    path: &ValuesPath,
    excluded: &BTreeSet<String>,
    data: &ObjectData,
) -> bool {
    match classify_path_overlap(original, path) {
        PathOverlap::Disjoint => false,
        PathOverlap::Same { literal_prefix } => match data {
            ObjectData::Map {
                fields,
                remainder: Remainder::Input,
            } => {
                if literal_prefix {
                    fields.keys().any(|key| !excluded.contains(key))
                } else {
                    !fields.is_empty()
                }
            }
            ObjectData::Map {
                fields: _,
                remainder: _,
            }
            | ObjectData::Strings(_)
            | ObjectData::Opaque { reachable: _ }
            | ObjectData::Widened {
                inputs: _,
                reachable: _,
            } => true,
        },
        PathOverlap::Descendant {
            literal_prefix,
            child,
        } => {
            if literal_prefix && child.is_some_and(|key| excluded.contains(key)) {
                return false;
            }
            !matches!(
                data,
                ObjectData::Map {
                    fields,
                    remainder: Remainder::Input,
                } if fields.is_empty()
            )
        }
        PathOverlap::Ancestor { literal_prefix } => {
            if !literal_prefix {
                return !matches!(
                    data,
                    ObjectData::Map {
                        fields,
                        remainder: Remainder::Input,
                    } if fields.is_empty()
                );
            }
            !matches!(
                data,
                ObjectData::Map {
                    fields: _,
                    remainder: Remainder::Input,
                }
            )
        }
    }
}

impl HeapVersion {
    /// A concrete map key can name the same object as a symbolic range member.
    pub(super) fn member_input_may_be_written(&self, path: &ValuesPath, kind: MemberRead) -> bool {
        if !path.segments().any(Segment::is_each_member) {
            return false;
        }
        if self.store.has_unknown_write() {
            return true;
        }
        let mut written = false;
        self.input_paths.visit(|object, _| {
            if written {
                return;
            }
            let Some(ObjectVersion {
                data,
                multiplicity: _,
                revision: _,
                strings: _,
            }) = self.borrowed_object(object)
            else {
                return;
            };
            written = self
                .input_paths
                .original_paths(object)
                .iter()
                .any(|original| {
                    let mut read = path.segments();
                    for write in original.segments() {
                        let Some(segment) = read.next() else {
                            break;
                        };
                        if let (Some(left), Some(right)) = (write.literal(), segment.literal())
                            && left != right
                        {
                            return false;
                        }
                    }
                    let key = read.next();
                    if matches!((kind, key), (MemberRead::Slot, None)) {
                        return false;
                    }
                    match data {
                        ObjectData::Map {
                            fields,
                            remainder: Remainder::Input,
                        } => match (kind, key) {
                            // Replacing a slot does not modify the object it previously held.
                            (MemberRead::Contents, Some(_)) => false,
                            (MemberRead::Slot, Some(_)) if read.next().is_some() => false,
                            (_, Some(Segment::Literal(key))) => fields.contains_key(key),
                            (_, Some(Segment::EachMember) | None) => !fields.is_empty(),
                        },
                        ObjectData::Map {
                            fields: _,
                            remainder: _,
                        }
                        | ObjectData::Strings(_)
                        | ObjectData::Opaque { reachable: _ }
                        | ObjectData::Widened {
                            inputs: _,
                            reachable: _,
                        } => true,
                    }
                });
        });
        written
    }

    /// Whether any member reachable through `path` (outside top-level keys in `excluded`) may
    /// have been mutated in this heap version.
    pub(super) fn input_members_may_be_written(
        &self,
        path: &ValuesPath,
        excluded: &BTreeSet<String>,
    ) -> bool {
        self.input_writes_overlap(path, excluded, |_, _| true)
    }

    /// The input maps at or under `path`, outside its `excluded` keys, that hold a write. `None`
    /// where a write of unknown extent may have reached any.
    pub(super) fn written_inputs_under(
        &self,
        path: &ValuesPath,
        excluded: &BTreeSet<String>,
    ) -> Option<Vec<ObjectId>> {
        if self.store.has_unknown_write() {
            return None;
        }
        let mut written = Vec::new();
        self.input_paths.visit(|object, _| {
            let Some(storage) = self.borrowed_object(object) else {
                return;
            };
            let under = |original: &ValuesPath| {
                matches!(
                    classify_path_overlap(original, path),
                    PathOverlap::Same { literal_prefix: _ }
                        | PathOverlap::Descendant {
                            literal_prefix: _,
                            child: _,
                        }
                ) && original_path_writes_members(original, path, excluded, &storage.data)
            };
            if self.input_paths.original_paths(object).iter().any(under) {
                written.push(object.clone());
            }
        });
        Some(written)
    }

    /// Classifies all writes overlapping `path` (outside `excluded`) so callers can retain
    /// containment for immutable non-object or scalar values at `path`.
    pub(super) fn input_write_scope(
        &self,
        path: &ValuesPath,
        excluded: &BTreeSet<String>,
    ) -> InputWriteScope {
        if self.store.has_unknown_write() {
            return InputWriteScope::Other;
        }
        let mut scope = InputWriteScope::SameMapOnly;
        self.input_paths.visit(|object, _| {
            if scope == InputWriteScope::Other {
                return;
            }
            let Some(ObjectVersion {
                data,
                multiplicity: _,
                revision: _,
                strings: _,
            }) = self.borrowed_object(object)
            else {
                return;
            };
            for original in self.input_paths.original_paths(object) {
                if !original_path_writes_members(original, path, excluded, data) {
                    continue;
                }
                match (classify_path_overlap(original, path), data) {
                    (
                        PathOverlap::Same { .. },
                        ObjectData::Map {
                            fields: _,
                            remainder: _,
                        },
                    ) => {}
                    (
                        PathOverlap::Descendant { .. },
                        ObjectData::Map {
                            fields: _,
                            remainder: _,
                        },
                    ) => {
                        scope = InputWriteScope::SameOrDescendantMapOnly;
                    }
                    _ => {
                        scope = InputWriteScope::Other;
                        return;
                    }
                }
            }
        });
        scope
    }

    /// The input relationship query already checks canonical backing objects.
    /// Check other backings that may alias that input, including wildcard members.
    pub(super) fn unindexed_input_members_may_be_written(&self, path: &ValuesPath) -> bool {
        let Some(arena) = self.arena.upgrade() else {
            return true;
        };
        let inputs = arena.input_objects.borrow();
        self.input_writes_overlap(path, &BTreeSet::new(), |original, object| {
            original.segments().any(Segment::is_each_member)
                || inputs
                    .get(original)
                    .is_none_or(|backing| &backing.object != object)
        })
    }

    fn input_writes_overlap(
        &self,
        path: &ValuesPath,
        excluded: &BTreeSet<String>,
        check_backing: impl Fn(&ValuesPath, &ObjectId) -> bool,
    ) -> bool {
        if self.store.has_unknown_write() {
            return true;
        }
        let mut written = false;
        self.input_paths.visit(|object, _| {
            if written {
                return;
            }
            let Some(ObjectVersion {
                data,
                multiplicity: _,
                revision: _,
                strings: _,
            }) = self.borrowed_object(object)
            else {
                return;
            };
            written = self
                .input_paths
                .original_paths(object)
                .iter()
                .any(|original| {
                    check_backing(original, object)
                        && original_path_writes_members(original, path, excluded, data)
                });
        });
        written
    }

    /// Whether any input object overlapping `path` (same path, ancestor, or descendant) gained a
    /// write between `since` and `self`.
    pub(super) fn input_members_changed_since(&self, path: &ValuesPath, since: &Self) -> bool {
        if self.unbounded_writes != since.unbounded_writes {
            return true;
        }
        let mut changed = false;
        self.input_paths.visit(|object, _| {
            if changed {
                return;
            }
            let Some(new_obj) = self.borrowed_object(object) else {
                return;
            };
            if since
                .borrowed_object(object)
                .is_some_and(|old_obj| old_obj.revision == new_obj.revision)
            {
                return;
            }
            if matches!(
                &new_obj.data,
                ObjectData::Map {
                    fields,
                    remainder: Remainder::Input,
                } if fields.is_empty()
            ) {
                return;
            }
            changed = self
                .input_paths
                .original_paths(object)
                .iter()
                .any(|original| {
                    !matches!(classify_path_overlap(original, path), PathOverlap::Disjoint)
                });
        });
        changed
    }

    /// How many objects allocated from `first_object` on nothing older references: a file's own
    /// maps and lists, which end with it. `started` is a version from before the first of them.
    pub(super) fn unreferenced_since(
        &self,
        first_object: u64,
        started: super::SnapshotId,
    ) -> usize {
        let (mut pending, mut unreferenced) = (Vec::new(), BTreeSet::new());
        for object in self.store.objects() {
            if object.ordinal >= first_object {
                unreferenced.insert(object);
            } else if self
                .borrowed_object(&object)
                .is_some_and(|version| version.revision.ordinal > started.ordinal)
            {
                pending.push(object);
            }
        }
        while let Some(object) = pending.pop() {
            let Some(version) = self.borrowed_object(&object) else {
                continue;
            };
            let super::Reach::Bounded(reach) = super::heap::data_reach(&version.data) else {
                return 0;
            };
            let mut children = Vec::new();
            if !super::layers::push_allocated_copy_children(
                &object,
                &version.data,
                self,
                (&mut BTreeSet::new(), &mut children),
                || true,
            ) {
                return 0;
            }
            children.extend(reach.objects.iter().cloned());
            pending.extend(
                children
                    .into_iter()
                    .filter(|child| unreferenced.remove(child)),
            );
        }
        unreferenced.len()
    }

    pub(super) fn has_allocated_object(&self, object: &ObjectId) -> bool {
        self.store.multiplicity(object).is_some()
    }
    pub(super) fn object_count(&self) -> usize {
        self.store.len()
    }
    #[tracing::instrument(skip_all)]
    pub(super) fn object(&self, object: &ObjectId) -> Option<Rc<ObjectVersion>> {
        super::tpl_memo::note_object_read(object.ordinal);
        self.store.object(object)
    }
    pub(super) fn borrowed_object(&self, object: &ObjectId) -> Option<&ObjectVersion> {
        super::tpl_memo::note_object_read(object.ordinal);
        self.store.borrowed(object)
    }
}

pub(super) fn data_inputs(heap: &Rc<HeapVersion>, data: &ObjectData) -> BTreeSet<ValuesPath> {
    data_inputs_with_budget(heap, data, &mut WorkBudget::new(MAX_VALUE_WORK))
}

fn data_inputs_with_budget(
    heap: &Rc<HeapVersion>,
    data: &ObjectData,
    budget: &mut WorkBudget,
) -> BTreeSet<ValuesPath> {
    let mut fields = Vec::new();
    let mut values = Vec::new();
    let mut inputs = BTreeSet::new();
    match data {
        ObjectData::Map {
            fields: known,
            remainder,
        } => {
            fields.extend(known.values());
            match remainder {
                Remainder::Unknown { inputs: known } => inputs.extend(known.iter().cloned()),
                // Unknown members of a layered map depend on their own inputs.
                Remainder::Layered(layers) => {
                    if let Some(known) = layers.unknown_inputs() {
                        inputs.extend(known.iter().cloned());
                    }
                }
                Remainder::Decoded { decoder: _, source } => {
                    inputs.extend(source.inputs());
                }
                Remainder::Closed | Remainder::Open | Remainder::Input => {}
            }
        }
        ObjectData::Strings(slots) => values.extend(slots.iter().cloned()),
        ObjectData::Opaque { reachable } => values.push(super::Value::leaf(super::Datum::Unknown(
            super::UnknownValue {
                types: super::TypeCoverage::Unresolved,
                aliases: reachable.clone(),
            },
        ))),
        ObjectData::Widened {
            inputs: known,
            reachable: _,
        } => inputs.extend(known.iter().cloned()),
    }
    while let Some(field) = fields.pop() {
        if !budget.charge(1) {
            return BTreeSet::from([ValuesPath::default()]);
        }
        match field {
            Field::Present(value) => values.push(value.clone()),
            Field::Select {
                decision: _,
                yes,
                no,
            } => fields.extend([yes.as_ref(), no.as_ref()]),
            Field::Unknown | Field::Absent => {}
        }
    }
    let include_unknown_aliases = matches!(data, ObjectData::Opaque { reachable: _ });
    for value in values {
        let frozen = super::FrozenValue::at(
            Rc::clone(heap),
            heap.consume_value(&value, budget, &mut AHashMap::new()),
        );
        inputs.extend(frozen.collect_inputs_with_budget(include_unknown_aliases, budget));
    }
    inputs
}

impl HeapVersion {
    /// Resolves live slots against this version without revisiting shared value nodes.
    #[tracing::instrument(skip_all)]
    pub(super) fn consume(&self, value: &super::Value) -> super::Value {
        if matches!(
            value.node.as_ref(),
            super::ValueNode::Leaf(super::Leaf {
                datum: super::Datum::Text(_)
                    | super::Datum::Scalar {
                        go_type: _,
                        content: _
                    }
                    | super::Datum::Map { view: _, target: _ }
                    | super::Datum::Sequence(_)
                    | super::Datum::Strings(_)
                    | super::Datum::Unknown(_),
                origin: _,
            })
        ) {
            return value.clone();
        }
        self.consume_value(
            value,
            &mut WorkBudget::new(MAX_VALUE_WORK),
            &mut AHashMap::new(),
        )
    }

    fn consume_value(
        &self,
        value: &super::Value,
        budget: &mut WorkBudget,
        memo: &mut AHashMap<*const super::ValueNode, super::Value>,
    ) -> super::Value {
        let key = Rc::as_ptr(&value.node);
        if let Some(value) = memo.get(&key) {
            return value.clone();
        }
        if !budget.charge(1) {
            return super::Value::influenced(
                BTreeSet::from([ValuesPath::default()]),
                lost!(flat Snapshot),
            );
        }
        let consumed = match value.node.as_ref() {
            super::ValueNode::Select { decision, yes, no } => {
                let consumed_yes = self.consume_value(yes, budget, memo);
                let consumed_no = self.consume_value(no, budget, memo);
                if Rc::ptr_eq(&yes.node, &consumed_yes.node)
                    && Rc::ptr_eq(&no.node, &consumed_no.node)
                {
                    value.clone()
                } else {
                    super::heap_select::value(decision, &consumed_yes, &consumed_no, budget)
                        .unwrap_or_else(|| {
                            super::Value::influenced(
                                BTreeSet::from([ValuesPath::default()]),
                                lost!(flat Snapshot),
                            )
                        })
                }
            }
            super::ValueNode::Leaf(super::Leaf {
                datum: super::Datum::Slot { backing, index },
                origin: _,
            }) => match self.object(backing).as_deref() {
                Some(ObjectVersion {
                    revision: _,
                    multiplicity: _,
                    data: ObjectData::Strings(slots),
                    strings: _,
                }) => slots
                    .get(*index)
                    .cloned()
                    .unwrap_or_else(super::Value::unknown),
                Some(ObjectVersion {
                    revision: _,
                    multiplicity: _,
                    data:
                        ObjectData::Widened {
                            inputs,
                            reachable: _,
                        },
                    strings: _,
                }) => super::Value {
                    node: Rc::new(super::ValueNode::Leaf(super::Leaf {
                        datum: super::Datum::Scalar {
                            go_type: super::ScalarType::String,
                            content: None,
                        },
                        origin: super::Origin {
                            lost: Some(lost!(WidenedObject)),
                            read: None,
                            derivation: None,
                            identity: None,
                            influences: inputs.as_ref().clone(),
                        },
                    })),
                },
                Some(ObjectVersion {
                    revision: _,
                    multiplicity: _,
                    data:
                        ObjectData::Map {
                            fields: _,
                            remainder: _,
                        }
                        | ObjectData::Opaque { reachable: _ },
                    strings: _,
                })
                | None => super::Value::unknown(),
            },
            super::ValueNode::Leaf(super::Leaf {
                datum:
                    super::Datum::Text(_)
                    | super::Datum::Scalar {
                        go_type: _,
                        content: _,
                    }
                    | super::Datum::Map { view: _, target: _ }
                    | super::Datum::Sequence(_)
                    | super::Datum::Strings(_)
                    | super::Datum::Unknown(_),
                origin: _,
            }) => value.clone(),
        };
        memo.insert(key, consumed.clone());
        consumed
    }
}
