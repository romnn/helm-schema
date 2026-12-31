use std::collections::BTreeSet;

use test_util::prelude::sim_assert_eq;

use crate::function_semantics::{
    CollectionShape, NilBehavior, OutputBehavior, PredicateSemantics, ProvenanceBehavior,
    function_semantics, strict_collection_item_pattern, strict_parser_operand_pattern,
};

const KNOWN_FUNCTIONS: &[&str] = &[
    "add",
    "add1",
    "add1f",
    "addf",
    "adler32sum",
    "append",
    "b64dec",
    "b64enc",
    "base",
    "ceil",
    "compact",
    "concat",
    "contains",
    "deepCopy",
    "dir",
    "durationDays",
    "durationHours",
    "durationMicroseconds",
    "durationMilliseconds",
    "durationMinutes",
    "durationNanoseconds",
    "durationRoundTo",
    "durationSeconds",
    "durationTruncateTo",
    "durationWeeks",
    "first",
    "float64",
    "floor",
    "fromYaml",
    "genSelfSignedCert",
    "genSignedCert",
    "get",
    "hasKey",
    "hasPrefix",
    "hasSuffix",
    "htpasswd",
    "indent",
    "index",
    "initial",
    "int",
    "int64",
    "keys",
    "kindOf",
    "last",
    "len",
    "lookup",
    "lower",
    "max",
    "maxf",
    "merge",
    "mergeOverwrite",
    "min",
    "minf",
    "mul",
    "mulf",
    "mustDateModify",
    "mustDeepCopy",
    "mustMerge",
    "mustMergeOverwrite",
    "mustRegexMatch",
    "mustRegexReplaceAll",
    "mustRegexReplaceAllLiteral",
    "mustSlice",
    "mustToDuration",
    "mustUniq",
    "nindent",
    "omit",
    "pick",
    "pluck",
    "prepend",
    "printf",
    "push",
    "quote",
    "regexMatch",
    "regexReplaceAll",
    "regexReplaceAllLiteral",
    "regexSplit",
    "repeat",
    "replace",
    "rest",
    "reverse",
    "round",
    "semverCompare",
    "sha1sum",
    "sha256sum",
    "sha512sum",
    "slice",
    "split",
    "splitList",
    "splitn",
    "squote",
    "sub",
    "subf",
    "substr",
    "ternary",
    "toString",
    "toYaml",
    "tpl",
    "trim",
    "trimAll",
    "trimPrefix",
    "trimSuffix",
    "trunc",
    "typeOf",
    "uniq",
    "unset",
    "upper",
    "urlParse",
    "urlquery",
    "uuidv4",
    "values",
];

#[test]
fn every_known_function_has_one_catalog_row() {
    let mut seen = BTreeSet::new();
    for function in KNOWN_FUNCTIONS {
        sim_assert_eq!(have: seen.insert(*function), want: true);
        sim_assert_eq!(have: function_semantics(function).is_known(), want: true);
    }
    sim_assert_eq!(have: function_semantics("notCatalogued").is_known(), want: false);
}

#[test]
fn dispatcher_special_forms_share_the_value_executor() {
    let db = crate::analysis_db::IrAnalysisDb::new(&helm_schema_ast::DefineIndex::new());
    for (source, expected) in [
        ("{{ and true \"kept\" }}", "kept"),
        ("{{ or false \"kept\" }}", "kept"),
        ("{{ default \"fallback\" \"kept\" }}", "kept"),
        ("{{ coalesce \"\" \"kept\" }}", "kept"),
        ("{{ required \"message\" \"kept\" }}", "kept"),
    ] {
        let execution = crate::value::tests::execute_document(source, None, &db);
        sim_assert_eq!(have: execution.text().map(|(_, text)| text.exact_text()).collect::<Vec<_>>(), want: vec![Some(expected.to_owned())]);
    }
}

#[test]
fn argument_evaluation_mode_preserves_grouping() {
    let db = crate::analysis_db::IrAnalysisDb::new(&helm_schema_ast::DefineIndex::new());
    for expression in [
        ".subject.child",
        "(.subject).child",
        "((.subject).child)",
        "$.subject.child",
        "$member.child",
        ".",
    ] {
        let source = if expression == "." {
            "{{ with \"kept\" }}{{ . }}{{ end }}".to_owned()
        } else {
            format!(
                "{{{{ with dict \"subject\" (dict \"child\" \"kept\") }}}}{{{{ $ := . }}}}{{{{ $member := .subject }}}}{{{{ {expression} }}}}{{{{ end }}}}"
            )
        };
        let execution = crate::value::tests::execute_document(&source, None, &db);
        sim_assert_eq!(have: execution.text().map(|(_, text)| text.exact_text()).collect::<Vec<_>>(), want: vec![Some("kept".to_owned())]);
    }
}

#[test]
fn overlapping_function_facets_are_intentional() {
    let quote = function_semantics("quote");
    sim_assert_eq!(have: quote.behavior, want: OutputBehavior::Frame);

    let indent = function_semantics("indent");
    sim_assert_eq!(have: indent.behavior, want: OutputBehavior::Frame);
    sim_assert_eq!(have: indent.provenance, want: ProvenanceBehavior::Preserve);

    let integer = function_semantics("int");
    sim_assert_eq!(have: integer.behavior, want: OutputBehavior::NumericCast);
    sim_assert_eq!(have: integer.provenance, want: ProvenanceBehavior::Preserve);

    sim_assert_eq!(
        have: function_semantics("uuidv4").behavior,
        want: OutputBehavior::NonEmpty
    );

    let semver = function_semantics("semverCompare");
    sim_assert_eq!(have: semver.predicate, want: PredicateSemantics::String);
    sim_assert_eq!(
        have: strict_parser_operand_pattern(semver, 2).map(|(index, _)| index),
        want: Some(1)
    );

    let split = function_semantics("split");
    sim_assert_eq!(have: split.collection, want: CollectionShape::StringSplit);

    let merge = function_semantics("merge");
    sim_assert_eq!(have: merge.collection, want: CollectionShape::Merge);
    sim_assert_eq!(have: merge.nil_behavior, want: NilBehavior::DirectAccessAborts);

    sim_assert_eq!(
        have: strict_collection_item_pattern(function_semantics("genSignedCert"), 1).is_some(),
        want: true
    );
}

#[test]
fn encoders_declare_their_output_alphabet_without_changing_string_parameters() {
    use crate::function_semantics::OutputAlphabet;
    use crate::value::kinds::GoType;

    for (function, alphabet) in [
        ("b64enc", OutputAlphabet::Base64),
        ("sha1sum", OutputAlphabet::Hexadecimal),
        ("sha256sum", OutputAlphabet::Hexadecimal),
        ("sha512sum", OutputAlphabet::Hexadecimal),
        ("adler32sum", OutputAlphabet::Decimal),
    ] {
        let semantics = function_semantics(function);
        sim_assert_eq!(have: semantics.behavior, want: OutputBehavior::Encoded(alphabet));
        sim_assert_eq!(have: semantics.parameter(0), want: Some(GoType::String));
        sim_assert_eq!(have: semantics.parameter(1), want: None);
    }
    sim_assert_eq!(have: function_semantics("b64dec").behavior, want: OutputBehavior::Transform);
}

#[test]
fn signatures_preserve_declared_parameters_and_success_types() {
    use crate::function_semantics::SuccessType;
    use crate::value::kinds::GoType;
    let round = function_semantics("round");
    sim_assert_eq!(have: (round.parameter(0), round.parameter(1), round.parameter(2), round.parameter(3)), want: (Some(GoType::Unknown), Some(GoType::Int), Some(GoType::Float64), Some(GoType::Float64)));
    let lower = function_semantics("lower");
    sim_assert_eq!(have: lower.parameter(0), want: Some(GoType::String));
    sim_assert_eq!(have: lower.parameter(1), want: None);
    for name in ["quote", "squote", "toString", "urlquery"] {
        sim_assert_eq!(have: function_semantics(name).parameter(0), want: Some(GoType::Unknown));
    }
    for name in ["fromJson", "fromYaml", "fromToml", "urlParse"] {
        sim_assert_eq!(have: function_semantics(name).success, want: SuccessType::Fixed(GoType::Map));
    }
    sim_assert_eq!(have: function_semantics("mustFromJson").success, want: SuccessType::Selected);
    sim_assert_eq!(have: function_semantics("mustDateModify").success, want: SuccessType::Selected);
}

#[test]
fn regex_find_records_a_read_only_string_signature() {
    use crate::function_semantics::{HeapEffect, SuccessType};
    use crate::value::kinds::GoType;

    for function in ["regexFind", "mustRegexFind"] {
        let semantics = function_semantics(function);
        sim_assert_eq!(
            have: (semantics.parameter(0), semantics.parameter(1), semantics.parameter(2)),
            want: (Some(GoType::String), Some(GoType::String), None)
        );
        sim_assert_eq!(have: semantics.success, want: SuccessType::Fixed(GoType::String));
        sim_assert_eq!(have: semantics.heap_effect, want: HeapEffect::ReadOnly);
    }
}

#[test]
fn helm_433_duration_functions_match_go_signatures() {
    use crate::function_semantics::{HeapEffect, SuccessType};
    use crate::value::kinds::GoType;

    for function in [
        "durationSeconds",
        "durationMinutes",
        "durationHours",
        "durationDays",
        "durationWeeks",
    ] {
        let semantics = function_semantics(function);
        sim_assert_eq!(have: semantics.accepts_arity(1), want: Some(true), "{function}");
        sim_assert_eq!(have: semantics.accepts_arity(2), want: Some(false), "{function}");
        sim_assert_eq!(have: semantics.success, want: SuccessType::Fixed(GoType::Float64), "{function}");
        sim_assert_eq!(have: semantics.nil_behavior, want: NilBehavior::Tolerates, "{function}");
        sim_assert_eq!(have: semantics.heap_effect, want: HeapEffect::ReadOnly, "{function}");
        sim_assert_eq!(have: semantics.is_deterministic(), want: true, "{function}");
        sim_assert_eq!(have: strict_parser_operand_pattern(semantics, 1), want: None, "{function}");
    }
    for function in [
        "durationMilliseconds",
        "durationMicroseconds",
        "durationNanoseconds",
    ] {
        let semantics = function_semantics(function);
        sim_assert_eq!(have: semantics.accepts_arity(1), want: Some(true), "{function}");
        sim_assert_eq!(have: semantics.success, want: SuccessType::Fixed(GoType::Int64), "{function}");
        sim_assert_eq!(have: semantics.nil_behavior, want: NilBehavior::Tolerates, "{function}");
        sim_assert_eq!(have: semantics.is_deterministic(), want: true, "{function}");
    }
    for function in ["durationRoundTo", "durationTruncateTo"] {
        let semantics = function_semantics(function);
        sim_assert_eq!(have: semantics.accepts_arity(2), want: Some(true), "{function}");
        sim_assert_eq!(have: semantics.accepts_arity(1), want: Some(false), "{function}");
        sim_assert_eq!(have: semantics.success, want: SuccessType::Selected, "{function}");
        sim_assert_eq!(have: semantics.nil_behavior, want: NilBehavior::Tolerates, "{function}");
        sim_assert_eq!(have: semantics.is_deterministic(), want: true, "{function}");
    }

    let must = function_semantics("mustToDuration");
    sim_assert_eq!(have: must.accepts_arity(1), want: Some(true));
    sim_assert_eq!(have: must.accepts_arity(0), want: Some(false));
    sim_assert_eq!(have: must.success, want: SuccessType::Selected);
    sim_assert_eq!(have: must.nil_behavior, want: NilBehavior::AlwaysAborts);
    sim_assert_eq!(have: must.is_deterministic(), want: true);
}

#[test]
fn helm_433_must_to_duration_grammar_matches_as_duration() {
    use serde_json::json;

    let must = function_semantics("mustToDuration");
    let Some((index, pattern)) = strict_parser_operand_pattern(must, 1) else {
        panic!("mustToDuration must declare a strict parser operand pattern");
    };
    sim_assert_eq!(have: index, want: 0);

    // Every string pattern in the union must convert cleanly to portable ECMA-262.
    if let helm_schema_core::ValuePattern::AnyOf(arms) = &pattern {
        for arm in arms {
            if let helm_schema_core::ValuePattern::String { pattern } = arm {
                sim_assert_eq!(
                    have: helm_schema_core::re2_to_ecma_pattern(pattern).is_some(),
                    want: true
                );
            }
        }
    }

    // Verified against Go 1.27.4 / Helm 4.3.3 `pkg/engine/funcs.go:asDuration`.
    for accepted in [
        json!(0),
        json!(5),
        json!(-2.5),
        json!("0"),
        json!("+0"),
        json!("-0"),
        json!("5"),
        json!("5."),
        json!(".5"),
        json!("1.5"),
        json!("1_000"),
        json!("1_0.2_5"),
        json!("1e2"),
        json!("1e+2"),
        json!("1e-2"),
        json!("1e0_2"),
        json!("0x1p2"),
        json!("0x_1p2"),
        json!("0x1_0p2"),
        json!("0x1.fp2"),
        json!("0x1.p2"),
        json!("0x.fp2"),
        json!("0x1p1_0"),
        json!("0x_1.2_3p-1_0"),
        json!("0X1P0"),
        json!("5m"),
        json!(" 5m "),
        json!("\t\u{0085}\u{00a0}\u{3000}5m\u{000b}"),
        json!("1h2m3s"),
        json!("1.5µs"),
        json!("1.5μs"),
    ] {
        sim_assert_eq!(have: pattern.matches(&accepted), want: Some(true), "accept {accepted}");
    }
    for rejected in [
        json!(null),
        json!(true),
        json!(false),
        json!([]),
        json!({}),
        json!(""),
        json!("   "),
        json!("bad"),
        json!("1d"),
        json!("1_0s"),
        json!("1e_2"),
        json!("1._5"),
        json!("1_.5"),
        json!("_1"),
        json!("1_"),
        json!("1__0"),
        json!("0x._fp2"),
        json!("0x1._fp2"),
        json!("0x1_.fp2"),
        json!("0x1p_2"),
        json!("0x1p+_2"),
        json!("0x1"),
        json!("NaN"),
        json!("nan"),
        json!("Inf"),
        json!("+Inf"),
        json!("-Inf"),
        json!("Infinity"),
    ] {
        sim_assert_eq!(have: pattern.matches(&rejected), want: Some(false), "reject {rejected}");
    }
}

#[test]
fn a_frame_keeps_its_operand_as_a_term() {
    for (function, index, want) in [
        ("nindent", 1, false),
        ("quote", 0, false),
        ("toYaml", 0, false),
        ("sha256sum", 0, false),
        ("trim", 0, true),
        ("eq", 0, true),
        ("fromYaml", 0, true),
        ("default", 0, false),
        ("get", 0, false),
        ("get", 1, true),
        ("index", 0, false),
        ("index", 1, true),
        ("index", 2, true),
    ] {
        let semantics = function_semantics(function);
        sim_assert_eq!(have: semantics.reads_spelling(index), want: want, "{function}");
    }
}
