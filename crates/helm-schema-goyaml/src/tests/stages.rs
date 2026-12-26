use indoc::{formatdoc, indoc};
use test_util::prelude::sim_assert_eq;

use crate::stages::{is_print, is_space, quote, split_manifest_ranges, split_manifests};

fn assert_split_cases(cases: &[(&str, &[&str])]) {
    for &(input, want) in cases {
        let want: Vec<String> = want.iter().map(|chunk| (*chunk).to_owned()).collect();
        let streamed = split_manifests(input);
        let from_ranges: Vec<String> = split_manifest_ranges(input)
            .into_iter()
            .filter_map(|range| {
                let trimmed = input.get(range)?.trim_start_matches(is_space);
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            })
            .collect();
        sim_assert_eq!(have: streamed, want: want, "split_manifests({input:?})");
        sim_assert_eq!(have: from_ranges, want: want, "split_manifest_ranges({input:?})");
    }
}

#[test]
fn split_manifest_ranges_agrees_with_streaming_splitter_on_helm_433_whitespace_edges() {
    let tab_line = formatdoc! {"
        a: 1
        {tab}
        ---
        b: 2
    ", tab = '\t'};
    let tab_chunk = formatdoc! {"
        a: 1
        {tab}
    ", tab = '\t'};
    let ff_line = formatdoc! {"
        a: 1
        {ff}
        ---
        b: 2
    ", ff = '\x0c'};
    let ff_chunk = formatdoc! {"
        a: 1
        {ff}
    ", ff = '\x0c'};
    let crlf_doc = concat!("a: 1\r\n", "---\r\n", "b: 2\r\n");
    let cr_glued = "a: 1\r---b: 2";
    let tab_after_sep = formatdoc! {"
        a: 1
        ---{tab}{sp}
        ---  {tab}b: 2
    ", tab = '\t', sp = ' '};
    let nel_before_sep = formatdoc! {"
        a: 1
        {nel}---b: 2
    ", nel = '\u{0085}'};
    let spaces_only = format!("   {nl}\t\u{0085}\u{00a0}", nl = '\n');

    assert_split_cases(&[
        ("", &[]),
        (&spaces_only, &[]),
        ("  ---  \t", &[]),
        (&tab_line, &[&tab_chunk, "b: 2\n"]),
        (&ff_line, &[&ff_chunk, "b: 2\n"]),
        (crlf_doc, &["a: 1\r\n", "b: 2\r\n"]),
        (cr_glued, &["a: 1\r---b: 2"]),
        (&tab_after_sep, &["a: 1\n", "b: 2\n"]),
        (&nel_before_sep, &[&nel_before_sep]),
    ]);
}

#[test]
fn split_manifest_ranges_agrees_with_streaming_splitter_on_helm_433_separator_edges() {
    assert_split_cases(&[
        (
            indoc! {"
                ---
                ---
            "},
            &[],
        ),
        (
            indoc! {"
                ---
                ---apiVersion: v1
            "},
            &["apiVersion: v1\n"],
        ),
        ("------apiVersion: v1\n", &["---apiVersion: v1\n"]),
        (
            indoc! {"
                a: 1

                ---
                b: 2
            "},
            &[
                indoc! {"
                    a: 1

                "},
                "b: 2\n",
            ],
        ),
        (
            indoc! {"
                a: 1
                ---   ---b: 2
            "},
            &["a: 1\n", "---b: 2\n"],
        ),
        (
            indoc! {"
                a: 1
                --
                ---b: 2
            "},
            &[
                indoc! {"
                    a: 1
                    --
                "},
                "b: 2\n",
            ],
        ),
        (
            indoc! {"
                --
                ---b: 2
            "},
            &["--\n", "b: 2\n"],
        ),
        (
            indoc! {"
                ---
                  ---b: 2
            "},
            &["---b: 2\n"],
        ),
        ("  ---b: 2", &["b: 2"]),
        (
            indoc! {"
                data:
                  conf: |+
                    hello

                ---
                kind: ConfigMap
            "},
            &[
                indoc! {"
                    data:
                      conf: |+
                        hello

                "},
                "kind: ConfigMap\n",
            ],
        ),
    ]);
}

#[test]
fn quote_print_matches_go_127_unicode_17_additions() {
    // Code points newly assigned and printable in Unicode 16.0 / 17.0 (Go 1.27.4 strconv.IsPrint).
    for ch in ['\u{0897}', '\u{10d40}', '\u{1fadf}'] {
        sim_assert_eq!(have: is_print(ch), want: true, "U+{:04X}", u32::from(ch));
        sim_assert_eq!(have: quote(&ch.to_string()), want: format!("\"{ch}\""));
    }
}
