use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use color_eyre::eyre::{self, OptionExt as _};
use helm_schema_core::{Predicate, PredicateMemo};
use test_util::prelude::sim_assert_eq;

use super::{Query, serialized_contained};
use crate::value::string_contents::{ContainedStrings, StringContents};
use crate::value::{Field, Reach, Remainder, State, Value};

#[test]
fn shared_text_reach_pays_the_full_walk_and_keeps_each_snapshot() -> eyre::Result<()> {
    let mut state = State::new(Value::nil());
    let child = state.heap.map(Remainder::Closed);
    let child_id = state.map_target(&child).ok_or_eyre("child map")?;
    let parent = state.heap.map(Remainder::Closed);
    let parent_id = state.map_target(&parent).ok_or_eyre("parent map")?;
    assert!(
        state
            .heap
            .write(&parent_id, "a", Field::Present(child.clone()))
    );
    assert!(state.heap.write(&parent_id, "b", Field::Present(child)));
    let old = Rc::clone(&state.heap.version);
    state.heap.map(Remainder::Closed);
    let live = Rc::clone(&state.heap.version);
    let root = Reach::objects(BTreeSet::from([parent_id]));
    let inputs = BTreeMap::new();
    let memo = PredicateMemo::new();
    let mut query = Query::new(&inputs, &memo, 9, false);

    // Both names point at the same child, so each comparison pays for two objects.
    assert!(query.reach_unchanged(root.clone(), &old, &live, None));
    sim_assert_eq!(have: query.remaining, want: 7);
    assert!(
        state
            .heap
            .write(&child_id, "key", Field::Present(Value::nil()))
    );
    let changed = &state.heap.version;
    assert!(!query.reach_unchanged(root.clone(), &old, changed, None));
    assert!(query.reach_unchanged(root.clone(), &old, changed, Some(changed.id)));
    sim_assert_eq!(have: query.remaining, want: 3);
    assert!(query.reach_unchanged(root.clone(), &old, &live, None));
    sim_assert_eq!(have: query.remaining, want: 1);
    assert!(!query.reach_unchanged(root.clone(), &old, &live, None));
    sim_assert_eq!(have: query.remaining, want: 0);

    // Three distinct comparisons retain one reference each, even after the short read.
    let Reach::Bounded(set) = root else {
        eyre::bail!("bounded parent")
    };
    sim_assert_eq!(have: Rc::strong_count(&set), want: 4);
    Ok(())
}

#[test]
fn shared_text_reach_distinguishes_inputs_even_at_the_last_charge() -> eyre::Result<()> {
    use helm_schema_core::ValuesPath;

    let mut state = State::new(Value::nil());
    let path = ValuesPath::parse("config");
    let id = state.input_object(&path);
    let sibling = state.heap.map(Remainder::Closed);
    let sibling_id = state.map_target(&sibling).ok_or_eyre("sibling map")?;
    let old = Rc::clone(&state.heap.version);
    assert!(state.heap.write(&id, "name", Field::Present(Value::nil())));
    let live = &state.heap.version;
    let inputs = BTreeMap::new();
    let memo = PredicateMemo::new();
    let mut query = Query::new(&inputs, &memo, 2, false);
    let root = Reach::objects(BTreeSet::from([sibling_id]));
    let input = |path| Reach::bounded(BTreeSet::new(), BTreeSet::from([path]));

    assert!(query.reach_unchanged(root.clone(), &old, live, None));
    assert!(!query.reach_unchanged(input(path.clone()), &old, live, None));
    assert!(query.reach_unchanged(input(ValuesPath::parse("other")), &old, live, None));

    // The final object fits exactly and checking input paths consumes no object visits.
    assert!(query.reach_unchanged(root, &old, live, None));
    sim_assert_eq!(have: query.remaining, want: 0);
    assert!(!query.reach_unchanged(input(path), &old, live, None));
    assert!(query.reach_unchanged(input(ValuesPath::parse("other")), &old, live, None));
    Ok(())
}

/// A text can print as itself where it is a value and not where it is a key. A map that a loop
/// keyed by such texts still says it of each of them, but a print of the map may not rely on it.
#[test]
fn a_text_known_as_a_value_is_not_contained_as_a_key() -> eyre::Result<()> {
    let keyed_by = |key: &str| -> eyre::Result<(ContainedStrings, bool)> {
        let key = Value::string(key);
        let mut state = State::new(Value::nil());
        let map = state.heap.map(Remainder::Closed);
        let id = state.map_target(&map).ok_or_eyre("map")?;
        let strings = StringContents::of(&key, &state).ok_or_eyre("facts of the key")?;
        state
            .heap
            .widen(BTreeSet::from([id.clone()]), Reach::empty(), Rc::default());
        state
            .heap
            .state_strings(&id, strings.with_entry_key(Some(&key)));
        let known = StringContents::of(&map, &state)
            .and_then(|strings| strings.contained)
            .ok_or_eyre("facts of the map")?;
        let printed = serialized_contained(
            &state.heap.freeze(&map),
            &BTreeMap::new(),
            &PredicateMemo::new(),
            &mut 2048,
        );
        Ok((known, printed != Predicate::False))
    };
    let always = |keys| ContainedStrings {
        condition: Predicate::True,
        keys,
    };
    sim_assert_eq!(have: keyed_by("name")?, want: (always(true), true));
    sim_assert_eq!(have: keyed_by("<<")?, want: (always(false), false));
    sim_assert_eq!(have: keyed_by(&"k".repeat(200))?, want: (always(false), false));
    Ok(())
}
