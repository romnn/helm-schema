use std::collections::BTreeSet;

use color_eyre::eyre::{self, OptionExt as _};
use helm_schema_ast::DefineIndex;
use helm_schema_core::{Guard, Predicate, PredicateKind, ValuePattern, ValuesPath};
use indoc::indoc;
use test_util::prelude::sim_assert_eq;

use super::execute_document;
use crate::analysis_db::IrAnalysisDb;

#[test]
fn an_opaque_choice_does_not_supply_template_action_certificates() {
    use super::super::{Coverage, State, Value};
    let state = State::new(Value::nil());
    let choice = state
        .heap
        .arena
        .decision(Predicate::True, Predicate::True, Coverage::Partial);
    let source = Value::select(choice, Value::string("safe"), Value::string("{{"));
    let result = super::super::text_actions::contains(&source, "{{", &state);
    let test = state.test(&result);
    sim_assert_eq!(have: test.coverage, want: Coverage::Partial);
    sim_assert_eq!(have: test.when_true.clone(), want: Predicate::False);
    sim_assert_eq!(have: test.when_false.clone(), want: Predicate::False);
}

#[test]
fn release_fields_have_helm_types_without_values_aliases() -> eyre::Result<()> {
    let db = IrAnalysisDb::new(&DefineIndex::new());
    for (field, kind) in [
        ("Name", "String"),
        ("Namespace", "String"),
        ("Service", "String"),
        ("IsInstall", "Bool"),
        ("IsUpgrade", "Bool"),
        ("Revision", "Int"),
    ] {
        let source = format!("{{{{ .Release.{field} }}}}");
        let execution = execute_initial_release(&source, &db);
        let output = execution
            .sites()
            .last()
            .ok_or_eyre("missing host observation")?;
        sim_assert_eq!(have: format!("{:?}", output.value().go_type()), want: kind);
        sim_assert_eq!(have: output.value().inputs(), want: BTreeSet::default());
    }
    Ok(())
}

#[test]
fn validated_release_name_cannot_supply_a_template_opener() {
    let db = IrAnalysisDb::new(&DefineIndex::new());
    for source in [
        r#"{{ contains "{{" .Release.Name }}"#,
        r#"{{ contains "{{" (quote .Release.Name .Release.Service) }}"#,
        r#"{{ contains "{{" (quote nil .Release.Name nil .Release.Service nil) }}"#,
        r#"{{ contains "{{" (toJson (dict "release" .Release.Name "service" .Release.Service)) }}"#,
        r#"{{ contains "{{" (toJson (dict "release" .Release.Name "install" .Release.IsInstall "upgrade" .Release.IsUpgrade "revision" .Release.Revision)) }}"#,
        r#"{{ contains "{{" (printf "%s-%s" (.Release.Name | trunc 10 | trimSuffix "-") .Release.Service) }}"#,
    ] {
        let execution = execute_initial_release(source, &db);
        sim_assert_eq!(have: execution.text().map(|(_, text)| text.exact_text()).collect::<Vec<_>>(), want: vec![Some("false".to_owned())]);
    }
}

#[test]
fn variadic_quotes_omit_nil_operands_and_only_separate_emitted_operands() {
    let db = IrAnalysisDb::new(&DefineIndex::new());
    for (source, expected) in [
        (r#"{{ quote nil "one" nil "two" nil }}"#, r#""one" "two""#),
        (r"{{ quote nil nil }}", ""),
        (r#"{{ quote "" nil "" }}"#, r#""" """#),
    ] {
        let execution = execute_document(source, None, &db);
        sim_assert_eq!(have: execution.text().map(|(_, text)| text.exact_text()).collect::<Vec<_>>(), want: vec![Some(expected.to_owned())]);
    }
}

#[test]
fn text_composition_preserves_literal_and_cross_boundary_openers() {
    let db = IrAnalysisDb::new(&DefineIndex::new());
    for (expression, expected) in [
        (r#"printf "%s%s" "{" "{""#, true),
        (r#"print "{" "" "{""#, true),
        (r#"printf "%s%s" "{" (toJson (dict))"#, true),
        (r#"quote (printf "%s%s" "{" "{")"#, true),
        (r#"quote "{{🙂""#, true),
        (r#"quote "🙂plain""#, false),
        (r#"toJson (list (dict "{{key" .Release.Name))"#, true),
        (r#"replace "" "-" "{{""#, false),
        (r#"replace "x" "" "{x{""#, true),
        (r#"trunc 2 "a{{""#, false),
        (r#"trunc 1 "{{""#, false),
        (r#"trunc -2 "a{{""#, true),
        (r#"trimSuffix "{{" "a{{""#, false),
        (r#"trimPrefix "{{" "{{a""#, false),
    ] {
        let source = format!(r#"{{{{ contains "{{{{" ({expression}) }}}}"#);
        let execution = execute_initial_release(&source, &db);
        sim_assert_eq!(have: execution.text().map(|(_, text)| text.exact_text()).collect::<Vec<_>>(), want: vec![Some(expected.to_string())], "{expression}");
    }
}

#[test]
fn a_derived_input_keeps_a_sound_skipped_tpl_domain() -> eyre::Result<()> {
    let db = IrAnalysisDb::new(&DefineIndex::new());
    let execution = execute_initial_release(
        indoc! {r#"
            {{- $name := .Values.nameOverride | default .Release.Name | trunc 63 | trimSuffix "-" -}}
            {{- contains "{{" (toJson (dict "name" $name "release" .Release.Name)) -}}
        "#},
        &db,
    );
    let mut checked = 0;
    for exit in &execution.exits {
        if !matches!(exit.flow, super::super::Flow::Normal(_)) {
            continue;
        }
        let site = exit
            .state
            .sites
            .iter()
            .last()
            .ok_or_eyre("missing containment observation")?;
        let test = exit.state.test(&site.value().value);
        assert_ne!(test.when_false, Predicate::False, "{test:?}");
        checked += 1;
    }
    assert!(checked > 0);
    Ok(())
}

#[test]
fn a_two_byte_truncation_has_an_exact_symbolic_opener_test() -> eyre::Result<()> {
    let db = IrAnalysisDb::new(&DefineIndex::new());
    for length in [2, -2] {
        let source = format!(r#"{{{{ contains "{{{{" (trunc {length} .Values.text) }}}}"#);
        let execution = execute_document(&source, None, &db);
        let site = execution
            .sites()
            .last()
            .ok_or_eyre("missing containment observation")?;
        let exit = execution
            .exits
            .iter()
            .find(|exit| matches!(exit.flow, super::super::Flow::Normal(_)))
            .ok_or_eyre("missing successful exit")?;
        let test = exit.state.test(&site.value().value);
        sim_assert_eq!(have: test.coverage, want: super::super::Coverage::Exact);
        let PredicateKind::Guard(Guard::MatchesPattern {
            path,
            pattern,
            templated: false,
        }) = test.when_true.kind()
        else {
            eyre::bail!("expected a direct input pattern: {:?}", test.when_true);
        };
        sim_assert_eq!(have: path, want: &ValuesPath::parse("text"));
        let pattern = regress::Regex::new(pattern)?;
        for text in [
            "",
            "{",
            "{{",
            "{{x",
            "x{{",
            "🙂{{",
            "{{🙂",
            "{{\n",
            "{{\r\n",
            indoc! {"

                {{"},
        ] {
            let expected = if length > 0 {
                text.starts_with("{{")
            } else {
                text.ends_with("{{")
            };
            sim_assert_eq!(have: pattern.find(text).is_some(), want: expected, "{length}: {text}");
        }
    }
    Ok(())
}

#[test]
fn host_domains_follow_heap_mutation_and_serialization_snapshots() {
    let db = IrAnalysisDb::new(&DefineIndex::new());
    let execution = execute_initial_release(
        indoc! {r#"
            {{- $saved := toJson (dict "name" .Release.Name) -}}
            {{- $_ := set .Release "Name" "{{unsafe" -}}
            {{- contains "{{" $saved -}}|{{- contains "{{" .Release.Name -}}
        "#},
        &db,
    );
    sim_assert_eq!(have: execution.text().map(|(_, text)| text.exact_text()).collect::<Vec<_>>(), want: vec![Some("false|true".to_owned())]);
}

#[test]
fn a_proven_skipped_root_program_keeps_the_values_receiver() -> eyre::Result<()> {
    let db = IrAnalysisDb::new(&DefineIndex::new());
    let execution = execute_initial_release(
        indoc! {r#"
            {{- $name := printf "%s" (.Release.Name | trunc 63 | trimSuffix "-") -}}
            {{- if contains "{{" (toJson (dict "name" $name "release" .Release.Name)) -}}
                {{- tpl .Values.program $ -}}
            {{- end -}}
            {{- .Values.after -}}
        "#},
        &db,
    );
    let site = execution.sites().last().ok_or_eyre("missing final read")?;
    sim_assert_eq!(have: site.value().identity(), want: Some(&ValuesPath::parse("after")));
    Ok(())
}

#[test]
fn an_encoding_failure_does_not_prove_a_positive_opener_test() -> eyre::Result<()> {
    let db = IrAnalysisDb::new(&DefineIndex::new());
    let execution = execute_document(
        indoc! {r#"
            {{- $map := dict "{{key" "value" -}}
            {{- $_ := set $map "cycle" $map -}}
            {{- contains "{{" (toJson $map) -}}
        "#},
        None,
        &db,
    );
    let site = execution
        .sites()
        .last()
        .ok_or_eyre("missing containment observation")?;
    let test = execution
        .exits
        .first()
        .ok_or_eyre("missing exit")?
        .state
        .test(&site.value().value);
    sim_assert_eq!(have: test.when_true.clone(), want: Predicate::False);
    Ok(())
}

#[test]
fn constructed_json_retains_an_exact_template_action_condition() -> eyre::Result<()> {
    let db = IrAnalysisDb::new(&DefineIndex::new());
    let execution = execute_initial_release(
        indoc! {r#"
            {{- $text := toJson (dict "name" .Values.nameOverride "release" .Release.Name "items" (list .Values.other "plain")) -}}
            {{- contains "{{" $text -}}
        "#},
        &db,
    );
    let site = execution
        .sites()
        .last()
        .ok_or_eyre("missing containment observation")?;
    let test = execution
        .exits
        .first()
        .ok_or_eyre("missing exit")?
        .state
        .test(&site.value().value);
    sim_assert_eq!(have: test.coverage, want: super::super::Coverage::Exact);
    assert_ne!(test.when_true, Predicate::False);
    assert_ne!(test.when_false, Predicate::False);
    Ok(())
}

#[test]
fn nonlossy_derived_text_keeps_the_exact_input_condition() -> eyre::Result<()> {
    let db = IrAnalysisDb::new(&DefineIndex::new());
    let execution = execute_initial_release(
        r#"{{ contains "{{" (toJson (dict "name" (quote (printf "%s-%s" (lower .Values.nameOverride) .Release.Name)))) }}"#,
        &db,
    );
    let site = execution
        .sites()
        .last()
        .ok_or_eyre("missing containment observation")?;
    let exit = execution
        .exits
        .iter()
        .find(|exit| matches!(exit.flow, super::super::Flow::Normal(_)))
        .ok_or_eyre("missing successful exit")?;
    let test = exit.state.test(&site.value().value);
    sim_assert_eq!(have: test.coverage, want: super::super::Coverage::Exact);
    let expected = Predicate::from(Guard::MatchesPattern {
        path: ValuesPath::parse("nameOverride"),
        pattern: r"\{\{".to_owned(),
        templated: false,
    });
    sim_assert_eq!(have: test.when_true.clone().normalize_boolean(), want: expected.clone().normalize_boolean());
    sim_assert_eq!(have: test.when_false.clone().normalize_boolean(), want: expected.negated().normalize_boolean());
    Ok(())
}

#[test]
fn quoting_raw_values_keeps_their_opener_condition_and_nil_omission() -> eyre::Result<()> {
    let db = IrAnalysisDb::new(&DefineIndex::new());
    let execution = execute_document(
        r#"{{ contains "{{" (print "{" (quote .Values.text) "{") }}"#,
        None,
        &db,
    );
    let exit = execution.exits.first().ok_or_eyre("missing exit")?;
    let site = exit
        .state
        .sites
        .iter()
        .last()
        .ok_or_eyre("missing containment observation")?;
    let test = exit.state.test(&site.value().value);
    let path = ValuesPath::parse("text");
    let unsafe_text = Predicate::Or(vec![
        Predicate::from(Guard::Absent { path: path.clone() }),
        Predicate::from(Guard::MatchesValue {
            path: path.clone(),
            pattern: ValuePattern::TemplateActionFree.into(),
        }),
    ])
    .negated();
    let expected = Predicate::Or(vec![
        unsafe_text,
        super::super::kinds::input_nil_predicate(&path),
    ]);
    sim_assert_eq!(have: test.coverage, want: super::super::Coverage::Exact);
    sim_assert_eq!(have: test.when_true.clone().normalize_boolean(), want: expected.normalize_boolean());
    Ok(())
}

#[test]
fn literal_openers_execute_tpl_and_an_unconditional_root_tpl_is_assumed_action_free()
-> eyre::Result<()> {
    let db = IrAnalysisDb::new(&DefineIndex::new());
    let execution = execute_initial_release(
        indoc! {r#"
            {{- $_ := set .Values "nameOverride" "{{ $_ := set .Values `after` `written` }}" -}}
            {{- $text := .Values.nameOverride | default "plain" | trunc 128 | trimSuffix "-" -}}
            {{- if contains "{{" (toJson (dict "name" $text "release" .Release.Name)) -}}
                {{- tpl $text $ -}}
            {{- end -}}
            {{- .Values.after -}}
        "#},
        &db,
    );
    sim_assert_eq!(have: execution.text().map(|(_, text)| text.exact_text()).collect::<Vec<_>>(), want: vec![Some("written".to_owned())]);
    // An unknown root program is assumed to hold no template action: the later read keeps its
    // input, claimed only where `program` is action-free (ADR 0072 §2, §5).
    let execution = execute_initial_release(r"{{ tpl .Values.program $ }}{{ .Values.after }}", &db);
    let site = execution.sites().last().ok_or_eyre("missing final read")?;
    sim_assert_eq!(
        have: site.value().identity(),
        want: Some(&helm_schema_core::ValuesPath::parse("after")),
    );
    sim_assert_eq!(have: site.condition(), want: Predicate::True);
    assert!(
        site.validity().is_some_and(|validity| {
            validity
                .value_paths_ref()
                .contains(&helm_schema_core::ValuesPath::parse("program"))
        }),
        "the read is not claimed under the program assumption: condition={:?} validity={:?}",
        site.condition(),
        site.validity()
    );
    Ok(())
}

#[test]
fn symbolic_print_does_not_freeze_an_unknown_separator() -> eyre::Result<()> {
    let db = IrAnalysisDb::new(&DefineIndex::new());
    let execution = execute_document(
        indoc! {r"data:
          value: '{{ print .Values.a .Values.b }}'
        "},
        None,
        &db,
    );
    let exit = execution
        .exits
        .first()
        .ok_or_eyre("missing execution exit")?;
    let abort = execution.abort_predicate();
    // Helm 4.2.3 emits no space between two strings, so `'`, `'` renders `''''` and `'`, `' '`
    // renders `''' '` (both valid single-quoted YAML), while `'x`+`""`, `foo`+`'`, and `["'"]`+`""`
    // fail YAML parsing regardless of whether Go inserts a separator space.
    for (doc, want_abort) in [
        (serde_json::json!({"a": "'", "b": "'"}), false),
        (serde_json::json!({"a": "'", "b": "' "}), false),
        (serde_json::json!({"a": "foo", "b": "bar"}), false),
        (serde_json::json!({"a": "'x", "b": ""}), true),
        (serde_json::json!({"a": "foo", "b": "'"}), true),
        (serde_json::json!({"a": ["'"], "b": ""}), true),
    ] {
        sim_assert_eq!(
            have: crate::tests::guard_oracle::predicate_holds(&abort, &doc)?,
            want: want_abort,
            "abort verdict for {doc}"
        );
    }
    assert!(!exit.state.output.parts.is_empty());
    Ok(())
}

#[test]
fn release_reads_abstain_until_shared_unit_effects_are_imported() -> eyre::Result<()> {
    let db = IrAnalysisDb::new(&DefineIndex::new());
    let execution = execute_document(r#"{{ contains "{{" .Release.Name }}"#, None, &db);
    let output = execution
        .sites()
        .last()
        .ok_or_eyre("missing host observation")?;
    sim_assert_eq!(have: output.value().exact_text(), want: None);
    Ok(())
}

/// A whole-text edit is elided only where it keeps every spelling of the whole operand: the
/// validated name fits `trunc 63` and never ends in `-`, the name joined with `law` is at most 57
/// bytes ending in `w`, but a 65-byte composition may be cut and a literal trailing `-` is trimmed.
#[test]
fn whole_text_edits_are_elided_only_when_they_keep_every_spelling() -> eyre::Result<()> {
    for (expression, elided) in [
        (r".Release.Name | trunc 63", true),
        (r#".Release.Name | trimSuffix "-""#, true),
        (r#".Release.Name | trimPrefix "-""#, true),
        (
            r#"printf "%s-%s" .Release.Name "law" | trunc 63 | trimSuffix "-""#,
            true,
        ),
        (r".Release.Name | trunc 52", false),
        // Sprig slices bytes from the end for a negative width: the identity needs |width| >= 53.
        (r".Release.Name | trunc -53", true),
        (r".Release.Name | trunc -52", false),
        (r#"printf "%s" .Release.Name | trunc 0"#, false),
        (r#".Release.Name | trimSuffix "a""#, false),
        (
            r#"printf "%s-%s" .Release.Name "abcdefghijk" | trunc 63"#,
            false,
        ),
        (r#"printf "%s-" .Release.Name | trimSuffix "-""#, false),
        (
            r#"printf "%s%s" .Release.Name .Values.suffix | trimSuffix "-""#,
            false,
        ),
    ] {
        let db = IrAnalysisDb::new(&DefineIndex::new());
        let execution = execute_initial_release(&format!("{{{{ {expression} }}}}"), &db);
        let output = execution
            .sites()
            .last()
            .ok_or_eyre("missing edit observation")?;
        sim_assert_eq!(
            have: output.value().value.operation_preimage().is_none(),
            want: elided,
            "{expression}"
        );
    }
    Ok(())
}

fn execute_initial_release(source: &str, db: &IrAnalysisDb) -> crate::value::DocumentExecution {
    use crate::value::{DocumentExecution, Field, FileOutput, Remainder, State, Value};
    let mut state = State::new(Value::nil());
    let root = state.heap.map(Remainder::Closed);
    if let Some(target) = state.map_target(&root) {
        let release = crate::value::hosts::release(&mut state, true);
        state
            .heap
            .write(&target, "Release", Field::Present(release));
        let values = Value::input(ValuesPath::default());
        state.heap.write(&target, "Values", Field::Present(values));
    }
    let occurrence = crate::value::session::FileOccurrence::new(&state);
    state.enter_file_call(&root, &occurrence);
    let parsed = db.parsed_source(source, None, "gotpl");
    let exits = crate::value::eval::Executor::new(db).parsed_file_body(
        source,
        None,
        parsed.root.syntax(),
        state,
        &occurrence,
    );
    DocumentExecution::new(exits, FileOutput::Manifest)
}

#[test]
fn quoted_falsy_inputs_certify_substring_absence_without_deciding_live_payloads() -> eyre::Result<()>
{
    let db = IrAnalysisDb::new(&DefineIndex::new());
    let execution = execute_document(
        r#"{{ contains "home" (quote .Values.volumes) }}"#,
        Some("templates/NOTES.txt"),
        &db,
    );
    let observed = execution
        .sites()
        .last()
        .ok_or_eyre("missing contains observation")?;
    let test = execution
        .exits
        .first()
        .ok_or_eyre("missing exit")?
        .state
        .test(&observed.value().value);
    sim_assert_eq!(have: test.coverage, want: super::super::Coverage::CertifiedPartial);
    sim_assert_eq!(have: test.when_true.clone(), want: Predicate::False);
    sim_assert_eq!(have: test.when_false.clone(), want: Predicate::truthy_path("volumes").negated());
    Ok(())
}

/// A copy or an encoder keeps a default program that only reads harmless: Helm 4.2.3 renders
/// `tpl (toYaml "{{ \"a\" }}")`, and refuses to parse `tpl (quote "{{ \"a\" }}")`. An edit can
/// build another program from it.
#[test]
fn a_reading_default_stays_harmless_through_copies_and_encoders_only() {
    let default = r#"{{ "a" }}"#;
    let db = IrAnalysisDb::with_policy(
        &DefineIndex::new(),
        crate::SymbolicPolicy {
            chart_defaults: Some(std::sync::Arc::new(serde_json::json!({
                "text": default,
                "list": [default],
            }))),
            ..crate::SymbolicPolicy::default()
        },
    );
    let texts = ValuePattern::AnyOf(vec![
        ValuePattern::TemplateActionFree,
        ValuePattern::StringEnum(vec![default.to_owned()]),
    ]);
    let items = ValuePattern::AnyOf(vec![
        ValuePattern::TemplateActionFree,
        ValuePattern::Array {
            prefix: Vec::new(),
            items: Some(Box::new(texts.clone())),
        },
    ]);
    for (program, path, pattern, want) in [
        ("(toYaml .Values.text)", "text", &texts, true),
        ("(quote .Values.text)", "text", &texts, true),
        ("(toYaml .Values.text | nindent 2)", "text", &texts, true),
        (r#"(printf "x: %s" .Values.text)"#, "text", &texts, true),
        ("(toYaml .Values.list)", "list", &items, true),
        ("(toJson .Values.list)", "list", &items, true),
        ("(toString .Values.list)", "list", &items, true),
        (r#"(join " " .Values.list)"#, "list", &items, true),
        ("(toYaml (deepCopy .Values.list))", "list", &items, true),
        (
            "(index (toYaml (dict \"k\" .Values.list) | fromYaml) \"k\" | toYaml)",
            "list",
            &items,
            true,
        ),
        ("(trunc 6 .Values.text)", "text", &texts, false),
        ("(lower .Values.text)", "text", &texts, false),
        (r#"(replace "a" "b" .Values.text)"#, "text", &texts, false),
        ("(b64dec .Values.text)", "text", &texts, false),
    ] {
        let execution = execute_document(
            &format!("{{{{ tpl {program} . }}}}"),
            Some("templates/cm.yaml"),
            &db,
        );
        let harmless = Predicate::from(Guard::MatchesValue {
            path: ValuesPath::parse(path),
            pattern: pattern.clone().into(),
        });
        let memo = helm_schema_core::PredicateMemo::default();
        let admitted = execution
            .exits
            .iter()
            .filter_map(|exit| exit.state.fact_validity())
            .any(|validity| {
                validity.atoms().iter().any(|atom| {
                    atom.ok()
                        .is_some_and(|ok| memo.exactly_implies(&harmless, ok))
                })
            });
        sim_assert_eq!(have: admitted, want: want, "{program}");
    }
}

/// Whether a call in `template` stays harmless wherever no string under `regions` holds an action.
fn harmless_without_actions(template: &str, regions: &[&str]) -> bool {
    let db = IrAnalysisDb::new(&DefineIndex::new());
    let execution = execute_document(template, Some("templates/cm.yaml"), &db);
    let clean = Predicate::all(
        regions
            .iter()
            .map(|path| {
                Predicate::from(Guard::MatchesValue {
                    path: ValuesPath::parse(path),
                    pattern: ValuePattern::TemplateActionFree.into(),
                })
            })
            .collect(),
    );
    let memo = helm_schema_core::PredicateMemo::default();
    let atoms: Vec<_> = execution
        .exits
        .iter()
        .filter_map(|exit| exit.state.fact_validity())
        .collect();
    let mut calls = atoms
        .iter()
        .flat_map(helm_schema_core::Validity::atoms)
        .peekable();
    calls.peek().is_some()
        && calls.all(|atom| atom.ok().is_some_and(|ok| memo.exactly_implies(&clean, ok)))
}

/// A deep copy keeps the strings its source had, whichever branch first uses it. Helm 4.2.3
/// prints the text of `labels` or `extra` in each of these templates, and prints `other` only
/// where the template writes it into the map it prints.
#[test]
fn a_copy_used_in_one_branch_keeps_its_strings_after_the_join() {
    const COPY: &str = "{{ $c := deepCopy .Values }}";
    const USE: &str = "{{ $_ := mustMerge $c.labels $c.extra }}";
    const PRINT: &str = "{{ tpl (toYaml $c.labels) . }}";
    let read = ["labels", "extra"];
    for (template, regions, want) in [
        (
            format!("{COPY}{{{{ if .Values.use }}}}{USE}{{{{ end }}}}{PRINT}"),
            &read[..],
            true,
        ),
        (
            format!("{COPY}{{{{ if .Values.use }}}}{{{{ else }}}}{USE}{{{{ end }}}}{PRINT}"),
            &read[..],
            true,
        ),
        // A write to the source after the copy does not reach the copy.
        (
            format!(
                r#"{COPY}{{{{ if .Values.use }}}}{USE}{{{{ else }}}}{{{{ $_ := set .Values.labels "k" .Values.other }}}}{{{{ end }}}}{PRINT}"#
            ),
            &read[..],
            true,
        ),
        // It does reach the source, and a copy taken after it.
        (
            format!(
                r#"{COPY}{{{{ if .Values.use }}}}{USE}{{{{ else }}}}{{{{ $_ := set .Values.labels "k" .Values.other }}}}{{{{ end }}}}{{{{ tpl (toYaml .Values.labels) . }}}}"#
            ),
            &read[..],
            false,
        ),
        (
            format!(
                r#"{{{{ if .Values.use }}}}{{{{ else }}}}{{{{ $_ := set .Values.labels "k" .Values.other }}}}{{{{ end }}}}{COPY}{{{{ if .Values.use }}}}{USE}{{{{ end }}}}{PRINT}"#
            ),
            &read[..],
            false,
        ),
        // The second pass of a loop starts from the join of the first.
        (
            format!(
                "{COPY}{{{{ range .Values.sets }}}}{{{{ if $.Values.use }}}}{USE}{{{{ end }}}}{{{{ tpl (toYaml $c.labels) $ }}}}{{{{ end }}}}"
            ),
            &read[..],
            true,
        ),
    ] {
        sim_assert_eq!(
            have: harmless_without_actions(&template, regions),
            want: want,
            "{template} with {regions:?}"
        );
    }
}

/// Law (`review-fix-1` #8): `FilePlacement::seal` must conjoin `file_survival_predicate` into
/// direct failure proofs so an exit whose `path_predicate()` omits its `Survival` link cannot
/// reject inputs that belong to a disjoint valid sibling exit.
#[test]
fn file_placement_seal_direct_proof_conjoins_file_survival_predicate() {
    use super::super::{DocumentExecution, Exit, FileOutput, Flow, Normal, State, Value};
    use helm_schema_core::PredicateMemo;

    let base = State::new(Value::nil());
    let safe_pred = Predicate::truthy_path("safe");
    let safe_test = base.heap.arena.decision(
        safe_pred.clone(),
        safe_pred.negated(),
        super::super::Coverage::Exact,
    );

    let mut broken = base.clone();
    broken = broken.survive(std::rc::Rc::clone(&safe_test), false);
    broken.output.bytes("k: [\n");

    let mut valid = base;
    valid = valid.survive(safe_test, true);
    valid.output.bytes(indoc::indoc! {"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: ok
    "});

    let execution = DocumentExecution::new(
        vec![
            Exit {
                state: broken,
                flow: Flow::Normal(Normal {
                    value: Value::nil(),
                }),
            },
            Exit {
                state: valid,
                flow: Flow::Normal(Normal {
                    value: Value::nil(),
                }),
            },
        ],
        FileOutput::Manifest,
    );
    let memo = PredicateMemo::default();
    assert!(
        !execution.placement.failures.is_empty(),
        "broken exit must still record a failure proof for !safe"
    );
    for proof in &execution.placement.failures {
        let on_safe = memo.may_be_true(Predicate::all(vec![
            proof.condition.clone(),
            safe_pred.clone(),
        ]));
        sim_assert_eq!(
            have: on_safe,
            want: false,
            "direct failure proof leaked onto the disjoint valid `safe=true` exit: {:?}",
            proof.condition
        );
    }
}

/// Law (`review-fix-1` #9): `guard_holds_on_defaults` must match Go/Helm `eq`/`ne` semantics on
/// missing keys (`missing == nil`, so `Eq(missing, Null)` is `true` and `NotEq(missing, Null)` is
/// `false`, matching Helm 4.2.3).
#[test]
fn guard_holds_on_defaults_treats_missing_keys_as_nil() {
    use helm_schema_core::{ConditionalGuard, GuardValue};

    let defaults = serde_json::json!({
        "presentNull": null,
        "presentString": "a",
    });
    let missing = ValuesPath::parse("missing");
    let present_null = ValuesPath::parse("presentNull");
    let present_string = ValuesPath::parse("presentString");

    sim_assert_eq!(
        have: super::super::validity::guard_holds_on_defaults(
            &ConditionalGuard::Eq {
                path: missing.clone(),
                value: GuardValue::Null,
            },
            &defaults,
        ),
        want: Some(true),
    );
    sim_assert_eq!(
        have: super::super::validity::guard_holds_on_defaults(
            &ConditionalGuard::NotEq {
                path: missing.clone(),
                value: GuardValue::Null,
            },
            &defaults,
        ),
        want: Some(false),
    );
    sim_assert_eq!(
        have: super::super::validity::guard_holds_on_defaults(
            &ConditionalGuard::Eq {
                path: missing.clone(),
                value: GuardValue::String("a".to_owned()),
            },
            &defaults,
        ),
        want: Some(false),
    );
    sim_assert_eq!(
        have: super::super::validity::guard_holds_on_defaults(
            &ConditionalGuard::NotEq {
                path: missing,
                value: GuardValue::String("a".to_owned()),
            },
            &defaults,
        ),
        want: Some(true),
    );
    sim_assert_eq!(
        have: super::super::validity::guard_holds_on_defaults(
            &ConditionalGuard::Eq {
                path: present_null.clone(),
                value: GuardValue::Null,
            },
            &defaults,
        ),
        want: Some(true),
    );
    sim_assert_eq!(
        have: super::super::validity::guard_holds_on_defaults(
            &ConditionalGuard::NotEq {
                path: present_null,
                value: GuardValue::Null,
            },
            &defaults,
        ),
        want: Some(false),
    );
    sim_assert_eq!(
        have: super::super::validity::guard_holds_on_defaults(
            &ConditionalGuard::Eq {
                path: present_string.clone(),
                value: GuardValue::Null,
            },
            &defaults,
        ),
        want: Some(false),
    );
    sim_assert_eq!(
        have: super::super::validity::guard_holds_on_defaults(
            &ConditionalGuard::NotEq {
                path: present_string,
                value: GuardValue::Null,
            },
            &defaults,
        ),
        want: Some(true),
    );
}

#[test]
fn guarded_tpl_executes_complete_yaml_program() {
    guarded_tpl_aborts_on_default(
        indoc! {r#"
            {{ $_ := set .Values "flag" false }}
            {{ define "repair" }}original{{ end }}
            {{ $_ := tpl (toYaml .Values.program) . }}
            {{ if .Values.flag }}{{ fail "program ran" }}{{ end }}
        "#},
        serde_json::json!({"program": {
            "a": r#"{{ include "repair" . }}"#,
            "b": r#"{{ define "repair" }}{{ $_ := set .Values "flag" true }}{{ end }}"#,
        }}),
    );
}

#[test]
fn guarded_tpl_reads_frozen_source_and_live_context() {
    guarded_tpl_aborts_on_default(
        indoc! {r#"
            {{ $_ := set .Values "flag" false }}
            {{ $source := toYaml .Values.program }}
            {{ $_ := set .Values "program" (dict) }}
            {{ $_ := set .Values "live" true }}
            {{ $_ := tpl $source . }}
            {{ if .Values.flag }}{{ fail "program ran" }}{{ end }}
        "#},
        serde_json::json!({"program": {
            "a": r#"{{ if .Values.live }}{{ $_ := set .Values "flag" true }}{{ end }}"#,
        }}),
    );
}

#[test]
fn guarded_tpl_composes_printf_program() {
    guarded_tpl_aborts_on_default(
        indoc! {r#"
            {{ $_ := set .Values "flag" false }}
            {{ $_ := tpl (printf "%s%s" .Values.left .Values.right) . }}
            {{ if .Values.flag }}{{ fail "program ran" }}{{ end }}
        "#},
        serde_json::json!({
            "left": "{",
            "right": r#"{ $_ := set .Values "flag" true }}"#,
        }),
    );
}

#[test]
fn guarded_tpl_composes_include_program() {
    guarded_tpl_aborts_on_default(
        indoc! {r#"
            {{ $_ := set .Values "flag" false }}
            {{ define "source" }}{{ .Values.left }}{{ .Values.right }}{{ end }}
            {{ $_ := tpl (include "source" .) . }}
            {{ if .Values.flag }}{{ fail "program ran" }}{{ end }}
        "#},
        serde_json::json!({
            "left": "{",
            "right": r#"{ $_ := set .Values "flag" true }}"#,
        }),
    );
}

#[test]
fn guarded_tpl_returns_marker_stripped_program() {
    guarded_tpl_aborts_on_default(
        indoc! {r#"
            {{ $_ := set .Values "flag" false }}
            {{ $_ := tpl (tpl .Values.program .) . }}
            {{ if .Values.flag }}{{ fail "program ran" }}{{ end }}
        "#},
        serde_json::json!({
            "program": r#"{<no value>{ $_ := set .Values "flag" true }}"#,
        }),
    );
}

fn guarded_tpl_aborts_on_default(source: &str, defaults: serde_json::Value) {
    let db = IrAnalysisDb::with_policy(
        &DefineIndex::new(),
        crate::SymbolicPolicy {
            chart_defaults: Some(std::sync::Arc::new(defaults)),
            ..crate::SymbolicPolicy::default()
        },
    );
    let execution = execute_document(source, Some("templates/cm.yaml"), &db);
    assert!(execution.exits.iter().any(|exit| {
        matches!(
            exit.flow,
            super::super::Flow::Abort(super::super::AbortReason::Fail)
        ) && exit.state.active.exported_coverage_exact()
    }));
}
