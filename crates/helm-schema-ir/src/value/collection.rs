use super::merged::Bounds;
use super::relationship::{SequencePartsPreservation, ValueOperation};
use ahash::{AHashMap, AHashSet};
use helm_schema_core::{Guard, GuardValue, Predicate, ValuePattern, ValuesPath};
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::rc::Rc;

use super::{
    Coverage, Datum, DecisionEdge, Field, FrozenTest, FrozenValue, Heap, HeapVersion,
    InterfaceSequence, Leaf, Multiplicity, ObjectData, ObjectFields, ObjectId, Remainder,
    ScalarType, State, StringSlice, Value, ValueNode,
};

/// Membership at one consumption boundary.
/// A map retains tombstones and conditional slots even when its remainder is closed.
pub(super) enum Collection<'a> {
    NilMap,
    Map {
        id: &'a ObjectId,
        view: super::MapType,
        fields: &'a ObjectFields,
        remainder: &'a Remainder,
    },
    Sequence(&'a InterfaceSequence),
    Runs(&'a Value),
    Strings {
        slice: &'a StringSlice,
        heap: &'a HeapVersion,
    },
}

impl HeapVersion {
    pub(super) fn collection<'a>(&'a self, value: &'a Value) -> Option<Collection<'a>> {
        let ValueNode::Leaf(Leaf { datum, origin: _ }) = value.node.as_ref() else {
            return None;
        };
        if value.runs().is_some() {
            return Some(Collection::Runs(value));
        }
        match datum {
            Datum::Map {
                target: None,
                view: _,
            } => Some(Collection::NilMap),
            Datum::Map {
                target: Some(id),
                view,
            } => {
                let ObjectData::Map { fields, remainder } = &self.borrowed_object(id)?.data else {
                    return None;
                };
                Some(Collection::Map {
                    id,
                    view: *view,
                    fields,
                    remainder,
                })
            }
            Datum::Sequence(sequence) => Some(Collection::Sequence(sequence)),
            Datum::Strings(slice) => Some(Collection::Strings { slice, heap: self }),
            Datum::Text(_)
            | Datum::Scalar {
                go_type: _,
                content: _,
            }
            | Datum::Slot {
                backing: _,
                index: _,
            }
            | Datum::Unknown(_) => None,
        }
    }
}

pub(super) struct MapKeys {
    pub(super) names: BTreeSet<String>,
    pub(super) inputs: BTreeSet<ValuesPath>,
    only_deletions: bool,
}

impl MapKeys {
    fn include_input(&mut self, map: &FrozenValue) -> Option<()> {
        if matches!(map.heap.collection(&map.value), Some(Collection::NilMap)) {
            return Some(());
        }
        let origin = super::layers::input_map_origin(&map.value)?;
        let path = origin.identity.as_ref()?;
        if origin.derivation.is_some() || map.heap.unindexed_input_members_may_be_written(path) {
            return None;
        }
        self.inputs.insert(path.clone());
        Some(())
    }

    #[allow(dead_code, reason = "kept for filtered open-remainder range callers")]
    pub(super) fn filtered_input(mut self) -> Option<(ValuesPath, BTreeSet<String>)> {
        if !self.only_deletions || self.inputs.len() != 1 {
            return None;
        }
        Some((self.inputs.pop_first()?, self.names))
    }
}

pub(super) fn filtered_nonempty(path: &ValuesPath, excluded: &BTreeSet<String>) -> Predicate {
    let source = Predicate::from(Guard::TypeIs {
        path: path.clone(),
        schema_type: "object".to_owned(),
    });
    let present = if excluded.is_empty() {
        Predicate::from(Guard::Range { path: path.clone() })
    } else {
        keys_within(path.clone(), excluded.iter().cloned().collect()).negated()
    };
    Predicate::all(vec![source, present])
}

pub(super) fn keys_within(path: ValuesPath, keys: Vec<String>) -> Predicate {
    use helm_schema_core::ValuePattern;

    Predicate::from(Guard::MatchesValue {
        path,
        pattern: ValuePattern::Object {
            keys: Box::new(ValuePattern::StringEnum(keys)),
            values: Box::new(ValuePattern::Any),
        }
        .into(),
    })
}

impl FrozenValue {
    /// Names include tombstones. Only the effective slot at the outer snapshot
    /// decides whether a candidate survives.
    pub(super) fn map_keys(&self) -> Option<MapKeys> {
        use super::layers::{Base, CopyDepth};
        let mut keys = MapKeys {
            names: BTreeSet::new(),
            inputs: BTreeSet::new(),
            only_deletions: true,
        };
        let mut pending = vec![self.clone()];
        let mut visited = AHashSet::new();
        let mut seen_layers = AHashSet::new();
        let mut budget = super::work::WorkBudget::new(1024);
        while let Some(map) = pending.pop() {
            let heap = &map.heap;
            if !visited.insert((heap.id.ordinal, Rc::as_ptr(&map.value.node))) {
                continue;
            }
            if !budget.charge(1) || heap.store.has_unknown_write() {
                return None;
            }
            if let ValueNode::Select {
                yes,
                no,
                decision: _,
            } = map.value.node.as_ref()
            {
                keys.only_deletions = false;
                pending.extend([yes, no].map(|arm| Self {
                    heap: Rc::clone(heap),
                    value: arm.clone(),
                }));
                continue;
            }
            let Some(id) = super::layers::source_object(&map) else {
                keys.include_input(&map)?;
                continue;
            };
            let storage = heap.borrowed_object(&id)?;
            let ObjectData::Map { fields, remainder } = &storage.data else {
                return None;
            };
            if storage.multiplicity != super::Multiplicity::Singleton
                || !budget.charge(fields.len())
            {
                return None;
            }
            keys.names.extend(fields.keys().cloned());
            keys.only_deletions &= fields
                .values()
                .all(|slot| matches!(slot, super::Field::Absent));
            let mut layers = match remainder {
                Remainder::Closed => continue,
                Remainder::Input => {
                    keys.inputs.insert(heap.input_paths.get(&id)?.clone());
                    continue;
                }
                Remainder::Layered(layers) => vec![layers],
                Remainder::Open | Remainder::Unknown { .. } | Remainder::Decoded { .. } => {
                    return None;
                }
            };
            while let Some(layer) = layers.pop() {
                if !seen_layers.insert((heap.id.ordinal, id.ordinal, Rc::as_ptr(layer))) {
                    continue;
                }
                if !budget.charge(1) {
                    return None;
                }
                keys.only_deletions &= !layer.has_merges();
                pending.extend(layer.merge_sources().cloned());
                match &layer.base {
                    Base::Closed => {}
                    Base::Input => {
                        keys.inputs.insert(heap.input_paths.get(&id)?.clone());
                    }
                    Base::Copy { source, depth } => {
                        if *depth == CopyDepth::Deep && keys.only_deletions {
                            keys.only_deletions = self
                                .heap
                                .deep_copy_children_unchanged(&id, || budget.charge(1));
                        }
                        pending.push(source.clone());
                    }
                    Base::DecodedInput(path) => {
                        keys.only_deletions = false;
                        keys.inputs.insert(path.clone());
                    }
                    Base::Select { yes, no, .. } => {
                        keys.only_deletions = false;
                        layers.extend([yes, no]);
                    }
                    Base::Unknown(_, _) | Base::DecodedText { .. } => return None,
                }
            }
        }
        Some(keys)
    }
}

impl<'a> Collection<'a> {
    /// Printing and copying read the elements now.
    /// Range over a string slice instead binds slots as it reaches each index.
    pub(super) fn items(&self) -> Option<&'a [Value]> {
        match *self {
            Self::Sequence(sequence) => sequence.items(),
            Self::Strings { slice, heap } => {
                let ObjectData::Strings(slots) = &heap.borrowed_object(&slice.backing)?.data else {
                    return None;
                };
                slots.get(slice.start..slice.start.checked_add(slice.length)?)
            }
            Self::Runs(_) | Self::NilMap | Self::Map { .. } => None,
        }
    }
}

impl super::relationship::Derivation {
    /// The lists that make up this one, and whether it holds them in reverse.
    pub(super) fn list_parts(&self) -> Option<(&[Value], bool)> {
        let reversed = match self.operation {
            ValueOperation::SequenceParts(SequencePartsPreservation::AllSlices) => false,
            ValueOperation::SequenceParts(SequencePartsPreservation::Reversed) => true,
            _ => return None,
        };
        let parts = self.source.heap.collection(&self.source.value)?.items()?;
        Some((parts, reversed))
    }

    /// Whether the list holds an item however its choices fall. Only an empty list can be nil.
    pub(super) fn holds_an_item(&self) -> bool {
        let Some((parts, _)) = self.list_parts() else {
            return false;
        };
        let check = |heap: &HeapVersion, value: &Value| {
            Run::holds_an_item(heap, value).map_or_else(Bounds::unknown, Bounds::decided)
        };
        let mut remaining = super::MAX_SCALAR_DISPATCH_STATES;
        parts.iter().any(|part| {
            let part = FrozenValue::at(Rc::clone(&self.source.heap), part.clone());
            Run::order(&part, &mut remaining)
                .and_then(|order| Run::any(&order, check))
                .is_some_and(|bounds| bounds.must == Predicate::True)
        })
    }
}

impl Value {
    /// The first choice between whole lists that `known` leaves undecided on the taken path.
    /// Whether one item is there is no such choice: a fork for each would double the paths.
    pub(super) fn list_choice(
        &self,
        known: &impl Fn(&FrozenTest) -> Option<bool>,
    ) -> Option<&Rc<FrozenTest>> {
        let mut list = self;
        while let ValueNode::Select { decision, yes, no } = list.node.as_ref() {
            list = match known(decision) {
                Some(true) => yes,
                Some(false) => no,
                None => return (!decision.is_opaque_choice()).then_some(decision),
            };
        }
        None
    }

    fn runs(&self) -> Option<(&FrozenValue, &[Self], bool)> {
        let edit = self.operation_preimage()?;
        let (parts, reversed) = edit.list_parts()?;
        Some((&edit.source, parts, reversed))
    }

    pub(super) fn from_runs(parts: Vec<Self>, heap: &Heap) -> Self {
        Self::sequence_runs(parts, heap, SequencePartsPreservation::AllSlices)
    }

    pub(super) fn sequence_runs(
        parts: Vec<Self>,
        heap: &Heap,
        order: SequencePartsPreservation,
    ) -> Self {
        // Go copies the items when it makes the list. `sortAlpha` sorts a `[]string` in place, so
        // a part that still named one would change with it.
        let copied = |part: &Self| match heap.version.collection(part) {
            Some(strings @ Collection::Strings { .. }) => strings
                .items()
                .map_or_else(|| part.clone(), |items| Self::sequence(items.to_vec())),
            _ => part.clone(),
        };
        let parts: Vec<_> = parts
            .into_iter()
            .map(|part| part.map_choices(copied))
            .collect();
        let aliases = super::heap::values_reach(&parts);
        Self::leaf(Datum::Unknown(super::UnknownValue {
            types: super::TypeCoverage::Sequence,
            aliases,
        }))
        .derived(
            heap.freeze(&Self::sequence(parts)),
            ValueOperation::SequenceParts(order),
        )
    }

    pub(super) fn edit_runs(&self) -> Vec<Self> {
        match self.runs() {
            Some((_, parts, false)) => parts.to_vec(),
            _ => vec![self.clone()],
        }
    }

    fn join_runs(&self, other: &Self) -> Option<Vec<Self>> {
        let shared = other.runs().is_some_and(|(_, parts, reversed)| {
            !reversed && (parts.first() == Some(self) || parts.last() == Some(self))
        });
        if self.runs().is_some() {
            return Some(if shared {
                vec![self.clone()]
            } else {
                self.edit_runs()
            });
        }
        let ValueNode::Leaf(Leaf {
            datum: Datum::Sequence(sequence),
            ..
        }) = self.node.as_ref()
        else {
            return None;
        };
        // A nil slice and an allocated empty slice print differently.
        if sequence.storage.as_ref()?.is_bytes() {
            return None;
        }
        if shared {
            return Some(vec![self.clone()]);
        }
        Some(
            sequence
                .items()?
                .iter()
                .map(|item| Self::sequence(vec![item.clone()]))
                .collect(),
        )
    }

    pub(super) fn is_assembled_sequence(&self) -> bool {
        matches!(
            self.node.as_ref(),
            ValueNode::Leaf(Leaf {
                datum: Datum::Sequence(_),
                ..
            })
        ) || self.runs().is_some()
    }

    fn shared_ends(left: &[Self], right: &[Self]) -> (usize, usize) {
        let prefix = left.iter().zip(right).take_while(|(a, b)| a == b).count();
        let suffix = left
            .iter()
            .rev()
            .zip(right.iter().rev())
            .take(left.len().min(right.len()) - prefix)
            .take_while(|(a, b)| a == b)
            .count();
        (prefix, suffix)
    }

    /// The rest of a range may run any number of times. Preserve what both
    /// iterations already share, including the first member of a growing list.
    pub(super) fn widen_sequence(
        &self,
        after: &Self,
        heap: &Heap,
        gap: impl FnOnce() -> Self,
    ) -> Option<Self> {
        if let Some((prefix, _, suffix)) = self.gap_between_ends(after) {
            let mut parts = prefix.to_vec();
            parts.push(gap());
            parts.extend_from_slice(suffix);
            return Some(Self::from_runs(parts, heap));
        }
        let mut parts = self.join_runs(after)?;
        let other = after.join_runs(self)?;
        let (prefix, suffix) = Self::shared_ends(&parts, &other);
        parts.splice(prefix..parts.len() - suffix, [gap()]);
        Some(Self::from_runs(parts, heap))
    }

    /// A summary can absorb only edits between the same two fixed ends.
    /// Concat may retain the entire previous value as a single run.
    pub(super) fn covering_gap(&self, after: &Self) -> Option<&Self> {
        self.gap_between_ends(after).map(|(_, gap, _)| gap)
    }

    fn gap_between_ends(&self, after: &Self) -> Option<(&[Self], &Self, &[Self])> {
        let (_, parts, false) = self.runs()? else {
            return None;
        };
        let (_, next, false) = after.runs()? else {
            return None;
        };
        for (index, part) in parts.iter().enumerate() {
            if !matches!(
                part.node.as_ref(),
                ValueNode::Leaf(Leaf {
                    datum: Datum::Unknown(super::UnknownValue {
                        types: super::TypeCoverage::Sequence,
                        ..
                    }),
                    origin: super::Origin {
                        derivation,
                        identity: None,
                        ..
                    },
                }) if derivation.as_deref().is_none_or(
                    |known| matches!(known.operation, ValueOperation::Summarized(_))
                )
            ) {
                continue;
            }
            let (prefix, rest) = parts.split_at_checked(index)?;
            let (gap, suffix) = rest.split_first()?;
            if next
                .strip_prefix(prefix)
                .is_some_and(|tail| tail.ends_with(suffix))
                || suffix.is_empty() && next.first() == Some(self)
                || prefix.is_empty() && next.last() == Some(self)
            {
                return Some((prefix, gap, suffix));
            }
        }
        None
    }

    pub(super) fn join_sequences(
        decision: &Rc<FrozenTest>,
        yes: &Self,
        no: &Self,
        heap: &Heap,
    ) -> Option<Self> {
        let left = yes.join_runs(no)?;
        if yes == no {
            return Some(yes.clone());
        }
        let right = no.join_runs(yes)?;
        let (prefix, suffix) = Self::shared_ends(&left, &right);
        let mut parts = left.get(..prefix)?.to_vec();
        let (left, tail) = left.split_at_checked(left.len() - suffix)?;
        let left = left.get(prefix..)?;
        let right = right.get(prefix..right.len() - suffix)?;
        let select = |a, b| Self::select(Rc::clone(decision), a, b);
        if left.len() == right.len() {
            parts.extend(
                left.iter()
                    .zip(right)
                    .map(|(a, b)| select(a.clone(), b.clone())),
            );
        } else {
            // One decision guards the entire change in length, including
            // all the members contributed by a range of unknown size.
            let middle = |runs: &[Self]| match runs {
                [] => Self::sequence(Vec::new()),
                [run] => run.clone(),
                _ => Self::from_runs(runs.to_vec(), heap),
            };
            parts.push(select(middle(left), middle(right)));
        }
        parts.extend_from_slice(tail);
        Some(Self::from_runs(parts, heap))
    }
}

fn charge_run(value: &Value, remaining: &mut usize) -> Option<()> {
    let Some(next) = remaining.checked_sub(1) else {
        crate::losses::record_with(crate::losses::lost!(PlacementBudget, PlacementWork), || {
            value.inputs()
        });
        return None;
    };
    *remaining = next;
    Some(())
}

/// Ordered reads retain every occurrence, even when two positions share a run.
impl HeapVersion {
    pub(super) fn walk_runs(
        &self,
        value: &Value,
        remaining: &mut usize,
        mut visit: impl FnMut(&Value, &[DecisionEdge], bool) -> Option<()>,
    ) -> Option<()> {
        let mut pending = vec![(value, self, Vec::new(), false)];
        while let Some((value, heap, guard, reversed)) = pending.pop() {
            charge_run(value, remaining)?;
            if let ValueNode::Select { decision, yes, no } = value.node.as_ref() {
                if let Some(pair) = paired_items(heap, decision, yes, no) {
                    visit(&pair, &guard, reversed)?;
                    continue;
                }
                for (taken, arm) in [(false, no), (true, yes)] {
                    let mut edges = guard.clone();
                    edges.push(DecisionEdge {
                        test: Rc::clone(decision),
                        taken,
                    });
                    pending.push((arm, heap, edges, reversed));
                }
            } else if let Some((source, parts, flip)) = value.runs() {
                let reversed = reversed ^ flip;
                let children = parts
                    .iter()
                    .map(|part| (part, source.heap.as_ref(), guard.clone(), reversed));
                if reversed {
                    pending.extend(children);
                } else {
                    pending.extend(children.rev());
                }
            } else {
                visit(value, &guard, reversed)?;
            }
        }
        Some(())
    }
}

fn paired_items(
    heap: &HeapVersion,
    decision: &Rc<FrozenTest>,
    yes: &Value,
    no: &Value,
) -> Option<Value> {
    let left = heap.collection(yes)?.items()?;
    let right = heap.collection(no)?.items()?;
    if left.len() != right.len() {
        return None;
    }
    let items = left
        .iter()
        .zip(right)
        .map(|(a, b)| Value::select(Rc::clone(decision), a.clone(), b.clone()));
    Some(Value::sequence(items.collect()))
}

/// One query's postorder. Child indices always precede their parent. Repeating
/// an edge cannot change an existential fact, but ordered readers keep it.
enum Run<'a> {
    Choice(&'a Rc<FrozenTest>, usize, usize),
    Parts(Vec<usize>),
    Slice(&'a HeapVersion, &'a Value),
}

impl<'a> Run<'a> {
    fn order(root: &'a FrozenValue, remaining: &mut usize) -> Option<Vec<Self>> {
        let key =
            |value: &Value, heap: &HeapVersion| (Rc::as_ptr(&value.node), std::ptr::from_ref(heap));
        let mut order = Vec::new();
        let mut indices = AHashMap::new();
        let mut stack = vec![(&root.value, root.heap.as_ref(), false)];
        while let Some((value, heap, expanded)) = stack.pop() {
            let id = key(value, heap);
            if indices.contains_key(&id) {
                continue;
            }
            if !expanded {
                charge_run(value, remaining)?;
            }
            let run = if let ValueNode::Select { decision, yes, no } = value.node.as_ref() {
                if !expanded {
                    stack.extend([(value, heap, true), (yes, heap, false), (no, heap, false)]);
                    continue;
                }
                Self::Choice(
                    decision,
                    *indices.get(&key(yes, heap))?,
                    *indices.get(&key(no, heap))?,
                )
            } else if let Some((source, parts, _)) = value.runs() {
                let snapshot = source.heap.as_ref();
                if !expanded {
                    stack.push((value, heap, true));
                    stack.extend(parts.iter().map(|part| (part, snapshot, false)));
                    continue;
                }
                let mut seen = AHashSet::new();
                let mut children = Vec::new();
                for part in parts {
                    let child = *indices.get(&key(part, snapshot))?;
                    if seen.insert(child) {
                        children.push(child);
                    }
                }
                Self::Parts(children)
            } else {
                Self::Slice(heap, value)
            };
            indices.insert(id, order.len());
            order.push(run);
        }
        Some(order)
    }

    fn any(
        order: &[Self],
        mut check: impl FnMut(&HeapVersion, &Value) -> Bounds,
    ) -> Option<Bounds> {
        let mut facts = Vec::<Bounds>::with_capacity(order.len());
        for node in order {
            let fact = match node {
                Self::Choice(test, yes, no) => {
                    Bounds::select(test, facts.get(*yes)?.clone(), facts.get(*no)?.clone())
                }
                Self::Parts(children) => Bounds::any(
                    children
                        .iter()
                        .map(|&i| facts.get(i).cloned())
                        .collect::<Option<_>>()?,
                ),
                Self::Slice(heap, value) => check(heap, value),
            };
            facts.push(Bounds {
                must: fact.must.normalize_boolean(),
                may: fact.may.normalize_boolean(),
            });
        }
        facts.pop()
    }

    fn nonempty(heap: &HeapVersion, value: &Value) -> Bounds {
        if let Some(path) = value.identity() {
            return Bounds::exact(Predicate::from(Guard::Truthy { path: path.clone() }));
        }
        let Some(holds) = Self::holds_an_item(heap, value) else {
            crate::losses::record_with(crate::losses::lost!(flat SequenceEdit), || value.inputs());
            return Bounds::unknown();
        };
        Bounds::decided(holds)
    }

    fn holds_an_item(heap: &HeapVersion, value: &Value) -> Option<bool> {
        match heap.collection(value)? {
            Collection::Sequence(list) => Some(list.length != 0),
            Collection::Strings { slice, heap: _ } => Some(slice.length != 0),
            Collection::Runs(_) | Collection::NilMap | Collection::Map { .. } => None,
        }
    }

    fn sources(
        order: &[Self],
        arena: &super::Arena,
        mut visit: impl FnMut(&ValuesPath, bool, Predicate),
    ) -> Option<()> {
        use super::guard::RuntimeGuard;

        // Join before projection. Both arms can reach the same slice even
        // when neither arm alone has a sufficient input predicate.
        let mut incoming = vec![RuntimeGuard::False; order.len()];
        *incoming.last_mut()? = RuntimeGuard::True;
        for (index, node) in order.iter().enumerate().rev() {
            let reach = incoming.get(index)?.clone();
            let mut include = |child: usize, guard: &RuntimeGuard| {
                let prior = incoming.get_mut(child)?;
                *prior = arena.union_runtime_guards(prior, guard);
                Some(())
            };
            match node {
                Self::Choice(test, yes, no) => {
                    for (child, taken) in [(*yes, true), (*no, false)] {
                        let edge = DecisionEdge {
                            test: Rc::clone(test),
                            taken,
                        };
                        include(child, &arena.conjoin_edge(&reach, &edge))?;
                    }
                }
                Self::Parts(children) => {
                    for &child in children {
                        include(child, &reach)?;
                    }
                }
                Self::Slice(heap, value) => {
                    let reach = arena.budget_test(reach).when_true.clone();
                    if let Some(path) = value.identity() {
                        visit(path, true, reach);
                    } else if let Some(Collection::Sequence(list)) = heap.collection(value) {
                        if list.storage.as_ref().is_some_and(|s| s.is_bytes()) {
                            return None;
                        }
                        for item in list.items()? {
                            if let Some(path) = item.identity() {
                                visit(path, false, reach.clone());
                            }
                        }
                    }
                }
            }
        }
        Some(())
    }
}

impl FrozenValue {
    pub(super) fn sequence_checks(
        &self,
        remaining: &mut usize,
        visit: impl FnMut(&ValuesPath, bool, Predicate),
    ) -> Option<Bounds> {
        let order = Run::order(self, remaining)?;
        let arena = self.heap.arena.upgrade()?;
        Run::sources(&order, &arena, visit)?;
        Run::any(&order, Run::nonempty)
    }

    pub(super) fn sequence_test(
        &self,
        state: &State,
        remaining: &mut usize,
        check: impl FnMut(&HeapVersion, &Value) -> Bounds,
    ) -> Option<Rc<FrozenTest>> {
        let order = Run::order(self, remaining)?;
        let bounds = Run::any(&order, check)?;
        bounds_decision(state, bounds)
    }

    /// Nonemptiness of any collection (sequence, runs, string slice, or map) at its frozen heap.
    ///
    /// Explicit map slots, including conditional writes, combine with remainder truth computed
    /// without the keys those explicit slots shadow.
    pub(super) fn nonempty(&self, state: &State, remaining: &mut usize) -> Option<Rc<FrozenTest>> {
        match self.heap.collection(&self.value)? {
            Collection::Runs(_) | Collection::Sequence(_) => {
                self.sequence_test(state, remaining, Run::nonempty)
            }
            Collection::Strings { slice, heap: _ } => Some(state.constant_test(slice.length != 0)),
            Collection::NilMap => Some(state.constant_test(false)),
            Collection::Map { view, .. } => match view {
                super::MapType::Capabilities
                | super::MapType::KubeVersion
                | super::MapType::Semver => Some(state.constant_test(true)),
                super::MapType::ApiVersions => None,
                super::MapType::Interface
                | super::MapType::String
                | super::MapType::Values
                | super::MapType::Files => {
                    let mut walk = MapTruth {
                        active: state.heap.arena.path_guard(&state.active),
                        remaining,
                        memo: AHashMap::new(),
                    };
                    let bounds = walk.value(self, &BTreeSet::new(), true, 0)?;
                    let decision = bounds_decision(state, bounds)?;
                    (decision.coverage != Coverage::Partial).then_some(decision)
                }
            },
        }
    }

    pub(super) fn guarded_items(&self, state: &State) -> Option<Vec<SequenceItem>> {
        self.guarded_parts(state, &|_, _| None)
    }

    /// The items in order. `rest` stands for a part whose items are not listed, with the test
    /// that the part holds any. It learns whether the part stands reversed.
    pub(super) fn guarded_parts(
        &self,
        state: &State,
        rest: &dyn Fn(&Value, bool) -> Option<UnlistedSequencePart>,
    ) -> Option<Vec<SequenceItem>> {
        let active = state.heap.arena.path_guard(&state.active);
        let mut result = Vec::new();
        let mut remaining = super::MAX_SCALAR_DISPATCH_STATES;
        self.heap
            .walk_runs(&self.value, &mut remaining, |value, guard, reversed| {
                let present = if guard.is_empty() {
                    None
                } else {
                    let arena = &state.heap.arena;
                    let test = match guard {
                        [edge] if edge.taken => Rc::clone(&edge.test),
                        _ => arena.budget_test(arena.runtime_path(guard)),
                    };
                    match active.implies_test(&test) {
                        Some(false) => return Some(()),
                        Some(true) => None,
                        None => Some(test),
                    }
                };
                let listed = self.heap.collection(value);
                let Some(items) = listed.as_ref().and_then(Collection::items) else {
                    let (held, value) = rest(value, reversed)?;
                    let present = match present {
                        Some(present) => {
                            let empty = state.test(&Value::literal(GuardValue::Bool(false)));
                            Some(state.heap.arena.choose_test(present, held, empty))
                        }
                        None => Some(held),
                    };
                    result.push(SequenceItem { present, value });
                    return Some(());
                };
                if result.len().checked_add(items.len())? > super::MAX_SCALAR_DISPATCH_STATES {
                    crate::losses::record_with(crate::losses::lost!(flat SequenceEdit), || {
                        self.inputs()
                    });
                    return None;
                }
                let values = items.iter().map(|item| SequenceItem {
                    present: present.clone(),
                    value: state.consumed(item),
                });
                if reversed {
                    result.extend(values.rev());
                } else {
                    result.extend(values);
                }
                Some(())
            })?;
        Some(result)
    }
}

type UnlistedSequencePart = (Rc<FrozenTest>, Value);

pub(super) struct SequenceItem {
    pub(super) present: Option<Rc<FrozenTest>>,
    pub(super) value: Value,
}

/// The test at position i says that more than i items have survived.
/// An optional item shifts these tests by one on its own arm.
#[derive(Default)]
pub(super) struct Rank {
    fixed: usize,
    extra: Vec<Rc<FrozenTest>>,
}

impl Rank {
    pub(super) fn include(&mut self, state: &State, present: Option<&Rc<FrozenTest>>) {
        let Some(test) = present else {
            self.fixed += 1;
            return;
        };
        let mut previous = state.test(&Value::literal(GuardValue::Bool(true)));
        self.extra
            .push(state.test(&Value::literal(GuardValue::Bool(false))));
        for threshold in &mut self.extra {
            let next =
                state
                    .heap
                    .arena
                    .choose_test(Rc::clone(test), previous, Rc::clone(threshold));
            previous = std::mem::replace(threshold, next);
        }
    }

    pub(super) fn contains(&self, state: &State, index: usize) -> Rc<FrozenTest> {
        index
            .checked_sub(self.fixed)
            .and_then(|i| self.extra.get(i))
            .cloned()
            .unwrap_or_else(|| state.test(&Value::literal(GuardValue::Bool(index < self.fixed))))
    }

    pub(super) fn value(&self) -> Value {
        let mut value = position(self.fixed + self.extra.len());
        for (i, threshold) in self.extra.iter().enumerate().rev() {
            value = Value::select(Rc::clone(threshold), value, position(self.fixed + i));
        }
        value
    }
}

pub(super) fn position(index: usize) -> Value {
    i64::try_from(index).map_or_else(
        |_| Value::unknown(),
        |index| Value::literal(GuardValue::Int(index)),
    )
}

const MAX_MAP_TRUTH_DEPTH: usize = 32;
const MAX_EXCLUDED_TRUTH_KEYS: usize = 32;

fn bounds_decision(state: &State, bounds: Bounds) -> Option<Rc<FrozenTest>> {
    let Bounds { must, may } = bounds;
    if must.contains_approximation() || may.contains_approximation() {
        return None;
    }
    let arena = &state.heap.arena;
    if must == may {
        return Some(arena.decision(must.clone(), must.negated(), Coverage::Exact));
    }
    let memo = &arena.predicate_memo;
    let when_true = memo.normalize(must);
    let when_false = memo.normalize(memo.normalize(may).negated());
    if when_true.contains_approximation() || when_false.contains_approximation() {
        return None;
    }
    let coverage = if when_true == Predicate::False && when_false == Predicate::False {
        Coverage::Partial
    } else if memo.normalize(Predicate::Or(vec![when_true.clone(), when_false.clone()]))
        == Predicate::True
    {
        Coverage::Exact
    } else {
        Coverage::CertifiedPartial
    };
    Some(arena.decision(when_true, when_false, coverage))
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct MapTruthKey {
    heap_id: u64,
    node: *const ValueNode,
    include_nil: bool,
}

struct MapTruth<'a> {
    active: super::guard::RuntimeGuard,
    remaining: &'a mut usize,
    memo: AHashMap<MapTruthKey, Bounds>,
}

impl MapTruth<'_> {
    fn charge(&mut self) -> bool {
        let Some(next) = self.remaining.checked_sub(1) else {
            return false;
        };
        *self.remaining = next;
        true
    }

    fn choose(
        &mut self,
        decision: &FrozenTest,
        yes: impl FnOnce(&mut Self) -> Option<Bounds>,
        no: impl FnOnce(&mut Self) -> Option<Bounds>,
    ) -> Option<Bounds> {
        match self.active.implies_test(decision) {
            Some(true) => yes(self),
            Some(false) => no(self),
            None => Some(Bounds::select(decision, yes(self)?, no(self)?)),
        }
    }

    fn value(
        &mut self,
        source: &FrozenValue,
        excluded: &BTreeSet<String>,
        include_nil: bool,
        depth: usize,
    ) -> Option<Bounds> {
        if depth > MAX_MAP_TRUTH_DEPTH || !self.charge() {
            return None;
        }
        let key = MapTruthKey {
            heap_id: source.heap.id.ordinal,
            node: Rc::as_ptr(&source.value.node),
            include_nil,
        };
        if excluded.is_empty()
            && let Some(cached) = self.memo.get(&key)
        {
            return Some(cached.clone());
        }
        let bounds = if let ValueNode::Select { decision, yes, no } = source.value.node.as_ref() {
            let eval = |walk: &mut Self, arm: &Value| {
                walk.value(
                    &FrozenValue::at(Rc::clone(&source.heap), arm.clone()),
                    excluded,
                    include_nil,
                    depth + 1,
                )
            };
            self.choose(decision, |walk| eval(walk, yes), |walk| eval(walk, no))?
        } else if let Some(plain) = plain_input(source) {
            match plain {
                PlainMap::Empty => Bounds::decided(false),
                PlainMap::Input(path) => input_nonempty(path, excluded, include_nil),
            }
        } else if let Some(id) = super::layers::source_object(source) {
            self.object(&source.heap, &id, excluded, include_nil, depth)?
        } else {
            Bounds::unknown()
        };
        let bounds = Bounds {
            must: bounds.must.normalize_boolean(),
            may: bounds.may.normalize_boolean(),
        };
        if excluded.is_empty() {
            self.memo.insert(key, bounds.clone());
        }
        Some(bounds)
    }

    fn object(
        &mut self,
        heap: &HeapVersion,
        id: &ObjectId,
        excluded: &BTreeSet<String>,
        include_nil: bool,
        depth: usize,
    ) -> Option<Bounds> {
        let Some(storage) = heap.borrowed_object(id) else {
            return Some(Bounds::unknown());
        };
        let ObjectData::Map { fields, remainder } = &storage.data else {
            return Some(Bounds::unknown());
        };
        if storage.multiplicity != Multiplicity::Singleton {
            return Some(Bounds::unknown());
        }
        if include_nil
            && fields
                .iter()
                .any(|(key, field)| !excluded.contains(key) && matches!(field, Field::Present(_)))
        {
            return Some(Bounds::decided(true));
        }
        let mut parts = Vec::new();
        let mut field_memo = AHashMap::new();
        for (key, field) in fields.iter() {
            if !excluded.contains(key)
                && push_bound(&mut parts, self.field(field, include_nil, &mut field_memo)?)
            {
                return Some(Bounds::decided(true));
            }
        }
        let rest = match remainder {
            Remainder::Closed => return Some(Bounds::any(parts)),
            Remainder::Open | Remainder::Unknown { .. } | Remainder::Decoded { .. } => {
                Bounds::unknown()
            }
            Remainder::Input => {
                let shadowed = extend_excluded(excluded, fields.keys());
                heap.input_paths
                    .get(id)
                    .map_or_else(Bounds::unknown, |path| {
                        input_nonempty(path, &shadowed, include_nil)
                    })
            }
            Remainder::Layered(layers) => {
                let shadowed = extend_excluded(excluded, fields.keys());
                self.layers(
                    layers,
                    heap.input_paths.get(id),
                    &shadowed,
                    include_nil,
                    depth + 1,
                )?
            }
        };
        if push_bound(&mut parts, rest) {
            return Some(Bounds::decided(true));
        }
        Some(Bounds::any(parts))
    }

    fn field(
        &mut self,
        field: &Field,
        include_nil: bool,
        memo: &mut AHashMap<*const Field, Bounds>,
    ) -> Option<Bounds> {
        match field {
            Field::Absent => Some(Bounds::decided(false)),
            Field::Unknown => Some(Bounds::unknown()),
            Field::Present(_) if include_nil => Some(Bounds::decided(true)),
            Field::Present(value) => self.non_nil(value, 0),
            Field::Select { decision, yes, no } => {
                let key = std::ptr::from_ref(field);
                if let Some(cached) = memo.get(&key) {
                    return Some(cached.clone());
                }
                if !self.charge() {
                    return None;
                }
                let result = match self.active.implies_test(decision) {
                    Some(true) => self.field(yes, include_nil, memo)?,
                    Some(false) => self.field(no, include_nil, memo)?,
                    None => Bounds::select(
                        decision,
                        self.field(yes, include_nil, memo)?,
                        self.field(no, include_nil, memo)?,
                    ),
                };
                memo.insert(key, result.clone());
                Some(result)
            }
        }
    }

    fn non_nil(&mut self, value: &Value, depth: usize) -> Option<Bounds> {
        use super::{TypeCoverage, UnknownValue};

        if depth > MAX_MAP_TRUTH_DEPTH || !self.charge() {
            return None;
        }
        match value.node.as_ref() {
            ValueNode::Select { decision, yes, no } => self.choose(
                decision,
                |walk| walk.non_nil(yes, depth + 1),
                |walk| walk.non_nil(no, depth + 1),
            ),
            // Go's mergo skips only untyped nil interface entries, never typed nil maps or slices.
            ValueNode::Leaf(Leaf { datum, origin }) => Some(match datum {
                Datum::Scalar {
                    go_type: ScalarType::Invalid | ScalarType::Nil,
                    ..
                } => Bounds::decided(false),
                Datum::Unknown(UnknownValue { types, .. }) => {
                    match (&origin.identity, origin.derivation.is_none(), types) {
                        (
                            Some(path),
                            true,
                            TypeCoverage::Unresolved
                            | TypeCoverage::Map(_)
                            | TypeCoverage::InputNonMap,
                        ) => Bounds::exact(super::kinds::input_nil_predicate(path).negated()),
                        (None, _, TypeCoverage::Map(_)) => Bounds::decided(true),
                        (_, _, TypeCoverage::Scalar(ScalarType::Invalid | ScalarType::Nil)) => {
                            Bounds::decided(false)
                        }
                        _ => Bounds::unknown(),
                    }
                }
                _ => Bounds::decided(true),
            }),
        }
    }

    fn layers(
        &mut self,
        layers: &super::layers::Layers,
        input_path: Option<&ValuesPath>,
        excluded: &BTreeSet<String>,
        include_nil: bool,
        depth: usize,
    ) -> Option<Bounds> {
        use super::layers::{Base, MergeLayer};

        if depth > MAX_MAP_TRUTH_DEPTH || !self.charge() {
            return None;
        }
        let base = match &layers.base {
            Base::Closed => Bounds::decided(false),
            Base::Unknown(_, _) | Base::DecodedText { .. } => Bounds::unknown(),
            Base::Select {
                decision, yes, no, ..
            } => self.choose(
                decision,
                |walk| walk.layers(yes, input_path, excluded, include_nil, depth + 1),
                |walk| walk.layers(no, input_path, excluded, include_nil, depth + 1),
            )?,
            Base::Input => input_path.map_or_else(Bounds::unknown, |path| {
                input_nonempty(path, excluded, include_nil)
            }),
            Base::DecodedInput(path) => input_nonempty(path, excluded, include_nil),
            Base::Copy { source, .. } => self.value(source, excluded, include_nil, depth + 1)?,
        };
        if layers.merges.is_empty() || (include_nil && base.must == Predicate::True) {
            return Some(base);
        }
        // Walk newest first so `survives` tracks whether later overwrite layers avoid nil.
        let mut survives = Some(Predicate::True);
        let mut parts = Vec::with_capacity(layers.merges.len() + 1);
        for MergeLayer {
            source,
            through: _,
            overwrite,
            explicit,
            guard,
        } in layers.key_layers().rev()
        {
            let layer_excluded = if excluded.is_empty() {
                Cow::Borrowed(explicit.as_ref())
            } else {
                extend_excluded(excluded, explicit.iter())
            };
            let contributes = self.value(
                source,
                &layer_excluded,
                *overwrite && include_nil,
                depth + 1,
            )?;
            let applied = self.guard_bounds(
                guard,
                with_survival(contributes, include_nil, survives.as_ref()),
            );
            if push_bound(&mut parts, applied) {
                return Some(Bounds::decided(true));
            }
            if !include_nil && *overwrite {
                let next = plain_input(source).map(|plain| match plain {
                    PlainMap::Empty => Predicate::True,
                    PlainMap::Input(path) => null_free_path(path),
                });
                survives = survives
                    .zip(next)
                    .map(|(acc, guard)| Predicate::all(vec![acc, guard]));
            }
        }
        push_bound(
            &mut parts,
            with_survival(base, include_nil, survives.as_ref()),
        );
        Some(Bounds::any(parts))
    }

    fn guard_bounds(&self, guard: &super::layers::Outcomes, inner: Bounds) -> Bounds {
        guard.iter().rev().fold(inner, |inner, (decision, taken)| {
            match self.active.implies_test(decision) {
                Some(outcome) if outcome == *taken => inner,
                Some(_) => Bounds::decided(false),
                None if *taken => Bounds::select(decision, inner, Bounds::decided(false)),
                None => Bounds::select(decision, Bounds::decided(false), inner),
            }
        })
    }
}

fn push_bound(parts: &mut Vec<Bounds>, bounds: Bounds) -> bool {
    if bounds.must == Predicate::True {
        return true;
    }
    if bounds.may != Predicate::False {
        parts.push(bounds);
    }
    false
}

fn extend_excluded<'a>(
    outer: &'a BTreeSet<String>,
    mut extra: impl Iterator<Item = &'a String>,
) -> Cow<'a, BTreeSet<String>> {
    let Some(first) = extra.next() else {
        return Cow::Borrowed(outer);
    };
    let mut set = outer.clone();
    set.insert(first.clone());
    set.extend(extra.cloned());
    Cow::Owned(set)
}

fn with_survival(mut bounds: Bounds, include_nil: bool, survives: Option<&Predicate>) -> Bounds {
    if !include_nil {
        bounds.must = survives.map_or(Predicate::False, |guard| {
            Predicate::all(vec![bounds.must, guard.clone()])
        });
    }
    bounds
}

/// A merge source or copied map that holds nothing or reads one input map unchanged.
enum PlainMap<'a> {
    Empty,
    Input(&'a ValuesPath),
}

fn plain_input(source: &FrozenValue) -> Option<PlainMap<'_>> {
    if let Some(id) = super::layers::source_object(source) {
        let storage = source.heap.borrowed_object(&id)?;
        let ObjectData::Map { fields, remainder } = &storage.data else {
            return None;
        };
        if !fields.is_empty() || storage.multiplicity != Multiplicity::Singleton {
            return None;
        }
        return match remainder {
            Remainder::Closed => Some(PlainMap::Empty),
            Remainder::Input => Some(PlainMap::Input(source.heap.input_paths.get(&id)?)),
            _ => None,
        };
    }
    if matches!(
        source.heap.collection(&source.value),
        Some(Collection::NilMap)
    ) || source.value.constant() == Some(&GuardValue::Null)
    {
        return Some(PlainMap::Empty);
    }
    let origin = super::layers::input_map_origin(&source.value)?;
    let path = origin.identity.as_ref()?;
    (origin.derivation.is_none() && !source.heap.unindexed_input_members_may_be_written(path))
        .then_some(PlainMap::Input(path))
}

fn object_values(path: &ValuesPath, values: ValuePattern) -> Predicate {
    Predicate::from(Guard::MatchesValue {
        path: path.clone(),
        pattern: ValuePattern::Object {
            keys: Box::new(ValuePattern::Any),
            values: Box::new(values),
        }
        .into(),
    })
}

fn input_map_truth(path: &ValuesPath, include_nil: bool) -> Predicate {
    let nonempty = Predicate::from(Guard::Truthy { path: path.clone() });
    if include_nil {
        nonempty
    } else {
        Predicate::all(vec![
            nonempty,
            object_values(path, ValuePattern::Null).negated(),
        ])
    }
}

fn null_free_path(path: &ValuesPath) -> Predicate {
    Predicate::Or(vec![
        Predicate::from(Guard::TypeIs {
            path: path.clone(),
            schema_type: "object".to_owned(),
        })
        .negated(),
        object_values(path, ValuePattern::Not(Box::new(ValuePattern::Null))),
    ])
}

fn input_nonempty(path: &ValuesPath, excluded: &BTreeSet<String>, include_nil: bool) -> Bounds {
    if excluded.is_empty() {
        return Bounds::exact(input_map_truth(path, include_nil));
    }
    if excluded.len() > MAX_EXCLUDED_TRUTH_KEYS {
        return Bounds {
            must: Predicate::False,
            may: input_map_truth(path, include_nil),
        };
    }
    let unshadowed = filtered_nonempty(path, excluded);
    if include_nil {
        Bounds::exact(unshadowed)
    } else {
        Bounds {
            must: Predicate::all(vec![unshadowed.clone(), null_free_path(path)]),
            may: Predicate::all(vec![unshadowed, input_map_truth(path, false)]),
        }
    }
}
