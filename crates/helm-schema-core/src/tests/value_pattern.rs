use serde_json::json;
use test_util::prelude::sim_assert_eq;

use super::ValuePattern;

#[test]
fn contained_excludes_merge_keys_forbidden_chars_and_explicit_block_indent() {
    let pattern = ValuePattern::Contained;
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
    for uncontained in [
        indoc::indoc! {"
         a
        b"},
        " a\n",
        "\n",
        concat!('\n', '\n'),
        concat!('\n', "a"),
        concat!('\n', " a"),
        "\u{7f}",
    ] {
        sim_assert_eq!(have: pattern.matches(&json!(uncontained)), want: Some(false));
    }
    for contained in [
        " ",
        " a",
        indoc::indoc! {"
        a
        b"},
        indoc::indoc! {"
        a
         b"},
        "a\n",
        indoc::indoc! {"
        a
        b
    "},
        "",
    ] {
        sim_assert_eq!(have: pattern.matches(&json!(contained)), want: Some(true));
    }
}
