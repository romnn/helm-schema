use serde_json::json;
use test_util::prelude::sim_assert_eq;

use super::enriched_metadata_schema;

/// Null leaves a member unset, whatever a CRD asks of it, and the CRD's rule still holds for a text.
#[test]
fn null_stands_beside_the_rules_of_a_custom_resource() {
    let one_of_two = json!({"type": "string", "enum": ["alpha-", "beta-"]});
    let alternatives = json!({"anyOf": [{"pattern": "^alpha-"}, {"pattern": "^beta-"}]});
    let metadata = enriched_metadata_schema(&json!({"properties": {"metadata": {"properties": {
        "generateName": one_of_two,
        "name": alternatives,
        "selfLink": {"type": "string", "maxLength": 63},
    }}}}));
    for (member, want) in [
        (
            "generateName",
            json!({"anyOf": [one_of_two, {"type": "null"}]}),
        ),
        ("name", json!({"anyOf": [alternatives, {"type": "null"}]})),
        (
            "selfLink",
            json!({"type": ["string", "null"], "maxLength": 63}),
        ),
        ("namespace", json!({"type": ["string", "null"]})),
    ] {
        sim_assert_eq!(have: metadata["properties"][member], want: want, "{member}");
    }
}
