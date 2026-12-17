use serde_json::json;
use test_util::prelude::sim_assert_eq;

use super::schema_paths;

#[test]
fn visits_a_shared_definition_at_each_property_prefix() {
    let mut definitions = serde_json::Map::new();
    for index in 0..32 {
        let reference = format!("#/definitions/n{}", index + 1);
        definitions.insert(
            format!("n{index}"),
            json!({"allOf": [{"$ref": &reference}, {"$ref": &reference}]}),
        );
    }
    definitions.insert("n32".to_owned(), json!({"required": ["leaf"]}));
    let schema = json!({
        "properties": {
            "left": {"$ref": "#/definitions/n0"},
            "right": {"$ref": "#/definitions/n0"}
        },
        "definitions": definitions
    });
    sim_assert_eq!(
        have: schema_paths(&schema, &schema),
        want: [vec!["left"], vec!["left", "leaf"], vec!["right"], vec!["right", "leaf"]]
    );
}

#[test]
fn revisits_a_definition_when_an_ancestor_ref_is_no_longer_active() {
    let schema = json!({
        "allOf": [{"$ref": "#/definitions/a"}, {"$ref": "#/definitions/b"}],
        "definitions": {
            "a": {
                "$ref": "#/definitions/b",
                "properties": {"a": {}}
            },
            "b": {"properties": {"next": {"$ref": "#/definitions/a"}}}
        }
    });
    sim_assert_eq!(
        have: schema_paths(&schema, &schema),
        want: [vec!["a"], vec!["next"], vec!["next", "a"]]
    );
}
