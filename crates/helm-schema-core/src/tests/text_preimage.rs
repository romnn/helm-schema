use color_eyre::eyre::{self, OptionExt as _};
use indoc::indoc;
use test_util::prelude::sim_assert_eq;

use std::collections::BTreeSet;

use super::{TextPreimage, pattern_end_states};

fn language(relation: &TextPreimage, pattern: &str) -> eyre::Result<regress::Regex> {
    let schema = relation
        .pattern_schema(pattern)
        .ok_or_else(|| eyre::eyre!("no language for {pattern:?}"))?;
    let pattern = schema
        .get("pattern")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| eyre::eyre!("no source reaches {pattern:?}"))?;
    Ok(regress::Regex::new(pattern)?)
}

#[test]
fn literal_boundaries_and_expanding_characters_compose() -> eyre::Result<()> {
    let relation = TextPreimage {
        before: "pre".to_owned(),
        after: "post".to_owned(),
        characters: [(b'x', "yz".to_owned())].into_iter().collect(),
    };
    let pattern = language(&relation, "^pre(yz){2}post$")?;
    for (text, want) in [
        ("xx", true),
        ("x", false),
        ("xxx", false),
        ("yz", false),
        ("", false),
    ] {
        sim_assert_eq!(have: pattern.find(text).is_some(), want: want, "{text:?}");
    }
    sim_assert_eq!(have: relation.apply("xx", 13), want: Some("preyzyzpost".to_owned()));
    sim_assert_eq!(have: relation.apply("xx", 9), want: None);
    Ok(())
}

#[test]
fn composition_maps_literal_affixes_once() -> eyre::Result<()> {
    let inner = TextPreimage {
        before: "a".to_owned(),
        after: "b".to_owned(),
        ..TextPreimage::default()
    };
    let outer = TextPreimage {
        before: "[".to_owned(),
        after: "]".to_owned(),
        characters: [(b'a', "A".to_owned()), (b'b', "B".to_owned())]
            .into_iter()
            .collect(),
    };
    let relation = inner.then(&outer).ok_or_eyre("missing composed relation")?;
    sim_assert_eq!(have: relation.apply("x", 32), want: Some("[AxB]".to_owned()));
    let pattern = language(&relation, r"^\[AxB\]$")?;
    sim_assert_eq!(have: pattern.find("x").is_some(), want: true);
    sim_assert_eq!(have: pattern.find("xx").is_some(), want: false);
    Ok(())
}

/// A relation that writes no text of a pattern's language refuses every ASCII source, which is a
/// known answer: `upper` never writes a lowercase letter.
#[test]
fn a_language_no_source_reaches_is_empty_rather_than_unknown() {
    let upper = TextPreimage {
        characters: (b'a'..=b'z')
            .map(|byte| (byte, char::from(byte.to_ascii_uppercase()).to_string()))
            .collect(),
        ..TextPreimage::default()
    };
    sim_assert_eq!(have: upper.pattern_schema("^ab$"), want: Some(serde_json::json!(false)));
    sim_assert_eq!(
        have: upper.schema_preimage(&serde_json::json!({"enum": ["ab"]})),
        want: serde_json::json!({"anyOf": [
            {"anyOf": [false]},
            {"type": "string", "pattern": r"[^\x00-\x7f]"},
            {"not": {"type": "string"}},
        ]})
    );
}

#[test]
fn suffixes_after_a_comment_keep_the_prefix_language() -> eyre::Result<()> {
    let relation = TextPreimage {
        after: ":tag".to_owned(),
        ..TextPreimage::default()
    };
    let pattern = language(&relation, r"^true[ \t]+#[\s\S]*$")?;
    for (text, want) in [
        ("true #b", true),
        ("true", false),
        ("true#b", false),
        ("a #b", false),
    ] {
        sim_assert_eq!(have: pattern.find(text).is_some(), want: want, "{text:?}");
    }
    Ok(())
}

#[test]
fn unsupported_regexes_and_unicode_sources_remain_unknown() {
    let relation = TextPreimage::default();
    sim_assert_eq!(have: relation.schema_preimage(&serde_json::json!({"pattern": "(?=x)"})), want: serde_json::json!({}));
    sim_assert_eq!(have: relation.apply("ß", 32), want: None);
    for pattern in [
        r"\Avalue\z",
        r"\a",
        "[a&&b]",
        "[[:alpha:]]",
        r"\x{41}",
        "(?s:.)",
    ] {
        sim_assert_eq!(have: relation.schema_preimage(&serde_json::json!({"pattern": pattern})), want: serde_json::json!({}), "{pattern}");
    }
}

#[test]
fn pattern_preimages_preserve_dot_line_break_semantics() -> eyre::Result<()> {
    let relation = TextPreimage::default();
    let pattern = language(&relation, "^a.b$")?;
    for (text, want) in [
        ("axb", true),
        ("a b", true),
        (
            indoc! {"
            a
            b"},
            false,
        ),
        ("a\rb", false),
    ] {
        sim_assert_eq!(have: pattern.find(text).is_some(), want: want, "{text:?}");
    }
    sim_assert_eq!(have: relation.pattern_schema("(?m)^x$"), want: None);
    Ok(())
}

#[test]
fn finite_preimages_and_reference_siblings_preserve_schema_algebra() {
    let relation = TextPreimage::default();
    let empty = serde_json::json!({"anyOf": [false,
        {"type": "string", "pattern": r"[^\x00-\x7f]"},
        {"not": {"type": "string"}}]});
    for schema in [
        serde_json::json!({"enum": [7, null, false]}),
        serde_json::json!({"const": 7}),
    ] {
        sim_assert_eq!(have: relation.schema_preimage(&schema), want: empty);
    }
    sim_assert_eq!(have: relation.schema_preimage(&serde_json::json!({
        "$ref": "#/definitions/anything", "type": "integer", "pattern": "^never$",
        "definitions": {"anything": {}}
    })), want: serde_json::json!({}));
}

/// The product reports every end the caller's automaton reaches on some word, and an unknown
/// end for words with no transition or with non-ASCII bytes.
#[test]
fn pattern_end_states_cover_every_word() -> eyre::Result<()> {
    let parity = |count: &u8, character: char| (character == 'a').then_some((count + 1) % 2);
    sim_assert_eq!(
        have: pattern_end_states("a{2}|a{4}", 0, parity, 64),
        want: Some(BTreeSet::from([Some(0)])),
    );
    sim_assert_eq!(
        have: pattern_end_states("a{1,2}", 0, parity, 64),
        want: Some(BTreeSet::from([Some(0), Some(1)])),
    );
    sim_assert_eq!(
        have: pattern_end_states("ab", 0, parity, 64),
        want: Some(BTreeSet::from([None])),
    );
    let ends = pattern_end_states(r"[\s\S]", 0, |_: &u8, _| Some(0), 64)
        .ok_or_eyre("a one-byte language is bounded")?;
    sim_assert_eq!(have: ends, want: BTreeSet::from([Some(0), None]));
    sim_assert_eq!(have: pattern_end_states("a*", 0_u8, |count, _| count.checked_add(1), 8), want: None);
    Ok(())
}
