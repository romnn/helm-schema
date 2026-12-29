use std::fmt::Write as _;

use crate::analysis_db::IrAnalysisDb;
use crate::value::tests::execute_document;
use color_eyre::eyre::{self, OptionExt as _};
use helm_schema_ast::DefineIndex;
use test_util::prelude::sim_assert_eq;

fn texts(source: &str) -> Vec<Option<String>> {
    let db = IrAnalysisDb::new(&DefineIndex::new());
    execute_document(source, Some("templates/test.yaml"), &db)
        .text()
        .map(|(_, text)| text.exact_text())
        .collect()
}

#[test]
fn merge_installs_source_references_but_retains_an_existing_destination_map() {
    sim_assert_eq!(
        have: texts(r#"{{ $source := dict "m" (dict "x" 0) }}{{ $destination := dict }}{{ $_ := merge $destination $source }}{{ $_ := set $destination.m "x" 4 }}{{ $source.m.x }}"#),
        want: vec![Some("4".to_owned())]
    );
    sim_assert_eq!(
        have: texts(r#"{{ $destination := dict "m" (dict "x" 1) }}{{ $source := dict "m" (dict "y" 2) }}{{ $_ := merge $destination $source }}{{ $_ := set $destination.m "y" 4 }}{{ $source.m.y }}/{{ $destination.m.x }}"#),
        want: vec![Some("2/1".to_owned())]
    );
}

#[test]
fn merge_precedence_and_empty_fields_follow_consumed_values() {
    sim_assert_eq!(
        have: texts(r#"{{ $d := dict "x" 0 "s" "" }}{{ $_ := merge $d (dict "x" 2 "s" "filled") (dict "x" 3) }}{{ $d.x }}/{{ $d.s }}"#),
        want: vec![Some("2/filled".to_owned())]
    );
    sim_assert_eq!(
        have: texts(r#"{{ $nested := dict "x" 1 }}{{ $d := dict "m" $nested }}{{ $_ := mergeOverwrite $d (dict "m" (dict "x" 2)) }}{{ $nested.x }}"#),
        want: vec![Some("2".to_owned())]
    );
}

#[test]
fn nil_merge_destination_is_allocated_only_for_a_nonnil_source() {
    for function in ["merge", "mustMerge", "mergeOverwrite", "mustMergeOverwrite"] {
        sim_assert_eq!(
            have: texts(&format!(r#"{{{{ $d := fromJson "null" }}}}{{{{ $r := {function} $d (dict "x" "yes") }}}}{{{{ $r.x }}}}/{{{{ len $d }}}}"#)),
            want: vec![Some("yes/0".to_owned())]
        );
        sim_assert_eq!(
            have: texts(&format!(r#"{{{{ $d := fromJson "null" }}}}{{{{ $r := {function} $d (fromJson "null") }}}}{{{{ len $r }}}}"#)),
            want: vec![Some("0".to_owned())]
        );
    }
}

#[test]
fn map_selection_and_pluck_copy_outer_structure_and_share_nested_maps() {
    sim_assert_eq!(
        have: texts(r#"{{ $m := dict "x" 0 }}{{ $d := dict "m" $m }}{{ $o := omit $d "none" }}{{ $p := pluck "m" (pick $o "m") }}{{ $_ := set (index $p 0) "x" 2 }}{{ $m.x }}"#),
        want: vec![Some("2".to_owned())]
    );
}

#[test]
fn copying_lists_freeze_string_elements_and_share_nested_maps() {
    sim_assert_eq!(
        have: texts(r#"{{ $s := splitList "," "b,a" }}{{ $c := append $s "c" }}{{ $_ := sortAlpha $s }}{{ index $c 0 }}"#),
        want: vec![Some("b".to_owned())]
    );
    sim_assert_eq!(
        have: texts(r#"{{ $m := dict "x" 0 }}{{ $a := list $m }}{{ $b := prepend (append $a 9) 8 }}{{ $_ := set (index $b 1) "x" 3 }}{{ len $a }}/{{ $m.x }}"#),
        want: vec![Some("1/3".to_owned())]
    );
}

#[test]
fn filtered_lists_share_retained_maps() {
    for function in ["without", "mustWithout"] {
        let source = format!(
            r#"{{{{ $m := dict "x" 0 }}}}{{{{ $items := list "drop" $m }}}}{{{{ $kept := {function} $items "drop" }}}}{{{{ $_ := set (index $kept 0) "x" 2 }}}}{{{{ len $items }}}}/{{{{ len $kept }}}}/{{{{ $m.x }}}}"#
        );
        sim_assert_eq!(have: texts(&source), want: vec![Some("2/1/2".to_owned())], "{function}");
    }
}

#[test]
fn aliased_merge_order_does_not_choose_one_map_traversal() {
    sim_assert_eq!(
        have: texts(r#"{{ $m := dict "x" 0 }}{{ $d := dict "a" $m "b" $m }}{{ $_ := mergeOverwrite $d (dict "a" (dict "x" 1) "b" (dict "x" 2)) }}{{ $m.x }}"#),
        want: vec![None]
    );
}

#[test]
fn empty_slice_ignores_indices_after_their_evaluation() {
    sim_assert_eq!(
        have: texts(r#"{{ $d := dict }}{{ $_ := slice (list) -1 99 (set $d "x" "yes") }}{{ $d.x }}"#),
        want: vec![Some("yes".to_owned())]
    );
}

#[test]
fn pure_calls_preserve_absent_present_and_conditional_membership() -> eyre::Result<()> {
    use helm_schema_core::{GuardValue, Predicate};
    use std::collections::BTreeSet;

    for call in [
        r"randAlphaNum 1",
        r#"printf "%d" .Values.number"#,
        "now",
        "uuidv4",
    ] {
        sim_assert_eq!(
            have: texts(&format!(r#"{{{{ $d := dict "x" 1 }}}}{{{{ $_ := unset $d "x" }}}}{{{{ $_ := {call} }}}}{{{{ hasKey $d "x" }}}}"#)),
            want: vec![Some("false".to_owned())]
        );
        sim_assert_eq!(
            have: texts(&format!(r#"{{{{ $d := dict "x" 1 }}}}{{{{ $_ := {call} }}}}{{{{ hasKey $d "x" }}}}"#)),
            want: vec![Some("true".to_owned())]
        );
        let source = format!(
            r#"{{{{ $d := dict }}}}{{{{ if .Values.choose }}}}{{{{ $_ := set $d "x" 1 }}}}{{{{ end }}}}{{{{ $_ := {call} }}}}{{{{ hasKey $d "x" }}}}"#
        );
        let execution = execute_document(
            &source,
            Some("templates/test.yaml"),
            &IrAnalysisDb::new(&DefineIndex::new()),
        );
        let mut present = BTreeSet::new();
        let mut absent = BTreeSet::new();
        for site in execution.sites().filter(|site| site.rendered()) {
            for alternative in site.value().alternatives() {
                let condition = Predicate::all(vec![
                    site.condition().clone(),
                    alternative.condition().clone(),
                ])
                .normalize_boolean();
                match alternative.value().literal() {
                    Some(GuardValue::Bool(true)) => {
                        present.insert(condition);
                    }
                    Some(GuardValue::Bool(false)) => {
                        absent.insert(condition);
                    }
                    Some(
                        GuardValue::Null
                        | GuardValue::String(_)
                        | GuardValue::Int(_)
                        | GuardValue::Float(_),
                    )
                    | None => eyre::bail!("membership lost its pure-call proof"),
                }
            }
        }
        sim_assert_eq!(have: present, want: BTreeSet::from([Predicate::truthy_path("choose")]));
        sim_assert_eq!(have: absent, want: BTreeSet::from([Predicate::truthy_path("choose").negated()]));
    }
    Ok(())
}

fn writer_defines() -> DefineIndex {
    let mut defines = DefineIndex::new();
    defines.add_file_source(
        "templates/_writers.tpl",
        indoc::indoc!(
            r#"
        {{ define "writer.keep" }}{{ end }}
        {{ define "writer.insert" }}{{ $_ := set . "x" 1 }}{{ end }}
        {{ define "writer.remove" }}{{ $_ := unset . "x" }}{{ end }}
        {{ define "writer.nested" }}{{ $_ := set .inner "x" .replacement }}{{ end }}
    "#
        ),
    );
    defines
}

/// An unresolved helper may write `$d`. An unknown `tpl` program is analyzed under the
/// assumption that it holds no template action, so it writes nothing (ADR 0072 §2, §5); the
/// assumption guards the observation instead (`unknown_tpl_writer_is_an_assumption`).
#[test]
fn unresolved_writers_do_not_manufacture_map_membership() -> eyre::Result<()> {
    let db = IrAnalysisDb::new(&writer_defines());
    for writer in [r"{{ $_ := include (toString .Values.helper) $d }}"] {
        for source in [
            format!(
                r#"{{{{ $d := dict "x" 1 }}}}{{{{ $_ := unset $d "x" }}}}{writer}{{{{ hasKey $d "x" }}}}"#
            ),
            format!(r#"{{{{ $d := dict "x" 1 }}}}{writer}{{{{ hasKey $d "x" }}}}"#),
            format!(
                r#"{{{{ $d := dict }}}}{{{{ if .Values.choose }}}}{{{{ $_ := set $d "x" 1 }}}}{{{{ end }}}}{writer}{{{{ hasKey $d "x" }}}}"#
            ),
        ] {
            let execution = execute_document(&source, Some("templates/test.yaml"), &db);
            let site = execution
                .sites()
                .last()
                .ok_or_eyre("missing membership observation")?;
            sim_assert_eq!(have: site.value().literal(), want: None);
            assert!(site.value().identity().is_none());
            sim_assert_eq!(have: execution.abort_predicate(), want: helm_schema_core::Predicate::False);
        }
    }
    Ok(())
}

#[test]
fn pure_call_cannot_prove_the_original_ghost_key_abort() {
    let db = IrAnalysisDb::new(&DefineIndex::new());
    let execution = execute_document(
        r#"{{ $d := dict "x" 1 }}{{ $_ := unset $d "x" }}{{ $_ := randAlphaNum 1 }}{{ if hasKey $d "x" }}{{ fail "ghost key" }}{{ end }}ok"#,
        Some("templates/test.yaml"),
        &db,
    );
    sim_assert_eq!(have: execution.abort_predicate(), want: helm_schema_core::Predicate::False);
    sim_assert_eq!(have: execution.text().map(|(_, text)| text.exact_text()).collect::<Vec<_>>(), want: vec![Some("ok".to_owned())]);
}

#[test]
fn unresolved_writer_preserves_transitive_input_influences() -> eyre::Result<()> {
    let db = IrAnalysisDb::new(&writer_defines());
    let writer = r"{{ $_ := include (toString .Values.helper) $outer }}";
    {
        let source = format!(
            r#"{{{{ $inner := dict "x" .Values.seed }}}}{{{{ $outer := dict "inner" $inner "replacement" .Values.replacement }}}}{writer}{{{{ $outer.inner.x }}}}"#
        );
        let execution = execute_document(&source, Some("templates/test.yaml"), &db);
        let site = execution.sites().last().ok_or_eyre("missing output site")?;
        let influences = site.value().inputs();
        assert!(influences.contains(&helm_schema_core::ValuesPath::from_segments(["seed"])));
        assert!(
            influences.contains(&helm_schema_core::ValuesPath::from_segments([
                "replacement"
            ]))
        );
        assert!(site.value().identity().is_none());
    }
    Ok(())
}

/// Under the assumption that the program holds no template action, the map keeps its
/// membership and its read keeps its input; the observation is claimed only where `program`
/// is action-free.
#[test]
fn unknown_tpl_writer_attaches_one_validity_atom() -> eyre::Result<()> {
    let db = IrAnalysisDb::new(&writer_defines());
    let execution = execute_document(
        r#"{{ $d := dict "x" .Values.seed }}{{ $_ := tpl (toString .Values.program) $d }}{{ $d.x }}"#,
        Some("templates/test.yaml"),
        &db,
    );
    let site = execution.sites().last().ok_or_eyre("missing output site")?;
    sim_assert_eq!(
        have: site.value().identity(),
        want: Some(&helm_schema_core::ValuesPath::from_segments(["seed"])),
    );
    sim_assert_eq!(have: site.condition(), want: helm_schema_core::Predicate::True);
    let validity = site.validity().ok_or_eyre("missing observation validity")?;
    let atoms = validity
        .ancestry()
        .flat_map(helm_schema_core::Validity::atoms);
    sim_assert_eq!(have: atoms.count(), want: 1);
    let guard = helm_schema_core::Guard::Validity(validity.clone());
    assert!(crate::tests::guard_oracle::guard_holds(
        &guard,
        &serde_json::json!({"program": "plain"}),
    )?);
    assert!(!crate::tests::guard_oracle::guard_holds(
        &guard,
        &serde_json::json!({"program": r#"{{ $_ := set . "x" 2 }}"#}),
    )?);
    Ok(())
}

/// A program that ran where nothing else can be reached without it assumes nothing new when it is
/// printed again, however narrow the later place is.
#[test]
fn a_repeated_tpl_writer_is_assumed_action_free_once() -> eyre::Result<()> {
    let db = IrAnalysisDb::new(&writer_defines());
    let run = "{{ $_ := tpl (toString .Values.program) $d }}";
    let source = format!(
        r#"{{{{ $d := dict "x" 1 }}}}{{{{ if .Values.first }}}}{run}{{{{ end }}}}{run}{{{{ if .Values.later }}}}{run}{{{{ end }}}}{{{{ $d.x }}}}"#
    );
    let execution = execute_document(&source, Some("templates/test.yaml"), &db);
    let site = execution.sites().last().ok_or_eyre("missing output site")?;
    let validity = site.validity().ok_or_eyre("missing observation validity")?;
    let atoms = validity
        .ancestry()
        .flat_map(helm_schema_core::Validity::atoms);
    sim_assert_eq!(have: atoms.count(), want: 2);
    let guard = helm_schema_core::Guard::Validity(validity.clone());
    for selected in [false, true] {
        for (program, holds) in [("plain", true), (r#"{{ $_ := set . "x" 2 }}"#, false)] {
            sim_assert_eq!(
                have: crate::tests::guard_oracle::guard_holds(
                    &guard,
                    &serde_json::json!({
                        "first": selected, "later": selected, "program": program,
                    }),
                )?,
                want: holds
            );
        }
    }
    Ok(())
}

/// Two places that exclude each other both state the program they run.
#[test]
fn a_tpl_writer_in_two_arms_keeps_both_reaches() -> eyre::Result<()> {
    let db = IrAnalysisDb::new(&writer_defines());
    let run = "{{ $_ := tpl (toString .Values.program) $d }}";
    let source = format!(
        r#"{{{{ $d := dict "x" 1 }}}}{{{{ if .Values.first }}}}{run}{{{{ end }}}}{{{{ if .Values.later }}}}{run}{{{{ end }}}}{{{{ $d.x }}}}"#
    );
    let execution = execute_document(&source, Some("templates/test.yaml"), &db);
    let site = execution.sites().last().ok_or_eyre("missing output site")?;
    let validity = site.validity().ok_or_eyre("missing observation validity")?;
    let guard = helm_schema_core::Guard::Validity(validity.clone());
    for (first, later, holds) in [
        (false, false, true),
        (true, false, false),
        (false, true, false),
    ] {
        sim_assert_eq!(
            have: crate::tests::guard_oracle::guard_holds(
                &guard,
                &serde_json::json!({
                    "first": first, "later": later, "program": r#"{{ $_ := set . "x" 2 }}"#,
                }),
            )?,
            want: holds
        );
    }
    Ok(())
}

#[test]
fn slice_views_preserve_capacity_and_ignore_extra_indices() {
    sim_assert_eq!(
        have: texts(r#"{{ $s := splitList "," "c,b,a" }}{{ $v := slice $s 0 1 1 }}{{ join "," (slice $v 0 3) }}"#),
        want: vec![Some("c,b,a".to_owned())]
    );
    sim_assert_eq!(
        have: texts(r#"{{ $s := list "a" "b" "c" }}{{ $v := slice $s 1 2 }}{{ toJson (slice $v 0 2) }}"#),
        want: vec![Some(r#"["b","c"]"#.to_owned())]
    );
}

#[test]
fn string_subview_sort_uses_live_slots_and_leaves_the_prefix_untouched() {
    sim_assert_eq!(
        have: texts(r#"{{ $s := splitList "," "z,b,a" }}{{ $v := slice $s 1 3 }}{{ $slot := index $v 0 }}{{ $slot }}|{{ $_ := sortAlpha $v }}{{ $slot }}|{{ join "," $s }}"#),
        want: vec![Some("b|a|z,a,b".to_owned())]
    );
}

#[test]
fn copied_windows_keep_capacity_with_a_zeroed_tail() {
    sim_assert_eq!(
        have: texts(r#"{{ $s := splitList "," "a,b,c" }}{{ $v := slice $s 0 1 }}{{ $c := deepCopy $v }}{{ join "," (slice $c 0 3) }}"#),
        want: vec![Some("a,,".to_owned())]
    );
    sim_assert_eq!(
        have: texts(r#"{{ $s := list "a" "b" "c" }}{{ $v := slice $s 0 1 }}{{ $c := deepCopy $v }}{{ toJson (slice $c 0 3) }}"#),
        want: vec![Some(r#"["a",null,null]"#.to_owned())]
    );
}

#[test]
fn to_strings_skips_nil_members_and_retains_zeroed_capacity() {
    sim_assert_eq!(
        have: texts(r#"{{ $s := toStrings (list "a" nil "b") }}{{ join "," $s }}|{{ join "," (slice $s 0 3) }}"#),
        want: vec![Some("a,b|a,b,".to_owned())]
    );
}

#[test]
fn unknown_dict_keys_do_not_mutate_an_existing_heap() {
    sim_assert_eq!(
        have: texts(r#"{{ $d := dict "x" "kept" }}{{ $_ := dict .Values.key .Values.value }}{{ $d.x }}"#),
        want: vec![Some("kept".to_owned())]
    );
}

#[test]
fn unproved_capacity_never_manufactures_a_bounds_rejection() {
    let db = IrAnalysisDb::new(&DefineIndex::new());
    for source in [
        r#"{{ $s := mustFromJson "[1,2,3]" }}{{ $_ := slice $s 0 4 }}ok"#,
        r"{{ $s := append (list 1 2 3) 4 }}{{ $_ := slice $s 0 6 }}ok",
    ] {
        let execution = execute_document(source, Some("templates/test.yaml"), &db);
        sim_assert_eq!(have: execution.abort_predicate(), want: helm_schema_core::Predicate::False);
    }
    let execution = execute_document(
        r"{{ $_ := slice (list 1 2 3) 0 4 }}",
        Some("templates/test.yaml"),
        &db,
    );
    sim_assert_eq!(have: execution.abort_predicate(), want: helm_schema_core::Predicate::True);
}

#[test]
fn concrete_non_sequence_intrinsics_abort_but_empty_concat_is_typed_nil() {
    let db = IrAnalysisDb::new(&DefineIndex::new());
    for source in [
        r"{{ first (dict) }}",
        r#"{{ last "text" }}"#,
        r"{{ slice 1 0 }}",
        r#"{{ append (dict) "x" }}"#,
        r"{{ concat (list) (dict) }}",
    ] {
        let execution = execute_document(source, Some("templates/test.yaml"), &db);
        sim_assert_eq!(have: execution.abort_predicate(), want: helm_schema_core::Predicate::True);
    }
    sim_assert_eq!(
        have: texts(r"{{ eq (concat) nil }}"),
        want: vec![Some("true".to_owned())]
    );
}

#[test]
fn unknown_decoders_preserve_format_nilness_and_allocate_fresh_maps() {
    let db = IrAnalysisDb::new(&DefineIndex::new());
    for (function, abort) in [
        ("fromJson", helm_schema_core::Predicate::False),
        ("fromYaml", helm_schema_core::Predicate::True),
    ] {
        let source = format!(
            r#"{{{{ $v := {function} (toString .Values.encoded) }}}}{{{{ if ne $v nil }}}}{{{{ fail "not nil" }}}}{{{{ end }}}}ok"#
        );
        let execution = execute_document(&source, Some("templates/test.yaml"), &db);
        sim_assert_eq!(have: execution.abort_predicate(), want: abort);
        sim_assert_eq!(
            have: texts(&format!(r#"{{{{ $d := dict "x" "kept" }}}}{{{{ $v := {function} (toString .Values.encoded) }}}}{{{{ $_ := set $v "x" "new" }}}}{{{{ $d.x }}}}"#)),
            want: vec![Some("kept".to_owned())]
        );
    }
}

#[test]
fn non_overwrite_merge_skips_nil_interface_sources_without_ghost_membership() {
    for function in ["merge", "mustMerge"] {
        sim_assert_eq!(
            have: texts(&format!(r#"{{{{ $d := dict }}}}{{{{ $_ := {function} $d (dict "x" nil) }}}}{{{{ if hasKey $d "x" }}}}{{{{ fail "ghost" }}}}{{{{ end }}}}ok"#)),
            want: vec![Some("ok".to_owned())]
        );
        sim_assert_eq!(
            have: texts(&format!(r#"{{{{ $d := dict "flag" false "empty" "" "typed" (fromJson "null") }}}}{{{{ $_ := {function} $d (dict "flag" nil "empty" nil "typed" nil) }}}}{{{{ toJson $d }}}}"#)),
            want: vec![Some(r#"{"empty":"","flag":false,"typed":null}"#.to_owned())]
        );
    }
    for function in ["mergeOverwrite", "mustMergeOverwrite"] {
        sim_assert_eq!(
            have: texts(&format!(r#"{{{{ $d := dict }}}}{{{{ $_ := {function} $d (dict "x" nil) }}}}{{{{ hasKey $d "x" }}}}"#)),
            want: vec![Some("true".to_owned())]
        );
    }
}

#[test]
fn scalar_overwrite_recovers_a_fixed_key_on_an_open_input_map() {
    for function in ["mergeOverwrite", "mustMergeOverwrite"] {
        sim_assert_eq!(
            have: texts(&format!(r#"{{{{ $_ := {function} .Values (dict "choose" false) (dict "choose" true) }}}}{{{{ .Values.choose }}}}"#)),
            want: vec![Some("true".to_owned())]
        );
        sim_assert_eq!(
            have: texts(&format!(r#"{{{{ $_ := {function} .Values (dict "flag" false "empty" "" "nil" nil) }}}}{{{{ toJson (pick .Values "flag" "empty" "nil") }}}}"#)),
            want: vec![Some(r#"{"empty":"","flag":false,"nil":null}"#.to_owned())]
        );
        sim_assert_eq!(
            have: texts(&format!(r#"{{{{ $old := dict "x" "kept" }}}}{{{{ $_ := set .Values "choose" $old }}}}{{{{ $_ := {function} .Values (dict "choose" true) }}}}{{{{ $old.x }}}}/{{{{ .Values.choose }}}}"#)),
            want: vec![Some("kept/true".to_owned())]
        );
    }
}

#[test]
fn returned_map_views_preserve_implicit_input_tail_influences() -> eyre::Result<()> {
    let root = helm_schema_core::ValuesPath::from_segments(std::iter::empty::<String>());
    let db = IrAnalysisDb::new(&DefineIndex::new());
    for source in [
        r#"{{ $r := set .Values "x" "new" }}{{ $r }}"#,
        r#"{{ $r := unset .Values "x" }}{{ $r }}"#,
        r#"{{ $r := mergeOverwrite .Values (dict "x" "new") }}{{ $r }}"#,
        r"{{ $r := merge .Values }}{{ $r }}",
    ] {
        let execution = execute_document(source, Some("templates/test.yaml"), &db);
        let site = execution
            .sites()
            .last()
            .ok_or_eyre("missing returned map site")?;
        assert!(
            site.value().inputs().contains(&root),
            "lost implicit input tail: {source}"
        );
    }
    Ok(())
}

#[test]
fn merge_without_sources_returns_an_unnamed_map_view() {
    sim_assert_eq!(
        have: texts(r"{{ typeOf (merge .Template) }}"),
        want: vec![Some("map[string]interface {}".to_owned())]
    );
}

#[test]
fn split_string_map_preserves_its_go_view_and_exact_unicode_members() {
    sim_assert_eq!(
        have: texts(r#"{{ typeOf (split "-" "a-b") }}|{{ toJson (split "-" "a-b") }}|{{ toJson (split "" "é😀x") }}"#),
        want: vec![Some(r#"map[string]string|{"_0":"a","_1":"b"}|{"_0":"é","_1":"😀","_2":"x"}"#.to_owned())]
    );
    for (count, expected) in [
        (-1, r#"{"_0":"a","_1":"b","_2":"c"}"#),
        (0, "{}"),
        (1, r#"{"_0":"a-b-c"}"#),
        (2, r#"{"_0":"a","_1":"b-c"}"#),
    ] {
        sim_assert_eq!(
            have: texts(&format!(r#"{{{{ toJson (splitn "-" {count} "a-b-c") }}}}"#)),
            want: vec![Some(expected.to_owned())]
        );
    }
    sim_assert_eq!(
        have: texts(r#"{{ toJson (splitn "" 2 "é😀x") }}|{{ toJson (splitn "" 1 "") }}"#),
        want: vec![Some(r#"{"_0":"é","_1":"😀x"}|{}"#.to_owned())]
    );
}

#[test]
fn string_map_signature_mismatch_is_distinct_from_values_and_unnamed_maps() {
    let db = IrAnalysisDb::new(&DefineIndex::new());
    for operation in [
        r#"get $m "_0""#,
        "keys $m",
        r#"hasKey $m "_0""#,
        r#"set $m "_0" "new""#,
        r#"unset $m "_0""#,
        r#"merge $m (dict "_0" "new")"#,
        r#"mergeOverwrite $m (dict "_0" "new")"#,
    ] {
        let source = format!(r#"{{{{ $m := split "-" "a-b" }}}}{{{{ $_ := {operation} }}}}"#);
        sim_assert_eq!(
            have: execute_document(&source, Some("templates/test.yaml"), &db).abort_predicate(),
            want: helm_schema_core::Predicate::True
        );
        for map in [".Values", r#"dict "_0" "a" "_1" "b""#] {
            let source = format!(r"{{{{ $m := {map} }}}}{{{{ $_ := {operation} }}}}");
            sim_assert_eq!(
                have: execute_document(&source, Some("templates/test.yaml"), &db).abort_predicate(),
                want: helm_schema_core::Predicate::False
            );
        }
    }
}

#[test]
fn selected_map_views_abort_only_on_the_string_map_arm_after_bool_validation() {
    use helm_schema_core::{Guard, Predicate, ValuesPath};
    let db = IrAnalysisDb::new(&DefineIndex::new());
    let execution = execute_document(
        r#"{{ $m := ternary (split "-" "a-b") (dict "_0" "a") .Values.flag }}{{ $_ := get $m "_0" }}"#,
        Some("templates/test.yaml"),
        &db,
    );
    let boolean = Predicate::from(Guard::TypeIs {
        path: ValuesPath::parse("flag"),
        schema_type: "boolean".to_owned(),
    });
    let normal = Predicate::all(vec![boolean, Predicate::truthy_path("flag").negated()]);
    let expected = normal.negated();
    let actual = execution.abort_predicate();
    assert!(
        actual.exactly_implies(&expected),
        "unexpected abort: {actual:?}; expected {expected:?}"
    );
    assert!(
        expected.exactly_implies(&actual),
        "missing abort: {actual:?}; expected {expected:?}"
    );
}

#[test]
fn unknown_split_contents_keep_string_members_without_invalidating_old_objects() {
    sim_assert_eq!(
        have: texts(r#"{{ $d := dict "x" "kept" }}{{ $m := split (toString .Values.separator) (toString .Values.text) }}{{ $d.x }}|{{ typeOf $m }}|{{ typeOf (index $m "missing") }}|{{ eq (index $m "missing") nil }}"#),
        want: vec![Some("kept|map[string]string|string|false".to_owned())]
    );
    sim_assert_eq!(
        have: texts(r"{{ toJson (splitn (toString .Values.separator) 0 (toString .Values.text)) }}"),
        want: vec![Some("{}".to_owned())]
    );
    sim_assert_eq!(
        have: texts(r#"{{ toJson (splitn (toString .Values.separator) 1 "whole") }}"#),
        want: vec![Some(r#"{"_0":"whole"}"#.to_owned())]
    );
}

#[test]
fn string_map_lookup_of_an_absent_member_is_the_zero_string() {
    sim_assert_eq!(
        have: texts(r#"{{ $m := split "-" "a-b" }}{{ typeOf (index $m "missing") }}/{{ eq (index $m "missing") nil }}/{{ len (index $m "missing") }}"#),
        want: vec![Some("string/false/0".to_owned())]
    );
}

#[test]
fn splitn_zero_does_not_suppress_eager_argument_abort() {
    let db = IrAnalysisDb::new(&DefineIndex::new());
    let execution = execute_document(
        r#"{{ splitn "-" 0 (fail "eager argument") }}"#,
        Some("templates/test.yaml"),
        &db,
    );
    sim_assert_eq!(have: execution.abort_predicate(), want: helm_schema_core::Predicate::True);
    sim_assert_eq!(
        have: texts(r#"{{ typeOf (splitn "-" (int .Values.count) "a-b" ) }}"#),
        want: vec![Some("map[string]string".to_owned())]
    );
}

#[test]
fn yaml_plain_booleans_resolve_before_alias_and_merge_expansion() {
    sim_assert_eq!(
        have: texts(r#"{{ $m := fromYaml "base: &base {enabled: yes, disabled: OFF}\nchild: {<<: *base}\nquoted: 'yes'" }}{{ $m.child.enabled }}/{{ $m.child.disabled }}/{{ $m.quoted }}"#),
        want: vec![Some("true/false/yes".to_owned())]
    );
    sim_assert_eq!(
        have: texts(r#"{{ first (fromYamlArray "- on") }}"#),
        want: vec![Some("true".to_owned())]
    );
}

#[test]
fn yaml_mapping_keys_use_the_decoded_boolean_or_integer_spelling() {
    sim_assert_eq!(
        have: texts(r#"{{ $m := fromYaml "on: enabled\nfalse: disabled\n1: one\n-2: two" }}{{ get $m "true" }}/{{ get $m "false" }}/{{ get $m "1" }}/{{ get $m "-2" }}"#),
        want: vec![Some("enabled/disabled/one/two".to_owned())]
    );
}

#[test]
fn yaml_merge_preserves_explicit_keys_and_the_first_source() {
    sim_assert_eq!(
        have: texts(r#"{{ $m := fromYaml "a: &a {x: first, picked: old}\nb: &b {x: second, z: kept}\nchild: {<<: [*a, *b], picked: new}" }}{{ $m.child.x }}/{{ $m.child.picked }}/{{ $m.child.z }}"#),
        want: vec![Some("first/new/kept".to_owned())]
    );
}

#[test]
fn yaml_empty_documents_allocate_nonnil_writable_containers() {
    for document in ["", "null", "~", "Null"] {
        sim_assert_eq!(
            have: texts(&format!(r#"{{{{ $m := fromYaml {document:?} }}}}{{{{ $_ := set $m "x" "written" }}}}{{{{ $m.x }}}}/{{{{ eq $m nil }}}}/{{{{ eq (fromYamlArray {document:?}) nil }}}}"#)),
            want: vec![Some("written/false/false".to_owned())]
        );
    }
}

#[test]
fn strslice_consumers_drop_nil_without_changing_scalar_conversion() {
    sim_assert_eq!(
        have: texts(r#"{{ first (toStrings (list nil "b")) }}/{{ join "," (sortAlpha (list "b" nil "a")) }}/{{ join "," (list nil "a" nil "b" nil) }}/{{ toString nil }}"#),
        want: vec![Some("b/a,b/a,b/<nil>".to_owned())]
    );
}

#[test]
fn default_selects_the_first_given_value_after_eager_operand_evaluation() {
    sim_assert_eq!(
        have: texts(r#"{{ $d := dict }}{{ default "fallback" "first" (set $d "x" "written") }}/{{ $d.x }}/{{ "last" | default "fallback" "" }}"#),
        want: vec![Some("first/written/fallback".to_owned())]
    );
}

#[test]
fn widened_destination_cannot_hide_a_mutated_nested_alias() -> eyre::Result<()> {
    let db = IrAnalysisDb::new(&DefineIndex::new());
    let mut extra_keys = String::new();
    for index in 0..128 {
        write!(extra_keys, r#" "k{index}" 0"#)?;
    }
    let source = format!(
        r#"{{{{ $shared := dict "x" "old" }}}}{{{{ $dst := dict "shared" $shared{extra_keys} }}}}{{{{ $_ := mergeOverwrite $dst (dict "shared" (dict "x" "new")) }}}}{{{{ if eq $shared.x "old" }}}}{{{{ fail "stale hidden alias" }}}}{{{{ end }}}}ok"#
    );
    let execution = execute_document(&source, Some("templates/test.yaml"), &db);
    sim_assert_eq!(have: execution.abort_predicate(), want: helm_schema_core::Predicate::False);
    Ok(())
}

/// Capturing a scalar freezes its value while capturing a map retains its alias.
#[test]
fn member_scalar_capture_and_map_alias_have_distinct_write_behavior() {
    sim_assert_eq!(
        have: texts(r#"{{ $map := dict "value" 1 }}{{ $scalar := $map.value }}{{ $alias := $map }}{{ $_ := set $map "value" 2 }}{{ $scalar }}/{{ $alias.value }}"#),
        want: vec![Some("1/2".to_owned())]
    );
}

/// A known last write restores a single member after an unknown writer.
#[test]
fn explicit_member_write_after_havoc_restores_that_member_only() {
    sim_assert_eq!(
        have: texts(r#"{{ $map := dict "value" 1 }}{{ $_ := tpl (toString .Values.program) $map }}{{ $_ := set $map "value" 2 }}{{ $map.value }}"#),
        want: vec![Some("2".to_owned())]
    );
}

fn abort_predicate(source: &str) -> helm_schema_core::Predicate {
    let db = IrAnalysisDb::new(&DefineIndex::new());
    execute_document(source, Some("templates/test.yaml"), &db).abort_predicate()
}

/// A `set` through a member of a `deepCopy` writes only the copy, so a later check of another
/// input keeps its exact guard. Helm 4.2.3 receipts: an empty `name` aborts whether `clusters`
/// is empty or holds a member; `name: x` renders.
#[test]
fn a_write_through_a_copied_member_keeps_the_other_inputs() -> eyre::Result<()> {
    use serde_json::json;
    crate::tests::guard_oracle::assert_helm_verdicts(
        &abort_predicate(
            r#"{{- range $n, $c := deepCopy .Values.clusters }}{{ $_ := set $c "name" $n }}{{ end }}{{ if eq .Values.name "" }}{{ fail "empty name" }}{{ end }}"#,
        ),
        &[
            (json!({"clusters": {"a": {"x": 1}}, "name": ""}), true),
            (json!({"clusters": {}, "name": ""}), true),
            (json!({"clusters": {"a": {"x": 1}}, "name": "x"}), false),
            (json!({"clusters": {}, "name": "x"}), false),
        ],
    )
}

/// Control: a `set` through a member of the values map itself changes that map, and Helm then
/// fails on the written member. Helm 4.2.3 receipts: `{a: {x: 1}}` aborts on the leaked
/// name; a map without `a` renders, and the analysis claims no abort where Helm renders.
#[test]
fn a_write_through_a_values_member_keeps_renderable_documents() -> eyre::Result<()> {
    use serde_json::json;
    let aborted = abort_predicate(
        r#"{{- range $n, $c := .Values.clusters }}{{ $_ := set $c "name" $n }}{{ end }}{{ if .Values.clusters.a }}{{ if eq (toString .Values.clusters.a.name) "a" }}{{ fail "leaked" }}{{ end }}{{ end }}"#,
    );
    for document in [
        json!({"clusters": {"b": {"x": 1}}}),
        json!({"clusters": {}}),
    ] {
        assert!(
            !crate::tests::guard_oracle::predicate_holds(&aborted, &document)?,
            "Helm renders {document}: {aborted:?}"
        );
    }
    Ok(())
}

/// A `deepCopy` isolates its members across loop passes and conditional joins.
///
/// Helm 4.2.3 receipts: an empty `name` aborts for both map and slice `clusters`;
/// `name: "ok"` renders for maps, slices, and empty slices.
#[test]
fn a_write_through_a_copied_slice_member_keeps_the_other_inputs() -> eyre::Result<()> {
    use serde_json::json;
    let source = indoc::indoc! {r#"
        {{- $out := dict }}
        {{- if kindIs "map" .Values.clusters }}
        {{- range $n, $c := deepCopy .Values.clusters }}
        {{- if ne $c.enabled false }}
        {{- $_ := unset $c "enabled" }}
        {{- $_ = set $c "name" $n }}
        {{- $_ = set $out $n $c }}
        {{- end }}
        {{- end }}
        {{- else if kindIs "slice" .Values.clusters }}
        {{- range $c := deepCopy .Values.clusters }}
        {{- if ne $c.enabled false }}
        {{- $_ := unset $c "enabled" }}
        {{- $_ := set $out $c.name $c }}
        {{- end }}
        {{- end }}
        {{- end }}
        {{- if eq .Values.name "" }}{{ fail "empty name" }}{{ end }}
    "#};
    crate::tests::guard_oracle::assert_helm_verdicts(
        &abort_predicate(source),
        &[
            (
                json!({"clusters": [{"enabled": true, "name": "c1"}], "name": ""}),
                true,
            ),
            (
                json!({"clusters": {"a": {"enabled": true}}, "name": ""}),
                true,
            ),
            (
                json!({"clusters": [{"enabled": true, "name": "c1"}], "name": "ok"}),
                false,
            ),
            (
                json!({"clusters": {"a": {"enabled": true}}, "name": "ok"}),
                false,
            ),
            (json!({"clusters": [], "name": "ok"}), false),
        ],
    )
}

/// A `deepCopy` of a range member writes only the copy, never other `.Values` keys.
///
/// Helm 4.2.3 receipts: an empty `name` aborts whether `ports` is empty or populated;
/// `name: "ok"` renders for map and non-map `ports` entries.
#[test]
fn a_write_through_a_copied_range_member_keeps_the_other_inputs() -> eyre::Result<()> {
    use serde_json::json;
    let source = indoc::indoc! {r#"
        {{- range $k, $v := .Values.ports }}
        {{- if kindIs "map" $v }}
        {{- $copy := deepCopy $v }}
        {{- $_ := set $copy "protocol" "UDP" }}
        {{- end }}
        {{- end }}
        {{- if eq .Values.name "" }}{{ fail "empty name" }}{{ end }}
    "#};
    crate::tests::guard_oracle::assert_helm_verdicts(
        &abort_predicate(source),
        &[
            (json!({"ports": {"web": {"port": 80}}, "name": ""}), true),
            (json!({"ports": {}, "name": ""}), true),
            (json!({"ports": {"web": {"port": 80}}, "name": "ok"}), false),
            (json!({"ports": {"web": "scalar"}, "name": "ok"}), false),
        ],
    )
}

/// A write through a range member mutates only that input subtree and its aliases.
///
/// Sibling `.Values` keys remain untouched, while captured or explicitly aliased objects
/// beneath the iterated subtree observe the write.
#[test]
fn a_write_through_an_unallocated_input_range_member_scopes_to_its_subtree() -> eyre::Result<()> {
    use serde_json::json;

    // Sibling `.Values.other` is untouched by mutating members of `.Values.items`.
    let sibling = indoc::indoc! {r#"
        {{- range $item := .Values.items }}{{ $_ := set $item "tag" 1 }}{{ end }}
        {{- if eq .Values.other "" }}{{ fail "empty other" }}{{ end }}
    "#};
    crate::tests::guard_oracle::assert_helm_verdicts(
        &abort_predicate(sibling),
        &[
            (json!({"items": [{"a": 1}], "other": ""}), true),
            (json!({"items": [{"a": 1}], "other": "ok"}), false),
        ],
    )?;

    // Soundness control: a reference captured before the range sees the in-place mutation.
    let captured = indoc::indoc! {r#"
        {{- $saved := .Values.items.first }}
        {{- range $item := .Values.items }}{{ $_ := set $item "tag" 1 }}{{ end }}
        {{- if not $saved }}{{ fail "still empty" }}{{ end }}
    "#};
    let captured_abort = abort_predicate(captured);
    assert!(
        !crate::tests::guard_oracle::predicate_holds(
            &captured_abort,
            &json!({"items": {"first": {}}})
        )?,
        "Helm renders when in-place set turns saved empty map truthy: {captured_abort:?}"
    );

    // Soundness control: an external dict stored inside `.Values.items` sees the write.
    let external = indoc::indoc! {r#"
        {{- $ext := dict "k" "old" }}
        {{- $_ := set .Values.items "alias" $ext }}
        {{- range $item := .Values.items }}{{ $_ := set $item "k" "new" }}{{ end }}
        {{- if eq $ext.k "old" }}{{ fail "stale alias" }}{{ end }}
    "#};
    assert!(
        !crate::tests::guard_oracle::predicate_holds(
            &abort_predicate(external),
            &json!({"items": {}})
        )?,
        "Helm renders when range mutation updates aliased external dict"
    );
    Ok(())
}

/// Storing range members in a local dynamic-key map keeps sibling `.Values` inputs intact.
///
/// Helm 4.2.3 receipts: empty `other` aborts while non-empty `other` renders.
#[test]
fn a_dynamic_key_map_holding_range_members_keeps_sibling_inputs() -> eyre::Result<()> {
    use serde_json::json;
    let source = indoc::indoc! {r#"
        {{- $ports := dict }}
        {{- range .Values.servers }}
        {{- $port := toString .port }}
        {{- $sp := default .port .servicePort }}
        {{- if not (hasKey $ports $port) }}
        {{- $ports := set $ports $port (dict "istcp" false "sp" $sp) }}
        {{- end }}
        {{- $inner := index $ports $port }}
        {{- $_ := set $inner "istcp" true }}
        {{- end }}
        {{- if eq .Values.other "" }}{{ fail "empty other" }}{{ end }}
    "#};
    crate::tests::guard_oracle::assert_helm_verdicts(
        &abort_predicate(source),
        &[
            (json!({"servers": [{"port": 53}], "other": ""}), true),
            (json!({"servers": [{"port": 53}], "other": "ok"}), false),
        ],
    )
}

/// Sequence edge and slice-trim functions require a slice operand.
///
/// Helm 4.2.3 receipts: `first`, `last`, `initial`, `rest`, and `reverse` abort on `{}` and
/// `null`, and succeed on `[]` and `["a", "b"]`.
#[test]
fn sequence_edge_and_trim_functions_require_a_slice_operand() {
    use crate::value::ConsumptionDomain;
    use helm_schema_core::{FailValueRequirement, ValuesPath};
    use std::collections::BTreeSet;

    let array = ConsumptionDomain::Known {
        preimage: FailValueRequirement::SchemaTypeEvenNull("array".to_owned()),
        requires_presence: true,
    };
    let db = IrAnalysisDb::new(&DefineIndex::new());
    for source in [
        r"{{ first .Values.teams }}",
        r"{{ last .Values.teams }}",
        r"{{ initial .Values.teams }}",
        r"{{ rest .Values.teams }}",
        r"{{ reverse .Values.teams }}",
    ] {
        let execution = execute_document(source, Some("templates/test.yaml"), &db);
        let demanded = execution
            .observed_facts()
            .consumptions
            .iter()
            .filter(|operand| operand.domain == array && operand.is_raw_unconditional())
            .map(|operand| operand.path.clone())
            .collect::<BTreeSet<_>>();
        sim_assert_eq!(
            have: demanded,
            want: BTreeSet::from([ValuesPath::parse("teams")]),
            "{source}"
        );
    }
}

/// Deep-copied input passed to `mergeOverwrite` rejects a non-map array operand and untyped nil.
///
/// Helm 4.2.3 receipts: `mergeOverwrite (deepCopy .Values.a) .Values.b` renders when `a` and `b`
/// are maps, aborts when `a` is `null` (`error calling deepCopy: reflect: call of
/// reflect.Value.Type on zero Value`), and aborts when `a` is `[]`.
#[test]
fn merge_overwrite_of_deep_copied_input_rejects_array_operand() -> eyre::Result<()> {
    use serde_json::json;
    let source = indoc::indoc! {"
        {{- $m := mergeOverwrite (deepCopy .Values.a) .Values.b }}
        {{- toYaml $m }}
    "};
    crate::tests::guard_oracle::assert_helm_verdicts(
        &abort_predicate(source),
        &[
            (json!({"a": {"x": 1}, "b": {"y": 2}}), false),
            (json!({"a": null, "b": {"y": 2}}), true),
            (json!({"a": [], "b": {"y": 2}}), true),
        ],
    )
}

/// Dynamic-key `set` aborts on a nil map while dynamic-key `unset` requires only a string key.
///
/// Helm 4.2.3 receipts: `set` panics with assignment to entry in nil map; `unset` with a string
/// key is a no-op and rejects non-string keys in template argument checking.
#[test]
fn dynamic_key_set_on_nil_map_aborts_while_unset_is_a_noop() {
    sim_assert_eq!(
        have: abort_predicate(r#"{{- $m := fromJson "null" }}{{- $_ := set $m .Values.key 1 }}ok"#),
        want: helm_schema_core::Predicate::True
    );
    sim_assert_eq!(
        have: abort_predicate(r#"{{- $m := fromJson "null" }}{{- $_ := unset $m .Values.key }}ok"#),
        want: helm_schema_core::Predicate::from(helm_schema_core::Guard::TypeIs {
            path: helm_schema_core::ValuesPath::parse("key"),
            schema_type: "string".to_owned(),
        })
        .negated()
    );
    sim_assert_eq!(
        have: abort_predicate(r#"{{- $m := fromJson "null" }}{{- $_ := unset $m (toString .Values.key) }}ok"#),
        want: helm_schema_core::Predicate::False
    );
    sim_assert_eq!(
        have: texts(r#"{{- $m := fromJson "null" }}{{- $_ := unset $m (toString .Values.key) }}ok"#),
        want: vec![Some("ok".to_owned())]
    );
}

/// Merging into a range member mutates only the ranged collection, never sibling inputs.
/// Helm 4.2.3 receipts: `other: "bad"` aborts for both non-empty and empty `items`;
/// `other: "ok"` renders. Control: `items` itself is mutated, so Helm-valid `{items: [{k: "keep"}]}`
/// and `{items: []}` must not be rejected.
#[test]
fn merge_on_range_member_widens_only_its_collection() -> eyre::Result<()> {
    use serde_json::json;
    crate::tests::guard_oracle::assert_helm_verdicts(
        &abort_predicate(
            r#"{{- range .Values.items }}{{ $_ := dict "k" "v" | merge . }}{{ end }}{{ if eq .Values.other "bad" }}{{ fail "bad" }}{{ end }}"#,
        ),
        &[
            (json!({"items": [{"a": 1}], "other": "bad"}), true),
            (json!({"items": [], "other": "bad"}), true),
            (json!({"items": [{"a": 1}], "other": "ok"}), false),
        ],
    )?;
    let mutated = abort_predicate(
        r#"{{- range .Values.items }}{{ $_ := dict "k" "v" | merge . }}{{ end }}{{ if .Values.items }}{{ if eq (toString (index .Values.items 0).k) "v" }}{{ fail "mutated" }}{{ end }}{{ end }}"#,
    );
    for document in [json!({"items": [{"k": "keep"}]}), json!({"items": []})] {
        assert!(
            !crate::tests::guard_oracle::predicate_holds(&mutated, &document)?,
            "Helm renders {document}: {mutated:?}"
        );
    }
    Ok(())
}

/// Merging into a deep-copied or direct input map keeps sibling inputs intact and rejects
/// non-map destinations as Helm 4.2.3 does.
#[test]
fn merge_into_copied_or_direct_input_keeps_sibling_inputs() -> eyre::Result<()> {
    use serde_json::json;
    crate::tests::guard_oracle::assert_helm_verdicts(
        &abort_predicate(
            r#"{{- with (mergeOverwrite (deepCopy .Values.a) .Values.b) }}{{ toYaml . }}{{ end }}{{ if eq .Values.other "bad" }}{{ fail "bad" }}{{ end }}"#,
        ),
        &[
            (json!({"a": {"x": 1}, "b": {"y": 2}, "other": "bad"}), true),
            (json!({"a": {"x": 1}, "b": {"y": 2}, "other": "ok"}), false),
        ],
    )?;
    crate::tests::guard_oracle::assert_helm_verdicts(
        &abort_predicate(
            r#"{{- $_ := mustMerge .Values.a .Values.b }}{{ if eq .Values.other "bad" }}{{ fail "bad" }}{{ end }}"#,
        ),
        &[
            (json!({"a": {}, "b": {}, "other": "bad"}), true),
            (json!({"a": "not-a-map", "b": {}, "other": "ok"}), true),
            (json!({"a": {}, "b": {}, "other": "ok"}), false),
        ],
    )?;
    crate::tests::guard_oracle::assert_helm_verdicts(
        &abort_predicate(
            r#"{{- $m := merge .Values.data (dict "K" "V") }}{{ $_ := merge $m (dict "K2" "V2") }}{{ if eq .Values.other "bad" }}{{ fail "bad" }}{{ end }}"#,
        ),
        &[
            (json!({"data": {"K": "x"}, "other": "bad"}), true),
            (json!({"data": {}, "other": "ok"}), false),
        ],
    )
}

/// Merging into a branch-selected destination (`default dict .Values.cfg`) preserves sibling
/// inputs across both arms.
#[test]
fn merge_with_selected_destination_keeps_sibling_inputs() -> eyre::Result<()> {
    use serde_json::json;
    crate::tests::guard_oracle::assert_helm_verdicts(
        &abort_predicate(
            r#"{{- $m := default dict .Values.cfg }}{{ $m = merge $m (dict "k" "v") }}{{ if eq .Values.other "bad" }}{{ fail "bad" }}{{ end }}"#,
        ),
        &[
            (json!({"cfg": {"a": 1}, "other": "bad"}), true),
            (json!({"cfg": {}, "other": "bad"}), true),
            (json!({"cfg": {"a": 1}, "other": "ok"}), false),
        ],
    )
}

/// `tpl (toYaml .Values.extra) $` is assumed action-free where `extra` contains no template
/// opener, preserving later checks while keeping Helm-valid documents that rewrite `.Values`
/// through `tpl`.
#[test]
fn tpl_over_to_yaml_preserves_siblings_for_action_free_inputs() -> eyre::Result<()> {
    use serde_json::json;
    crate::tests::guard_oracle::assert_helm_verdicts(
        &abort_predicate(
            r#"{{- with .Values.extra }}{{ $_ := tpl (toYaml .) $ }}{{ end }}{{ if eq .Values.other "bad" }}{{ fail "bad" }}{{ end }}"#,
        ),
        &[
            (json!({"extra": {"k": "plain"}, "other": "bad"}), true),
            (json!({"extra": null, "other": "bad"}), true),
            (json!({"extra": {"k": "plain"}, "other": "ok"}), false),
            (
                json!({"extra": {"k": r#"{{ $_ := set .Values "other" "ok" }}"#}, "other": "bad"}),
                false,
            ),
        ],
    )
}

/// Rendering `toYaml` of a `merge` over an input map stays action-free through `Remainder::Layered`
/// while remaining sound for live template actions and for raw `fromYaml` strings that decode
/// `\u007b\u007b` into a template action (verified against Helm 4.2.3).
#[test]
fn nested_render_over_merged_from_yaml_stays_action_free_for_maps_and_sound_for_escaped_strings()
-> eyre::Result<()> {
    use indoc::indoc;
    use serde_json::json;
    let merged = indoc! {r#"
        {{- $dst := merge (dict "base" "v") .Values.labels -}}
        {{- $_ := tpl (toYaml $dst) $ -}}
        {{- if eq .Values.other "bad" }}{{ fail "bad" }}{{ end -}}
    "#};
    crate::tests::guard_oracle::assert_helm_verdicts(
        &abort_predicate(merged),
        &[
            (json!({"labels": {"app": "demo"}, "other": "bad"}), true),
            (json!({"labels": {}, "other": "bad"}), true),
            (json!({"labels": {"app": "demo"}, "other": "ok"}), false),
            (json!({"labels": "not-a-map", "other": "ok"}), true),
            (
                json!({
                    "labels": {"app": r#"{{ $_ := set .Values "other" "ok" }}"#},
                    "other": "bad"
                }),
                false,
            ),
        ],
    )?;
    let raw_yaml = indoc! {r#"
        {{- $dst := dict -}}
        {{- $dst = fromYaml .Values.raw | merge $dst -}}
        {{- $_ := tpl (toYaml $dst) $ -}}
        {{- if eq .Values.other "bad" }}{{ fail "bad" }}{{ end -}}
    "#};
    crate::tests::guard_oracle::assert_helm_verdicts(
        &abort_predicate(raw_yaml),
        &[(
            json!({
                "raw": r#"k: "\u007b\u007b $_ := set .Values \"other\" \"ok\" \u007d\u007d""#,
                "other": "bad"
            }),
            false,
        )],
    )
}

/// Calling `tpl` inside the `contains "{{"` true-branch must not assume the action-free
/// predicate contradicted by that branch or leak an assumption onto subsequent checks.
#[test]
fn guarded_tpl_over_to_yaml_does_not_leak_contradictory_assumption() -> eyre::Result<()> {
    use indoc::indoc;
    use serde_json::json;
    let helpers = indoc! {r#"
        {{- define "render" -}}
        {{- $v := typeIs "string" .value | ternary .value (.value | toYaml) -}}
        {{- if contains "{{" (toJson .value) -}}
          {{- tpl $v .context -}}
        {{- else -}}
          {{- $v -}}
        {{- end -}}
        {{- end -}}
    "#};
    let source = indoc! {r#"
        {{- if .Values.flag -}}
        {{- $_ := include "render" (dict "value" .Values.labels "context" .) -}}
        {{- end -}}
        {{- if .Values.other.bad -}}{{ fail "bad" }}{{- end -}}
    "#};
    let mut defines = DefineIndex::new();
    defines.add_file_source("templates/_helpers.tpl", helpers);
    let db = IrAnalysisDb::new(&defines);
    let predicate = execute_document(source, Some("templates/test.yaml"), &db).abort_predicate();
    crate::tests::guard_oracle::assert_helm_verdicts(
        &predicate,
        &[
            (
                json!({"flag": false, "labels": {"k": "{{ .Values.x }}"}, "other": {"bad": true}}),
                true,
            ),
            (
                json!({"flag": true, "labels": {"k": "plain"}, "other": {"bad": true}}),
                true,
            ),
            (
                json!({
                    "flag": true,
                    "labels": {"k": r#"{{ $_ := set .Values "other" (dict "bad" false) }}"#},
                    "other": {"bad": true}
                }),
                false,
            ),
            (
                json!({"flag": false, "labels": {}, "other": {"bad": false}}),
                false,
            ),
        ],
    )
}

/// A subchart failure whose guard references `.Values.global` as a map (`TypeIs("object")`)
/// projects cleanly onto root and subchart global paths per Helm 4.2.3's coalescing semantics.
#[test]
fn dependency_global_failure_projects_through_global_map_guard() -> eyre::Result<()> {
    use helm_schema_core::{Guard, Predicate, ValuesPath};
    use indoc::indoc;
    use serde_json::json;

    let helpers = indoc! {r#"
        {{- define "sub.domain" -}}
        {{- if regexMatch ".*=.*" .Values.global.ldapDomain -}}
          {{- $_ := .Values.global.adminUser -}}
        {{- else -}}
          {{- $_ := .Values.global.ldapPort -}}
        {{- end -}}ok
        {{- end -}}
    "#};
    let configmap = indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: x
        data:
          x: "{{ include "sub.domain" . }}"
    "#};
    let mut defines = DefineIndex::new();
    defines.add_file_source("root/templates/_helpers.tpl", helpers);
    let context = crate::SymbolicIrContext::new(&defines);
    let charts = [
        crate::SymbolicChart {
            namespace: "root".to_owned(),
            values_path: ValuesPath::default(),
            enabled: Predicate::True,
            static_root_strings: std::collections::BTreeMap::new(),
        },
        crate::SymbolicChart {
            namespace: "root/charts/sub".to_owned(),
            values_path: ValuesPath::parse("sub"),
            enabled: Predicate::from(Guard::Truthy {
                path: ValuesPath::parse("sub.enabled"),
            }),
            static_root_strings: std::collections::BTreeMap::new(),
        },
    ];
    let sources = [crate::SymbolicTemplate {
        source: configmap,
        source_path: "root/charts/sub/templates/configmap.yaml",
    }];
    let mut graph = context.generate_contract_irs_for_render_graph(&sources, &charts);
    let ir = graph
        .files
        .first_mut()
        .ok_or_else(|| eyre::eyre!("missing subchart contract IR"))?;
    ir.project_dependency_global_contracts(&["sub".to_owned()]);
    let signals = std::mem::take(ir).finalize().into_schema_signals();
    let predicate = Predicate::Or(
        signals
            .terminal_clauses()
            .iter()
            .map(|clause| {
                Predicate::all(
                    clause
                        .iter()
                        .map(helm_schema_core::ConditionalGuard::predicate)
                        .collect(),
                )
            })
            .collect(),
    );
    crate::tests::guard_oracle::assert_helm_verdicts(
        &predicate,
        &[
            (
                json!({"sub": {"enabled": true, "global": {"ldapDomain": 1.5}}, "global": {"ldapDomain": 1.5}}),
                true,
            ),
            (
                json!({"sub": {"enabled": true}, "global": {"ldapDomain": 1.5}}),
                true,
            ),
            (
                json!({"sub": {"enabled": true, "global": {"ldapDomain": "example.org"}}, "global": {"ldapDomain": "example.org"}}),
                false,
            ),
            (
                json!({"sub": {"enabled": false, "global": {"ldapDomain": 1.5}}, "global": {"ldapDomain": 1.5}}),
                false,
            ),
            (
                json!({"sub": {"enabled": true, "global": {"ldapDomain": "example.org"}}, "global": "not-a-map"}),
                false,
            ),
        ],
    )
}

/// Projecting a pathless dependency-global failure memoizes over shared `Predicate` DAG nodes so
/// a compact BDD with large tree expansion does not exhaust the projection budget.
#[test]
fn dependency_global_failure_projection_memoizes_shared_predicate_dag() -> eyre::Result<()> {
    use helm_schema_core::{Guard, Predicate, ValuesPath};
    use serde_json::json;

    let mut dag = Predicate::from(Guard::TypeIs {
        path: ValuesPath::parse("sub.global.ldapDomain"),
        schema_type: "string".to_owned(),
    })
    .negated();
    for step in 0..16 {
        let gate = Predicate::from(Guard::Truthy {
            path: ValuesPath::parse(&format!("sub.flag{step}")),
        });
        dag = Predicate::Or(vec![
            Predicate::all(vec![gate.clone(), dag.clone()]),
            Predicate::all(vec![gate.negated(), dag]),
        ]);
    }
    let mut contract = crate::ContractIr::default();
    contract.add_terminal_fail_condition(dag);
    contract.project_dependency_global_contracts(&["sub".to_owned()]);
    let signals = contract.finalize().into_schema_signals();
    assert!(
        !signals.terminal_clauses().is_empty(),
        "shared DAG fail capture must survive global projection"
    );
    let predicate = Predicate::Or(
        signals
            .terminal_clauses()
            .iter()
            .map(|clause| {
                Predicate::all(
                    clause
                        .iter()
                        .map(helm_schema_core::ConditionalGuard::predicate)
                        .collect(),
                )
            })
            .collect(),
    );
    crate::tests::guard_oracle::assert_helm_verdicts(
        &predicate,
        &[
            (json!({"global": {"ldapDomain": 1.5}}), true),
            (json!({"global": {"ldapDomain": "example.org"}}), false),
        ],
    )
}

/// Reading an input map inside one branch of a conditional widening must not store a
/// branch-local remainder in global derived state where an unallocated sibling arm would
/// inherit it on join and drop the enclosing branch guard.
#[test]
fn branch_local_input_derivation_does_not_poison_sibling_arm_on_join() -> eyre::Result<()> {
    use indoc::indoc;
    use serde_json::json;

    let source = indoc! {r#"
        {{- if .Values.trigger -}}
          {{- $_ := tpl .Values.program .Values.target -}}
          {{- $_ := .Values.target.nested.a -}}
        {{- end -}}
        {{- if .Values.other -}}
          {{- if eq .Values.target.nested.b 1 -}}{{ fail "bad" }}{{- end -}}
        {{- end -}}
    "#};
    let db = IrAnalysisDb::new(&DefineIndex::new());
    let predicate = execute_document(source, Some("templates/test.yaml"), &db).abort_predicate();
    crate::tests::guard_oracle::assert_helm_verdicts(
        &predicate,
        &[
            (
                json!({
                    "trigger": false,
                    "program": "{{ $_ := set . \"nested\" (dict \"b\" 0) }}",
                    "other": true,
                    "target": {"nested": {"b": 1}}
                }),
                true,
            ),
            (
                json!({
                    "trigger": true,
                    "program": "{{ $_ := set . \"nested\" (dict \"a\" 1 \"b\" 0) }}",
                    "other": true,
                    "target": {"nested": {"b": 1}}
                }),
                false,
            ),
            (
                json!({
                    "trigger": true,
                    "program": "plain",
                    "other": true,
                    "target": {"nested": {"a": 1, "b": 1}}
                }),
                true,
            ),
            (
                json!({
                    "trigger": false,
                    "program": "",
                    "other": true,
                    "target": {"nested": {"b": 0}}
                }),
                false,
            ),
        ],
    )
}

/// Mutating an aliased map inside a `range` loop widens the aliased field so a later check does
/// not falsely reject documents where the loop repaired the aliased member.
#[test]
fn aliased_loop_mutation_widens_aliased_input_field() -> eyre::Result<()> {
    use indoc::indoc;
    use serde_json::json;

    let source = indoc! {r#"
        {{- $alias := .Values.cfg -}}
        {{- range .Values.items -}}
          {{- $_ := set $alias "bad" false -}}
        {{- end -}}
        {{- if .Values.cfg.bad -}}{{ fail "bad" }}{{- end -}}
    "#};
    let db = IrAnalysisDb::new(&DefineIndex::new());
    let predicate = execute_document(source, Some("templates/test.yaml"), &db).abort_predicate();
    crate::tests::guard_oracle::assert_helm_verdicts(
        &predicate,
        &[
            (json!({"cfg": {"bad": true}, "items": []}), true),
            (json!({"cfg": {"bad": true}, "items": ["x"]}), false),
            (json!({"cfg": {"bad": false}, "items": []}), false),
        ],
    )
}

#[test]
fn child_select_layers_keep_nested_merge_bounded_to_subtree() {
    let source = indoc::indoc! {r#"
        {{- if .Values.flag }}
        {{- $_ := merge .Values.sub (fromYaml .Values.rawA) }}
        {{- else }}
        {{- $_ := merge .Values.sub (fromYaml .Values.rawB) }}
        {{- end }}
        {{- $nested := .Values.sub.nested }}
        {{- $_ := merge $nested (dict "k" "v") }}
        {{- range .Values.sibling }}{{- end }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: demo
    "#};
    let db = IrAnalysisDb::new(&DefineIndex::new());
    let execution = execute_document(source, Some("templates/test.yaml"), &db);
    let sibling_consumed = execution
        .observed_facts()
        .consumptions
        .iter()
        .any(|consumption| consumption.path == helm_schema_core::ValuesPath::parse("sibling"));
    assert!(
        sibling_consumed,
        "conditional merge on .Values.sub must not widen unrelated .Values.sibling via root/Top"
    );
}

/// Real Helm 4.2.3 receipt `opus_merge_nested_alias`: mergo aliases nested maps from sources
/// into the destination, so even when a merge falls back to widening its destination, a later
/// write through `$d.sub` must widen `$src.sub` instead of leaving stale reads.
#[test]
fn widened_merge_retains_nested_source_aliases() -> eyre::Result<()> {
    use indoc::indoc;
    use serde_json::json;

    let source = indoc! {r#"
        {{- $src := dict "sub" (dict "k" "a") -}}
        {{- $dst := dict -}}
        {{- if .Values.b1 }}{{- $dst = dict "a" 1 }}{{- end -}}
        {{- if .Values.b2 }}{{- $dst = dict "b" 2 }}{{- end -}}
        {{- if .Values.b3 }}{{- $dst = dict "c" 3 }}{{- end -}}
        {{- if .Values.b4 }}{{- $dst = dict "d" 4 }}{{- end -}}
        {{- if .Values.b5 }}{{- $dst = dict "e" 5 }}{{- end -}}
        {{- $d := merge $dst $src -}}
        {{- $_ := set $d.sub "k" "b" -}}
        {{- if eq $src.sub.k "a" -}}{{ fail "stale read after nested alias write" }}{{- end -}}
    "#};
    let db = IrAnalysisDb::new(&DefineIndex::new());
    let predicate = execute_document(source, Some("templates/test.yaml"), &db).abort_predicate();
    crate::tests::guard_oracle::assert_helm_verdicts(
        &predicate,
        &[
            (
                json!({"b1": false, "b2": false, "b3": false, "b4": false, "b5": false}),
                false,
            ),
            (
                json!({"b1": true, "b2": false, "b3": true, "b4": false, "b5": true}),
                false,
            ),
        ],
    )
}

/// A shared `Select` value inside a nested merge that is a no-op under one guard (non-map arm)
/// must still merge into its live map arm under the opposite guard.
#[test]
fn nested_merge_noop_memo_respects_branch_guard() -> eyre::Result<()> {
    use indoc::indoc;
    use serde_json::json;

    let source = indoc! {r#"
        {{- $shared := "scalar" -}}
        {{- $live := dict "a" 1 -}}
        {{- if .Values.flag -}}
          {{- $shared = $live -}}
        {{- end -}}
        {{- $outer := dict -}}
        {{- if not .Values.flag -}}
          {{- $_ := set $outer "m" $shared -}}
        {{- else -}}
          {{- $_ := set $outer "m" $shared -}}
        {{- end -}}
        {{- $_ := merge $outer (dict "m" (dict "b" 2)) -}}
        {{- if and .Values.flag (not (hasKey $live "b")) -}}{{ fail "missed nested merge" }}{{- end -}}
    "#};
    let db = IrAnalysisDb::new(&DefineIndex::new());
    let predicate = execute_document(source, Some("templates/test.yaml"), &db).abort_predicate();
    crate::tests::guard_oracle::assert_helm_verdicts(
        &predicate,
        &[
            (json!({"flag": false}), false),
            (json!({"flag": true}), false),
        ],
    )
}
