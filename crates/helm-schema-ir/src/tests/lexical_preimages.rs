//! Laws: every lexical preimage is a sound subset, and an exact one equals the true preimage.

use color_eyre::eyre::{self, OptionExt as _};
use helm_schema_core::ValuePattern;
use indoc::indoc;
use test_util::prelude::sim_assert_eq;

use super::{
    Lexical, NumberDisjoint, PrintedDisjoint, any_string, printed_disjoint, text_preimage,
};
use crate::value::relationship::TextTransform;

const DURATION: &str = r"^[+-]?(0|((0*[0-9]{1,19}(\.[0-9]*)?|\.[0-9]+)ns|(0*[0-9]{1,16}(\.[0-9]*)?|\.[0-9]+)(us|µs|μs)|(0*[0-9]{1,13}(\.[0-9]*)?|\.[0-9]+)ms|(0*[0-9]{1,10}(\.[0-9]*)?|\.[0-9]+)s|(0*[0-9]{1,9}(\.[0-9]*)?|\.[0-9]+)m|(0*[0-9]{1,7}(\.[0-9]*)?|\.[0-9]+)h)+)$";

const SEMVER: &str = r"^v?(0*[0-9]{1,20})(\.0*[0-9]{1,20})?(\.0*[0-9]{1,20})?(-(0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)(\.(0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*))*)?(\+([0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*))?$";

const SAMPLES: &[&str] = &[
    "",
    "v",
    "1.2.3",
    "v1.2.3",
    "vv1.2.3",
    "1.2.3-jmx",
    "1.2.3-jmx-jmx",
    "junk-jmx",
    "v-jmx-7.80.1",
    "1.2.3@sha256:abc",
    "v1.2.3@sha256:abc",
    "@1.2.3",
    // Go's `@.*$` erases from the first `@` after the last newline: this keeps "1.2.3@x\n1.2.3".
    indoc! {"
        1.2.3@x
        1.2.3@y"},
    "1.2.3@",
    "1.2.3@a@b",
    indoc! {"
        1.2.3@a
        b"},
    indoc! {"
        1.2
        @x"},
    // A token before the newline and another after it: Go keeps "a@b\nx-jmx" and "a@b\nc.d".
    indoc! {"
        a@b
        x-jmx@d"},
    indoc! {"
        a@b
        c.d@e"},
    "garbage",
    "latest-1.2.3",
    "master",
    "1.2.3 ",
];

fn output_patterns() -> Vec<ValuePattern> {
    let semver = ValuePattern::String {
        pattern: SEMVER.to_owned(),
    };
    vec![
        semver.clone(),
        ValuePattern::Not(Box::new(semver.clone())),
        ValuePattern::AllOf(vec![
            semver,
            ValuePattern::String {
                pattern: r"^v?0*1\.".to_owned(),
            },
        ]),
        ValuePattern::String {
            pattern: "jmx$".to_owned(),
        },
        ValuePattern::String {
            pattern: r"\.".to_owned(),
        },
        ValuePattern::Not(Box::new(ValuePattern::String {
            pattern: "jmx$".to_owned(),
        })),
        ValuePattern::Not(Box::new(ValuePattern::String {
            pattern: r"\.".to_owned(),
        })),
    ]
}

fn transforms() -> Vec<TextTransform> {
    vec![
        TextTransform::TrimPrefix("v".to_owned()),
        TextTransform::TrimSuffix("-jmx".to_owned()),
        TextTransform::Replace {
            from: "latest-".to_owned(),
            to: String::new(),
        },
        TextTransform::Cut("@".to_owned()),
        TextTransform::RegexReplace {
            pattern: "@.*$".to_owned(),
            replacement: String::new(),
        },
        TextTransform::RegexReplace {
            pattern: r"@[^\n]*$".to_owned(),
            replacement: String::new(),
        },
    ]
}

/// The reference semantics of each transform, as Go executes it.
fn executed(transform: &TextTransform, text: &str) -> eyre::Result<String> {
    match transform {
        TextTransform::RegexReplace {
            pattern,
            replacement,
        } => Ok(regex::Regex::new(pattern)?
            .replace_all(text, replacement.as_str())
            .into_owned()),
        transform => transform.apply(text, 4096).ok_or_eyre("transform declined"),
    }
}

fn matches(pattern: &ValuePattern, text: &str) -> eyre::Result<bool> {
    pattern
        .matches(&serde_json::Value::String(text.to_owned()))
        .ok_or_eyre("pattern did not compile")
}

#[test]
fn preimages_are_sound_and_exact_ones_are_complete() -> eyre::Result<()> {
    let transforms = transforms();
    let outputs = output_patterns();
    let mut produced = 0_usize;
    let mut exact = 0_usize;
    for transform in &transforms {
        for output in &outputs {
            let Some(Lexical {
                pattern,
                exact: complete,
            }) = text_preimage(transform, output)
            else {
                continue;
            };
            produced += 1;
            exact += usize::from(complete);
            for sample in SAMPLES {
                let image = matches(output, &executed(transform, sample)?)?;
                let preimage = matches(&pattern, sample)?;
                assert!(
                    !preimage || image,
                    "unsound preimage: {transform:?} {output:?} at {sample:?} via {pattern:?}"
                );
                if complete {
                    sim_assert_eq!(have: preimage, want: image);
                }
            }
        }
    }
    // Every catalogued transform produces a sound preimage, including Go's `@.*$` line-tail form.
    sim_assert_eq!(have: produced, want: transforms.len() * outputs.len());
    // The line-tail regex erasure is a subset: multi-line sources with an erased tail stay undecided.
    sim_assert_eq!(have: exact, want: 21);
    Ok(())
}

#[test]
fn replacement_preimage_stays_a_subset() -> eyre::Result<()> {
    let output = ValuePattern::String {
        pattern: SEMVER.to_owned(),
    };
    let preimage = text_preimage(
        &TextTransform::Replace {
            from: "master".to_owned(),
            to: "1.20.0".to_owned(),
        },
        &output,
    )
    .ok_or_eyre("replace keeps its identity region")?;
    sim_assert_eq!(have: preimage.exact, want: false);
    sim_assert_eq!(have: matches(&preimage.pattern, "master")?, want: false);
    sim_assert_eq!(have: matches(&preimage.pattern, "1.2.3")?, want: true);
    Ok(())
}

#[test]
fn printed_disjoint_detects_duration_semver_and_anchored_patterns() -> eyre::Result<()> {
    let not_pattern = |pattern: &str| {
        ValuePattern::Not(Box::new(ValuePattern::String {
            pattern: pattern.to_owned(),
        }))
    };

    // Duration (`time.ParseDuration`): accepts `"0"` / `"-0"` (numeric 0), rejects non-zero
    // numbers, booleans, arrays, objects and nil (`"<nil>"`).
    let duration = printed_disjoint(&not_pattern(DURATION), Some("<nil>"));
    sim_assert_eq!(
        have: duration,
        want: PrintedDisjoint {
            null: true,
            bool_true: true,
            bool_false: true,
            array: true,
            object: true,
            number: NumberDisjoint::NonZero,
        }
    );

    // Composed two-step `toString` / `printf "%v"` (`AllOf([any_string(), Not(DURATION)])`) keeps
    // the same disjointness even when `complementary == false`.
    let two_step = printed_disjoint(
        &ValuePattern::AllOf(vec![any_string(), not_pattern(DURATION)]),
        Some("<nil>"),
    );
    sim_assert_eq!(have: two_step, want: duration);

    // Composed `trimPrefix "v"` before `mustDateModify`: `AnyOf` preserves non-string disjointness.
    let trimmed = text_preimage(
        &TextTransform::TrimPrefix("v".to_owned()),
        &not_pattern(DURATION),
    )
    .ok_or_eyre("trimPrefix preimage")?;
    sim_assert_eq!(
        have: printed_disjoint(&trimmed.pattern, Some("<nil>")),
        want: duration
    );

    // Semver accepts numeric `"0"`, `"1"`, `"1.5"`, rejects nil/bool/array/object.
    sim_assert_eq!(
        have: printed_disjoint(&not_pattern(SEMVER), Some("<nil>")),
        want: PrintedDisjoint {
            null: true,
            bool_true: true,
            bool_false: true,
            array: true,
            object: true,
            number: NumberDisjoint::None,
        }
    );

    // Anchored `^[a-z]+$` accepts `"true"` / `"false"`, rejects nil, all numbers, arrays, objects.
    sim_assert_eq!(
        have: printed_disjoint(&not_pattern("^[a-z]+$"), Some("<nil>")),
        want: PrintedDisjoint {
            null: true,
            bool_true: false,
            bool_false: false,
            array: true,
            object: true,
            number: NumberDisjoint::All,
        }
    );

    // Nullable prefix `^a?` matches empty prefix at position 0 of every string, so no kind is
    // proved disjoint.
    sim_assert_eq!(
        have: printed_disjoint(&not_pattern("^a?"), Some("<nil>")),
        want: PrintedDisjoint::default()
    );

    // Unanchored `[a-z]+` matches `"1e+06"`, `"[a]"`, `"map[]"`, `"true"`, `"false"`, `"<nil>"`.
    sim_assert_eq!(
        have: printed_disjoint(&not_pattern("[a-z]+"), Some("<nil>")),
        want: PrintedDisjoint::default()
    );

    // Unanchored `foo` cannot match any finite Go `%v` number (`0-9.-+eE`) or booleans/nil,
    // while containers (`[foo]`, `map[foo:1]`) stay undecided.
    sim_assert_eq!(
        have: printed_disjoint(&not_pattern("foo"), Some("<nil>")),
        want: PrintedDisjoint {
            null: true,
            bool_true: true,
            bool_false: true,
            array: false,
            object: false,
            number: NumberDisjoint::All,
        }
    );

    // Multiline `(?m)^foo$` can match inside a multi-line map/slice value, so containers abstain.
    let multiline = printed_disjoint(&not_pattern("(?m)^foo$"), Some("<nil>"));
    sim_assert_eq!(have: multiline.array, want: false);
    sim_assert_eq!(have: multiline.object, want: false);
    sim_assert_eq!(have: multiline.number, want: NumberDisjoint::None);
    Ok(())
}

#[test]
fn printed_disjoint_is_sound_against_go_percent_v_spellings() -> eyre::Result<()> {
    let patterns = [
        DURATION,
        SEMVER,
        "^[a-z]+$",
        "^a?",
        "a?$",
        "^a?$",
        "[a-z]+",
        "^foo",
        "foo$",
        "foo",
        "^[0-9]+$",
        "^0$",
        "^[+-]?0$",
        r"^\+0$",
        "^$",
        "(?m)^foo$",
        "(?i)^true$",
    ];
    let samples: &[(&str, serde_json::Value)] = &[
        ("<nil>", serde_json::Value::Null),
        ("true", serde_json::Value::Bool(true)),
        ("false", serde_json::Value::Bool(false)),
        ("0", serde_json::json!(0)),
        ("-0", serde_json::json!(0.0)),
        ("1", serde_json::json!(1)),
        ("-1", serde_json::json!(-1)),
        ("1.5", serde_json::json!(1.5)),
        ("1e+06", serde_json::json!(1_000_000)),
        ("1e-05", serde_json::json!(0.00001)),
        ("[]", serde_json::json!([])),
        ("[a]", serde_json::json!(["a"])),
        ("[foo]", serde_json::json!(["foo"])),
        ("map[]", serde_json::json!({})),
        ("map[a:1]", serde_json::json!({"a": 1})),
        (
            indoc::indoc! {"
                map[a:
                foo
                ]"},
            serde_json::json!({"a": indoc::indoc! {"
                
                foo
            "}}),
        ),
    ];
    for pattern in patterns {
        let output = ValuePattern::String {
            pattern: pattern.to_owned(),
        };
        let unmatched = ValuePattern::Not(Box::new(output.clone()));
        let disjoint = printed_disjoint(&unmatched, Some("<nil>"));
        for (spelling, constant) in samples {
            if disjoint.matches_constant(constant) {
                assert!(
                    !matches(&output, spelling)?,
                    "unsound disjointness: {pattern:?} matched {spelling:?} ({constant:?}) despite {disjoint:?}"
                );
            }
        }
    }
    Ok(())
}
