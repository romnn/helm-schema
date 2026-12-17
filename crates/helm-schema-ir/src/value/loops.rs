//! The carried state of a range transfer (ADR 0072 §6): whether the state one pass of a body
//! ends in stays inside the state it started from, and the join that summarizes both.
//!
//! Coverage compares the states the next iteration would start from, not the operations that
//! produced them: every carried object's storage (fields, slots, remainder, installs) by
//! identity, every outer binding the body can still see, and the analysis validity. The
//! persistent stores' diff only finds the objects whose storage may differ; no body text is
//! inspected. A join only raises carried locations: it records no read and no other fact.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use helm_schema_core::{Predicate, ValuesPath};

use super::work::WorkBudget;
use super::{
    Field, FrozenValue, ObjectData, ObjectId, ObjectVersion, Reach, State, Value, ValueNode,
};
use crate::losses::lost;

/// The passes after which a transfer stops refining one key at a time and widens whole objects
/// (ADR 0072 §10: the bound widens only the loop's carried locations).
pub(super) const MAX_LOOP_PASSES: usize = 4;

/// Work reading one carried object's provenance may take; a read that exhausts it proves no
/// coverage, so the location widens.
const MAX_COVERAGE_WORK: usize = 1 << 16;

/// How far a join raises the locations a pass left uncovered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Widening {
    /// A changed field of an exact map becomes a summary of both values (keeping both arms'
    /// carried aliases); a changed key set, slot, or remainder widens the whole object.
    Fields,
    /// Every uncovered object widens whole (the pass bound).
    Objects,
    /// Every uncovered location becomes the top summary, which covers every later value; each
    /// pass then tops a location not topped before, so the transfer terminates.
    Top,
}

/// The outer state a range body can reach: the frames that outlive an iteration, and the names
/// each iteration declares afresh. A binding an inner frame or a fresh declaration shadows can be
/// neither read nor written by the body, so it is not carried; neither is an outer dot, which the
/// iteration's member shadows.
#[derive(Clone, Copy)]
pub(super) struct CarriedScope<'a> {
    pub(super) frames: usize,
    pub(super) rebound: &'a BTreeSet<String>,
}

/// A start state of the Rest passes, raised by the joins of the passes run from it.
pub(super) struct Carried {
    pub(super) state: State,
    validity_top: bool,
}

impl Carried {
    pub(super) fn new(state: State) -> Self {
        Self {
            state,
            validity_top: false,
        }
    }

    /// Whether `end`, reached by one pass from this start, stays inside it.
    pub(super) fn covers(&self, end: &State, scope: CarriedScope<'_>) -> bool {
        uncovered(&self.state, end, scope, true, self.validity_top).is_empty()
    }

    /// Joins `end` into this start: every location `end` leaves uncovered rises to a summary of
    /// both states (ADR 0072 §6), retaining observations independently of that join.
    pub(super) fn widen(&mut self, end: &State, scope: CarriedScope<'_>, widening: Widening) {
        let uncovered = uncovered(&self.state, end, scope, false, self.validity_top);
        self.state.retain_loop_facts(end);
        let state = &mut self.state;
        let top = widening == Widening::Top;
        let mut validity_top = self.validity_top;
        for location in uncovered {
            match location {
                Uncovered::Fields { object, keys } if widening == Widening::Fields => {
                    for key in keys {
                        let before = state.heap.version.field(&object, &key);
                        let after = end.heap.version.field(&object, &key);
                        let mut inputs = field_inputs(state, &before);
                        inputs.extend(field_inputs(end, &after));
                        let before_values = field_values(&before);
                        let after_values = field_values(&after);
                        let aliases = super::heap::values_reach(&before_values).union(
                            &carried_reach(state, end, &super::heap::values_reach(&after_values)),
                        );
                        let summary = summary_value(inputs, aliases);
                        state.heap.write(&object, &key, Field::Present(summary));
                    }
                }
                Uncovered::Fields { object, keys: _ } | Uncovered::Object(object) => {
                    widen_object(state, end, &object, top);
                }
                Uncovered::Binding { frame, name } => {
                    let before = state.frames.get(frame).and_then(|f| f.bindings.get(&name));
                    let after = end.frames.get(frame).and_then(|f| f.bindings.get(&name));
                    let summary =
                        summary(state, before, end, after, top, widening == Widening::Fields);
                    if let Some(target) = state.frames.get_mut(frame) {
                        Rc::make_mut(target).bindings.insert(name, summary);
                    }
                }
                Uncovered::Validity => {
                    // The atoms a pass states join the start, each scoped by its own reach. At
                    // Top the chains stop being compared, so fresh atoms cannot extend the
                    // ladder; every later pass still states its own on its exits. Facts after the
                    // loop keep exactly the atoms their passes stated (ADR 0072 §10).
                    if top && !validity_top {
                        let _bound = tracing::debug_span!(
                            target: "helm_schema_ir::counters", "loop_assumption_top"
                        )
                        .entered();
                        validity_top = true;
                    }
                    state.validity = state
                        .heap
                        .arena
                        .join_validity(&state.validity, &end.validity);
                }
            }
        }
        self.validity_top = validity_top;
    }
}

/// Whether `end`, a state a pass from `start` reached, stays inside `start`: every carried object
/// and visible outer binding holds what `start` holds or what a summary there covers, and the
/// pass assumed nothing `start` does not.
pub(super) fn covers(start: &State, end: &State, scope: CarriedScope<'_>) -> bool {
    uncovered(start, end, scope, true, false).is_empty()
}

/// A carried location whose value at a pass's end the start does not cover.
enum Uncovered {
    /// Present fields of an exact map, none aliasing storage.
    Fields {
        object: ObjectId,
        keys: Vec<String>,
    },
    Object(ObjectId),
    Binding {
        frame: usize,
        name: String,
    },
    /// The pass stated validity atoms the start does not hold.
    Validity,
}

/// The locations `end` leaves uncovered; with `first`, stops at the first one.
fn uncovered(
    start: &State,
    end: &State,
    scope: CarriedScope<'_>,
    first: bool,
    validity_top: bool,
) -> Vec<Uncovered> {
    let mut found = Vec::new();
    if !validity_top
        && !start
            .heap
            .arena
            .validity_holds(&start.validity, &end.validity)
    {
        found.push(Uncovered::Validity);
        if first {
            return found;
        }
    }
    // Innermost frame first: a name is visible in the outermost frame not shadowed by a fresh
    // declaration of the iteration or by a frame inside it.
    let mut shadowed = scope.rebound.iter().collect::<BTreeSet<_>>();
    let frames = start
        .frames
        .iter()
        .zip(&end.frames)
        .take(scope.frames)
        .enumerate()
        .collect::<Vec<_>>();
    for (index, (before, after)) in frames.into_iter().rev() {
        let names = before
            .bindings
            .keys()
            .chain(after.bindings.keys())
            .collect::<BTreeSet<_>>();
        for name in names {
            if !shadowed.insert(name) || Rc::ptr_eq(before, after) {
                continue;
            }
            if !value_covers(
                start,
                before.bindings.get(name),
                end,
                after.bindings.get(name),
            ) {
                found.push(Uncovered::Binding {
                    frame: index,
                    name: name.clone(),
                });
                if first {
                    return found;
                }
            }
        }
    }
    for object in changed_objects(start, end) {
        if let Some(location) = object_uncovered(start, end, object) {
            found.push(location);
            if first {
                return found;
            }
        }
    }
    found
}

/// The carried objects whose storage may differ between `start` and `end`: those whose identity
/// or contents the persistent stores do not share, and every object after an unknown write
/// changed the epoch. Carried objects exist at the start or are input maps, whose identity
/// outlives the pass that first read them; objects the pass allocated are reached only through a
/// carried location.
fn changed_objects(start: &State, end: &State) -> BTreeSet<ObjectId> {
    let start_version = &start.heap.version;
    let end_version = &end.heap.version;
    super::heap_store::Store::differing(&start_version.store, &end_version.store)
        .into_iter()
        .filter(|object| {
            start_version.has_allocated_object(object)
                || end_version.input_paths.get(object).is_some()
        })
        .cloned()
        .collect()
}

/// How `end` leaves `object` uncovered, if it does.
fn object_uncovered(start: &State, end: &State, object: ObjectId) -> Option<Uncovered> {
    let before = start.heap.version.object(&object);
    if let Some(before) = &before
        && let ObjectData::Widened {
            inputs,
            reachable: _,
        } = &before.data
        && inputs.contains(&ValuesPath::default())
    {
        // The top summary covers every storage.
        return None;
    }
    let after = end.heap.version.object(&object);
    let (before, after) = match (before, after) {
        (None, None) => return None,
        (None, Some(_)) => {
            // Materialize the entry's actual remainder, including inherited merge layers.
            // The arena gives this input the same identity in both versions.
            let Some(path) = end.heap.version.input_paths.get(&object) else {
                return Some(Uncovered::Object(object));
            };
            let mut baseline = start.clone();
            baseline.input_object(path);
            return object_uncovered(&baseline, end, object);
        }
        (Some(_), None) => return Some(Uncovered::Object(object)),
        (Some(before), Some(after)) => (before, after),
    };
    if Rc::ptr_eq(&before, &after) || before.data == after.data {
        return None;
    }
    match (&before.data, &after.data) {
        // A summary covers later contents that depend on its inputs and reference only what it
        // may reference.
        (ObjectData::Widened { inputs, reachable }, _) => (object_inputs(end, &object, &after)
            .is_none_or(|after_inputs| !after_inputs.is_subset(inputs))
            || !reach_covers(
                reachable,
                &carried_reach(start, end, &super::heap::data_reach(&after.data)),
            ))
        .then_some(Uncovered::Object(object)),
        (
            ObjectData::Map {
                fields: before_fields,
                remainder: before_remainder,
            },
            ObjectData::Map {
                fields: after_fields,
                remainder: after_remainder,
            },
        ) if before_remainder == after_remainder => {
            let keys = before_fields
                .keys()
                .chain(after_fields.keys())
                .collect::<BTreeSet<_>>();
            let mut changed = Vec::new();
            for key in keys {
                match (before_fields.get(key), after_fields.get(key)) {
                    (Some(before_field), Some(after_field)) => {
                        if field_covers(start, before_field, end, after_field) {
                            continue;
                        }
                        match (before_field, after_field) {
                            (Field::Present(_), Field::Present(_)) => {
                                changed.push(key.clone());
                            }
                            _ => return Some(Uncovered::Object(object)),
                        }
                    }
                    (None, None) => {}
                    (Some(_), None) | (None, Some(_)) => return Some(Uncovered::Object(object)),
                }
            }
            (!changed.is_empty()).then_some(Uncovered::Fields {
                object,
                keys: changed,
            })
        }
        (
            ObjectData::Map {
                fields: _,
                remainder: _,
            }
            | ObjectData::Strings(_)
            | ObjectData::Opaque { reachable: _ },
            _,
        ) => Some(Uncovered::Object(object)),
    }
}

/// Projects a reach from `end` onto carried objects (those present in `start` or backed by
/// an input path) and input prefixes, expanding any object allocated freshly during the pass
/// through what it transitively reaches in `end`.
fn carried_reach(start: &State, end: &State, reach: &Reach) -> Reach {
    let Reach::Bounded(set) = reach else {
        return Reach::Top;
    };
    let mut objects = BTreeSet::new();
    let mut inputs = set.inputs.clone();
    let mut pending: Vec<ObjectId> = set.objects.iter().cloned().collect();
    let mut seen = BTreeSet::new();
    while let Some(id) = pending.pop() {
        if !seen.insert(id.clone()) {
            continue;
        }
        if start.heap.version.has_allocated_object(&id)
            || end.heap.version.input_paths.get(&id).is_some()
        {
            objects.insert(id);
            continue;
        }
        let Some(object) = end.heap.version.object(&id) else {
            continue;
        };
        match super::heap::data_reach(&object.data) {
            Reach::Top => return Reach::Top,
            Reach::Bounded(inner) => {
                pending.extend(inner.objects.iter().cloned());
                inputs.extend(inner.inputs.iter().cloned());
            }
        }
    }
    Reach::bounded(objects, inputs)
}

fn reach_covers(have: &Reach, needed: &Reach) -> bool {
    match (have, needed) {
        (Reach::Top, _) => true,
        (Reach::Bounded(_), Reach::Top) => false,
        (Reach::Bounded(have), Reach::Bounded(needed)) => {
            needed.objects.is_subset(&have.objects)
                && needed
                    .inputs
                    .iter()
                    .all(|prefix| super::heap::prefix_covered(&have.inputs, prefix))
        }
    }
}

/// Raises `object` in `state` to a widened map over both states' contents; `top`, or contents
/// whose inputs exceed the allowance, add the root path, so the result covers every later
/// storage.
fn widen_object(state: &mut State, end: &State, object: &ObjectId, top: bool) {
    if !state.heap.version.has_allocated_object(object)
        && let Some(path) = end.heap.version.input_paths.get(object).cloned()
    {
        // An input map the pass read first starts from the map the input holds.
        state.input_object(&path);
    }
    let Some(before) = state.heap.version.object(object) else {
        return;
    };
    let mut inputs = object_inputs(state, object, &before)
        .unwrap_or_else(|| BTreeSet::from([ValuesPath::default()]));
    let mut reachable = super::heap::data_reach(&before.data);
    if let Some(after) = end.heap.version.object(object) {
        inputs.extend(
            object_inputs(end, object, &after)
                .unwrap_or_else(|| BTreeSet::from([ValuesPath::default()])),
        );
        reachable = reachable.union(&carried_reach(
            state,
            end,
            &super::heap::data_reach(&after.data),
        ));
    }
    if top {
        inputs.insert(ValuesPath::default());
        reachable = super::Reach::Top;
    }
    // The join abstracts the state; it is not a read of the program, so it records none.
    let revision = state.heap.arena.snapshot();
    state.heap.install(
        object.clone(),
        ObjectVersion {
            revision,
            multiplicity: before.multiplicity,
            data: ObjectData::Widened {
                inputs: Rc::new(inputs),
                reachable,
            },
        },
    );
}

/// Every input `storage` of `object` in `state` depends on, through its fields, slots, unknown
/// regions and lazy merge layers; `None` when that exceeds the comparison's allowance, which
/// proves no coverage.
fn object_inputs(
    state: &State,
    object: &ObjectId,
    storage: &Rc<ObjectVersion>,
) -> Option<BTreeSet<ValuesPath>> {
    let mut budget = WorkBudget::new(MAX_COVERAGE_WORK);
    let inputs = FrozenValue::object_inputs(&state.heap.version, object, storage, &mut budget);
    (!budget.is_exhausted()).then_some(inputs)
}

fn field_inputs(state: &State, field: &Field) -> BTreeSet<ValuesPath> {
    match field {
        Field::Present(value) => state.heap.freeze(value).inputs(),
        Field::Absent | Field::Unknown => BTreeSet::new(),
        Field::Select {
            decision: _,
            yes,
            no,
        } => {
            let mut inputs = field_inputs(state, yes);
            inputs.extend(field_inputs(state, no));
            inputs
        }
    }
}

/// A summary of both values at a carried binding: no identity, referencing what either value
/// references, influenced by every input either reaches (ADR 0072 §6).
fn summary(
    start: &State,
    before: Option<&Value>,
    end: &State,
    after: Option<&Value>,
    top: bool,
    allow_action_free: bool,
) -> Value {
    let mut inputs = before.map_or_else(BTreeSet::new, |value| start.heap.freeze(value).inputs());
    inputs.extend(after.map_or_else(BTreeSet::new, |value| end.heap.freeze(value).inputs()));
    // An exhausted summary may reference anything the remaining iterations allocate.
    let aliases = if top {
        inputs.insert(ValuesPath::default());
        Reach::Top
    } else {
        super::heap::values_reach(before).union(&carried_reach(
            start,
            end,
            &super::heap::values_reach(after),
        ))
    };
    let value = summary_value(inputs, aliases.clone());
    if !top
        && allow_action_free
        && start.heap.version.unknown_writes == end.heap.version.unknown_writes
        && let Reach::Bounded(reach) = &aliases
        && reach.objects.len() <= 8
        && let Some((guard, yaml_escape_free, preserved_collections)) =
            combined_loop_action_free(start, before, end, after)
    {
        return value.derived(
            FrozenValue::at(start.heap.empty_snapshot(), Value::nil()),
            super::relationship::ValueOperation::LoopActionFree {
                guard,
                yaml_escape_free,
                unknown_writes: end.heap.version.unknown_writes,
                preserved_collections,
            },
        );
    }
    value
}

type CombinedLoopActionFree = (
    Predicate,
    Option<Predicate>,
    Rc<BTreeMap<ValuesPath, Predicate>>,
);

fn combined_loop_action_free(
    start: &State,
    before: Option<&Value>,
    end: &State,
    after: Option<&Value>,
) -> Option<CombinedLoopActionFree> {
    let before_guard = match before {
        Some(value) => super::text_actions::action_free_contents(value, start)?,
        None => Predicate::True,
    };
    let after_guard = match after {
        Some(value) => super::text_actions::action_free_contents(value, end)?,
        None => Predicate::True,
    };
    let combined = start
        .heap
        .arena
        .predicate_memo
        .normalize(Predicate::all(vec![before_guard, after_guard]));
    combined.node_work(512)?;
    let before_yaml = match before {
        Some(value) => super::text_actions::yaml_escape_free_contents(value, start),
        None => Some(Predicate::True),
    };
    let after_yaml = match after {
        Some(value) => super::text_actions::yaml_escape_free_contents(value, end),
        None => Some(Predicate::True),
    };
    let mut yaml_escape_free = before_yaml.zip(after_yaml).and_then(|(before, after)| {
        let combined_yaml = start
            .heap
            .arena
            .predicate_memo
            .normalize(Predicate::all(vec![before, after]));
        (combined_yaml != Predicate::False && combined_yaml.node_work(512).is_some())
            .then_some(combined_yaml)
    });
    let mut preserved = BTreeMap::new();
    for collection in super::text_actions::template_action_free_paths(&combined)
        .into_iter()
        .take(8)
    {
        let before_rest = match before {
            Some(value) => {
                let Some(rest) =
                    super::text_actions::action_free_modulo_collection(value, start, &collection)
                else {
                    continue;
                };
                rest
            }
            None => Predicate::True,
        };
        let after_rest = match after {
            Some(value) => {
                let Some(rest) =
                    super::text_actions::action_free_modulo_collection(value, end, &collection)
                else {
                    continue;
                };
                rest
            }
            None => Predicate::True,
        };
        let rest = start
            .heap
            .arena
            .predicate_memo
            .normalize(Predicate::all(vec![before_rest, after_rest]));
        if rest != Predicate::False
            && rest.node_work(512).is_some()
            && !rest
                .value_paths()
                .iter()
                .any(|path| super::text_actions::paths_overlap(path, &collection))
        {
            preserved.insert(collection, rest);
        }
    }
    if let Some((previous, previous_yaml, _, previous_preserved)) =
        before.and_then(loop_action_free)
    {
        if *previous != combined {
            return None;
        }
        // Keep `yaml_escape_free` monotone across fixpoint passes by dropping it if it changes.
        if *previous_yaml != yaml_escape_free {
            yaml_escape_free = None;
        }
        // Keep only entries already stable in `previous_preserved` so the map is strictly
        // monotone and terminates immediately on the next pass.
        preserved.retain(|path, rest| previous_preserved.get(path) == Some(rest));
    }
    Some((combined, yaml_escape_free, Rc::new(preserved)))
}

type LoopActionSummary<'a> = (
    &'a Predicate,
    &'a Option<Predicate>,
    u64,
    &'a BTreeMap<ValuesPath, Predicate>,
);

fn loop_action_free(value: &Value) -> Option<LoopActionSummary<'_>> {
    let derivation = value.operation_preimage()?;
    match &derivation.operation {
        super::relationship::ValueOperation::LoopActionFree {
            guard,
            yaml_escape_free,
            unknown_writes,
            preserved_collections,
        } => Some((
            guard,
            yaml_escape_free,
            *unknown_writes,
            preserved_collections.as_ref(),
        )),
        _ => None,
    }
}

fn summary_value(inputs: BTreeSet<ValuesPath>, aliases: Reach) -> Value {
    Value::with_influences(
        Value::leaf(super::Datum::Unknown(super::UnknownValue {
            types: super::TypeCoverage::Unresolved,
            aliases,
        })),
        inputs,
        lost!(flat LoopSummary),
    )
}

/// The values a field may hold.
fn field_values(field: &Field) -> Vec<Value> {
    let mut values = Vec::new();
    let mut pending = vec![field];
    while let Some(field) = pending.pop() {
        match field {
            Field::Absent | Field::Unknown => {}
            Field::Present(value) => values.push(value.clone()),
            Field::Select {
                decision: _,
                yes,
                no,
            } => pending.extend([yes.as_ref(), no.as_ref()]),
        }
    }
    values
}

fn field_covers(start: &State, before: &Field, end: &State, after: &Field) -> bool {
    before == after
        || matches!((before, after), (Field::Present(before), Field::Present(after))
            if value_covers(start, Some(before), end, Some(after)))
}

/// Whether `before`, a value at a carried location of a start state, covers `after` in `end`:
/// equal, or a summary whose influences include `after`'s (the root path covers every value).
fn value_covers(start: &State, before: Option<&Value>, end: &State, after: Option<&Value>) -> bool {
    match (before, after) {
        (None, None) => true,
        (Some(before), Some(after)) if before == after => true,
        (Some(before), Some(after)) => summary_inputs(before).is_some_and(|(have, aliases)| {
            let referenced = reach_covers(
                aliases,
                &carried_reach(start, end, &super::heap::values_reach([after])),
            );
            let action_free_covered = match loop_action_free(before) {
                None => true,
                Some((guard, yaml_escape_free, unknown_writes, preserved_collections)) => {
                    end.heap.version.unknown_writes == unknown_writes
                        && super::text_actions::action_free_contents(after, end)
                            .is_some_and(|after_guard| after_guard == *guard)
                        && yaml_escape_free.as_ref().is_none_or(|yaml_guard| {
                            super::text_actions::yaml_escape_free_contents(after, end)
                                .is_some_and(|after_yaml| after_yaml == *yaml_guard)
                        })
                        && preserved_collections.iter().all(|(path, rest)| {
                            super::text_actions::action_free_modulo_collection(after, end, path)
                                .is_some_and(|after_rest| after_rest == *rest)
                        })
                }
            };
            referenced
                && action_free_covered
                && (have.contains(&ValuesPath::default())
                    || end.heap.freeze(after).inputs().is_subset(have))
        }),
        (None, Some(_)) | (Some(_), None) => false,
    }
}

/// The influences and references of a summary: a value with no identity.
fn summary_inputs(value: &Value) -> Option<(&BTreeSet<ValuesPath>, &Reach)> {
    match value.node.as_ref() {
        ValueNode::Leaf(super::Leaf {
            datum:
                super::Datum::Unknown(super::UnknownValue {
                    types: super::TypeCoverage::Unresolved,
                    aliases,
                }),
            origin:
                super::Origin {
                    derivation,
                    identity: None,
                    influences,
                    lost: _,
                    read: _,
                },
        }) => match derivation.as_deref().map(|d| &d.operation) {
            None | Some(super::relationship::ValueOperation::LoopActionFree { .. }) => {
                Some((influences, aliases))
            }
            Some(_) => None,
        },
        ValueNode::Leaf(_)
        | ValueNode::Select {
            decision: _,
            yes: _,
            no: _,
        } => None,
    }
}
