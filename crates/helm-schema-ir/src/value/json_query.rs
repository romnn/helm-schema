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
    type Output;
    fn charge(&mut self, depth: usize) -> bool;
    fn unknown(&self) -> Self::Output;
    fn examine(
        &mut self,
        value: &Value,
        heap: &HeapRef<'_>,
        depth: usize,
        excluded: &BTreeSet<String>,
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
    /// [`Fact::covered`] for members read from the original input at `path`.
    fn covered_input(
        &mut self,
        path: &ValuesPath,
        decoded: bool,
        heap: &HeapVersion,
        excluded: &BTreeSet<String>,
        own_fields: &BTreeSet<String>,
    ) -> Self::Output;
    /// The answer an earlier step of this walk computed for `object` at `heap`, if kept.
    fn remembered(&self, heap: &HeapVersion, object: &ObjectId) -> Option<Self::Output>;
    /// Keeps a complete answer for `object` at `heap` for later steps of this walk.
    fn remember(&mut self, heap: &HeapVersion, object: &ObjectId, output: &Self::Output);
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
    if !fact.charge(depth) {
        return fact.unknown();
    }
    if let Some(result) = fact.examine(source, heap, depth, excluded) {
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
fn object<F: Fact>(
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
    let object = heap.object(target);
    let Some(ObjectData::Map { fields, remainder }) = object.as_deref().map(|object| &object.data)
    else {
        return fact.unknown();
    };
    if !active.insert(target.clone()) {
        return fact.unknown();
    }
    let own_fields: BTreeSet<String> = fields.keys().cloned().collect();
    let mut results = Vec::new();
    let unwritten = match remainder {
        Remainder::Closed => None,
        Remainder::Input => Some(match heap.input_paths.get(target) {
            Some(path) => fact.covered_input(path, false, heap, excluded, &own_fields),
            None => fact.unknown(),
        }),
        Remainder::Layered(layers) => Some(layers.contents(
            &super::layers::MapContentsContext {
                path: heap.input_paths.get(target),
                heap,
                excluded,
                own_fields: &own_fields,
            },
            depth + 1,
            active,
            fact,
        )),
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
        results.push(field(child, key, source, depth + 1, active, fact));
    }
    active.remove(target);
    let result = fact.join(results);
    if excluded.is_empty() {
        fact.remember(heap, target, &result);
    }
    result
}

pub(super) fn field<F: Fact>(
    source: &Field,
    key: &str,
    heap: &HeapRef<'_>,
    depth: usize,
    active: &mut BTreeSet<ObjectId>,
    fact: &mut F,
) -> F::Output {
    if !fact.charge(depth) {
        return fact.unknown();
    }
    match source {
        Field::Absent => fact.join(Vec::new()),
        Field::Unknown => fact.unknown(),
        Field::Present(child) => {
            let key = fact.key(key);
            if fact.decisive(&key) {
                return key;
            }
            let child = value(child, heap, depth + 1, active, fact);
            fact.join(vec![key, child])
        }
        Field::Select { decision, yes, no } => {
            let yes = field(yes, key, heap, depth + 1, active, fact);
            let no = field(no, key, heap, depth + 1, active, fact);
            fact.select(decision, yes, no)
        }
    }
}
