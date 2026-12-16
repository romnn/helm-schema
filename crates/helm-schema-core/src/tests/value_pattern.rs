use serde_json::json;
use test_util::prelude::sim_assert_eq;

use super::ValuePattern;

#[test]
fn marker_and_template_free_exclude_yaml_merge_keys_only_in_key_position() {
    for pattern in [ValuePattern::MarkerFree, ValuePattern::TemplateFree] {
        sim_assert_eq!(have: pattern.matches(&json!({"<<": {"a": "b"}})), want: Some(false));
        sim_assert_eq!(
            have: pattern.matches(&json!({"<<": [{"a": "b"}, {"c": "d"}]})),
            want: Some(false)
        );
        sim_assert_eq!(
            have: pattern.matches(&json!({"nested": [{"<<": {"a": "b"}}]})),
            want: Some(false)
        );
        sim_assert_eq!(have: pattern.matches(&json!({"a": "<<"})), want: Some(true));
        sim_assert_eq!(have: pattern.matches(&json!({"<< ": "b"})), want: Some(true));
    }
}
