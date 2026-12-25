use serde_json::{Value, json};
use test_util::prelude::sim_assert_eq;

use super::put_cheap_tests_first_with_scope;

fn ordered(schema: &Value) -> Value {
    let mut schema = schema.clone();
    put_cheap_tests_first_with_scope(&mut schema, false);
    schema
}

/// A definition counts with everything a walk through it may visit, at every use.
#[test]
fn members_start_with_the_cheapest_and_a_definition_costs_what_it_holds() {
    let choice = json!({"anyOf": [{"required": ["a"]}, {"required": ["b"]}]});
    let small = json!({"not": {"required": ["c"]}});
    let shared = json!({"$ref": "#/definitions/shared"});
    let twice = json!({"$ref": "#/definitions/twice"});
    let definitions = json!({
        "shared": {"properties": {"a": {"type": "string"}, "b": {"type": "string"}}},
        "twice": {"properties": {"c": shared, "d": shared}}
    });
    for junction in ["allOf", "anyOf"] {
        sim_assert_eq!(
            have: ordered(&json!({
                "if": {junction: [twice, shared, choice, small]},
                "definitions": definitions
            })),
            want: json!({
                "if": {junction: [small, choice, shared, twice]},
                "definitions": definitions
            })
        );
    }
}

#[test]
fn members_of_definitions_and_of_members_are_sorted_too() {
    let test = json!({"required": ["a"]});
    let dear = json!({"properties": {"a": {"type": "string"}}});
    sim_assert_eq!(
        have: ordered(&json!({
            "allOf": [{"anyOf": [dear, test]}, test],
            "definitions": {"held": {"items": {"allOf": [dear, test]}}}
        })),
        want: json!({
            "allOf": [test, {"anyOf": [test, dear]}],
            "definitions": {"held": {"items": {"allOf": [test, dear]}}}
        })
    );
}

/// The output must not depend on anything but the input, so equal costs keep their order.
#[test]
fn members_of_equal_cost_keep_their_order() {
    let schema = json!({"anyOf": [
        {"required": ["b"]}, {"type": "string"}, {"required": ["a"]}, {"enum": [2, 1]}
    ]});
    sim_assert_eq!(have: ordered(&schema), want: schema);
}

/// `oneOf` evaluates every member, and a list of `items` gives each member its place.
#[test]
fn other_lists_keep_their_order() {
    let dear = json!({"not": {"type": "string"}});
    let schema = json!({
        "oneOf": [dear, {"type": "string"}],
        "items": [dear, {"type": "string"}],
        "enum": [[1, 2], 1]
    });
    sim_assert_eq!(have: ordered(&schema), want: schema);
}

#[test]
fn a_schema_that_reaches_itself_comes_last() {
    let test = json!({"not": {"required": ["a"]}});
    for reference in ["#/definitions/nested", "#/definitions/outer", "#"] {
        let itself = json!({"$ref": reference});
        let definitions = json!({
            "nested": {"additionalProperties": {"$ref": "#/definitions/outer"}},
            "outer": {"items": {"$ref": "#/definitions/nested"}}
        });
        sim_assert_eq!(
            have: ordered(&json!({"anyOf": [itself, test], "definitions": definitions})),
            want: json!({"anyOf": [test, itself], "definitions": definitions})
        );
    }
}

#[test]
fn members_stay_where_a_reference_counts_them() {
    let schema = json!({
        "properties": {"a": {"$ref": "#/definitions/held/anyOf/1"}},
        "definitions": {"held": {"anyOf": [{"not": {"type": "string"}}, {"type": "string"}]}}
    });
    sim_assert_eq!(have: ordered(&schema), want: schema);
}
