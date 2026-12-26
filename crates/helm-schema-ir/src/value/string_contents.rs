//! What holds of every string a summarized value or map keeps, its keys included.

use std::rc::Rc;

use helm_schema_core::{Predicate, PredicateMemo};

use super::read_only_defaults::ReadOnlyDefaults;
use super::{FrozenValue, SnapshotId, State, Value, relationship::ValueOperation};

/// Conditions on the chart's inputs, each sufficient for a fact about every string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct StringContents {
    /// No string holds a template action.
    pub(super) action_free: Predicate,
    /// No string holds an action that writes: weaker, where it is known to differ.
    pub(super) read_only: Option<ReadOnlyContents>,
    /// No string holds a YAML escape or tag trigger.
    pub(super) yaml_escape_free: Option<Predicate>,
    /// The last write of unknown extent that had run: a later one may have changed any map. A
    /// write that names what it reaches gives those maps new versions instead.
    pub(super) unbounded_writes: u64,
    /// The heap whose maps were read: one that still has the version it had there is covered.
    pub(super) read_at: SnapshotId,
}

/// A condition under which every string of a value holds no action that writes.
#[derive(Clone, Debug)]
pub(super) struct ReadOnlyContents {
    /// The defaults the condition admits: it says nothing where other templates are in scope.
    pub(super) defaults: Rc<ReadOnlyDefaults>,
    pub(super) condition: Predicate,
}

impl PartialEq for ReadOnlyContents {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.defaults, &other.defaults) && self.condition == other.condition
    }
}

impl Eq for ReadOnlyContents {}

/// A statement about a helper that calls itself, for every argument whose strings `strings`
/// describe: a call prints nothing but what `encoder` makes of a value of such strings.
///
/// It is assumed of the calls in the body while one call with an argument of which nothing else is
/// known is run and checked. A call that returns made finitely many calls of itself, so the
/// statement holds of all by induction.
#[derive(Debug)]
pub(super) struct AssumedCall {
    pub(super) program: crate::analysis_db::ParsedProgramId,
    pub(super) strings: Rc<StringContents>,
    pub(super) encoder: &'static str,
}

impl StringContents {
    pub(super) fn of(value: &Value, state: &State) -> Option<Self> {
        let value = FrozenValue::at(Rc::clone(&state.heap.version), value.clone());
        Self::of_frozen(&value, state)
    }

    /// What holds of the strings of `value` in the heap it was frozen in.
    pub(super) fn of_frozen(value: &FrozenValue, state: &State) -> Option<Self> {
        super::text_actions::string_contents(
            value,
            &state.heap.arena.input_objects.borrow(),
            &state.heap.arena.predicate_memo,
            state.read_only_defaults(),
        )
    }

    /// What holds of the strings of both.
    pub(super) fn and(&self, other: &Self, memo: &PredicateMemo) -> Option<Self> {
        let Self {
            action_free,
            read_only,
            yaml_escape_free,
            unbounded_writes,
            read_at,
        } = other;
        if self.unbounded_writes != *unbounded_writes {
            return None;
        }
        let both = |left: &Predicate, right: &Predicate| {
            let both = memo.normalize(Predicate::all(vec![left.clone(), right.clone()]));
            (both != Predicate::False && both.node_work(512).is_some()).then_some(both)
        };
        Some(Self {
            action_free: both(&self.action_free, action_free)?,
            read_only: self
                .read_only
                .as_ref()
                .zip(read_only.as_ref())
                .filter(|(left, right)| Rc::ptr_eq(&left.defaults, &right.defaults))
                .and_then(|(left, right)| {
                    Some(ReadOnlyContents {
                        defaults: Rc::clone(&left.defaults),
                        condition: both(&left.condition, &right.condition)?,
                    })
                }),
            yaml_escape_free: self
                .yaml_escape_free
                .as_ref()
                .zip(yaml_escape_free.as_ref())
                .and_then(|(left, right)| both(left, right)),
            unbounded_writes: *unbounded_writes,
            // A map changed since the earlier of the two is read again; so is one the branches
            // of a join left different, which the join gives a new version.
            read_at: if self.read_at.ordinal < read_at.ordinal {
                self.read_at
            } else {
                *read_at
            },
        })
    }

    /// The facts of a loop pass that started from `self`: one that changes is dropped, so the
    /// passes reach a fixpoint.
    pub(super) fn settled(&self, pass: Self) -> Option<Self> {
        (self.action_free == pass.action_free && self.unbounded_writes == pass.unbounded_writes)
            .then(|| Self {
                read_only: pass
                    .read_only
                    .filter(|known| self.read_only.as_ref() == Some(known)),
                yaml_escape_free: pass
                    .yaml_escape_free
                    .filter(|known| self.yaml_escape_free.as_ref() == Some(known)),
                ..pass
            })
    }

    /// Whether every fact kept here also holds of the strings of `value`.
    pub(super) fn cover(&self, value: &Value, state: &State) -> bool {
        Self::of(value, state)
            .and_then(|found| self.also_in(&found, &state.heap.arena.predicate_memo))
            .is_some_and(|kept| kept.states_as_much_as(self))
    }

    /// The facts kept here that `found` states as well.
    pub(super) fn also_in(&self, found: &Self, memo: &PredicateMemo) -> Option<Self> {
        let implies = |known: &Predicate, found: &Predicate| {
            known == found || memo.exactly_implies(known, found)
        };
        (self.unbounded_writes == found.unbounded_writes
            && implies(&self.action_free, &found.action_free))
        .then(|| Self {
            action_free: self.action_free.clone(),
            read_only: self
                .read_only
                .as_ref()
                .filter(|known| {
                    found.read_only.as_ref().is_some_and(|found| {
                        Rc::ptr_eq(&known.defaults, &found.defaults)
                            && implies(&known.condition, &found.condition)
                    })
                })
                .cloned(),
            yaml_escape_free: self
                .yaml_escape_free
                .as_ref()
                .filter(|known| {
                    found
                        .yaml_escape_free
                        .as_ref()
                        .is_some_and(|found| implies(known, found))
                })
                .cloned(),
            unbounded_writes: self.unbounded_writes,
            read_at: self.read_at,
        })
    }

    /// Whether none of the facts of `other`, from which these were kept, was dropped.
    pub(super) fn states_as_much_as(&self, other: &Self) -> bool {
        self.read_only.is_some() == other.read_only.is_some()
            && self.yaml_escape_free.is_some() == other.yaml_escape_free.is_some()
    }

    /// `value` as a summary whose strings these facts describe.
    pub(super) fn describe(self: &Rc<Self>, value: Value, heap: &super::Heap) -> Value {
        value.derived(
            FrozenValue::at(heap.empty_snapshot(), Value::nil()),
            ValueOperation::Summarized(Rc::clone(self)),
        )
    }
}
