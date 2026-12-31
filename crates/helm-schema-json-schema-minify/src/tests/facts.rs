use color_eyre::eyre::{self, OptionExt as _};
use fastrand::Rng;
use serde_json::{Value, json};
use test_util::prelude::sim_assert_eq;

use super::{compact, share};

const DRAFT: &str = "http://json-schema.org/draft-07/schema#";

#[test]
fn keep_the_smaller_graph_even_above_the_limit() {
    let repeated = json!({"const":"x".repeat(512)});
    let original = json!({"$schema":DRAFT, "properties":{"a":repeated,"b":repeated}});
    let copy = compact(&original, 128);
    assert!(copy.shared);
    sim_assert_eq!(have: copy.schema.get("$ref"), want: Some(&json!("#d-root")));
    assert!(
        copy.schema
            .pointer("/definitions/d-root/properties/b/$ref")
            .is_some()
    );
}

#[test]
fn keep_the_cheap_exit_before_a_choice() -> eyre::Result<()> {
    let choice = json!({"anyOf":[{"type":"object"},{"type":"integer"}]});
    let schema = json!({"$schema":DRAFT, "not":{"allOf":[choice, {"required":["a"]}]}});
    let shared = share(schema).ok_or_eyre("could not share the choice")?;
    sim_assert_eq!(have: shared.schema.pointer("/not/allOf/0/required"), want: Some(&json!(["a"])));
    sim_assert_eq!(have: shared.schema.pointer("/not/allOf/1"), want: Some(&choice));
    Ok(())
}

#[test]
fn an_earlier_success_decides_the_negated_alternative() -> eyre::Result<()> {
    let first = json!({"properties":{"a":{"type":"number"}}});
    let second = json!({"properties":{"a":{"minimum":1}}});
    let schema = json!({"$schema":DRAFT,"not":{"allOf":[first,{"anyOf":[{"not":first},second]}]}});
    let shared = share(schema).ok_or_eyre("could not share the field")?;
    sim_assert_eq!(
        have: shared.schema.get("not"),
        want: Some(&json!({"properties":{"a":{"type":"number"}},"allOf":[second]}))
    );
    Ok(())
}

fn document(random: &mut Rng, depth: usize) -> Value {
    match random.u8(0..if depth == 0 { 9 } else { 14 }) {
        0 => Value::Null,
        1 => json!(random.bool()),
        2 => json!(random.i32(-1..=1)),
        3 => json!(""),
        4 => json!("x"),
        5 => json!([]),
        6 => json!({}),
        7 => json!({"a":null}),
        8 => json!({"b":false}),
        9 => json!([document(random, depth - 1)]),
        10 => json!({"b":document(random,depth-1)}),
        11 => json!({"a":document(random,depth-1),"b":document(random,depth-1)}),
        _ => json!({"a":document(random,depth-1)}),
    }
}

fn formula(random: &mut Rng, depth: usize) -> Value {
    if depth == 0 {
        return match random.u8(0..8) {
            0 => json!({"type":"number"}),
            1 => json!({"required":["a"]}),
            2 => json!({"enum":[false, "x"]}),
            3 => json!({"const":document(random, 1)}),
            4 => json!(random.bool()),
            5 => json!({}),
            _ => json!({"properties":{"a":{"type":"null"}}}),
        };
    }
    let left = formula(random, depth - 1);
    let right = formula(random, depth - 1);
    let shared = json!({"anyOf":[left,right]});
    match random.u8(0..12) {
        0 => json!({"not":left}),
        1 => json!({"allOf":[left,right]}),
        2 => shared,
        3 => json!({"if":left,"then":right,"else":{"not":left}}),
        4 => json!({"properties":{"a":left}}),
        5 => json!({"oneOf":[left,right]}),
        6 => json!({"if":left,"then":shared}),
        7 => json!({"anyOf":[left,{"items":shared}]}),
        8 => json!({"allOf":[{"properties":{"a":left}},{"not":{"properties":{"a":right}}}]}),
        9 => json!({"anyOf":[{"not":{"properties":{"a":left}}},{"properties":{"a":right}}]}),
        10 => json!({"allOf":[left,{"anyOf":[{"not":left},right]}]}),
        _ => json!({"allOf":[{"if":left,"then":shared},{"if":{"not":left},"then":shared}]}),
    }
}

#[test]
fn facts_must_hold_at_every_use_of_the_same_instance() -> eyre::Result<()> {
    let mut random = Rng::with_seed(31);
    for _ in 0..567 {
        let rule = formula(&mut random, 3);
        let schema = json!({"$schema":DRAFT, "allOf":[rule]});
        let before = jsonschema::validator_for(&schema)?;
        let mut shared = share(schema.clone()).ok_or_eyre("could not share a formula")?;
        // jsonschema 0.56 can resolve plain names to the wrong target (issue 1668).
        crate::restore_helm_pointers(&mut shared.schema);
        let after = jsonschema::validator_for(&shared.schema)?;
        for _ in 0..180 {
            let value = document(&mut random, 3);
            sim_assert_eq!(
                have: after.is_valid(&value), want: before.is_valid(&value),
                "{schema} became {} for {value}", shared.schema
            );
        }
    }
    Ok(())
}

#[test]
fn the_same_definition_can_have_opposite_callers_and_an_unrelated_field() -> eyre::Result<()> {
    let a = json!({"properties":{"a":{"type":"number"}}});
    let b = json!({"properties":{"b":{"type":"null"}}});
    let both = json!({"$ref":"#/definitions/both"});
    let schema = json!({
        "$schema":DRAFT,
        "definitions":{"both":{"allOf":[a,b]}},
        "allOf":[
            {"if":a, "then":both, "else":{"not":both}},
            {"properties":{"other":both}}
        ]
    });
    let mut shared = share(schema.clone()).ok_or_eyre("could not share the definition")?;
    crate::restore_helm_pointers(&mut shared.schema);
    let before = jsonschema::validator_for(&schema)?;
    let after = jsonschema::validator_for(&shared.schema)?;
    for doc in [
        json!({}),
        json!({"a":0,"b":true}),
        json!({"a":null,"b":false}),
        json!({"a":1,"other":{"a":false}}),
        json!({"a":"","other":{"b":1}}),
        json!({"a":true,"other":{"a":1,"b":null}}),
    ] {
        sim_assert_eq!(have: after.is_valid(&doc), want: before.is_valid(&doc), "{doc}");
    }
    Ok(())
}

#[test]
fn reused_field_checks_cost_one_path_per_bound() -> eyre::Result<()> {
    let key = "connectionReadTimeoutInMilliseconds";
    let mut properties = serde_json::Map::new();
    for lower in 0..12 {
        for upper in 12..24 {
            properties.insert(
                format!("case{lower}_{upper}"),
                json!({"allOf":[
                    {"properties":{(key):{"minimum":lower}}},
                    {"properties":{(key):{"maximum":upper}}}
                ]}),
            );
        }
    }
    let schema = json!({"$schema":DRAFT,"properties":properties});
    let shared = share(schema).ok_or_eyre("could not share the bounds")?;
    let bytes = serde_json::to_string(&shared.schema)?;
    sim_assert_eq!(have: bytes.matches(key).count(),want: 24);
    assert!(bytes.len() < 12 * 12 * 80);
    Ok(())
}

#[test]
fn cached_definition_chains_do_not_recurse_through_their_resolved_paths() -> eyre::Result<()> {
    let mut definitions = serde_json::Map::new();
    let mut properties = serde_json::Map::new();
    let mut tips = vec![json!({"const":0}), json!({"const":1})];
    for depth in 0..16_000 {
        for (index, tip) in tips.iter_mut().enumerate() {
            let name = format!("{depth:05}-{index}");
            definitions.insert(name.clone(), json!({"properties":{"a":tip}}));
            *tip = json!({"$ref":format!("#/definitions/{name}")});
            properties.insert(name, tip.clone());
        }
    }
    properties.insert("tips".into(), json!({"allOf":tips}));
    let schema = json!({"$schema":DRAFT,"definitions":definitions,"properties":properties});
    let shared = share(schema).ok_or_eyre("could not share the two chains")?;
    assert!(
        shared
            .schema
            .pointer("/definitions/d-root/properties/tips/allOf/1/$ref")
            .is_some()
    );
    Ok(())
}

#[test]
fn stripping_can_reveal_repeats_even_with_an_interior_reference() -> eyre::Result<()> {
    let text = "x".repeat(1024);
    let schema = json!({
        "$schema":DRAFT,
        "definitions":{"record":{"properties":{"count":{"type":"number"}}}},
        "properties":{
            "a":{"description":"first","const":text},
            "b":{"description":"second","const":text},
            "c":{"$ref":"#/definitions/record/properties/count"}
        }
    });
    let packed = compact(&schema, 1600);
    assert!(packed.omitted_descriptions && !packed.shared);
    assert!(serde_json::to_vec(&packed.schema)?.len() <= 1600);
    let validator = jsonschema::validator_for(&packed.schema)?;
    assert!(validator.is_valid(&json!({"a":text,"c":1})));
    assert!(!validator.is_valid(&json!({"c":false})));
    Ok(())
}

#[test]
fn recursive_entries_do_not_inherit_the_first_callers_guard() -> eyre::Result<()> {
    let guard = json!({"properties":{"a":{"type":"integer"}}});
    let link = json!({"$ref":"#/definitions/link"});
    let schema = json!({
        "$schema":DRAFT,
        "definitions":{"link":{"allOf":[guard,{"properties":{"next":link}}]}},
        "allOf":[{"if":guard,"then":link}]
    });
    let mut shared = share(schema).ok_or_eyre("could not share the recursive check")?;
    crate::restore_helm_pointers(&mut shared.schema);
    let validator = jsonschema::validator_for(&shared.schema)?;
    assert!(validator.is_valid(&json!({"a":false,"next":{"a":false}})));
    assert!(!validator.is_valid(&json!({"a":1,"next":{"a":false}})));
    Ok(())
}

#[test]
fn a_full_prefix_leaves_the_unknown_suffix_in_place() -> eyre::Result<()> {
    let mut terms: Vec<_> = (0..420).map(|i| json!({"not":{"const":i}})).collect();
    terms.push(json!({"not":{"required":["a"]}}));
    let shared = share(json!({"$schema":DRAFT,"not":{"not":{"allOf":terms}}}))
        .ok_or_eyre("could not share the long prefix")?;
    let validator = jsonschema::validator_for(&shared.schema)?;
    assert!(validator.is_valid(&json!({})));
    assert!(!validator.is_valid(&json!({"a":1})));
    Ok(())
}

#[test]
fn packed_names_rescue_borderline_schema_when_stable_hashes_exceed_limit() -> eyre::Result<()> {
    let repeated = json!({"type":"object","properties":{"count":{"type":"integer","minimum":1}}});
    let mut properties = serde_json::Map::new();
    for index in 0..40 {
        properties.insert(format!("p{index:02}"), repeated.clone());
    }
    let schema = json!({"$schema": DRAFT, "properties": properties});
    // With an unconstrained limit, stable content-hash names (3+ chars) are used.
    let stable = share(schema.clone()).ok_or_eyre("stable sharing failed")?;
    let stable_len = serde_json::to_vec(&stable.schema)?.len();
    let stable_id = stable
        .schema
        .pointer("/definitions/d-root/properties/p00/$id")
        .and_then(Value::as_str)
        .ok_or_eyre("expected stable anchor")?;
    assert!(
        stable_id.len() >= 4,
        "expected 3+ char hash anchor, got {stable_id}"
    );

    // With a tight limit 1 byte below the stable size, packed names (`#a`) fit within the limit.
    let borderline_limit = stable_len - 1;
    let packed = compact(&schema, borderline_limit);
    let packed_len = serde_json::to_vec(&packed.schema)?.len();
    assert!(packed.shared);
    assert!(
        packed_len <= borderline_limit,
        "{packed_len} > {borderline_limit}"
    );
    sim_assert_eq!(
        have: packed.schema.pointer("/definitions/d-root/properties/p00/$id"),
        want: Some(&json!("#a"))
    );
    Ok(())
}
