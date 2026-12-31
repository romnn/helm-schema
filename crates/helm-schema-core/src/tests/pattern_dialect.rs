use color_eyre::eyre::{self, OptionExt as _, WrapErr as _};
use test_util::prelude::sim_assert_eq;

use super::{
    ecma_case_folded_pattern, escape_regex_literal, normalize_schema_pattern_dialects,
    unicode_mode_escaped_pattern,
};

#[test]
fn go_regex_literal_escaping_leaves_re2_hyphens_bare() {
    sim_assert_eq!(
        have: escape_regex_literal("prefix-with.+symbols"),
        want: r"prefix-with\.\+symbols"
    );
}

#[test]
fn leading_case_insensitive_group_folds_exactly() {
    sim_assert_eq!(
        have: ecma_case_folded_pattern("^(?i)(abort|warn)?$"),
        want: Some("^([aA][bB][oO][rR][tT]|[wW][aA][rR][nN])?$".to_string()),
    );
    sim_assert_eq!(
        have: ecma_case_folded_pattern("(?i)x-.*"),
        want: Some("[xX]-.*".to_string()),
    );
    sim_assert_eq!(
        have: ecma_case_folded_pattern("^(?i)(?:no|off)$"),
        want: Some("^(?:[nN][oO]|[oO][fF][fF])$".to_string()),
    );
}

#[test]
fn fold_keeps_unicode_simple_fold_partners() {
    sim_assert_eq!(
        have: ecma_case_folded_pattern("^(?i)ks$"),
        want: Some("^[kK\u{212A}][sS\u{017F}]$".to_string()),
    );
    sim_assert_eq!(
        have: ecma_case_folded_pattern("^(?i)[ks]$"),
        want: Some("^[kK\u{212A}sS\u{017F}]$".to_string()),
    );
}

#[test]
fn fold_handles_classes_and_negations_member_wise() {
    sim_assert_eq!(
        have: ecma_case_folded_pattern("^(?i)[abc7_.-]+$"),
        want: Some("^[aAbBcC7_.-]+$".to_string()),
    );
    sim_assert_eq!(
        have: ecma_case_folded_pattern("^(?i)[^ab]$"),
        want: Some("^[^aAbB]$".to_string()),
    );
    sim_assert_eq!(
        have: ecma_case_folded_pattern(r"^(?i)a\.b\d+$"),
        want: Some(r"^[aA]\.[bB]\d+$".to_string()),
    );
}

#[test]
fn unfoldable_constructs_abstain() {
    for pattern in [
        // no leading global flag group at all
        "^(abort|warn)?$",
        // letter ranges cannot fold member-wise
        "^(?i)[a-z]+$",
        // indirect letter escapes and group references
        r"^(?i)\x41$",
        r"^(?i)\p{L}$",
        r"^(?i)(a)\1$",
        // lookaround, named groups, mid-pattern flags
        "^(?i)(?=a)b$",
        "^(?i)(?P<name>a)$",
        "^(?i)a(?m)b$",
        // non-ASCII case orbits (σ/Σ/ς) are not char-wise foldable
        "^(?i)σ$",
        // unterminated class
        "^(?i)[ab$",
    ] {
        sim_assert_eq!(
            have: ecma_case_folded_pattern(pattern),
            want: None,
            "pattern {pattern:?} must abstain",
        );
    }
}

#[test]
fn normalization_walks_schema_positions_only() {
    let mut schema = serde_json::json!({
        "type": "object",
        "properties": {
            "strategy": { "type": "string", "pattern": "^(?i)(abort|warn)?$" },
            // A property NAMED pattern: its value is a schema, and the
            // instance-data spelling inside `enum`/`const`/`default`
            // stays untouched.
            "pattern": {
                "type": "string",
                "enum": ["^(?i)raw$"],
                "default": "^(?i)raw$",
            },
        },
        "patternProperties": {
            "^(?i)x-": { "type": "string" },
        },
        "$defs": {
            "shared": {
                "allOf": [ { "pattern": "(?i)abc" } ],
            },
        },
        "const": { "pattern": "^(?i)raw$" },
    });
    normalize_schema_pattern_dialects(&mut schema);
    sim_assert_eq!(
        have: schema,
        want: serde_json::json!({
            "type": "object",
            "properties": {
                "strategy": {
                    "type": "string",
                    "pattern": "^([aA][bB][oO][rR][tT]|[wW][aA][rR][nN])?$",
                },
                "pattern": {
                    "type": "string",
                    "enum": ["^(?i)raw$"],
                    "default": "^(?i)raw$",
                },
            },
            "patternProperties": {
                "^[xX]-": { "type": "string" },
            },
            "$defs": {
                "shared": {
                    "allOf": [ { "pattern": "[aA][bB][cC]" } ],
                },
            },
            "const": { "pattern": "^(?i)raw$" },
        }),
    );
}

#[test]
fn folded_patterns_accept_exactly_the_re2_language() {
    // Differential check against Rust's regex crate, whose `(?i)` follows
    // the same simple-fold semantics as Go's RE2.
    let cases: &[(&str, &[&str])] = &[
        (
            "^(?i)(abort|warn)?$",
            &[
                "abort", "ABORT", "Abort", "warn", "WaRn", "", "abort ", "x", "warnn",
            ],
        ),
        ("^(?i)[abc7_.-]+$", &["aB7", "CCC", "-._", "d", "", "A-b"]),
        (
            "^(?i)ks$",
            &["ks", "KS", "kS", "\u{212A}s", "k\u{017F}", "kss"],
        ),
    ];
    for (pattern, inputs) in cases {
        let folded = ecma_case_folded_pattern(pattern).expect("foldable");
        let original = regex::Regex::new(pattern).expect("compile RE2 spelling");
        let rewritten = regex::Regex::new(&folded).expect("compile folded spelling");
        for input in *inputs {
            sim_assert_eq!(
                have: rewritten.is_match(input),
                want: original.is_match(input),
                "pattern {pattern:?} folded {folded:?} input {input:?}",
            );
        }
    }
}

/// Keys that would meet at one spelling keep their originals, so neither
/// constraint is dropped and a `$ref` to either keeps its target.
#[test]
fn pattern_properties_keys_meeting_at_one_spelling_keep_their_originals() {
    let original = serde_json::json!({
        "patternProperties": {
            "^(?i)x-": { "maxLength": 3 },
            "^[xX]-": { "type": "string" },
            r"^a\ b c$": { "const": "left" },
            r"^a b\ c$": { "const": "right" },
        },
        "properties": {
            "other": { "$ref": "#/patternProperties/^a b\\ c$" },
        },
    });
    let mut schema = original.clone();
    normalize_schema_pattern_dialects(&mut schema);
    sim_assert_eq!(have: schema, want: original);
}

#[test]
fn value_is_unchanged_when_no_pattern_present() {
    let mut schema = serde_json::json!({ "type": "string", "minLength": 1 });
    let expected = schema.clone();
    normalize_schema_pattern_dialects(&mut schema);
    sim_assert_eq!(have: schema, want: expected);
}

/// The zalando postgres-operator CRD's maintenance-window pattern escapes its
/// padding spaces, which ECMA-262 rejects under the `u` flag.
#[test]
fn escaped_spaces_become_bare_literals() {
    sim_assert_eq!(
        have: unicode_mode_escaped_pattern(r"^\ *((Mon|Tue):(2[0-3]|[01]?\d))\ *$"),
        want: Some(r"^ *((Mon|Tue):(2[0-3]|[01]?\d)) *$".to_string()),
    );
}

#[test]
fn unicode_mode_rejected_escapes_are_dropped_in_every_position() {
    // Outside a class
    sim_assert_eq!(
        have: unicode_mode_escaped_pattern(r"^a\%b\-c\#d\&e\~f\:g\,h$"),
        want: Some("^a%b-c#d&e~f:g,h$".to_string()),
    );
    // Class members and range endpoints
    sim_assert_eq!(
        have: unicode_mode_escaped_pattern(r"^[\ \%]+[\!-\/]$"),
        want: Some("^[ %]+[!-\\/]$".to_string()),
    );
    // An escaped backslash is itself a syntax-character escape, so the space after it stays bare.
    sim_assert_eq!(
        have: unicode_mode_escaped_pattern(r"a\\ b\ c"),
        want: Some(r"a\\ b c".to_string()),
    );
}

#[test]
fn unicode_byte_escapes_respell_control_ranges() {
    sim_assert_eq!(
        have: unicode_mode_escaped_pattern(r"^[^\u0000-\u001F\u007F]*$"),
        want: Some(r"^[^\x00-\x1F\x7F]*$".to_string()),
    );
}

#[test]
fn unicode_byte_escapes_preserve_literal_backslashes() {
    sim_assert_eq!(
        have: unicode_mode_escaped_pattern(r"^\\u0000\u001F\\\u007F$"),
        want: Some(r"^\\u0000\x1F\\\x7F$".to_string()),
    );
    sim_assert_eq!(have: unicode_mode_escaped_pattern(r"^\\u0000$"), want: None);
}

#[test]
fn unicode_byte_escapes_respect_boundaries() {
    sim_assert_eq!(
        have: unicode_mode_escaped_pattern(r"^\u0000\u00ff[\u00FE-\u0100]\u0100\uFFFF$"),
        want: Some(r"^\x00\xFF[\xFE-\u0100]\u0100\uFFFF$".to_string()),
    );
    for pattern in [r"^\u0100\uFFFF$", r"^\x00\xFF$", r"^\u{FF}$", r"^\uD800$"] {
        sim_assert_eq!(have: unicode_mode_escaped_pattern(pattern), want: None, "{pattern:?}");
    }
}

#[test]
fn unicode_mode_escapes_are_kept() {
    for pattern in [
        // Syntax characters, `/`, and a class-member `-`
        r"^\^\$\\\.\*\+\?\(\)\[\]\{\}\|\/$",
        r"^[a\-z]$",
        // Letter escapes keep their meaning
        r"^\d+\s\w$",
        "^plain text$",
    ] {
        sim_assert_eq!(have: unicode_mode_escaped_pattern(pattern), want: None, "{pattern:?}");
    }
}

#[test]
fn escapes_abstain_where_rust_and_re2_disagree() {
    for pattern in [
        // Under `x`, an escaped space is the only significant space.
        r"(?x)a\ b",
        r"(?x:a\ b)",
        // RE2 reads `[` inside a class and `&&` literally; Rust nests and intersects.
        r"[a[b]\ ]",
        r"[a&&b\ ]",
        // RE2 reads `{` literally when it does not form a repetition; Rust rejects it.
        r"a{2\,3}\ ",
    ] {
        sim_assert_eq!(have: unicode_mode_escaped_pattern(pattern), want: None, "{pattern:?}");
    }
}

/// Each dialect reads the respelled pattern exactly as it read the original.
///
/// The `regex` crate compares the Rust/RE2-family character language, including
/// original `\u` escapes that Go refuses to parse.
/// `regress` compares ECMA-262's legacy reading of the original with its
/// `u`-mode reading of the rewrite.
/// The comparison stays within each dialect because the rewrite only claims
/// to preserve each dialect's own reading; RE2 and ECMA-262 already differ on
/// constructs such as `\s`.
#[test]
fn respelled_escapes_accept_exactly_the_original_language() -> eyre::Result<()> {
    let cases: &[(&str, &[&str])] = &[
        (
            r"^\ *((Mon|Tue):(2[0-3]|[01]?\d))\ *$",
            &[
                "Mon:23",
                "  Tue:7  ",
                "Wed:1",
                "Mon:24",
                " Mon:1\t",
                "Mon:\u{661}",
            ],
        ),
        (r"^a\%b\-c\#d$", &["a%b-c#d", "a%b\\-c#d", "a%bc#d"]),
        (r"^[\ \%\!-\~]+$", &["% !~", "a", "\t", ""]),
        (r"^[a\&\&b\~\~]$", &["a", "&", "b", "~", "c", ""]),
        (r"^\ \s$", &["  ", " \t", " \u{a0}", "x"]),
        (
            r"^[^\u0000-\u001F\u007F]*$",
            &[
                "", "text", "\0", "\u{1f}", "\u{20}", "\u{7f}", "\u{80}", "😀",
            ],
        ),
        (r"^[\u0000-\u00FF]$", &["\0", "\u{ff}", "\u{100}", "😀"]),
        (r"^\\u0000\u00FF$", &["\\u0000\u{ff}", "\0\u{ff}"]),
    ];
    for (pattern, inputs) in cases {
        let rewritten = unicode_mode_escaped_pattern(pattern)
            .ok_or_else(|| eyre::eyre!("{pattern:?} must be rewritten"))?;
        sim_assert_eq!(
            have: jsonschema_regex::is_valid_ecma_regex(&rewritten),
            want: true,
            "{rewritten:?} must pass the strict u-mode parser",
        );
        let re2_original = regex::Regex::new(pattern)?;
        let re2_rewritten = regex::Regex::new(&rewritten)?;
        let ecma_original = regress::Regex::new(pattern)?;
        let ecma_rewritten = regress::Regex::with_flags(&rewritten, "u")
            .wrap_err_with(|| format!("{rewritten:?} must compile under the u flag"))?;
        for input in *inputs {
            sim_assert_eq!(
                have: re2_rewritten.is_match(input),
                want: re2_original.is_match(input),
                "RE2 {pattern:?} -> {rewritten:?} on {input:?}",
            );
            sim_assert_eq!(
                have: ecma_rewritten.find(input).is_some(),
                want: ecma_original.find(input).is_some(),
                "ECMA {pattern:?} -> {rewritten:?} on {input:?}",
            );
        }
    }
    Ok(())
}

/// Hex escapes keep a doubled `&` or `~` from spelling a Rust class set operator.
#[test]
fn class_ampersands_and_tildes_become_hex_escapes() {
    sim_assert_eq!(
        have: unicode_mode_escaped_pattern(r"^[a\&\&b\~\~]$"),
        want: Some(r"^[a\x26\x26b\x7E\x7E]$".to_string()),
    );
}

/// RE2 reads `\<` and `\>` as literal angle brackets, which Rust parses as
/// word-boundary assertions.
///
/// The `regex` crate cannot stand in for RE2 here, so this case sits outside
/// the differential test.
#[test]
fn escaped_angle_brackets_become_bare_literals() {
    sim_assert_eq!(
        have: unicode_mode_escaped_pattern(r"^\<a\ \>$"),
        want: Some("^<a >$".to_string()),
    );
}

#[test]
fn provider_patterns_fold_then_drop_escapes() {
    let mut schema = serde_json::json!({
        "pattern": r"^(?i)a\ b$",
        "patternProperties": { r"^x\%$": {} },
    });
    normalize_schema_pattern_dialects(&mut schema);
    sim_assert_eq!(
        have: schema,
        want: serde_json::json!({
            "pattern": "^[aA] [bB]$",
            "patternProperties": { "^x%$": {} },
        }),
    );
}

#[test]
fn go_patterns_keep_their_language_in_unicode_ecma() -> eyre::Result<()> {
    for (source, samples) in [
        (
            r"^a{01}[bc]$",
            [
                ("a{01}b", true),
                ("a{01}c", true),
                ("ab", false),
                ("aab", false),
            ],
        ),
        (
            r"^a{ 2 }[bc]$",
            [
                ("a{ 2 }b", true),
                ("a{ 2 }c", true),
                ("ab", false),
                ("aab", false),
            ],
        ),
        (
            r"^a{2,3}[bc]$",
            [
                ("aab", true),
                ("aaac", true),
                ("ab", false),
                ("a{2,3}b", false),
            ],
        ),
        (
            r"^a{2,03}[bc]$",
            [
                ("a{2,03}b", true),
                ("a{2,03}c", true),
                ("aab", false),
                ("aaab", false),
            ],
        ),
        (
            r"^a{2,}[bc]$",
            [
                ("aab", true),
                ("aaaac", true),
                ("ab", false),
                ("a{2,}b", false),
            ],
        ),
        (
            r"^[{}]\x{61}\{01\}$",
            [
                ("{a{01}", true),
                ("}a{01}", true),
                ("ab", false),
                ("a{01}", false),
            ],
        ),
        (
            r"^v\x{61}+$",
            [("vaa", true), ("vb", false), ("va\n", false), ("v", false)],
        ),
        (
            r"^[\s\S]+$",
            [("\n", true), ("\r", true), ("😀", true), ("", false)],
        ),
        (
            r"^[\D]+$",
            [("1", false), ("A", true), ("😀", true), ("١", true)],
        ),
        (
            r"^[\W]+$",
            [("a", false), (" ", true), ("😀", true), ("_", false)],
        ),
        (
            r"^[\S]+$",
            [
                (" ", false),
                ("\t", false),
                ("😀", true),
                ("\u{00A0}", true),
            ],
        ),
        (
            r"^\s\d\w$",
            [
                (" 1a", true),
                ("\u{00A0}1a", false),
                ("\u{000B}1a", false),
                ("\r1_", true),
            ],
        ),
    ] {
        assert_go_pattern_samples(source, &samples)?;
    }
    Ok(())
}

#[test]
fn go_patterns_preserve_safe_classes_at_the_surrogate_boundary() -> eyre::Result<()> {
    assert_go_pattern_samples(
        r"^[-.+]+$",
        &[("-", true), (".+", true), ("5", false), ("😀", false)],
    )?;
    assert_go_pattern_samples(
        r"^[a-z-]+$",
        &[("a-z", true), ("-", true), ("0", false), ("😀", false)],
    )?;
    assert_go_pattern_samples(
        r"^\D*\W+$",
        &[("😀", true), ("a😀", true), ("ab", false), ("", false)],
    )?;
    assert_go_pattern_samples(
        r"^[\x{D7FE}-\x{D7FF}]+$",
        &[
            ("\u{D7FE}", true),
            ("\u{D7FF}", true),
            ("\u{E000}", false),
            ("😀", false),
        ],
    )
}

fn assert_go_pattern_samples(source: &str, samples: &[(&str, bool)]) -> eyre::Result<()> {
    let lowered = super::re2_to_ecma_pattern(source).ok_or_eyre("pattern must lower")?;
    let ecma = regress::Regex::with_flags(&lowered, "u")
        .map_err(|err| eyre::eyre!("compile {lowered:?}: {err}"))?;
    for &(sample, matches) in samples {
        sim_assert_eq!(have: ecma.find(sample).is_some(), want: matches, "{source:?} against {sample:?}");
    }
    Ok(())
}

#[test]
fn go_patterns_abstain_on_unproven_syntax() {
    for source in [
        r"^[--a]+$",
        r"^v.$",
        r"^[^a]$",
        r"^[\D]{1,2}$",
        r"^\W$",
        r"^[\S_]$",
        r"^[\s\S]$",
        r"^[😀]$",
        r"^[^\x{D7FF}-\x{E000}]+$",
        r"^[\x{D7FF}-\x{E000}]+$",
        r"^[^a]+[^b]+$",
        r"^(?:[^a]+){2}$",
        r"^(?:a{501}){2}$",
        r"(?i)abc",
        r"(?s).",
        r"\p{Greek}",
        r"[[:alnum:]]",
        r"(?m)^name$",
    ] {
        sim_assert_eq!(have: super::re2_to_ecma_pattern(source), want: None, "{source:?}");
    }
}

#[test]
fn re2_to_rust_pattern_shares_go_repeat_rules_and_handles_utf8_classes() {
    // Bitnami release-name pattern uses an astral-admitting negated class inside a group.
    sim_assert_eq!(
        have: super::re2_to_rust_pattern(r"(-?[^a-z\d\-])+-?", false),
        want: Some(r"(-?[^a-z0-9\-])+-?".to_owned())
    );
    // Anchors are admitted only when explicitly requested.
    sim_assert_eq!(
        have: super::re2_to_rust_pattern(r"[^A-Za-z0-9]+$", false),
        want: None
    );
    sim_assert_eq!(
        have: super::re2_to_rust_pattern(r"[^A-Za-z0-9]+$", true),
        want: Some(r"[^A-Za-z0-9]+$".to_owned())
    );
    // Non-canonical Go RE2 repeat braces become literal escaped braces, never quantifiers.
    for (source, want) in [
        ("a{01}", r"a\{01\}"),
        ("a{00}", r"a\{00\}"),
        ("a{1,03}", r"a\{1,03\}"),
        ("a{1, 3}", r"a\{1, 3\}"),
        ("a{,3}", r"a\{,3\}"),
    ] {
        sim_assert_eq!(
            have: super::re2_to_rust_pattern(source, true),
            want: Some(want.to_owned()),
            "{source:?}"
        );
    }
    // Invalid Go RE2 repeat counts, inline flags, `.`, and unsupported classes abstain cleanly.
    for source in [
        "a{3,1}",
        "a{1001}",
        "a{1,1001}",
        "(a{100}){20}",
        "(?s).{01}",
        "(?m)^a",
        "(?i)a",
        ".",
        r"[^a\D]",
    ] {
        sim_assert_eq!(
            have: super::re2_to_rust_pattern(source, true),
            want: None,
            "{source:?} must abstain"
        );
    }
}

#[test]
fn re2_literal_extracts_exact_go_literals_and_abstains_on_non_literals() {
    for (source, want) in [
        ("", ""),
        (",", ","),
        ("=", "="),
        (r"\n", "\n"),
        (r"\t\r\f\v\a", "\t\r\x0C\x0B\x07"),
        (r"\.\+\\\[", r".+\["),
        (r"\x0a", "\n"),
        (r"\x{20}", " "),
        ("(?:foo)", "foo"),
        ("(bar)", "bar"),
        ("[a]", "a"),
        ("[aa]", "a"),
        ("[a-a]", "a"),
        ("[-]", "-"),
        (r"[\n]", "\n"),
        ("a{3}", "aaa"),
        ("(?:ab){2}?", "abab"),
        ("a{0}", ""),
        ("a{01}", "a{01}"),
    ] {
        sim_assert_eq!(
            have: super::re2_literal(source),
            want: Some(want.to_owned()),
            "{source:?}"
        );
    }
    for source in [
        // Go RE2 treats `[a&&a]` as the 2-char class `{a, &}`, never Rust's intersection.
        "[a&&a]",
        "[ab]",
        "[a-b]",
        "[a-]",
        "[^a]",
        r"[\d]",
        r"\d",
        r"\s",
        r"\w",
        r"\ ",
        ".",
        "^a",
        "a$",
        "a|b",
        "a|a",
        "a*",
        "a+",
        "a?",
        "a{1,2}",
        "a{1,}",
        "(?i)a",
        "(?m)a",
        "(?P<x>a)",
        "(a{100}){100}",
        "[a",
        "a)",
    ] {
        sim_assert_eq!(
            have: super::re2_literal(source),
            want: None,
            "{source:?} must abstain"
        );
    }
}
