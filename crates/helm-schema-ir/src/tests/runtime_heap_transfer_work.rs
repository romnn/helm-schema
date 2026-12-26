use std::collections::BTreeSet;
use std::rc::Rc;

use color_eyre::eyre::{self, OptionExt as _};
use helm_schema_core::{Predicate, ValuesPath};
use test_util::prelude::sim_assert_eq;

use super::{JoinObject, join_object};
use crate::losses::lost;
use crate::value::heap_select::MemberJoin;
use crate::value::work::WorkBudget;
use crate::value::{
    Coverage, Field, Multiplicity, ObjectData, ObjectVersion, Remainder, SnapshotId, State, Value,
};

#[test]
fn exhausted_join_of_widened_operands_keeps_unknown_provenance_local() -> eyre::Result<()> {
    let mut state = State::new(Value::nil());
    let map = state.heap.map(Remainder::Closed);
    let object = state.map_target(&map).ok_or_eyre("map missing")?;
    let other = state.heap.map(Remainder::Closed);
    let other_id = state.map_target(&other).ok_or_eyre("other map missing")?;
    state
        .heap
        .write(&other_id, "saved", Field::Present(Value::string("exact")));
    let yes = state.heap.fork();
    let no = state.heap.fork();
    let predicate = Predicate::truthy_path("choose");
    let decision =
        state
            .heap
            .arena
            .decision(predicate.clone(), predicate.negated(), Coverage::Exact);
    let widened = |ordinal, path| {
        Some(Rc::new(ObjectVersion {
            revision: SnapshotId { ordinal },
            multiplicity: Multiplicity::Singleton,
            data: ObjectData::Widened {
                inputs: Rc::new(BTreeSet::from([ValuesPath::parse(path)])),
                reachable: crate::value::Reach::empty(),
            },
            strings: None,
        }))
    };
    let paths = state.heap.arena.input_paths.borrow();
    let input_objects = state.heap.arena.input_objects.borrow();
    let joined = join_object(
        &JoinObject {
            id: SnapshotId { ordinal: 100 },
            arena: &state.heap.arena,
            paths: &paths,
            input_objects: &input_objects,
            yes: &yes.version,
            no: &no.version,
            object: &object,
        },
        widened(1, "left"),
        widened(2, "right"),
        &mut WorkBudget::new(0),
        &mut MemberJoin::new(&state.heap.arena, &decision),
        &mut ahash::AHashMap::new(),
    )
    .ok_or_eyre("bounded join dropped the object")?;
    // Both operands are already widened, so exhaustion must not erase their dependencies.
    sim_assert_eq!(have: &joined.data, want: &ObjectData::Widened { inputs: Rc::new(BTreeSet::from([ValuesPath::default()])), reachable: crate::value::Reach::empty() });
    sim_assert_eq!(have: state.heap.version.field(&other_id, "saved"), want: Field::Present(Value::string("exact")));
    Ok(())
}

#[test]
fn widened_join_reuses_union_when_original_path_is_already_present() -> eyre::Result<()> {
    let mut state = State::new(Value::nil());
    let map = state.heap.map(Remainder::Closed);
    let object = state.map_target(&map).ok_or_eyre("map missing")?;
    let source = ValuesPath::parse("source");
    state.heap.register_input(object.clone(), source.clone());
    let yes = state.heap.fork();
    let no = state.heap.fork();
    let predicate = Predicate::truthy_path("choose");
    let decision =
        state
            .heap
            .arena
            .decision(predicate.clone(), predicate.negated(), Coverage::Exact);
    let left = Rc::new(BTreeSet::from([source.clone(), ValuesPath::parse("left")]));
    let right = Rc::new(BTreeSet::from([source.clone(), ValuesPath::parse("right")]));
    let storage = |ordinal, inputs| {
        Some(Rc::new(ObjectVersion {
            revision: SnapshotId { ordinal },
            multiplicity: Multiplicity::Singleton,
            data: ObjectData::Widened {
                inputs,
                reachable: crate::value::Reach::empty(),
            },
            strings: None,
        }))
    };
    let paths = state.heap.arena.input_paths.borrow();
    let input_objects = state.heap.arena.input_objects.borrow();
    let joined = join_object(
        &JoinObject {
            id: SnapshotId { ordinal: 100 },
            arena: &state.heap.arena,
            paths: &paths,
            input_objects: &input_objects,
            yes: &yes.version,
            no: &no.version,
            object: &object,
        },
        storage(1, Rc::clone(&left)),
        storage(2, Rc::clone(&right)),
        &mut WorkBudget::new(crate::value::work::OBJECT_WORK),
        &mut MemberJoin::new(&state.heap.arena, &decision),
        &mut ahash::AHashMap::new(),
    )
    .ok_or_eyre("joined object missing")?;
    let ObjectData::Widened {
        inputs,
        reachable: _,
    } = &joined.data
    else {
        eyre::bail!("join changed its storage shape");
    };
    sim_assert_eq!(have: inputs.as_ref(), want: &BTreeSet::from([source, ValuesPath::parse("left"), ValuesPath::parse("right")]));
    let cached = crate::value::heap::join_input_sets(
        &left,
        &right,
        Some(&state.heap.arena.input_unions),
        &mut WorkBudget::new(64),
    );
    assert!(
        Rc::ptr_eq(inputs, &cached),
        "an existing original path must preserve the union's weak memo"
    );
    Ok(())
}

#[test]
fn member_join_bound_keeps_its_sibling_and_possible_aliases() -> eyre::Result<()> {
    use crate::value::{ObjectFields, Reach};

    let mut state = State::new(Value::nil());
    let owner = state.heap.map(Remainder::Closed);
    let owner_id = state.map_target(&owner).ok_or_eyre("owner missing")?;
    let alias = state.heap.map(Remainder::Closed);
    let alias_id = state.map_target(&alias).ok_or_eyre("alias missing")?;
    let sibling = Field::Present(Value::input(ValuesPath::parse("sibling")));
    let make = |choice| ObjectData::Map {
        fields: Rc::new(ObjectFields::from_iter([
            ("choice".to_owned(), choice),
            ("sibling".to_owned(), sibling.clone()),
        ])),
        remainder: Remainder::Closed,
    };
    let test = |name| {
        let truth = Predicate::truthy_path(name);
        state
            .heap
            .arena
            .decision(truth.clone(), truth.negated(), Coverage::Exact)
    };
    let yes = make(Field::select(
        test("inner"),
        Field::Present(alias),
        Field::Present(Value::with_influences(
            Value::string("second"),
            BTreeSet::from([ValuesPath::parse("second")]),
            lost!(flat FieldAccess),
        )),
    ));
    let no = make(Field::Present(Value::with_influences(
        Value::string("third"),
        BTreeSet::from([ValuesPath::parse("third")]),
        lost!(flat FieldAccess),
    )));
    let joined = crate::value::heap::join_data(
        &mut MemberJoin::new(&state.heap.arena, &test("outer")),
        &owner_id,
        None,
        &yes,
        &no,
        &mut WorkBudget::new(128),
    )?;
    let ObjectData::Map { fields, remainder } = joined else {
        eyre::bail!("member bound widened its map");
    };
    sim_assert_eq!(have: remainder, want: Remainder::Closed);
    sim_assert_eq!(have: fields.get("sibling"), want: Some(&sibling));
    let choice = fields.get("choice").ok_or_eyre("choice missing")?;
    let Field::Present(value) = choice else {
        eyre::bail!("member lost its known presence");
    };
    assert!(value.identity().is_none());
    sim_assert_eq!(have: value.inputs(), want: BTreeSet::from([ValuesPath::parse("second"), ValuesPath::parse("third")]));
    sim_assert_eq!(have: crate::value::heap::values_reach([value]), want: Reach::objects(BTreeSet::from([alias_id])));
    Ok(())
}

#[test]
fn member_join_keeps_three_stored_literals_within_the_work_budget() -> eyre::Result<()> {
    let state = State::new(Value::nil());
    let arena = &state.heap.arena;
    let decision = |key| {
        let test = Predicate::truthy_path(key);
        arena.decision(test.clone(), test.negated(), Coverage::Exact)
    };
    let literal = |text| Field::Present(Value::string(text));
    let two = crate::value::heap_select::bounded_field(
        arena,
        &decision("first"),
        &literal("external"),
        &literal("standalone"),
    )
    .ok_or_eyre("lost the two literal arms")?;
    let repeated = crate::value::heap_select::bounded_field(
        arena,
        &decision("second"),
        &two,
        &literal("external"),
    );
    assert!(repeated.is_some(), "an equal arm used another slot");
    let third =
        crate::value::heap_select::bounded_field(arena, &decision("second"), &two, &literal("ha"));
    assert!(
        third.is_some(),
        "three small literal arms fit the work budget"
    );
    Ok(())
}

/// Joining a layered map branch against a branch that wrote key `k` keeps the layered remainder's
/// base and merge-layer inputs on the synthesized `JoinedParts` member.
#[test]
fn layered_missing_field_preserves_layer_source_and_decoded_inputs() -> eyre::Result<()> {
    let mut state = State::new(Value::nil());
    let raw_source = state.heap.freeze(&Value::input(ValuesPath::parse("raw")));
    let map = state.heap.map(Remainder::Decoded {
        decoder: crate::value::relationship::Decoder::YamlMap,
        source: Rc::new(raw_source),
    });
    let owner_id = state.map_target(&map).ok_or_eyre("owner missing")?;

    // Branch `yes` merges an open dict holding `.Values.extra` onto the decoded map, turning its
    // remainder into `Remainder::Layered` (`Base::DecodedText` plus a `MergeLayer`).
    let mut yes_state = state.clone();
    let extra_dict = yes_state.heap.map(Remainder::Open);
    let extra_id = yes_state.map_target(&extra_dict).ok_or_eyre("extra dict")?;
    yes_state.heap.write(
        &extra_id,
        "a",
        Field::Present(Value::input(ValuesPath::parse("extra"))),
    );
    assert!(yes_state.merge_into(&owner_id, &extra_dict, true, 0, &Rc::default()));
    let yes_data = yes_state
        .heap
        .version
        .object(&owner_id)
        .ok_or_eyre("yes object missing")?
        .data
        .clone();

    // Branch `no` writes explicit key `k`.
    let mut no_state = state.clone();
    no_state
        .heap
        .write(&owner_id, "k", Field::Present(Value::string("clean")));
    let no_data = no_state
        .heap
        .version
        .object(&owner_id)
        .ok_or_eyre("no object missing")?
        .data
        .clone();

    let predicate = Predicate::truthy_path("choose");
    let decision =
        state
            .heap
            .arena
            .decision(predicate.clone(), predicate.negated(), Coverage::Exact);
    let mut member_join = MemberJoin::with_heaps(
        &state.heap.arena,
        &decision,
        state.heap.arena.snapshot(),
        &yes_state.heap.version,
        &no_state.heap.version,
    );
    let joined = crate::value::heap::join_data(
        &mut member_join,
        &owner_id,
        None,
        &yes_data,
        &no_data,
        &mut WorkBudget::new(crate::value::work::OBJECT_WORK),
    )?;
    let ObjectData::Map {
        fields,
        remainder: _,
    } = joined
    else {
        eyre::bail!("join widened layered map");
    };
    let Field::Select {
        decision: _,
        yes: yes_field,
        no: _,
    } = fields.get("k").ok_or_eyre("joined field k missing")?
    else {
        eyre::bail!("expected select on joined field k");
    };
    let Field::Select {
        decision: _,
        yes: _,
        no: present_field,
    } = yes_field.as_ref()
    else {
        eyre::bail!("expected layered missing field select on yes arm");
    };
    let Field::Present(present_value) = present_field.as_ref() else {
        eyre::bail!("expected present value on layered missing field");
    };

    // Both the decoded text source (`raw`) and the merged source (`extra`) must survive on
    // `present_value.inputs()` so downstream read/validity tracking observes them.
    sim_assert_eq!(
        have: present_value.inputs(),
        want: BTreeSet::from([ValuesPath::parse("extra"), ValuesPath::parse("raw")]),
    );
    Ok(())
}
