//! One bounded walk over the contents visible to JSON serialization.

use std::collections::BTreeSet;
use std::rc::Rc;

use helm_schema_core::ValuesPath;

use super::{
    Datum, Field, FrozenTest, FrozenValue, HeapVersion, Leaf, ObjectData, ObjectId, Remainder,
    Value, ValueNode,
};

pub(super) enum HeapRef<'a> {
    Borrowed(&'a HeapVersion),
    Shared(&'a Rc<HeapVersion>),
}

impl HeapRef<'_> {
    pub(super) fn as_ref(&self) -> &HeapVersion {
        match self {
            Self::Borrowed(heap) => heap,
            Self::Shared(heap) => heap,
        }
    }

    pub(super) fn shared(&self) -> Option<&Rc<HeapVersion>> {
        match self {
            Self::Borrowed(_) => None,
            Self::Shared(heap) => Some(heap),
        }
    }
}

pub(super) trait Fact {
    type Output: Clone;
    fn charge(&mut self, depth: usize) -> bool;
    fn unknown(&self) -> Self::Output;
    /// Possible strings alone cannot establish that the object is serializable.
    fn covering(
        &mut self,
        _cover: Option<&super::layers::Cover>,
        _context: &super::layers::MapContentsContext<'_>,
        _depth: usize,
        _active: &mut BTreeSet<ObjectId>,
    ) -> Self::Output {
        self.unknown()
    }
    fn examine(
        &mut self,
        value: &Value,
        heap: &HeapRef<'_>,
        depth: usize,
        excluded: &BTreeSet<String>,
        active: &mut BTreeSet<ObjectId>,
    ) -> Option<Self::Output>;
    fn key(&self, key: &str) -> Self::Output;
    fn join(&self, values: Vec<Self::Output>) -> Self::Output;
    fn select(&self, decision: &FrozenTest, yes: Self::Output, no: Self::Output) -> Self::Output;
    fn decisive(&self, value: &Self::Output) -> bool;
    /// The fact over members an unwritten key reads from `source`, frozen where a merge or copy
    /// read it. A later layer or written field may shadow some of them, so a fact claims only
    /// what holds of every member the source can contribute.
    fn covered(
        &mut self,
        source: &FrozenValue,
        shallow: bool,
        excluded: &BTreeSet<String>,
        depth: usize,
        active: &mut BTreeSet<ObjectId>,
    ) -> Self::Output;
    /// [`Fact::covered`] for members read from the original input at `path`: from its maps, which
    /// writes may have changed, by the map of `reader`, or decoded from its text without one.
    fn covered_input(
        &mut self,
        path: &ValuesPath,
        reader: Option<&super::layers::MapContentsContext<'_>>,
        depth: usize,
        active: &mut BTreeSet<ObjectId>,
    ) -> Self::Output;
    /// [`Fact::covered`] for members decoded from frozen source text (`fromJson` / `fromYaml`).
    fn decoded_text(
        &mut self,
        _decoder: super::relationship::Decoder,
        _source: &FrozenValue,
        _depth: usize,
    ) -> Self::Output {
        self.unknown()
    }
    /// The fact over the strings of a stored map, where its version states what holds of them.
    fn stated(
        &mut self,
        _object: &super::ObjectVersion,
        _depth: usize,
        _active: &mut BTreeSet<ObjectId>,
    ) -> Option<Self::Output> {
        None
    }
    /// Additional contents or widening acquired by a shallowly-aliased `target` in the live heap
    /// after `heap` was frozen (`None` when `heap` is already the live heap or `target` is
    /// unchanged).
    fn shallow_live_delta(
        &mut self,
        _target: &ObjectId,
        _heap: &HeapRef<'_>,
        _source_object: &super::ObjectVersion,
        _excluded: &BTreeSet<String>,
        _depth: usize,
        _active: &mut BTreeSet<ObjectId>,
    ) -> Option<Self::Output> {
        None
    }
    /// The answer an earlier step of this walk computed for `object` at `heap`, if kept.
    fn remembered(&self, heap: &HeapVersion, object: &ObjectId) -> Option<Self::Output>;
    /// Keeps a complete answer for `object` at `heap` for later steps of this walk.
    fn remember(&mut self, heap: &HeapRef<'_>, object: &ObjectId, output: &Self::Output);
    /// Records that a cycle in `active` was encountered during the current walk.
    fn note_cycle(&mut self) {}
    /// Number of cycle hits observed so far in the current walk.
    fn cycles(&self) -> usize {
        0
    }
    /// The answer an earlier step of this walk computed for `value` at `heap` with no excluded
    /// keys and no reachable cycle, if kept.
    fn remembered_value(&self, _value: &Value, _heap: &HeapVersion) -> Option<Self::Output> {
        None
    }
    /// Keeps a complete cycle-free answer for `value` at `heap` (with no excluded keys).
    fn remember_value(
        &mut self,
        _value: &Value,
        _heap: &HeapRef<'_>,
        _depth: usize,
        _output: &Self::Output,
    ) {
    }
}

pub(super) fn value<F: Fact>(
    source: &Value,
    heap: &HeapRef<'_>,
    depth: usize,
    active: &mut BTreeSet<ObjectId>,
    fact: &mut F,
) -> F::Output {
    value_excluding(source, heap, depth, active, &BTreeSet::new(), fact)
}

pub(super) fn value_excluding<F: Fact>(
    source: &Value,
    heap: &HeapRef<'_>,
    depth: usize,
    active: &mut BTreeSet<ObjectId>,
    excluded: &BTreeSet<String>,
    fact: &mut F,
) -> F::Output {
    if excluded.is_empty()
        && let Some(known) = fact.remembered_value(source, heap.as_ref())
    {
        return known;
    }
    let start_cycles = fact.cycles();
    let output = value_excluding_uncached(source, heap, depth, active, excluded, fact);
    if excluded.is_empty() && (fact.cycles() == start_cycles || active.is_empty()) {
        fact.remember_value(source, heap, depth, &output);
    }
    output
}

fn value_excluding_uncached<F: Fact>(
    source: &Value,
    heap: &HeapRef<'_>,
    depth: usize,
    active: &mut BTreeSet<ObjectId>,
    excluded: &BTreeSet<String>,
    fact: &mut F,
) -> F::Output {
    if !fact.charge(depth) {
        return fact.unknown();
    }
    if let Some(result) = fact.examine(source, heap, depth, excluded, active) {
        return result;
    }
    let datum = match source.node.as_ref() {
        ValueNode::Select { decision, yes, no } => {
            let yes = value_excluding(yes, heap, depth + 1, active, excluded, fact);
            let no = value_excluding(no, heap, depth + 1, active, excluded, fact);
            return fact.select(decision, yes, no);
        }
        ValueNode::Leaf(Leaf { datum, origin: _ }) => datum,
    };
    let version = heap.as_ref();
    match datum {
        Datum::Map {
            target: Some(target),
            view: _,
        } => object(target, heap, depth, active, excluded, fact),
        Datum::Sequence(sequence) => {
            let Some(children) = sequence.items() else {
                return fact.unknown();
            };
            let results = children
                .iter()
                .map(|child| value(child, heap, depth + 1, active, fact))
                .collect();
            fact.join(results)
        }
        Datum::Strings(slice) => {
            let object = version.object(&slice.backing);
            let children = match object.as_deref().map(|object| &object.data) {
                Some(ObjectData::Strings(slots)) => slice
                    .start
                    .checked_add(slice.length)
                    .and_then(|end| slots.get(slice.start..end)),
                _ => None,
            };
            match children {
                Some(children) => {
                    if !active.insert(slice.backing.clone()) {
                        fact.note_cycle();
                        return fact.unknown();
                    }
                    let results = children
                        .iter()
                        .map(|child| value(child, heap, depth + 1, active, fact))
                        .collect();
                    active.remove(&slice.backing);
                    fact.join(results)
                }
                None => fact.unknown(),
            }
        }
        Datum::Text(_)
        | Datum::Scalar {
            go_type: _,
            content: _,
        }
        | Datum::Unknown(_)
        | Datum::Map {
            target: None,
            view: _,
        }
        | Datum::Slot {
            backing: _,
            index: _,
        } => fact.unknown(),
    }
}

/// The fact over the serialized contents of the map `target`: its written fields, and the
/// members its unwritten keys read.
pub(super) fn object<F: Fact>(
    target: &ObjectId,
    source: &HeapRef<'_>,
    depth: usize,
    active: &mut BTreeSet<ObjectId>,
    excluded: &BTreeSet<String>,
    fact: &mut F,
) -> F::Output {
    let heap = source.as_ref();
    if excluded.is_empty()
        && let Some(known) = fact.remembered(heap, target)
    {
        return known;
    }
    let Some(source_object) = heap.object(target) else {
        return fact.unknown();
    };
    if !active.insert(target.clone()) {
        fact.note_cycle();
        return fact.unknown();
    }
    let stated = fact.stated(&source_object, depth, active);
    let ObjectData::Map { fields, remainder } = &source_object.data else {
        active.remove(target);
        return stated.unwrap_or_else(|| fact.unknown());
    };
    let start_cycles = fact.cycles();
    let own_fields: BTreeSet<String> = fields.keys().cloned().collect();
    let mut results = Vec::new();
    if let Some(live_delta) =
        fact.shallow_live_delta(target, source, &source_object, excluded, depth, active)
    {
        if fact.decisive(&live_delta) {
            active.remove(target);
            return live_delta;
        }
        results.push(live_delta);
    }
    if let Some(stated) = stated {
        active.remove(target);
        results.push(stated);
        return fact.join(results);
    }
    let reader = super::layers::MapContentsContext {
        target: Some(target),
        path: heap.input_paths.get(target),
        heap: source,
        excluded,
        own_fields: &own_fields,
    };
    let unwritten = match remainder {
        Remainder::Closed => None,
        Remainder::Input => Some(match reader.path {
            Some(path) => fact.covered_input(path, Some(&reader), depth + 1, active),
            None => fact.unknown(),
        }),
        Remainder::Layered(layers) => Some(layers.contents(&reader, depth + 1, active, fact)),
        Remainder::Decoded { decoder, source } => {
            Some(fact.decoded_text(*decoder, source, depth + 1))
        }
        Remainder::Open | Remainder::Unknown { inputs: _ } => Some(fact.unknown()),
    };
    if let Some(unwritten) = unwritten {
        if fact.decisive(&unwritten) {
            active.remove(target);
            return unwritten;
        }
        results.push(unwritten);
    }
    for (key, child) in fields.iter() {
        if excluded.contains(key) {
            continue;
        }
        let slot = Slot {
            key,
            own: remainder.own_member(heap.input_paths.get(target), key),
        };
        results.push(field(child, &slot, source, depth + 1, active, fact));
    }
    if let Some(decisive) = copy_children_contents(
        target,
        source,
        remainder,
        excluded,
        &own_fields,
        depth,
        active,
        &mut results,
        fact,
    ) {
        active.remove(target);
        return decisive;
    }
    active.remove(target);
    let result = fact.join(results);
    if excluded.is_empty() && (fact.cycles() == start_cycles || active.is_empty()) {
        fact.remember(source, target, &result);
    }
    result
}

#[expect(
    clippy::too_many_arguments,
    reason = "helper split out of object walks allocated copy_children with the caller's accumulator"
)]
fn copy_children_contents<F: Fact>(
    target: &ObjectId,
    source: &HeapRef<'_>,
    remainder: &Remainder,
    excluded: &BTreeSet<String>,
    own_fields: &BTreeSet<String>,
    depth: usize,
    active: &mut BTreeSet<ObjectId>,
    results: &mut Vec<F::Output>,
    fact: &mut F,
) -> Option<F::Output> {
    let heap = source.as_ref();
    let arena = heap.arena.upgrade()?;
    if arena.aggregate_summary.get().is_some()
        && matches!(remainder, Remainder::Layered(layers) if layers.has_decoded_or_deep_copy_base())
    {
        return Some(fact.unknown());
    }
    let copy_children: Vec<ObjectId> = {
        let children = arena.copy_children.borrow();
        super::layers::copy_child_entries(&children, target)
            .filter(|(key, child)| {
                !excluded.contains(*key)
                    && !own_fields.contains(*key)
                    && heap.has_allocated_object(child)
            })
            .map(|(_, child)| child.clone())
            .collect()
    };
    let empty = BTreeSet::new();
    for child in copy_children {
        let child_result = object(&child, source, depth + 1, active, &empty, fact);
        if fact.decisive(&child_result) {
            return Some(child_result);
        }
        results.push(child_result);
    }
    None
}

/// The place of a written field in its map.
pub(super) struct Slot<'a> {
    pub(super) key: &'a str,
    /// The input member the field still holds where no write to it is known.
    pub(super) own: Option<ValuesPath>,
}

pub(super) fn field<F: Fact>(
    source: &Field,
    slot: &Slot<'_>,
    heap: &HeapRef<'_>,
    depth: usize,
    active: &mut BTreeSet<ObjectId>,
    fact: &mut F,
) -> F::Output {
    let mut memo = ahash::AHashMap::new();
    field_memoized(source, slot, heap, depth, active, fact, &mut memo)
}

fn field_memoized<F: Fact>(
    source: &Field,
    slot: &Slot<'_>,
    heap: &HeapRef<'_>,
    depth: usize,
    active: &mut BTreeSet<ObjectId>,
    fact: &mut F,
    memo: &mut ahash::AHashMap<*const Field, F::Output>,
) -> F::Output {
    if matches!(source, Field::Select { .. })
        && let Some(cached) = memo.get(&std::ptr::from_ref(source))
    {
        return cached.clone();
    }
    if !fact.charge(depth) {
        return fact.unknown();
    }
    match source {
        Field::Absent => fact.join(Vec::new()),
        Field::Unknown => {
            let Some(own) = &slot.own else {
                return fact.unknown();
            };
            let own = Field::Present(Value::input(own.clone()));
            field_memoized(&own, slot, heap, depth + 1, active, fact, memo)
        }
        Field::Present(child) => {
            let key = fact.key(slot.key);
            if fact.decisive(&key) {
                return key;
            }
            let child = value(child, heap, depth + 1, active, fact);
            fact.join(vec![key, child])
        }
        Field::Select { decision, yes, no } => {
            let start_cycles = fact.cycles();
            let yes = field_memoized(yes, slot, heap, depth + 1, active, fact, memo);
            let no = field_memoized(no, slot, heap, depth + 1, active, fact, memo);
            let out = fact.select(decision, yes, no);
            if fact.cycles() == start_cycles {
                memo.insert(std::ptr::from_ref(source), out.clone());
            }
            out
        }
    }
}
