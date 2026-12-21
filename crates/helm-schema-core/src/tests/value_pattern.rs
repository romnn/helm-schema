use serde_json::json;
use test_util::prelude::sim_assert_eq;

use super::ValuePattern;

#[test]
fn contained_excludes_merge_keys_forbidden_chars_and_explicit_block_indent() {
    for pattern in [ValuePattern::Contained, ValuePattern::TemplateContained] {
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
        for uncontained in [" a\nb", " a\n", "\n", "\n\n", "\na", "\n a", "\u{7f}"] {
            sim_assert_eq!(have: pattern.matches(&json!(uncontained)), want: Some(false));
        }
        for contained in [" ", " a", "a\nb", "a\n b", "a\n", "a\nb\n", ""] {
            sim_assert_eq!(have: pattern.matches(&json!(contained)), want: Some(true));
        }
    }
}
