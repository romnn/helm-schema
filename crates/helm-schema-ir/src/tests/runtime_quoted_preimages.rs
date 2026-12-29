use super::*;
use color_eyre::eyre::{self, OptionExt as _};
use test_util::prelude::sim_assert_eq;

#[test]
fn composed_character_edits_retain_the_source_language() -> eyre::Result<()> {
    let transforms = [
        TextTransform::Replace {
            from: ".".to_owned(),
            to: "\"".to_owned(),
        },
        TextTransform::Upper,
        TextTransform::Lower,
    ];
    let states = transformed_input(
        LexicalState::Double,
        &ValuesPath::parse("text"),
        &transforms,
        &PredicateMemo::new(),
    );
    let invalid = states
        .get(&LexicalState::Invalid)
        .ok_or_eyre("missing invalid language")?;
    let helm_schema_core::PredicateKind::Guard(Guard::MatchesPattern { pattern, .. }) =
        invalid.kind()
    else {
        eyre::bail!("expected a direct source pattern");
    };
    let pattern = regress::Regex::new(pattern)?;
    // The replacement closes the surrounding YAML quote; following text breaks the token.
    for (text, want) in [("a.x", true), ("a..x", true), ("plain", false), ("", false)] {
        sim_assert_eq!(have: pattern.find(text).is_some(), want: want, "{text:?}");
    }
    let unsupported = transformed_input(
        LexicalState::Double,
        &ValuesPath::parse("text"),
        &[TextTransform::TrimPrefix("x".to_owned())],
        &PredicateMemo::new(),
    );
    sim_assert_eq!(have: unsupported, want: BTreeMap::new());
    Ok(())
}

#[test]
fn recursive_formatted_objects_do_not_launder_quoted_failures() -> eyre::Result<()> {
    let patterns = patterns(LexicalState::Double, Domain::Map, 3, &[""]);
    let invalid = patterns
        .get(&LexicalState::Invalid)
        .ok_or_eyre("missing object failure language")?;
    for (value, want) in [
        (serde_json::json!({"x": "a\"b"}), true),
        (serde_json::json!({"x": {"y": "a\"b"}, "neutral": 7}), true),
        (serde_json::json!({"x": ["a\"b"]}), true),
        (serde_json::json!({"x": "safe"}), false),
        (serde_json::json!({"x": {"y": 7}}), false),
    ] {
        sim_assert_eq!(have: invalid.matches(&value), want: Some(want), "{value}");
    }
    Ok(())
}

#[test]
fn stable_prefixes_survive_edits_without_inventing_an_unknown_tail() {
    use crate::value::{State, TextBuffer, Value};
    let state = State::new(Value::nil());
    let mut graph = TextBuffer::default();
    graph.bytes("%!s(");
    graph.emit(state.heap.freeze(&Value::unknown()));
    graph.bytes(")");
    let value = state
        .heap
        .freeze(&crate::value::text::capture(&graph, false));
    for (transform, expected) in [
        (TextTransform::Truncate(5), "%!s("),
        (TextTransform::Truncate(-2), ""),
        (TextTransform::TrimSuffix("-x".to_owned()), "%!s("),
        (TextTransform::TrimSuffix("s(x".to_owned()), "%!"),
        (TextTransform::TrimPrefix("%!".to_owned()), "s("),
    ] {
        let prefix = crate::value::text_actions::prefix(&value, &[transform], &mut 1024);
        sim_assert_eq!(have: prefix, want: expected);
    }
}

#[test]
fn case_preimages_do_not_substitute_full_unicode_folding_for_go_rune_mapping() {
    use crate::value::{State, TextBuffer, Value};
    // Go keeps sharp s under upper; Rust's full case mapping expands it to SS.
    // A following trimPrefix SS must not expose a fabricated directive prefix.
    sim_assert_eq!(have: mapped_character('ß', &[TextTransform::Upper]), want: None);
    let state = State::new(Value::nil());
    let mut graph = TextBuffer::default();
    graph.bytes("ß%!");
    graph.emit(state.heap.freeze(&Value::unknown()));
    let source = state
        .heap
        .freeze(&crate::value::text::capture(&graph, false));
    let prefix = crate::value::text_actions::prefix(
        &source,
        &[
            TextTransform::Upper,
            TextTransform::TrimPrefix("SS".to_owned()),
        ],
        &mut 1024,
    );
    sim_assert_eq!(have: prefix, want: "");
}

#[test]
fn replacement_growth_is_bounded_before_allocating_the_result() {
    sim_assert_eq!(have: crate::value::text::bounded_replace("aa", "a", "xxxx", 5), want: None);
    sim_assert_eq!(have: crate::value::text::bounded_replace("é", "", "-", 4), want: Some("-é-".to_owned()));
    let transform = TextTransform::Replace {
        from: "a".to_owned(),
        to: "x".repeat(4096),
    };
    sim_assert_eq!(have: mapped_text("aa", &[transform]), want: None);
}

#[test]
fn formatted_map_keys_keep_their_colon_boundary_before_members() -> eyre::Result<()> {
    let patterns = patterns(LexicalState::PlainStart, Domain::Map, 3, &[""]);
    let invalid = patterns
        .get(&LexicalState::BlockInvalid)
        .ok_or_eyre("missing plain mapping failure language")?;
    for (value, want) in [
        (serde_json::json!({"a: b": {}}), true),
        (serde_json::json!({"a": {}}), false),
        (serde_json::json!({"a": {"b: c": {}}}), true),
        (serde_json::json!({"a": "safe", "b": 7}), false),
    ] {
        sim_assert_eq!(have: invalid.matches(&value), want: Some(want), "{value}");
    }
    Ok(())
}

/// Helm reads a leading `-` before a safe character, and `=` anywhere, as plain text in block
/// and flow, but its manifest splitter cuts a line-start `---` and `- ` opens a nested sequence
/// (transfer/helm-receipts/dash-plain-start/receipts.txt).
#[test]
fn dash_led_flag_words_stay_plain_until_a_third_dash() {
    let end = |text: &str| {
        text.chars()
            .try_fold(LexicalState::PlainStart, LexicalState::step)
    };
    for (text, want) in [
        ("-m", Some(LexicalState::Plain)),
        ("--port=1", Some(LexicalState::Plain)),
        ("--metrics-bind-address=:8080", Some(LexicalState::Plain)),
        ("-_", Some(LexicalState::Plain)),
        ("x=y", Some(LexicalState::Plain)),
        ("-", Some(LexicalState::PlainDash)),
        ("- x", None),
        ("---x", None),
    ] {
        sim_assert_eq!(have: end(text), want: want, "{text:?}");
    }
}

/// Inside a flow collection the same words stay plain, but `[` and `]` end the scalar
/// (transfer/helm-receipts/dash-plain-start/receipts.txt, review r2).
#[test]
fn flow_plain_words_leave_brackets_unknown() {
    let end = |text: &str| {
        text.chars()
            .try_fold(LexicalState::FlowPlainStart, LexicalState::step)
    };
    for (text, want) in [
        ("--x=a", Some(LexicalState::FlowPlain)),
        ("-m", Some(LexicalState::FlowPlain)),
        ("--x=a[b]", None),
        ("a]", None),
        ("[]", Some(LexicalState::FlowEnd)),
    ] {
        sim_assert_eq!(have: end(text), want: want, "{text:?}");
    }
}

/// A serialized number may be negative: after `--` it can spell the `---` that starts a Helm
/// 4.2.3 manifest at column zero (receipts, review r2), so only one dash admits it as a word.
#[test]
fn serialized_numbers_cross_the_two_dash_boundary_like_formatted_ones() {
    let state = crate::value::State::new(crate::value::Value::nil());
    let value = state
        .heap
        .freeze(&crate::value::Value::input(ValuesPath::parse("n")));
    let memo = PredicateMemo::new();
    let number = Predicate::from(Guard::TypeIs {
        path: ValuesPath::parse("n"),
        schema_type: "number".to_owned(),
    });
    for (start, word, admitted) in [
        (LexicalState::PlainDash, LexicalState::Plain, true),
        (LexicalState::PlainDashes, LexicalState::Plain, false),
        (
            LexicalState::FlowPlainDashes,
            LexicalState::FlowPlain,
            false,
        ),
    ] {
        let states = serialized_input(States::from([(start, Predicate::True)]), &value, &memo);
        let word = states.get(&word).cloned().unwrap_or(Predicate::False);
        sim_assert_eq!(
            have: memo.exactly_implies(&number, &word),
            want: admitted,
            "{start:?}"
        );
    }
}

/// A string domain certifies an end only when every word reaches it, after character edits only;
/// whole-text edits are elided where they run when they keep every word, so the reader certifies
/// nothing for them.
#[test]
fn string_domains_certify_only_an_end_every_word_reaches() {
    const NAME: &str = r"[a-z0-9]([-a-z0-9]*[a-z0-9])?(\.[a-z0-9]([-a-z0-9]*[a-z0-9])?)*";
    let certified = |end| States::from([(end, Predicate::True)]);
    for (start, end) in [
        (LexicalState::PlainStart, LexicalState::Plain),
        (LexicalState::Double, LexicalState::Double),
        (LexicalState::Single, LexicalState::Single),
    ] {
        sim_assert_eq!(have: domain(start, NAME, &[]), want: certified(end), "{start:?}");
    }
    let descriptor = "^(?:float64|int64)$";
    sim_assert_eq!(
        have: domain(LexicalState::PlainStart, descriptor, &[TextTransform::Upper]),
        want: certified(LexicalState::Plain),
    );
    for (pattern, transforms) in [
        // `float64` stays plain, `[]x` is a flow sequence followed by text.
        (r"^(?:float64|\[\]x)$", Vec::new()),
        (r"[\s\S]*", Vec::new()),
        (NAME, vec![TextTransform::Truncate(63)]),
        (NAME, vec![TextTransform::TrimSuffix("-".to_owned())]),
    ] {
        sim_assert_eq!(
            have: domain(LexicalState::PlainStart, pattern, &transforms),
            want: States::new(),
            "{pattern} {transforms:?}"
        );
    }
}

#[test]
fn a_line_break_keeps_an_open_flow_collection() {
    for (open, close) in [('[', ']'), ('{', '}')] {
        let prefix = format!("{open}\r\n");
        let state = prefix
            .chars()
            .try_fold(LexicalState::PlainStart, LexicalState::step);
        assert!(state.is_some_and(LexicalState::is_unterminated));
        sim_assert_eq!(
            have: state.and_then(|state| state.step(close)),
            want: Some(LexicalState::FlowEnd),
        );
    }
}

#[test]
fn a_comment_keeps_the_closed_quote_until_a_line_break() {
    let memo = PredicateMemo::new();
    let initial = States::from([(LexicalState::Double, Predicate::True)]);
    let commented = literal(initial, "a\" # : \"", &memo);
    sim_assert_eq!(have: commented, want: States::from([(LexicalState::Comment, Predicate::True)]));
    let bare_line = indoc::indoc! {r#"

        d""#};
    let next_line = literal(commented, bare_line, &memo);
    sim_assert_eq!(have: next_line, want: States::from([(LexicalState::LineWord, Predicate::True)]));
    assert!(literal(next_line.clone(), ": value", &memo).is_empty());
    sim_assert_eq!(
        have: literal(next_line, "\n", &memo),
        want: States::from([(LexicalState::LineInvalid, Predicate::True)]),
    );
}

#[test]
fn invalid_quote_continuations_have_portable_preimages() -> eyre::Result<()> {
    for start in [LexicalState::Escape, LexicalState::FoldedDouble] {
        let language = preimage_language(start, LexicalState::Invalid, &[""], &[])
            .ok_or_eyre("missing invalid continuation language")?;
        let portable = helm_schema_core::re2_to_ecma_pattern(&language)
            .ok_or_eyre("invalid continuation language must fit the portable dialect")?;
        let regex = regress::Regex::new(&portable)?;
        for (text, want) in [("a\"b", true), ("n", false), ("a\" # c", false)] {
            sim_assert_eq!(have: regex.find(text).is_some(), want: want, "{start:?} {text:?}");
        }
    }
    Ok(())
}

/// Every printable ASCII character except `#`, `:`, `<`, `\t` stays plain inside a block plain
/// scalar, whereas YAML 1.1 flow plain scalars also stop at the 6 flow indicators `,?[]{}`
/// (`transfer/helm-receipts/textcap-plain-lexical/`).
#[test]
fn plain_scalar_ascii_alphabet_separates_block_from_flow_indicators() {
    let block_end = |text: &str| {
        text.chars()
            .try_fold(LexicalState::PlainStart, LexicalState::step)
    };
    let flow_end = |text: &str| {
        text.chars()
            .try_fold(LexicalState::FlowPlainStart, LexicalState::step)
    };
    for text in [
        "repo/img@sha256:abcdef",
        "a-%!s(bool=false)",
        "a-%!s(float64=3)",
        "a+b(c)!d%e>f$g&h;i,j?k{l}m",
    ] {
        sim_assert_eq!(have: block_end(text), want: Some(LexicalState::Plain), "{text:?}");
    }
    sim_assert_eq!(have: block_end("a#b"), want: None);
    sim_assert_eq!(have: block_end("a\tb"), want: None);
    sim_assert_eq!(have: block_end("a: b"), want: Some(LexicalState::BlockInvalid));

    sim_assert_eq!(
        have: flow_end("repo/img@sha256:abcdef"),
        want: Some(LexicalState::FlowPlain)
    );
    for indicator in [',', '?', '[', ']', '{', '}'] {
        let sample = format!("a{indicator}b");
        sim_assert_eq!(have: flow_end(&sample), want: None, "{sample:?}");
    }
}

/// Literal `<` that provably cannot start or complete Helm's `<no value>` marker (`<nil>`,
/// `%!s(<nil>)`) steps cleanly, while any marker prefix (`<`, `<no `, `<no value>`) stays unknown
/// (`transfer/helm-receipts/textcap-plain-lexical/`).
#[test]
fn marker_free_literal_less_than_steps_while_marker_prefixes_stay_unknown() {
    let memo = PredicateMemo::new();
    let run = |start, text| literal(States::from([(start, Predicate::True)]), text, &memo);
    sim_assert_eq!(
        have: run(LexicalState::PlainStart, "<nil>"),
        want: States::from([(LexicalState::Plain, Predicate::True)])
    );
    sim_assert_eq!(
        have: run(LexicalState::FlowPlainStart, "<nil>"),
        want: States::from([(LexicalState::FlowPlain, Predicate::True)])
    );
    sim_assert_eq!(
        have: run(LexicalState::Plain, "-%!s(<nil>)"),
        want: States::from([(LexicalState::Plain, Predicate::True)])
    );
    sim_assert_eq!(
        have: run(LexicalState::TruncatableWord, "-%!s(<nil>)"),
        want: States::from([(LexicalState::TruncatableWord, Predicate::True)])
    );
    sim_assert_eq!(
        have: run(LexicalState::PlainStart, "%!s(<nil>)"),
        want: States::from([(LexicalState::DirectiveInvalid, Predicate::True)])
    );
    sim_assert_eq!(
        have: run(LexicalState::PlainStart, "\"%!s(<nil>)/suffix\""),
        want: States::from([(LexicalState::Closed, Predicate::True)])
    );
    sim_assert_eq!(
        have: run(LexicalState::PlainStart, "\"[]/suffix\""),
        want: States::from([(LexicalState::Closed, Predicate::True)])
    );
    sim_assert_eq!(
        have: run(LexicalState::PlainStart, "\"a\" \"b\""),
        want: States::from([(LexicalState::Invalid, Predicate::True)])
    );
    assert!(run(LexicalState::PlainStart, "\"<no value>\"").is_empty());
    // TruncatableStart must still reject `<` so truncating `<nil>` to `<` cannot form `<no value>`.
    assert!(run(LexicalState::TruncatableStart, "<nil>").is_empty());
    for risky in ["<", "<no ", "<no value>", "a<no "] {
        assert!(
            run(LexicalState::Plain, risky).is_empty(),
            "{risky:?} must remain unknown"
        );
    }
}

/// A closed flow collection followed by `:` (`[]://...`, `[]: 1`, `{}://...`) enters
/// `BlockInvalid` on `FlowEnd` while leaving `ClosedCollection` conservative
/// (`transfer/helm-receipts/textcap-plain-lexical/`).
#[test]
fn flow_end_before_colon_marks_block_invalid() {
    let end = |text: &str| {
        text.chars()
            .try_fold(LexicalState::PlainStart, LexicalState::step)
    };
    for sample in [
        "[]://example.com",
        "[]: 1",
        "[] : 1",
        "{}://example.com",
        "[a]: 1",
    ] {
        sim_assert_eq!(have: end(sample), want: Some(LexicalState::BlockInvalid), "{sample:?}");
    }
    sim_assert_eq!(have: LexicalState::ClosedCollection.step(':'), want: None);
}

#[test]
fn serialized_input_lifts_direct_collection_members_and_abstains_on_nested_wildcards()
-> eyre::Result<()> {
    let state = crate::value::State::new(crate::value::Value::nil());
    let memo = PredicateMemo::new();

    let mut direct_path = ValuesPath::parse("spread");
    direct_path.push_each_member();
    let direct_value = state.heap.freeze(&crate::value::Value::input(direct_path));
    let lifted = serialized_input(
        States::from([(LexicalState::TrimPlainStart, Predicate::True)]),
        &direct_value,
        &memo,
    );
    let guard = lifted
        .get(&LexicalState::TruncatableWord)
        .ok_or_eyre("TrimPlainStart should lift boolean/null serialized members")?;
    assert!(
        guard.value_paths().iter().all(|path| !path
            .segments()
            .any(helm_schema_core::Segment::is_each_member)),
        "lifted serialized_input guard must not leak Segment::EachMember: {guard:?}"
    );
    assert!(
        guard.value_paths().contains(&ValuesPath::parse("spread")),
        "lifted serialized_input guard must target parent collection: {guard:?}"
    );

    let mut nested_path = ValuesPath::parse("items");
    nested_path.push_each_member();
    nested_path.push("name");
    let nested_value = state.heap.freeze(&crate::value::Value::input(nested_path));
    let nested = serialized_input(
        States::from([(LexicalState::DoubleSafe, Predicate::True)]),
        &nested_value,
        &memo,
    );
    sim_assert_eq!(have: nested, want: States::new());
    Ok(())
}

/// After a loop, a printed field is known to be one safe word only if every member has a number or
/// a safe text there.
#[test]
fn field_tests_of_one_round_hold_for_every_member_after_the_loop() -> eyre::Result<()> {
    let mut port = ValuesPath::parse("ports");
    port.push_each_member();
    port.push("port");
    let typed = |schema_type: &str| Guard::TypeIs {
        path: port.clone(),
        schema_type: schema_type.to_owned(),
    };
    let word = Guard::MatchesPattern {
        path: port.clone(),
        pattern: "^[a-z]+$".to_owned(),
        templated: false,
    };
    let number = typed("number");
    let lifted = all_members_match(&[&word, &number, &typed("null")]);
    let [lifted] = lifted.as_slice() else {
        eyre::bail!("the tests of one field join: {lifted:?}");
    };
    let helm_schema_core::PredicateKind::Guard(Guard::MatchesValue { path, pattern }) =
        lifted.kind()
    else {
        eyre::bail!("expected a test of the collection: {lifted:?}");
    };
    sim_assert_eq!(have: path, want: &ValuesPath::parse("ports"));
    for (ports, want) in [
        (serde_json::json!([]), true),
        (serde_json::json!([{"port": 80}]), true),
        (
            serde_json::json!([{"port": -5}, {"port": 1.5}, {"port": 1e6}]),
            true,
        ),
        (serde_json::json!([{"port": 80}, {"port": "http"}]), true),
        (
            serde_json::json!({"a": {"port": 80}, "b": {"port": "http"}}),
            true,
        ),
        // One member without the proof is enough to lose it.
        (serde_json::json!([{"port": 80}, {"port": "a: b"}]), false),
        (serde_json::json!([{"port": 80}, {"port": null}]), false),
        (serde_json::json!([{"port": 80}, {"port": true}]), false),
        (serde_json::json!([{"port": 80}, {"port": false}]), false),
        (serde_json::json!([{"port": 80}, {"port": [80]}]), false),
        (serde_json::json!([{"port": 80}, {}]), false),
        (serde_json::json!([{"port": 80}, 80]), false),
        (serde_json::json!(null), false),
        (serde_json::json!(2), false),
    ] {
        sim_assert_eq!(have: pattern.matches(&ports), want: Some(want), "{ports}");
    }
    sim_assert_eq!(have: all_members_match(&[&typed("null"), &typed("boolean")]), want: vec![]);
    Ok(())
}

#[test]
fn closed_sublanguages_enforce_ascii_and_delimiters_for_whole_text_edits() {
    let run = |start: LexicalState, text: &str| text.chars().try_fold(start, LexicalState::step);
    sim_assert_eq!(
        have: run(LexicalState::DoubleSafe, "argo-workflow_1:2"),
        want: Some(LexicalState::DoubleSafe)
    );
    sim_assert_eq!(have: run(LexicalState::DoubleSafe, r"a\b"), want: None);
    sim_assert_eq!(have: run(LexicalState::DoubleSafe, "a\"b"), want: None);
    sim_assert_eq!(have: run(LexicalState::DoubleSafe, "é"), want: None);

    sim_assert_eq!(
        have: run(LexicalState::SingleSafe, r"a\b"),
        want: Some(LexicalState::SingleSafe)
    );
    sim_assert_eq!(have: run(LexicalState::SingleSafe, "a'b"), want: None);
    sim_assert_eq!(have: run(LexicalState::SingleSafe, "é"), want: None);

    sim_assert_eq!(
        have: run(LexicalState::TrimPlainStart, "   abc-123  "),
        want: Some(LexicalState::TruncatableWord)
    );
    sim_assert_eq!(have: run(LexicalState::TrimPlainStart, "   -flag"), want: None);

    sim_assert_eq!(
        have: run(LexicalState::RootedPlainStart, "/var/run/reboot-required"),
        want: Some(LexicalState::TruncatableWord)
    );
    sim_assert_eq!(
        have: run(LexicalState::RootedPlainStart, "var/run/reboot-required"),
        want: None
    );
    sim_assert_eq!(
        have: run(LexicalState::SuffixWordStart, "abc"),
        want: Some(LexicalState::SuffixWord)
    );
    sim_assert_eq!(have: run(LexicalState::SuffixWordStart, "a-b"), want: None);
}

/// Every text of four frequent characters, and every one of three that has a rare one.
fn short_texts() -> Vec<String> {
    let frequent = [' ', '\n', ':', '-', '"', '/', 'a', 'b'];
    let rare = ['<', '>', '\'', '[', '{', '|', '\t', '\r', '\u{2028}'];
    let mut texts = vec![String::new()];
    for (characters, length) in [
        (frequent.to_vec(), 4),
        ([frequent.as_slice(), rare.as_slice()].concat(), 3),
    ] {
        let mut longest = vec![String::new()];
        for _ in 0..length {
            longest = longest
                .iter()
                .flat_map(|text| characters.iter().map(move |last| format!("{text}{last}")))
                .collect();
            texts.extend(longest.iter().cloned());
        }
    }
    texts.sort_unstable();
    texts.dedup();
    texts
}

/// Edits of a text, and what may map its characters afterwards.
fn edits_and_maps() -> (Vec<TextTransform>, Vec<Vec<TextTransform>>) {
    let replace = |from: &str, to: &str| TextTransform::Replace {
        from: from.to_owned(),
        to: to.to_owned(),
    };
    let regex_replace = |replacement: &str| TextTransform::RegexReplace {
        pattern: "[ab]".to_owned(),
        replacement: replacement.to_owned(),
    };
    let edits = vec![
        TextTransform::Truncate(2),
        TextTransform::Truncate(-2),
        TextTransform::TrimPrefix("a".to_owned()),
        TextTransform::TrimPrefix("-".to_owned()),
        TextTransform::TrimSuffix(":".to_owned()),
        TextTransform::TrimAll("-:".to_owned()),
        TextTransform::PathBase,
        TextTransform::PathDir,
        TextTransform::Cut(":".to_owned()),
        replace("a:", "- "),
        replace("ab", "\n"),
        replace("ab", "\""),
        regex_replace("-"),
        regex_replace("\n"),
        TextTransform::CodecRoundTrip,
    ];
    let maps = vec![
        vec![],
        vec![TextTransform::Upper],
        vec![replace("a", " ")],
        vec![replace("a", "\n")],
        vec![replace("a", "\"")],
        vec![replace(".", "\n")],
    ];
    (edits, maps)
}

/// A plan promises where an edited text ends from where its source ends, whatever the source.
/// The edits run here as Go runs them, on every short text over the characters that matter.
#[test]
fn edited_plans_hold_for_every_text_they_admit() {
    let run = |start: LexicalState, text: &str| text.chars().try_fold(start, LexicalState::step);
    let map = |text: &str, maps: &[TextTransform]| {
        text.chars()
            .map(|character| mapped_character(character, maps))
            .collect::<Option<String>>()
    };
    let run_edit = |edit: &TextTransform, text: &str| match edit {
        TextTransform::RegexReplace {
            pattern: _,
            replacement,
        } => Some(text.replace(['a', 'b'], replacement)),
        TextTransform::CodecRoundTrip => Some(text.to_owned()),
        edit => edit.apply(text, 4096),
    };
    let texts = short_texts();
    let (edits, maps) = edits_and_maps();
    let states = [
        LexicalState::PlainStart,
        LexicalState::PlainDash,
        LexicalState::PlainDashes,
        LexicalState::Plain,
        LexicalState::PlainColon,
        LexicalState::Double,
        LexicalState::Single,
        LexicalState::Inline,
        LexicalState::TrimInlineStart,
        LexicalState::TrimInline,
        LexicalState::TrimInlineEnd,
    ];
    let mut admitted = std::collections::BTreeMap::<LexicalState, usize>::new();
    let mut check = |state: LexicalState,
                     op: EditedOp<'_>,
                     maps: &[TextTransform],
                     edit: &dyn Fn(&str) -> Option<String>| {
        for EditedPlan {
            source_start,
            source_end,
            target_end,
        } in state.edited_plans(op, maps)
        {
            for text in &texts {
                let Some(source) = map(text, maps) else {
                    continue;
                };
                if run(source_start, &source) != Some(source_end) {
                    continue;
                }
                let Some(output) = edit(text).and_then(|text| map(&text, maps)) else {
                    continue;
                };
                // The inline states promise nothing about the text, only what follows from it.
                let start = match target_end {
                    LexicalState::Inline | LexicalState::TrimInline => target_end,
                    _ => state,
                };
                sim_assert_eq!(
                    have: (text, &output, run(start, &output)),
                    want: (text, &output, Some(target_end)),
                    "{state:?} {op:?} {maps:?}"
                );
                *admitted.entry(target_end).or_default() += 1;
            }
        }
    };
    for state in states {
        for maps in &maps {
            for edit in &edits {
                check(state, EditedOp::Text(edit), maps, &|text: &str| {
                    run_edit(edit, text)
                });
            }
            check(state, EditedOp::Trim, maps, &|text: &str| {
                Some(text.trim().to_owned())
            });
            for (start, end) in [(0, 1), (0, 2), (1, 2), (1, 3), (2, 4)] {
                check(state, EditedOp::Substring, maps, &|text: &str| {
                    text.get(start..end).map(str::to_owned)
                });
            }
        }
    }
    for state in [
        LexicalState::Plain,
        LexicalState::Double,
        LexicalState::Inline,
        LexicalState::TrimInline,
    ] {
        assert!(admitted.contains_key(&state), "no text reaches {state:?}");
    }
}
