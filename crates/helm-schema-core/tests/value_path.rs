//! Structural and wire compatibility tests for the values-path carrier.

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::hash::{Hash as _, Hasher as _};

use helm_schema_core::{Segment, ValuesPath};
use test_util::prelude::sim_assert_eq;

#[test]
fn path_construction_and_navigation_are_structural() {
    let parsed = ValuesPath::parse(r"service.annotations.prometheus\.io\\path.*");
    sim_assert_eq!(
        have: parsed.segments().collect::<Vec<_>>(),
        want: vec![
            &Segment::Literal("service".to_string()),
            &Segment::Literal("annotations".to_string()),
            &Segment::Literal("prometheus.io\\path".to_string()),
            &Segment::EachMember,
        ]
    );
    sim_assert_eq!(
        have: parsed.encode(),
        want: r"service.annotations.prometheus\.io\\path.*"
    );

    let item_parent = parsed.item_parent().map(|path| path.encode());
    sim_assert_eq!(
        have: item_parent,
        want: Some(r"service.annotations.prometheus\.io\\path".to_string())
    );
    let item_parent = ValuesPath::parse(r"service.annotations.prometheus\.io\\path");
    assert!(parsed.is_descendant_of(&item_parent));
    assert!(!item_parent.is_descendant_of(&item_parent));

    let mut rebuilt = ValuesPath::from_segments(["service", "annotations"]);
    rebuilt.push("prometheus.io\\path");
    rebuilt.push_each_member();
    sim_assert_eq!(have: rebuilt, want: parsed);
}

#[test]
fn an_empty_literal_key_round_trips_as_a_path_segment() {
    let mut path = ValuesPath::from_segments(["a"]);
    path.push("");
    path.push("b");
    sim_assert_eq!(have: path.encode().as_str(), want: r"a.\e.b");
    sim_assert_eq!(have: ValuesPath::parse(&path.encode()), want: path);
    assert_ne!(path, ValuesPath::parse("a.b"));
    assert_ne!(ValuesPath::from_segments([""]), ValuesPath::default());
}

#[test]
fn cloned_paths_mutate_independently_and_keep_the_empty_root() {
    let mut original = ValuesPath::from_segments(["service", "prometheus.io", "*"]);
    let retained = original.clone();
    let mut literal = original.clone();
    let mut ranged = original.clone();
    original.push("original");
    literal.push("child");
    ranged.push_each_member();
    sim_assert_eq!(
        have: [retained.encode(), original.encode(), literal.encode(), ranged.encode()],
        want: [
            r"service.prometheus\.io.\*".to_owned(),
            r"service.prometheus\.io.\*.original".to_owned(),
            r"service.prometheus\.io.\*.child".to_owned(),
            r"service.prometheus\.io.\*.*".to_owned(),
        ]
    );
    sim_assert_eq!(have: ranged.parent(), want: Some(retained));
    let mut root = ValuesPath::default();
    let untouched = root.clone();
    root.push_each_member();
    sim_assert_eq!(have: root, want: ValuesPath::parse("*"));
    sim_assert_eq!(have: untouched, want: ValuesPath::parse(""));
    sim_assert_eq!(have: ValuesPath::default(), want: ValuesPath::parse(""));
    sim_assert_eq!(have: format!("{:?}", ValuesPath::default()), want: "ValuesPath { segments: [], encoded: \"\" }");
}

#[test]
fn equal_paths_hash_alike_after_construction_and_forked_mutation() {
    let hash = |path: &ValuesPath| {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        path.hash(&mut hasher);
        hasher.finish()
    };
    let mut paths = vec![ValuesPath::default(), ValuesPath::parse("")];
    let original = ValuesPath::from_segments(["a.b", "*", "東京"]);
    let mut fork = original.clone();
    fork.push("child");
    paths.extend([original, fork]);
    for path in paths {
        let reparsed = ValuesPath::parse(&path.encode());
        sim_assert_eq!(have: hash(&path), want: hash(&reparsed));
        sim_assert_eq!(have: &path, want: &reparsed);
        let mut extended = path.clone();
        extended.push_each_member();
        let rebuilt = ValuesPath::from_segments(extended.segments().cloned());
        sim_assert_eq!(have: hash(&extended), want: hash(&rebuilt));
        sim_assert_eq!(have: extended, want: rebuilt);
    }
}

#[test]
fn parse_and_encode_preserve_legacy_canonical_spelling() {
    for (encoded, segments, canonical) in [
        ("", vec![], ""),
        (".a..b.", vec!["a", "b"], "a.b"),
        (r"a\.b.c", vec!["a.b", "c"], r"a\.b.c"),
        (r"a\\b.c", vec!["a\\b", "c"], r"a\\b.c"),
        (r"a\qb", vec![r"a\qb"], r"a\\qb"),
    ] {
        let path = ValuesPath::parse(encoded);
        sim_assert_eq!(
            have: path.segments().cloned().collect::<Vec<_>>(),
            want: segments.into_iter().map(Segment::from).collect::<Vec<_>>()
        );
        sim_assert_eq!(have: path.encode(), want: canonical);
    }
}

#[test]
fn serde_preserves_the_encoded_string_wire() -> serde_json::Result<()> {
    let path = ValuesPath::from_segments(["service", "prometheus.io/path", r"a\b"]);
    let encoded = serde_json::to_value(&path)?;
    sim_assert_eq!(
        have: encoded,
        want: serde_json::json!(r"service.prometheus\.io/path.a\\b")
    );
    let decoded: ValuesPath = serde_json::from_value(encoded)?;
    sim_assert_eq!(have: decoded, want: path);
    Ok(())
}

#[test]
fn literal_star_and_each_member_are_distinct() -> serde_json::Result<()> {
    let literal = ValuesPath::from_segments(["sets", "*"]);
    let ranged = ValuesPath::parse("sets.*");

    sim_assert_eq!(have: literal.encode(), want: r"sets.\*");
    sim_assert_eq!(have: ranged.encode(), want: "sets.*");
    sim_assert_eq!(
        have: helm_schema_core::append_value_path("sets", "*"),
        want: r"sets.\*"
    );
    sim_assert_eq!(
        have: helm_schema_core::append_each_member_value_path("sets"),
        want: "sets.*"
    );
    sim_assert_eq!(
        have: helm_schema_core::join_encoded_value_path(["sets", "*"]),
        want: "sets.*"
    );
    sim_assert_eq!(
        have: helm_schema_core::join_encoded_value_path(["sets", r"\*"]),
        want: r"sets.\*"
    );
    sim_assert_eq!(have: literal.item_parent(), want: None);
    sim_assert_eq!(
        have: ranged.item_parent(),
        want: Some(ValuesPath::from_segments(["sets"]))
    );
    sim_assert_eq!(
        have: serde_json::from_str::<ValuesPath>(&serde_json::to_string(&literal)?)?,
        want: literal
    );
    let backslash_star = Segment::Literal(r"\*".to_string());
    sim_assert_eq!(have: backslash_star.encode_component(), want: r"\\*");
    sim_assert_eq!(
        have: Segment::from_encoded_component(&backslash_star.encode_component()),
        want: backslash_star
    );
    Ok(())
}

#[test]
fn ordering_matches_legacy_encoded_strings() {
    let segments = [
        Segment::Literal("a".to_string()),
        Segment::Literal("b".to_string()),
        Segment::Literal("a.b".to_string()),
        Segment::Literal(r"a\b".to_string()),
        Segment::Literal("*".to_string()),
        Segment::Literal("-".to_string()),
        Segment::Literal("/".to_string()),
        Segment::Literal(" ".to_string()),
        Segment::Literal("a*b".to_string()),
        Segment::Literal("é".to_string()),
        Segment::Literal("東京".to_string()),
        Segment::EachMember,
    ];
    let mut paths = vec![ValuesPath::default()];
    for first in &segments {
        paths.push(ValuesPath::from_segments([first]));
        for second in &segments {
            paths.push(ValuesPath::from_segments([first, second]));
        }
    }
    let encoded = paths.iter().map(ValuesPath::encode).collect::<Vec<_>>();

    for (left_index, left) in paths.iter().enumerate() {
        for (right_index, right) in paths.iter().enumerate() {
            let comparison = left.cmp(right);
            sim_assert_eq!(
                have: comparison,
                want: encoded[left_index].cmp(&encoded[right_index])
            );
            sim_assert_eq!(
                have: comparison == Ordering::Equal,
                want: left == right
            );
        }
    }

    let have = paths.iter().cloned().collect::<BTreeSet<_>>();
    let have = have.iter().map(ValuesPath::encode).collect::<Vec<_>>();
    let want = paths
        .iter()
        .map(ValuesPath::encode)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    sim_assert_eq!(have: have, want: want);
}

#[test]
fn segment_ordering_matches_legacy_encoded_components() {
    let segments = [
        Segment::Literal("a".to_string()),
        Segment::Literal("a.b".to_string()),
        Segment::Literal(r"a\b".to_string()),
        Segment::Literal("*".to_string()),
        Segment::Literal("-".to_string()),
        Segment::Literal("/".to_string()),
        Segment::Literal(" ".to_string()),
        Segment::Literal("é".to_string()),
        Segment::Literal("東京".to_string()),
        Segment::EachMember,
    ];
    let encoded = segments
        .iter()
        .map(Segment::encode_component)
        .collect::<Vec<_>>();

    for (left_index, left) in segments.iter().enumerate() {
        for (right_index, right) in segments.iter().enumerate() {
            let comparison = left.cmp(right);
            sim_assert_eq!(
                have: comparison,
                want: encoded[left_index].cmp(&encoded[right_index])
            );
            sim_assert_eq!(
                have: comparison == Ordering::Equal,
                want: left == right
            );
        }
    }
}

#[test]
fn a_path_reads_its_innermost_ranged_member() {
    for (path, member) in [
        ("groups", None),
        ("groups.*", Some("groups.*")),
        ("groups.*.name", Some("groups.*")),
        ("groups.*.items.*.name", Some("groups.*.items.*")),
    ] {
        sim_assert_eq!(
            have: ValuesPath::parse(path).ranged_member(),
            want: member.map(ValuesPath::parse),
            "{path}"
        );
    }
}
