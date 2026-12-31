use color_eyre::eyre::{self, OptionExt as _};
use test_util::prelude::sim_assert_eq;

use super::{
    AsciiStringTransform, regex_replace_constant, regex_replace_output_domain,
    transform_string_domain,
};

fn full_match(pattern: &str) -> eyre::Result<regex::Regex> {
    Ok(regex::Regex::new(&format!(r"\A(?:{pattern})\z"))?)
}

#[test]
fn bitnami_release_name_regex_replace_preserves_alphanumeric_boundaries() -> eyre::Result<()> {
    let release_pattern = r"[a-z0-9]([-a-z0-9]*[a-z0-9])?(\.[a-z0-9]([-a-z0-9]*[a-z0-9])?)*";
    let domain = regex_replace_output_domain(
        r"(-?[^a-z\d\-])+-?",
        "-",
        false,
        Some((release_pattern, 1, 53)),
    )
    .ok_or_eyre("expected Bitnami release-name output domain")?;

    sim_assert_eq!(have: domain.min_bytes, want: 1);
    sim_assert_eq!(have: domain.max_bytes, want: 53);

    let re = full_match(&domain.pattern)?;
    for (sample, want) in [
        ("rel", true),
        ("a", true),
        ("a-b", true),
        ("a-b-c-d", true),
        ("my-release-1", true),
        ("", false),
        ("-abc", false),
        ("abc-", false),
        ("a.b", false),
        ("a: b", false),
        (
            indoc::indoc! {"
            a
            b"},
            false,
        ),
        ("{{x}}", false),
    ] {
        sim_assert_eq!(
            have: re.is_match(sample),
            want: want,
            "{sample:?} against {}",
            domain.pattern
        );
    }
    Ok(())
}

#[test]
fn sanitizing_patterns_over_arbitrary_utf8_yield_ascii_character_class_domain() -> eyre::Result<()>
{
    for (pattern, repl, literal, accepted, rejected) in [
        (
            r"[^a-zA-Z0-9._-]",
            "-",
            true,
            &["", "foo-bar", "a.b_c-1", "---"][..],
            &[
                "a: b",
                indoc::indoc! {"
                a
                b"},
                "café",
                "{{x}}",
            ][..],
        ),
        (
            r"[^-A-Za-z0-9_.]",
            "-",
            false,
            &["", "v1.2.3-rc_1"][..],
            &[
                "v1:2",
                indoc::indoc! {"
                v1
                2"},
                "🚀",
            ][..],
        ),
        (
            r"[^0-9]",
            "",
            false,
            &["", "0123456789"][..],
            &["a", "-", "٠"][..],
        ),
        (
            r"[^\w]",
            "-",
            false,
            &["", "a_Z0-9"][..],
            &["é", " ", ":"][..],
        ),
        (
            r"[^\s]",
            " ",
            false,
            &[
                "",
                indoc::indoc! {"
                 \t
                \x0c\r"},
            ][..],
            &["\x0b", "\u{00a0}", "a"][..],
        ),
    ] {
        let domain = regex_replace_output_domain(pattern, repl, literal, None)
            .ok_or_eyre("expected sanitizing domain")?;
        sim_assert_eq!(have: domain.min_bytes, want: 0, "{pattern}");
        sim_assert_eq!(have: domain.max_bytes, want: usize::MAX, "{pattern}");
        let re = full_match(&domain.pattern)?;
        for sample in accepted {
            sim_assert_eq!(have: re.is_match(sample), want: true, "{pattern}: {sample:?}");
        }
        for sample in rejected {
            sim_assert_eq!(have: re.is_match(sample), want: false, "{pattern}: {sample:?}");
        }
    }
    // `[^a\D]` sits outside the shared RE2 parser's single-member Perl negation subset and
    // abstains cleanly both over arbitrary UTF-8 and over an ASCII subject.
    sim_assert_eq!(
        have: regex_replace_output_domain(r"[^a\D]", "-", false, None),
        want: None
    );
    sim_assert_eq!(
        have: regex_replace_output_domain(
            r"[^a\D]",
            "-",
            false,
            Some((r"[0-9a-zA-Z!]*", 0, 16)),
        ),
        want: None
    );
    Ok(())
}

#[test]
fn preserved_trailing_boundary_only_keeps_nonempty_last_class() -> eyre::Result<()> {
    let domain = regex_replace_output_domain("x", "-", false, Some((r"x[a-z]*z", 2, 10)))
        .ok_or_eyre("expected trailing-boundary domain")?;
    sim_assert_eq!(have: domain.min_bytes, want: 1);
    sim_assert_eq!(have: domain.max_bytes, want: 10);
    let re = full_match(&domain.pattern)?;
    for (sample, want) in [
        ("-z", true),
        ("-abz", true),
        ("z", true),
        ("-a", false),
        ("", false),
        ("xz", false),
    ] {
        sim_assert_eq!(have: re.is_match(sample), want: want, "{sample:?}");
    }
    Ok(())
}

#[test]
fn anchored_and_empty_matching_patterns_keep_ascii_superset_only_over_ascii_subject()
-> eyre::Result<()> {
    let release_pattern = r"[a-z0-9]([-a-z0-9]*[a-z0-9])?(\.[a-z0-9]([-a-z0-9]*[a-z0-9])?)*";

    // Over arbitrary UTF-8, empty-matching and anchored patterns abstain cleanly.
    sim_assert_eq!(have: regex_replace_output_domain("a*", "-", false, None), want: None);
    sim_assert_eq!(
        have: regex_replace_output_domain("^[^a-z]", "-", false, None),
        want: None
    );
    sim_assert_eq!(
        have: regex_replace_output_domain("[^A-Za-z0-9]+$", "", false, None),
        want: None
    );

    // Over a known ASCII subject, anchored/empty-matching patterns still stay within
    // `subject_chars ∪ replacement_bytes` without claiming any character was eliminated.
    let anchored =
        regex_replace_output_domain("[^A-Za-z0-9]+$", "", false, Some((release_pattern, 1, 63)))
            .ok_or_eyre("expected anchored ASCII fallback domain")?;
    sim_assert_eq!(have: anchored.min_bytes, want: 0);
    sim_assert_eq!(have: anchored.max_bytes, want: 63);
    let anchored_re = full_match(&anchored.pattern)?;
    for (sample, want) in [
        ("", true),
        ("a.b-1", true),
        ("a-", true),
        ("a: b", false),
        ("{{x}}", false),
    ] {
        sim_assert_eq!(have: anchored_re.is_match(sample), want: want, "{sample:?}");
    }

    let empty_match = regex_replace_output_domain("a*", "-", false, Some((release_pattern, 1, 53)))
        .ok_or_eyre("expected empty-match ASCII fallback domain")?;
    sim_assert_eq!(have: empty_match.min_bytes, want: 0);
    sim_assert_eq!(have: empty_match.max_bytes, want: usize::MAX);
    let empty_re = full_match(&empty_match.pattern)?;
    sim_assert_eq!(have: empty_re.is_match("-x-y-z-"), want: true);
    sim_assert_eq!(have: empty_re.is_match("a: b"), want: false);
    Ok(())
}

#[test]
fn go_re2_soundness_guards_reject_non_re2_and_unsound_syntax() {
    // Non-literal `$` expands capture groups; arbitrary characters survive.
    sim_assert_eq!(
        have: regex_replace_output_domain("(.)", "${1}", false, None),
        want: None
    );
    // Literal mode treats `$` verbatim, so all non-ASCII + ASCII chars become `$`, `{`, `1`, `}`.
    assert!(regex_replace_output_domain(r"[\s\S]", "${1}", true, None).is_some());
    // Pattern omitting a non-ASCII scalar (`é`) cannot certify ASCII-only output.
    sim_assert_eq!(
        have: regex_replace_output_domain(r"[^a-z\x{00e9}]", "-", false, None),
        want: None
    );
    // Case-insensitive flag `(?i)` has Unicode fold nuances (`U+017F`, `U+212A`).
    sim_assert_eq!(
        have: regex_replace_output_domain("(?i)[^a-z]", "-", false, None),
        want: None
    );
    // Rust-only class set operators, nested bracketed classes, `\u` escapes, `(?<name>...)`,
    // inline flags, inverted ranges, and over-limit repeat counts abstain cleanly.
    for pattern in [
        r"[^a-z--d]",
        r"[[a-z]]",
        r"[^\u0061]",
        r"(?<g>[^a-z])",
        r"(?s).{01}",
        r"(?m)^a",
        r"a{3,1}",
        r"a{1001}",
        r"(a{100}){20}",
        "[invalid",
    ] {
        sim_assert_eq!(
            have: regex_replace_output_domain(pattern, "-", false, None),
            want: None,
            "pattern {pattern:?} must abstain"
        );
    }
    // Non-ASCII replacement abstains cleanly.
    sim_assert_eq!(
        have: regex_replace_output_domain("[^a-z]", "é", false, None),
        want: None
    );
}

#[test]
fn noncanonical_repeats_preserve_subject_chars_and_invalid_counts_abstain_with_subject()
-> eyre::Result<()> {
    let subject = Some((r"[a-z]+", 1, 10));
    // Non-canonical Go RE2 repeat braces match only literal `{...}` sequences, so they never
    // eliminate `'a'` or claim empty output on an alphabetic subject.
    for pattern in ["a{01}", "a{1, 3}", "a{,3}"] {
        let domain = regex_replace_output_domain(pattern, "", false, subject)
            .ok_or_eyre("expected sound domain for literal-brace pattern")?;
        sim_assert_eq!(have: domain.min_bytes, want: 1, "{pattern:?}");
        let re = full_match(&domain.pattern)?;
        sim_assert_eq!(have: re.is_match("a"), want: true, "{pattern:?}");
        sim_assert_eq!(have: re.is_match("aa"), want: true, "{pattern:?}");
    }
    for abstaining in ["(?s).{01}", "a{3,1}", "a{1001}"] {
        sim_assert_eq!(
            have: regex_replace_output_domain(abstaining, "", false, subject),
            want: None,
            "{abstaining:?} must abstain even over an ASCII subject"
        );
    }
    Ok(())
}

#[test]
fn regex_replace_constant_matches_helm_go_re2_receipts() {
    // Bitnami `_labels.tpl`: `regexReplaceAll "[^A-Za-z0-9]+$" (trunc 63 .Chart.AppVersion) ""`.
    sim_assert_eq!(
        have: regex_replace_constant("[^A-Za-z0-9]+$", "16.4.0-rc1+", "", false, 64 * 1024),
        want: Some("16.4.0-rc1".to_owned())
    );
    sim_assert_eq!(
        have: regex_replace_constant("[^A-Za-z0-9]+$", "1.2.3---", "", false, 64 * 1024),
        want: Some("1.2.3".to_owned())
    );
    sim_assert_eq!(
        have: regex_replace_constant("[^A-Za-z0-9]+$", "---", "", false, 64 * 1024),
        want: Some(String::new())
    );
    // Inline flags such as `(?m)` and `(?s)` abstain cleanly under the unified Go RE2 parser.
    sim_assert_eq!(
        have: regex_replace_constant("(?m)^a", "a\na", "X", false, 64 * 1024),
        want: None
    );
    sim_assert_eq!(
        have: regex_replace_constant("(?s).{01}", "foo", "", false, 64 * 1024),
        want: None
    );
    // Go RE2 treats leading zeros, spaces, and missing min in `{...}` as literal braces, never
    // quantifiers (verified against Helm 4.2.3 in `transfer/helm-receipts/tc5-1/re2-repeat-receipts.txt`).
    for (pattern, non_matching, literal_match) in [
        ("a{01}", "a", "a{01}"),
        ("a{00}", "a", "a{00}"),
        ("a{1,03}", "aa", "a{1,03}"),
        ("a{1, 3}", "aa", "a{1, 3}"),
        ("a{,3}", "aa", "a{,3}"),
    ] {
        sim_assert_eq!(
            have: regex_replace_constant(pattern, non_matching, "", false, 64 * 1024),
            want: Some(non_matching.to_owned()),
            "{pattern:?} must not treat braces as a repeat quantifier"
        );
        sim_assert_eq!(
            have: regex_replace_constant(pattern, literal_match, "", false, 64 * 1024),
            want: Some(String::new()),
            "{pattern:?} must match literal braces"
        );
    }
    // Inverted ranges and repeat counts above 1000 fail Go `regexp.Compile` and abstain cleanly.
    for invalid in ["a{3,1}", "a{1001}", "a{1,1001}", "(a{100}){20}"] {
        sim_assert_eq!(
            have: regex_replace_constant(invalid, "aaa", "", false, 64 * 1024),
            want: None,
            "{invalid:?} must abstain"
        );
    }
    // Literal mode keeps `$1` verbatim; non-literal `$1` abstains.
    sim_assert_eq!(
        have: regex_replace_constant("a", "aba", "$1", true, 64 * 1024),
        want: Some("$1b$1".to_owned())
    );
    sim_assert_eq!(
        have: regex_replace_constant("a", "aba", "$1", false, 64 * 1024),
        want: None
    );
    // Empty-matching, non-ASCII, and over-budget cases abstain cleanly.
    sim_assert_eq!(
        have: regex_replace_constant("a*", "xyz", "-", false, 64 * 1024),
        want: None
    );
    sim_assert_eq!(
        have: regex_replace_constant("[^a-z]", "café", "-", false, 64 * 1024),
        want: None
    );
    sim_assert_eq!(
        have: regex_replace_constant("a", "aaaa", "xxxx", false, 8),
        want: None
    );
}

#[test]
fn transform_string_domain_preserves_ascii_bounds_across_text_edits() -> eyre::Result<()> {
    let base = r"[0-9a-z](?:[-0-9a-z]*[0-9a-z])?";

    // `trunc 63` preserves leading alphanumeric and tightens max_bytes.
    let truncated = transform_string_domain(base, 1, 100, AsciiStringTransform::Truncate(63))
        .ok_or_eyre("trunc domain")?;
    sim_assert_eq!(have: truncated.min_bytes, want: 1);
    sim_assert_eq!(have: truncated.max_bytes, want: 63);
    let trunc_re = full_match(&truncated.pattern)?;
    sim_assert_eq!(have: trunc_re.is_match("a-b-"), want: true);
    sim_assert_eq!(have: trunc_re.is_match("-a"), want: false);
    sim_assert_eq!(have: trunc_re.is_match(""), want: false);

    // `trimSuffix "-"` after `trunc 63` keeps leading `[0-9a-z]` and non-emptiness.
    let trimmed_suffix = transform_string_domain(
        &truncated.pattern,
        truncated.min_bytes,
        truncated.max_bytes,
        AsciiStringTransform::TrimSuffix("-"),
    )
    .ok_or_eyre("trimSuffix domain")?;
    sim_assert_eq!(have: trimmed_suffix.min_bytes, want: 1);
    sim_assert_eq!(have: trimmed_suffix.max_bytes, want: 63);
    let suffix_re = full_match(&trimmed_suffix.pattern)?;
    sim_assert_eq!(have: suffix_re.is_match("a-b"), want: true);
    sim_assert_eq!(have: suffix_re.is_match("-a"), want: false);
    sim_assert_eq!(have: suffix_re.is_match(""), want: false);

    // `trunc -5` keeps trailing boundary.
    let neg_trunc = transform_string_domain(base, 1, 100, AsciiStringTransform::Truncate(-5))
        .ok_or_eyre("neg trunc domain")?;
    sim_assert_eq!(have: neg_trunc.min_bytes, want: 1);
    sim_assert_eq!(have: neg_trunc.max_bytes, want: 5);
    let neg_re = full_match(&neg_trunc.pattern)?;
    sim_assert_eq!(have: neg_re.is_match("-b"), want: true);
    sim_assert_eq!(have: neg_re.is_match("b-"), want: false);

    // `trim` over whitespace-free domain is exact; over whitespace-bearing domain drops `min_bytes`.
    let trimmed_clean =
        transform_string_domain(base, 2, 53, AsciiStringTransform::Trim).ok_or_eyre("trim")?;
    sim_assert_eq!(have: trimmed_clean.min_bytes, want: 2);
    sim_assert_eq!(have: trimmed_clean.max_bytes, want: 53);

    let trimmed_ws =
        transform_string_domain(r"[ \t\n\x0b\x0c\ra-z]+", 1, 20, AsciiStringTransform::Trim)
            .ok_or_eyre("trim ws")?;
    sim_assert_eq!(have: trimmed_ws.min_bytes, want: 0);
    sim_assert_eq!(have: trimmed_ws.max_bytes, want: 20);

    // `replace` eliminates single-byte needle and preserves non-matching boundaries.
    let replaced = transform_string_domain(
        base,
        1,
        53,
        AsciiStringTransform::Replace { from: "-", to: "_" },
    )
    .ok_or_eyre("replace domain")?;
    sim_assert_eq!(have: replaced.min_bytes, want: 1);
    sim_assert_eq!(have: replaced.max_bytes, want: 53);
    let rep_re = full_match(&replaced.pattern)?;
    sim_assert_eq!(have: rep_re.is_match("a_b"), want: true);
    sim_assert_eq!(have: rep_re.is_match("a-b"), want: false);
    sim_assert_eq!(have: rep_re.is_match("_a"), want: false);
    Ok(())
}
