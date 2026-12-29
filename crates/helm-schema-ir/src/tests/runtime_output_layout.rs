use std::collections::{BTreeMap, BTreeSet};

use color_eyre::eyre::{self, OptionExt as _};

use std::rc::Rc;

use helm_schema_core::{PlainScalarPlacement, Predicate, PredicateKind, PredicateMemo, ValuesPath};
use helm_schema_syntax::Span;
use test_util::prelude::sim_assert_eq;

use super::{LexicalTransfers, OutputPlacement};
use crate::value::input_paths::InputPaths;
use crate::value::quoted::LexicalState;
use crate::value::{Coverage, Value};
use crate::value::{ExecutedSite, ObservationId, OutputNode, State, TextBuffer, TextPart};

struct Fixture {
    state: State,
    site: ExecutedSite,
    memo: PredicateMemo,
}

fn fixture(prefix: &str, suffix: &str) -> Fixture {
    let mut state = State::new(Value::nil());
    let value = state.heap.freeze(&Value::input(ValuesPath::parse("value")));
    state.output.bytes(prefix);
    state.output.parts.push(OutputNode {
        occurrences: vec![ObservationId {
            program: state.program,
            ordinal: 0,
            span: Span::new(0, 1),
        }],
        part: TextPart::Frozen(value.clone()),
    });
    state.output.bytes(suffix);
    let site = ExecutedSite {
        program: state.program,
        coverage_exact: true,
        rendered_unchanged: true,
        plain_scalar_placement: PlainScalarPlacement::Unknown,
        consumption_binder: Vec::new(),
        ordinal: 0,
        span: Span::new(0, 1),
        source_path: None,
        helper: None,
        condition: Predicate::True.into(),
        value,
        rendered: true,
    };
    Fixture {
        state,
        site,
        memo: PredicateMemo::new(),
    }
}

fn placement(fixture: &Fixture) -> PlainScalarPlacement {
    OutputPlacement::new(
        &Rc::new(fixture.state.output.clone()),
        &Predicate::True,
        &fixture.memo,
        crate::value::FileOutput::Manifest,
        &mut super::SyntaxContexts::default(),
        &fixture.state.heap.arena.input_paths.borrow(),
        &fixture.state.heap.arena.input_objects.borrow(),
    )
    .plain_placement(&fixture.site, &fixture.memo)
}

#[test]
fn a_single_unknown_block_mapping_or_sequence_value_is_certified() {
    for (prefix, suffix) in [
        (
            indoc::indoc! {r"
            data:
              value: "},
            "\n",
        ),
        (
            indoc::indoc! {r"
            values:
              - "},
            "\n",
        ),
        (
            indoc::indoc! {r"
            data:
              value: "},
            indoc::indoc! {r"
            
            <no value>"},
        ),
    ] {
        let fixture = fixture(prefix, suffix);
        sim_assert_eq!(have: placement(&fixture), want: PlainScalarPlacement::BlockValue);
    }
}

#[test]
fn flow_quoted_partial_key_and_root_positions_never_gain_a_block_certificate() {
    for (prefix, suffix) in [
        ("data: {value: ", "}\n"),
        ("data: &anchor ", "\n"),
        (
            indoc::indoc! {r"
            data: {
              value: "},
            indoc::indoc! {r"
            
            }
            "},
        ),
        (
            indoc::indoc! {r"
            data:
              values: ["},
            "]\n",
        ),
        (
            indoc::indoc! {r"
            data:
              values: [
            "},
            indoc::indoc! {r"
            
            ]
            "},
        ),
        (
            indoc::indoc! {r#"
            data:
              value: ""#},
            "\"\n",
        ),
        (
            indoc::indoc! {r"
            data:
              value: prefix"},
            "\n",
        ),
        (
            indoc::indoc! {r"
            data:
              value: "},
            "suffix\n",
        ),
        ("", ": value\n"),
        ("", "\n"),
        ("data: [<no value>", "]\n"),
    ] {
        let fixture = fixture(prefix, suffix);
        sim_assert_eq!(have: placement(&fixture), want: PlainScalarPlacement::Unknown, "prefix={prefix:?}; suffix={suffix:?}");
    }
}

/// The Boolean work limits count predicate nodes by address. A node kept from an earlier analysis
/// moves the point at which a later one runs out, and the same chart then gets other bytes.
#[test]
fn a_placement_shares_no_predicate_node_with_an_earlier_analysis() {
    fn collect(predicate: &Predicate, nodes: &mut BTreeSet<usize>) {
        if predicate.is_trivial() || !nodes.insert(predicate.node_id()) {
            return;
        }
        match predicate.kind() {
            PredicateKind::Not(inner) => collect(inner, nodes),
            PredicateKind::And(parts) | PredicateKind::Or(parts) => {
                for part in parts {
                    collect(part, nodes);
                }
            }
            PredicateKind::True
            | PredicateKind::False
            | PredicateKind::Guard(_)
            | PredicateKind::Approximate {
                marker: _,
                paths: _,
                role: _,
                sound_subset: _,
            } => {}
        }
    }
    let invalid = || {
        let fixture = fixture("value: \"", "\"\n");
        OutputPlacement::new(
            &Rc::new(fixture.state.output.clone()),
            &Predicate::True,
            &fixture.memo,
            crate::value::FileOutput::Manifest,
            &mut super::SyntaxContexts::default(),
            &fixture.state.heap.arena.input_paths.borrow(),
            &fixture.state.heap.arena.input_objects.borrow(),
        )
        .invalid(&fixture.memo)
    };
    // Both results stay alive, so no address is given out twice.
    let (first, second) = (invalid(), invalid());
    assert_ne!(first, Predicate::False);
    sim_assert_eq!(have: &second, want: &first);
    let (mut earlier, mut later) = (BTreeSet::new(), BTreeSet::new());
    collect(&first, &mut earlier);
    collect(&second, &mut later);
    sim_assert_eq!(have: earlier.intersection(&later).count(), want: 0);
}

#[test]
fn two_unknown_emissions_abstain_even_when_the_frozen_value_is_identical() {
    let mut fixture = fixture(
        "first: ",
        indoc::indoc! {r"
        
        second: "},
    );
    fixture.state.output.emit(fixture.site.value.clone());
    fixture.state.output.bytes("\n");
    sim_assert_eq!(have: placement(&fixture), want: PlainScalarPlacement::Unknown);
}

#[test]
fn another_unknown_output_and_recovery_or_size_overflow_abstain() {
    let mut other = fixture(
        "first: ",
        indoc::indoc! {r"
        
        second: "},
    );
    other.state.output.emit(
        other
            .state
            .heap
            .freeze(&Value::input(ValuesPath::parse("other"))),
    );
    sim_assert_eq!(have: placement(&other), want: PlainScalarPlacement::Unknown);
    let broken = fixture(
        indoc::indoc! {r"
        data: [
         value: "},
        "\n",
    );
    sim_assert_eq!(have: placement(&broken), want: PlainScalarPlacement::Unknown);
    let oversized = fixture(&"x".repeat(65 * 1024), "\n");
    sim_assert_eq!(have: placement(&oversized), want: PlainScalarPlacement::Unknown);
}

#[test]
fn selected_output_uses_the_target_condition_without_forking_state() {
    let mut fixture = fixture(
        indoc::indoc! {r"
        data:
          value: "},
        "\n",
    );
    let condition = Predicate::truthy_path("enabled");
    let decision = fixture.state.heap.arena.decision(
        condition.clone(),
        condition.clone().negated(),
        Coverage::Exact,
    );
    let selected = fixture.state.output.clone();
    let mut other = TextBuffer::default();
    other.bytes("other: known\n");
    fixture.state.output = TextBuffer {
        parts: vec![
            TextPart::Select {
                decision,
                yes: Rc::new(selected),
                no: Rc::new(other),
            }
            .into(),
        ]
        .into(),
        ..TextBuffer::default()
    };
    fixture.site.condition = condition.into();
    let decisions = fixture.state.heap.arena.next_decision.get();
    sim_assert_eq!(have: placement(&fixture), want: PlainScalarPlacement::BlockValue);
    sim_assert_eq!(have: fixture.state.heap.arena.next_decision.get(), want: decisions);
    fixture.site.condition = Predicate::True.into();
    sim_assert_eq!(have: placement(&fixture), want: PlainScalarPlacement::Unknown);
}

#[test]
fn partial_choices_only_preserve_states_proved_by_both_arms() {
    use super::quoted::LexicalState;

    let fixture = fixture("value: ", "\n");
    let decision =
        fixture
            .state
            .heap
            .arena
            .decision(Predicate::False, Predicate::False, Coverage::Partial);
    for (other, preserves) in [
        (TextPart::Bytes("other".to_owned()), true),
        (TextPart::Bytes("\" # repaired".to_owned()), false),
        (TextPart::Unknown(BTreeSet::new()), false),
    ] {
        let selected = TextPart::Select {
            decision: Rc::clone(&decision),
            yes: Rc::new(TextBuffer {
                parts: vec![TextPart::Bytes("safe".to_owned()).into()].into(),
                ..TextBuffer::default()
            }),
            no: Rc::new(TextBuffer {
                parts: vec![other.into()].into(),
                ..TextBuffer::default()
            }),
        };
        let input_paths = fixture.state.heap.arena.input_paths.borrow();
        let input_objects = fixture.state.heap.arena.input_objects.borrow();
        let mut transfers = super::LexicalTransfers::new(
            crate::value::FileOutput::Manifest,
            &input_paths,
            &input_objects,
        );
        let states = transfers.part(&selected, LexicalState::Double, &[], &fixture.memo);
        sim_assert_eq!(have: states.get(&LexicalState::Double).cloned().map(|condition| fixture.memo.normalize(condition)), want: preserves.then_some(Predicate::True));
        sim_assert_eq!(have: states.len(), want: usize::from(preserves));
    }
}

#[test]
fn partial_control_does_not_hide_output_failure() {
    use crate::value::{AbortReason, DecisionEdge, Exit, FileOutput, Flow, Normal};

    let mut fixture = fixture("value: \"", "\"");
    let expected = OutputPlacement::new(
        &Rc::new(fixture.state.output.clone()),
        &Predicate::True,
        &fixture.memo,
        FileOutput::Manifest,
        &mut super::SyntaxContexts::default(),
        &fixture.state.heap.arena.input_paths.borrow(),
        &fixture.state.heap.arena.input_objects.borrow(),
    )
    .invalid(&fixture.memo);
    assert_ne!(expected, Predicate::False);
    let decision =
        fixture
            .state
            .heap
            .arena
            .decision(Predicate::False, Predicate::False, Coverage::Partial);
    fixture.state.active.push_branch(DecisionEdge {
        test: decision,
        taken: true,
    });
    let normal = Exit {
        state: fixture.state.clone(),
        flow: Flow::Normal(Normal {
            value: Value::nil(),
        }),
    };
    let alone = super::FilePlacement::seal(std::slice::from_ref(&normal), FileOutput::Manifest);
    sim_assert_eq!(have: alone.abort_predicate(), want: expected);

    // Helm refuses a document on either exit: one aborts, the other prints broken YAML.
    let aborted = Exit {
        state: fixture.state,
        flow: Flow::Abort(AbortReason::Fail),
    };
    let joined = super::FilePlacement::seal(&[normal, aborted], FileOutput::Manifest);
    sim_assert_eq!(have: joined.abort_predicate(), want: expected);
}

#[test]
fn marker_provenance_uses_graph_boundaries_for_manifests_and_notes() {
    let db = crate::analysis_db::IrAnalysisDb::new(&helm_schema_ast::DefineIndex::new());
    for path in ["templates/probe.yaml", "templates/NOTES.txt"] {
        for (source, literal_unchanged) in [
            (">safe{{ .Values.tail }}", true),
            ("<no {{ .Values.tail }}", false),
        ] {
            let execution = crate::value::tests::execute_document(source, Some(path), &db);
            sim_assert_eq!(
                have: execution.text_sites().map(|site| site.rendered_unchanged).collect::<Vec<_>>(),
                want: vec![literal_unchanged],
                "path={path}, source={source}"
            );
            sim_assert_eq!(
                have: execution.sites().filter(|site| site.rendered()).map(|site| site.rendered_unchanged).collect::<Vec<_>>(),
                want: vec![false],
                "path={path}, source={source}"
            );
        }
    }
}

#[test]
fn serializer_nindent_keeps_leading_lf_until_trimmed() -> eyre::Result<()> {
    let db = crate::analysis_db::IrAnalysisDb::new(&helm_schema_ast::DefineIndex::new());
    for (source, want_lead) in [
        (r"{{ toYaml .Values.x | nindent 2 -}}", "\n  "),
        (r"{{ toYaml .Values.x | nindent 2 | trim -}}", ""),
    ] {
        let execution =
            crate::value::tests::execute_document(source, Some("templates/NOTES.txt"), &db);
        let output = execution.text().next().ok_or_eyre("missing output")?.1;
        let node = output
            .parts
            .single()
            .ok_or_eyre("missing single emission")?;
        let TextPart::Frozen(value) = node.content() else {
            eyre::bail!("expected an action emission for {source}");
        };
        let detected = super::detect_serializer(value).ok_or_eyre("expected serializer")?;
        sim_assert_eq!(have: detected.lead_prefix.as_str(), want: want_lead, "{source}");
        sim_assert_eq!(have: detected.indent_width, want: 2, "{source}");
    }
    Ok(())
}

#[test]
fn captured_key_places_both_block_and_inline_selected_outputs() {
    let mut defines = helm_schema_ast::DefineIndex::new();
    defines.add_file_source(
        "templates/_helpers.tpl",
        indoc::indoc! {r#"
            {{- define "ann" -}}
            annotations:
            {{- if .Values.choose }}
              left: {{ .Values.left }}
            {{ else }}
              right: {{ .Values.right }}
            {{ end -}}
            {{- end -}}
        "#},
    );
    let template = indoc::indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: demo
        {{ include "ann" . | indent 2 }}
        data:
          k: {{ .Values.k }}
    "#};
    let db = crate::analysis_db::IrAnalysisDb::new(&defines);
    let execution = crate::value::tests::execute_document(template, Some("templates/cm.yaml"), &db);
    let documents: Vec<_> = execution.placed_documents().collect();
    sim_assert_eq!(have: documents.len(), want: 1);
}

#[test]
fn complete_marker_provenance_demotes_split_emissions_but_keeps_safe_neighbours() {
    let db = crate::analysis_db::IrAnalysisDb::new(&helm_schema_ast::DefineIndex::new());
    for path in ["templates/probe.yaml", "templates/NOTES.txt"] {
        let execution = crate::value::tests::execute_document(
            r#"A<no {{ "value" }}>B{{ "untouched" }}"#,
            Some(path),
            &db,
        );
        sim_assert_eq!(have: execution.text_sites().map(|site| site.rendered_unchanged).collect::<Vec<_>>(), want: vec![false, false]);
        sim_assert_eq!(have: execution.sites().map(|site| site.rendered_unchanged).collect::<Vec<_>>(), want: vec![false, true]);
        sim_assert_eq!(have: execution.text().map(|(_, output)| output.exact_text()).collect::<Vec<_>>(), want: vec![Some("ABuntouched".to_owned())]);
    }
}

#[test]
fn nested_capture_contexts_share_the_marker_provenance() {
    let mut defines = helm_schema_ast::DefineIndex::new();
    defines.add_file_source(
        "templates/_helpers.tpl",
        indoc::indoc! {r#"
            {{- define "inner" -}}<no {{ .Values.part }}{{- end -}}
            {{- define "outer" -}}{{ include "inner" . }}{{- end -}}
        "#},
    );
    let db = crate::analysis_db::IrAnalysisDb::new(&defines);
    for path in ["templates/probe.yaml", "templates/NOTES.txt"] {
        let execution = crate::value::tests::execute_document(
            r#"A{{ include "outer" . }}B{{ "safe" }}"#,
            Some(path),
            &db,
        );
        sim_assert_eq!(have: execution.sites().filter(|site| site.rendered()).map(|site| site.rendered_unchanged).collect::<Vec<_>>(), want: vec![false, true]);
        sim_assert_eq!(have: execution.text_sites().map(|site| site.rendered_unchanged).collect::<Vec<_>>(), want: vec![true, true]);
        sim_assert_eq!(
            have: execution.all_sites().filter(|site| site.rendered() && site.source_path() == Some("templates/_helpers.tpl")).map(|site| site.rendered_unchanged).collect::<Vec<_>>(),
            want: vec![false, false]
        );
    }
}

#[test]
fn independent_scalar_choices_share_one_ownership_context() {
    let mut fixture = fixture("", "");
    fixture.state.output = TextBuffer::default();
    for index in 0..12 {
        fixture.state.output.bytes(&format!("value{index}: \""));
        let predicate = Predicate::truthy_path(format!("enabled{index}"));
        let decision = fixture.state.heap.arena.decision(
            predicate.clone(),
            predicate.negated(),
            Coverage::Exact,
        );
        let mut branches = Vec::new();
        for side in ["left", "right"] {
            let mut branch = TextBuffer::default();
            branch.emit(
                fixture
                    .state
                    .heap
                    .freeze(&Value::input(ValuesPath::parse(&format!("{side}{index}")))),
            );
            branches.push(Rc::new(branch));
        }
        let mut branches = branches.into_iter();
        if let (Some(yes), Some(no)) = (branches.next(), branches.next()) {
            fixture
                .state
                .output
                .parts
                .push(TextPart::Select { decision, yes, no }.into());
        }
        fixture.state.output.bytes("\"\n");
    }
    let placement = OutputPlacement::new(
        &Rc::new(fixture.state.output),
        &Predicate::True,
        &fixture.memo,
        crate::value::FileOutput::Manifest,
        &mut super::SyntaxContexts::default(),
        &fixture.state.heap.arena.input_paths.borrow(),
        &fixture.state.heap.arena.input_objects.borrow(),
    );
    sim_assert_eq!(have: placement.layouts.len(), want: 1);
    sim_assert_eq!(have: placement.unknown, want: Predicate::False);
    let inputs = placement
        .layouts
        .iter()
        .flat_map(|layout| {
            layout.documents.iter().flat_map(move |document| {
                let placed = super::PlacedDocument {
                    condition: document.condition.clone(),
                    validity: None,
                    ownership: &document.ownership,
                    layout,
                    document,
                };
                placed
                    .terms(Span::new(0, document.ownership.skeleton.text.len()))
                    .filter(|term| term.placeholder)
                    .map(|term| term.inputs())
                    .collect::<Vec<_>>()
            })
        })
        .collect::<Vec<_>>();
    sim_assert_eq!(have: inputs.len(), want: 12);
    for (index, inputs) in inputs.into_iter().enumerate() {
        sim_assert_eq!(have: inputs, want: BTreeSet::from([
            ValuesPath::parse(&format!("left{index}")), ValuesPath::parse(&format!("right{index}")),
        ]));
    }
}

#[test]
fn shared_layouts_keep_concatenated_emissions_separate() {
    let source = "value: {{ if .Values.enabled }}{{ .Values.a }}{{ .Values.b }}{{ else }}{{ .Values.c }}{{ .Values.d }}{{ end }}";
    let db = crate::analysis_db::IrAnalysisDb::new(&helm_schema_ast::DefineIndex::new());
    let execution =
        crate::value::tests::execute_document(source, Some("templates/probe.yaml"), &db);
    let slots = execution
        .placed_documents()
        .map(|document| {
            document
                .terms(Span::new(0, document.ownership.skeleton.text.len()))
                .filter(|term| term.placeholder)
                .count()
        })
        .collect::<Vec<_>>();
    // `superpose` collapses the inline `if` into one placeholder slot while `occurrence_is_whole`
    // keeps every concatenated site `PlainScalarPlacement::Unknown`.
    sim_assert_eq!(have: slots, want: vec![1]);
    sim_assert_eq!(have: execution.sites().filter(|site| site.rendered()).map(|site| site.plain_scalar_placement).collect::<Vec<_>>(),
        want: vec![PlainScalarPlacement::Unknown; 4]);
}

#[test]
fn infeasible_structural_choices_do_not_consume_the_layout_budget() {
    let fixture = fixture("value: \"", "\"\n");
    let mut impossible = TextBuffer::default();
    impossible.bytes("unused: ");
    for index in 0..6 {
        let guard = Predicate::truthy_path(format!("branch{index}"));
        let mut yes = TextBuffer::default();
        yes.bytes("a");
        let mut no = TextBuffer::default();
        no.bytes("b");
        impossible.parts.push(
            TextPart::Select {
                decision: fixture.state.heap.arena.decision(
                    guard.clone(),
                    guard.negated(),
                    Coverage::Exact,
                ),
                yes: Rc::new(yes),
                no: Rc::new(no),
            }
            .into(),
        );
    }
    let active = Predicate::truthy_path("active");
    let graph = TextBuffer {
        parts: vec![
            TextPart::Select {
                decision: fixture.state.heap.arena.decision(
                    active.clone().negated(),
                    active.clone(),
                    Coverage::Exact,
                ),
                yes: Rc::new(impossible),
                no: Rc::new(fixture.state.output),
            }
            .into(),
        ]
        .into(),
        ..TextBuffer::default()
    };
    let placement = OutputPlacement::new(
        &Rc::new(graph),
        &active,
        &fixture.memo,
        crate::value::FileOutput::Manifest,
        &mut super::SyntaxContexts::default(),
        &fixture.state.heap.arena.input_paths.borrow(),
        &fixture.state.heap.arena.input_objects.borrow(),
    );
    sim_assert_eq!(have: placement.layouts.len(), want: 1);
    sim_assert_eq!(have: placement.unknown, want: Predicate::False);
}

#[test]
fn exhausted_shared_occurrence_queries_remain_unknown() {
    let fixture = fixture("value: ", "\n");
    let id = ObservationId {
        program: fixture.site.program,
        ordinal: fixture.site.ordinal,
        span: fixture.site.span,
    };
    let mut graph = Rc::new(TextBuffer {
        parts: vec![OutputNode {
            occurrences: vec![id],
            part: TextPart::Frozen(fixture.site.value),
        }]
        .into(),
        ..TextBuffer::default()
    });
    for index in 0..8 {
        let guard = Predicate::truthy_path(format!("branch{index}"));
        graph = Rc::new(TextBuffer {
            parts: vec![OutputNode {
                occurrences: vec![id],
                part: TextPart::Select {
                    decision: fixture.state.heap.arena.decision(
                        guard.clone(),
                        guard.negated(),
                        Coverage::Exact,
                    ),
                    yes: Rc::clone(&graph),
                    no: graph,
                },
            }]
            .into(),
            ..TextBuffer::default()
        });
    }
    let node = super::NodeRef {
        buffer: graph,
        index: 0,
        start: 0,
        indentation: 0,
        context: Rc::new(Vec::new()),
        serializer: None,
    };
    let term = super::PlacedTerm {
        range: Span::new(0, 8),
        placeholder: true,
        node: &node,
    };
    sim_assert_eq!(have: term.occurrence_guard(id), want: None);
    sim_assert_eq!(have: term.inputs(), want: BTreeSet::from([ValuesPath::parse("value")]));
}

/// An escaped line break continues a double-quoted scalar onto an unindented line. Helm's
/// reader accepts `value: "\`, a line break, then `ab"` (the pinned helmsweep 4.2.3 renders it,
/// while an unterminated quote fails with "found unexpected end of stream"), so the reader
/// places the document directly, without the multiline recovery.
#[test]
fn escaped_break_continuations_place_their_document_as_helm_reads_it() {
    let mut fixture = fixture("value: \"", "\"\n");
    let continuation = fixture.state.heap.freeze(&Value::string("\\\n"));
    fixture.state.output.parts = {
        let mut parts = fixture
            .state
            .output
            .parts
            .iter()
            .cloned()
            .collect::<Vec<_>>();
        parts.insert(1, TextPart::Frozen(continuation).into());
        parts.into()
    };
    let placed = OutputPlacement::new(
        &Rc::new(fixture.state.output),
        &Predicate::True,
        &fixture.memo,
        crate::value::FileOutput::Manifest,
        &mut super::SyntaxContexts::default(),
        &fixture.state.heap.arena.input_paths.borrow(),
        &fixture.state.heap.arena.input_objects.borrow(),
    );
    assert_ne!(placed.invalid(&fixture.memo), Predicate::False);
    sim_assert_eq!(have: placed.layouts.iter().map(|layout| layout.documents.len()).sum::<usize>(), want: 1);
}

#[test]
fn shared_syntax_keeps_frozen_inputs_and_guards_separate() {
    let first = fixture("value: \"", "\"\n");
    let mut second = fixture("value: \"", "\"\n");
    let other = second
        .state
        .heap
        .freeze(&Value::input(ValuesPath::parse("other")));
    second.state.output.parts = {
        let mut parts = second
            .state
            .output
            .parts
            .iter()
            .cloned()
            .collect::<Vec<_>>();
        if let Some(part) = parts.get_mut(1) {
            part.part = TextPart::Frozen(other);
        }
        parts.into()
    };
    let mut syntax = super::SyntaxContexts::default();
    let first = OutputPlacement::new(
        &Rc::new(first.state.output),
        &Predicate::True,
        &first.memo,
        crate::value::FileOutput::Manifest,
        &mut syntax,
        &first.state.heap.arena.input_paths.borrow(),
        &first.state.heap.arena.input_objects.borrow(),
    );
    let guard = Predicate::truthy_path("flag");
    let second = OutputPlacement::new(
        &Rc::new(second.state.output),
        &guard,
        &second.memo,
        crate::value::FileOutput::Manifest,
        &mut syntax,
        &second.state.heap.arena.input_paths.borrow(),
        &second.state.heap.arena.input_objects.borrow(),
    );
    assert!(Rc::ptr_eq(
        &first.layouts[0].documents[0].ownership,
        &second.layouts[0].documents[0].ownership,
    ));
    sim_assert_eq!(have: &first.layouts[0].documents[0].condition, want: &Predicate::True);
    sim_assert_eq!(have: &second.layouts[0].documents[0].condition, want: &guard);
    let memo = PredicateMemo::new();
    sim_assert_eq!(have: first.invalid(&memo).value_paths(), want: BTreeSet::from([ValuesPath::parse("value")]));
    sim_assert_eq!(have: second.invalid(&memo).value_paths(), want: BTreeSet::from([ValuesPath::parse("other"), ValuesPath::parse("flag")]));
}

#[test]
fn stringification_does_not_reapply_an_overwritten_input_members_text() -> eyre::Result<()> {
    use crate::value::kinds::GoType;
    use crate::value::relationship::ValueOperation;
    use crate::value::{Field, ScalarType};
    use color_eyre::eyre::OptionExt as _;

    let mut state = State::new(Value::nil());
    state
        .map_target(&Value::input(ValuesPath::default()))
        .ok_or_eyre("root backing missing")?;
    let source = crate::value::kinds::refined_parameter(
        &Value::input(ValuesPath::parse("payload")),
        GoType::Map,
    );
    let target = state
        .map_target(&source)
        .ok_or_eyre("map backing missing")?;
    state
        .heap
        .write(&target, "x", Field::Present(Value::string("safe")));
    let stringified = Value::scalar(ScalarType::String, None).derived(
        state.heap.freeze(&source),
        ValueOperation::Format(crate::value::relationship::TextFormat::Value),
    );
    let frozen = state.heap.freeze(&stringified);
    let input_paths = state.heap.arena.input_paths.borrow();
    let input_objects = state.heap.arena.input_objects.borrow();
    let mut transfers = super::LexicalTransfers::new(
        crate::value::FileOutput::Manifest,
        &input_paths,
        &input_objects,
    );
    // An original x containing a quote is overwritten before formatting, so it cannot
    // establish an invalid output quote through its old input identity.
    let states = transfers.value(&frozen, super::LexicalState::Double, &PredicateMemo::new());
    sim_assert_eq!(have: states.get(&super::LexicalState::Invalid), want: None);
    Ok(())
}

impl super::FilePlacement {
    /// Inspect sealed YAML ownership even when a layout has no constraint-bearing origin.
    pub(crate) fn inspection_documents(&self) -> impl Iterator<Item = super::PlacedDocument<'_>> {
        self.outputs
            .iter()
            .flat_map(super::OutputPlacement::placed_documents)
    }
}

#[test]
fn lexical_transfers_keep_every_cached_key_alive() -> eyre::Result<()> {
    use color_eyre::eyre::OptionExt as _;

    let memo = PredicateMemo::default();
    let input_paths = InputPaths::default();
    let input_objects = BTreeMap::new();
    let text = |bytes: &str| {
        let mut buffer = TextBuffer::default();
        buffer.bytes(bytes);
        Rc::new(buffer)
    };
    let mut lexical = LexicalTransfers::new(
        crate::value::FileOutput::Manifest,
        &input_paths,
        &input_objects,
    );

    let state = State::new(Value::nil());
    let value = state.heap.freeze(&Value::input(ValuesPath::parse("value")));
    let node_owners = Rc::strong_count(&value.value.node);
    lexical.value(&value, LexicalState::PlainStart, &memo);
    sim_assert_eq!(have: Rc::strong_count(&value.value.node), want: node_owners + 1);

    let opened = text("\"open");
    let opened_states = lexical.buffer(&opened, LexicalState::PlainStart, &memo);
    sim_assert_eq!(have: Rc::strong_count(&opened), want: 2);
    let address = Rc::as_ptr(&opened);
    drop(opened);

    // A buffer the allocator places at the dropped buffer's address must not see its states.
    let candidates = (0..64).map(|_| text("plain")).collect::<Vec<_>>();
    let plain = candidates
        .iter()
        .find(|candidate| Rc::as_ptr(candidate) == address)
        .or(candidates.first())
        .ok_or_eyre("no candidate buffer")?;
    let fresh = LexicalTransfers::new(
        crate::value::FileOutput::Manifest,
        &input_paths,
        &input_objects,
    )
    .buffer(plain, LexicalState::PlainStart, &memo);
    sim_assert_eq!(have: opened_states == fresh, want: false);
    sim_assert_eq!(
        have: lexical.buffer(plain, LexicalState::PlainStart, &memo),
        want: fresh
    );
    Ok(())
}

/// Spending the capture's aggregate allowance cannot discard an already completed layout.
#[test]
fn capture_placement_keeps_layouts_completed_at_the_budget_boundary() -> eyre::Result<()> {
    use color_eyre::eyre::OptionExt as _;
    let mut state = State::new(Value::nil());
    state.output.bytes(indoc::indoc! {"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: law
    "});
    let graph = Rc::new(state.output.clone());
    let execution = crate::value::DocumentExecution::new(
        crate::value::eval::normal(state.clone(), Value::nil()),
        crate::value::FileOutput::Manifest,
    );
    let fuel = (1..256)
        .find(|&fuel| {
            let placement = OutputPlacement::bounded(
                super::PlacementSource {
                    graph: &graph,
                    condition: &Predicate::True,
                    decision_scope: 0,
                    chain: None,
                },
                &state.heap.arena.predicate_memo,
                crate::value::FileOutput::Manifest,
                &mut super::SyntaxContexts::default(),
                &state.heap.arena.input_paths.borrow(),
                &state.heap.arena.input_objects.borrow(),
                fuel,
            );
            !placement.layouts.is_empty()
        })
        .ok_or_eyre("no completed layout at the allowance boundary")?;
    let placement = execution
        .place_capture(&graph, &Predicate::True, fuel)
        .ok_or_eyre("completed capture was discarded")?;
    sim_assert_eq!(have: placement.layouts.len(), want: 1);
    sim_assert_eq!(have: placement.unknown, want: Predicate::False);
    Ok(())
}

/// Merging a 1-var `range` in `local_choices` leaves a guarded zero-width repetition hole when
/// `place_repetitions` seals the loop; downstream fields retain placement both on zero iterations
/// and when every iterated member stays lexically closed inside its sequence item, while widening
/// when any member can break YAML structure or inject lines.
#[test]
fn local_choices_ranged_zero_width_hole_preserves_zero_iteration_suffix_placement()
-> eyre::Result<()> {
    use serde_json::json;

    let source = indoc::indoc! {r"
        apiVersion: v1
        kind: Service
        metadata:
          name: law
        spec:
          {{- if .Values.cidrs }}
          loadBalancerSourceRanges:
          {{- range $cidr := .Values.cidrs }}
            - {{ $cidr }}
          {{- end }}
          {{- end }}
          ports:
            - port: {{ .Values.port }}
    "};
    crate::tests::guard_oracle::assert_helm_verdicts(
        &scalar_placement_guard(source, "port"),
        &[
            (json!({"cidrs": [], "port": 8080}), true),
            (json!({"cidrs": ["10.0.0.0/8"], "port": 8080}), true),
            (json!({"cidrs": ["["], "port": 8080}), false),
            (
                json!({"cidrs": ["10.0.0.0/8\n  ports: []"], "port": 8080}),
                false,
            ),
        ],
    )
}

fn scalar_placement_guard(source: &str, input: &str) -> Predicate {
    let db = crate::analysis_db::IrAnalysisDb::new(&helm_schema_ast::DefineIndex::new());
    let execution = crate::value::tests::execute_document(source, Some("templates/svc.yaml"), &db);
    let path = ValuesPath::parse(input);
    let mut guards = Vec::new();
    for document in execution.placed_documents() {
        for scalar in document.nodes() {
            if !document.is_key(scalar)
                && matches!(
                    document.kind(scalar),
                    Some(helm_schema_syntax::YamlNodeKind::Scalar(_))
                )
                && document
                    .holes(scalar)
                    .iter()
                    .any(|term| term.inputs().contains(&path))
            {
                guards.push(Predicate::all(vec![
                    document.condition.clone(),
                    document.placement_guard(scalar),
                ]));
            }
        }
    }
    Predicate::Or(guards)
}

/// A line break in any selected name can move the following field into a second document.
#[test]
fn chosen_range_checks_every_printed_field_of_the_selected_input() -> eyre::Result<()> {
    use serde_json::json;

    let source = indoc::indoc! {r"
        apiVersion: v1
        kind: Pod
        metadata: {name: test}
        spec:
          containers:
          - name: test
            image: test
          volumes:
          {{- range .Values.primary | default .Values.backup }}
          - name: {{ .name }}
          {{- end }}
          terminationGracePeriodSeconds: {{ .Values.seconds }}
    "};
    let moved = indoc::indoc! {"
        disk
        ---
        apiVersion: v1
        kind: ConfigMap
        metadata: {name: extra}
        data:"};
    let disk = json!({"name": "disk", "other": ["irrelevant"]});
    let split = json!({"name": moved});
    let placed = scalar_placement_guard(source, "seconds");
    let mut cases = vec![
        (json!({}), true),
        (json!({"primary": [disk], "backup": [split]}), true),
        (json!({"primary": [disk, split]}), false),
        (json!({"primary": [disk, {"name": "two"}]}), true),
        (json!({"primary": {"a": disk}}), true),
        (json!({"primary": [], "backup": null}), true),
        (json!({"primary": null, "backup": {}}), true),
    ];
    for empty in [
        json!(null),
        json!([]),
        json!({}),
        json!(0),
        json!(false),
        json!(""),
    ] {
        cases.push((json!({"primary": empty, "backup": [disk]}), true));
        cases.push((json!({"primary": empty, "backup": [split]}), false));
    }
    for (document, _) in &mut cases {
        document["seconds"] = json!("soon");
    }
    crate::tests::guard_oracle::assert_helm_verdicts(&placed, &cases)
}

#[test]
fn chosen_range_uses_only_the_selected_maps_keys() -> eyre::Result<()> {
    use serde_json::json;

    let source = indoc::indoc! {r"
        apiVersion: v1
        kind: Pod
        metadata: {name: test}
        spec:
          containers:
          - name: test
            image: test
          nodeSelector:
          {{- range $k, $v := .Values.primary | default .Values.backup }}
            {{ $k }}: linux
          {{- end }}
          terminationGracePeriodSeconds: {{ .Values.seconds }}
    "};
    let key = indoc::indoc! {"
        os: linux
        ---
        apiVersion: v1
        kind: ConfigMap
        metadata: {name: extra}
        data:
          arch"};
    crate::tests::guard_oracle::assert_helm_verdicts(
        &scalar_placement_guard(source, "seconds"),
        &[
            (
                json!({"primary": {"os": 1}, "backup": {(key): 1}, "seconds": "soon"}),
                true,
            ),
            (
                json!({"primary": {}, "backup": {"os": 1}, "seconds": "soon"}),
                true,
            ),
            (json!({"primary": {(key): 1}, "seconds": "soon"}), false),
            (
                json!({"primary": {}, "backup": {(key): 1}, "seconds": "soon"}),
                false,
            ),
        ],
    )
}

fn invalid_output(source: &str) -> Predicate {
    let db = crate::analysis_db::IrAnalysisDb::new(&helm_schema_ast::DefineIndex::new());
    let execution = crate::value::tests::execute_document(source, Some("templates/pod.yaml"), &db);
    let memo = PredicateMemo::default();
    Predicate::Or(
        execution
            .placement
            .outputs
            .iter()
            .map(|output| output.invalid(&memo))
            .collect(),
    )
}

#[test]
fn chosen_range_keeps_a_sibling_failure_with_or_without_an_append() -> eyre::Result<()> {
    use serde_json::json;

    let source = indoc::indoc! {r#"
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          {{- $items := concat .Values.local .Values.shared | uniq }}
          {{- if .Values.add }}
            {{- $items = append $items "extra" | uniq }}
          {{- end }}
          imagePullSecrets:
          {{- range $items }}
          - name: {{ . | toString | quote }}
          {{- end }}
          containers:
          - name: app
            image: example
            args:
            - base
            {{- toYaml .Values.args | trim | nindent 4 }}
            imagePullPolicy: Always
    "#};
    let mut cases = Vec::new();
    for add in [false, true] {
        let values =
            |args| json!({"local": ["local"], "shared": ["shared"], "add": add, "args": args});
        cases.push((values(json!(true)), true));
        cases.push((values(json!(["ok"])), false));
    }
    crate::tests::guard_oracle::assert_helm_verdicts(&invalid_output(source), &cases)
}

#[test]
fn chosen_range_keeps_a_trimmed_sequence_failure_at_document_scope() -> eyre::Result<()> {
    use serde_json::json;

    let source = indoc::indoc! {r"
        apiVersion: v1
        kind: Pod
        metadata: {name: demo}
        spec:
          containers:
          - name: app
            image: example
            env:
            - name: BASE
            {{- range .Values.primary | default .Values.backup }}
            - name: {{ .name }}
            {{- end }}
            args:
            - base
            {{- with .Values.args }}
            {{- toYaml . | trim | nindent 4 }}
            {{- end }}
            imagePullPolicy: Always
    "};
    let invalid = invalid_output(source);
    let mut cases = Vec::new();
    for (primary, backup) in [
        (json!([]), json!([])),
        (json!([]), json!([{"name": "ONE"}])),
        (json!([{"name": "TWO"}]), json!([{"name": "untaken"}])),
    ] {
        let values = |args| json!({"primary": primary, "backup": backup, "args": args});
        for scalar in [json!(true), json!(1.5), json!("3"), json!("not-a-value")] {
            cases.push((values(scalar), true));
        }
        cases.push((values(json!(["ok"])), false));
        cases.push((values(json!([])), false));
    }
    crate::tests::guard_oracle::assert_helm_verdicts(&invalid, &cases)
}

#[test]
fn merged_range_checks_keys_from_both_layers_and_quotes_the_winner() -> eyre::Result<()> {
    use serde_json::json;

    let source = indoc::indoc! {r"
        apiVersion: v1
        kind: Pod
        metadata: {name: test}
        spec:
          containers:
          - name: test
            image: test
          {{- $a := .Values.a | default dict }}
          {{- $m := merge $a (.Values.b | default dict) }}
          {{- with $m }}
          nodeSelector:
          {{- range $k, $v := . }}
            {{ $k }}: {{ $v | quote }}
          {{- end }}
          {{- end }}
          terminationGracePeriodSeconds: {{ .Values.seconds }}
    "};
    let key = indoc::indoc! {"
        os: linux
        ---
        apiVersion: v1
        kind: ConfigMap
        metadata: {name: extra}
        data:
          arch"};
    let values = |a, b| json!({"a": a, "b": b, "seconds": "soon"});
    let cases = [
        (values(json!({}), json!({})), true),
        (values(json!({}), json!({"arch": "arm"})), true),
        (values(json!({"os": "linux"}), json!({})), true),
        (values(json!({"os": "linux"}), json!({"arch": "arm"})), true),
        (values(json!({"os": ""}), json!({"os": "second"})), true),
        (values(json!({"os": "linux"}), json!({"os": "other"})), true),
        (
            values(json!({"os": {"a": "one"}}), json!({"os": {"b": "two"}})),
            true,
        ),
        (values(json!({"os": "a\nb"}), json!({})), true),
        (values(json!({(key): "arm"}), json!({})), false),
        (values(json!({}), json!({(key): "arm"})), false),
        (values(json!({"a": "linux"}), json!({(key): "arm"})), false),
    ];
    crate::tests::guard_oracle::assert_helm_verdicts(
        &scalar_placement_guard(source, "seconds"),
        &cases,
    )?;
    let chosen = source.replace(
        "(.Values.b | default dict)",
        "(ternary .Values.b (dict) .Values.enabled)",
    );
    let conditional = |enabled| json!({"a": {"a": "linux"}, "b": {(key): "arm"}, "enabled": enabled, "seconds": "soon"});
    crate::tests::guard_oracle::assert_helm_verdicts(
        &scalar_placement_guard(&chosen, "seconds"),
        &[(conditional(false), true), (conditional(true), false)],
    )
}

/// Layouts that overlap on an unexported runtime decision keep the failure of each site.
#[test]
fn overlapping_layouts_preserve_per_site_yaml_invalidation_proofs() -> eyre::Result<()> {
    use serde_json::json;

    let source = indoc::indoc! {r"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          {{- if contains .Chart.Name .Release.Name }}
          name: fixed-a
          {{- else }}
          name: fixed-b
          {{- end }}
          labels:
            app: demo
            {{- with .Values.deploymentLabels }}
            {{- toYaml . | nindent 4 }}
            {{- end }}
        spec:
          template:
            metadata:
              labels:
                app: demo
                {{- with .Values.podLabels }}
                {{- toYaml . | nindent 8 }}
                {{- end }}
            spec:
              containers:
                - name: app
                  image: busybox
                  env:
                    {{- range $k, $v := .Values.env }}
                    - name: {{ $k }}
                      value: {{ $v | quote }}
                    {{- end }}
                  {{- with .Values.resources }}
                  resources:
                    {{- toYaml . | nindent 12 }}
                  {{- end }}
    "};
    let db = crate::analysis_db::IrAnalysisDb::new(&helm_schema_ast::DefineIndex::new());
    let execution =
        crate::value::tests::execute_document(source, Some("templates/deploy.yaml"), &db);
    crate::tests::guard_oracle::assert_helm_verdicts(
        &execution.abort_predicate(),
        &[
            (
                json!({"deploymentLabels": "bad", "podLabels": {}, "env": {}, "resources": {}}),
                true,
            ),
            (
                json!({"deploymentLabels": {}, "podLabels": true, "env": {}, "resources": {}}),
                true,
            ),
            (
                json!({"deploymentLabels": {}, "podLabels": {}, "env": {}, "resources": {}}),
                false,
            ),
        ],
    )
}

/// A map whose first `choices` entries each print a list or a map, which the reader cannot read
/// side by side: every choice doubles the layouts of the file.
fn map_of_choices(choices: usize, rest: &str) -> String {
    let entries: String = (0..choices)
        .map(|choice| {
            format!(
                r#"  k{choice}: {{{{ if .Values.c{choice} }}}}[{{{{ else }}}}{{{{ "{{" }}}}{{{{ end }}}}a{{{{ if .Values.c{choice} }}}}]{{{{ else }}}}: b}}{{{{ end }}}}
"#
            )
        })
        .collect();
    format!("apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: demo\ndata:\n{entries}{rest}")
}

/// A text that breaks the file under every choice is refused under every choice, and a rest that is
/// not laid out limits only the failures of the file: what its sites state does not depend on it.
/// Helm 4.3.3 receipts: a double quote inside either text aborts under every choice.
#[test]
fn a_text_that_breaks_every_layout_is_refused_in_each() -> eyre::Result<()> {
    use serde_json::json;

    let db = crate::analysis_db::IrAnalysisDb::new(&helm_schema_ast::DefineIndex::new());
    for (choices, complete) in [(2, true), (6, false)] {
        let source = map_of_choices(
            choices,
            concat!(
                "  first: \"{{ .Values.first }}\"\n",
                "  second: \"{{ .Values.second }}\"\n",
            ),
        );
        let execution =
            crate::value::tests::execute_document(&source, Some("templates/map.yaml"), &db);
        let output = execution
            .placement
            .outputs
            .first()
            .ok_or_eyre("missing placement")?;
        assert!(output.layouts.len() > 1, "{source}");
        sim_assert_eq!(have: output.unknown == Predicate::False, want: complete);
        assert!(execution.sites().all(|site| site.validity().is_none()));
        if !complete {
            continue;
        }
        for selected in 0..1_u32 << choices {
            let mut verdicts = Vec::new();
            for (first, second, aborts) in [
                ("x", "y", false),
                (r#"x"y"#, "y", true),
                ("x", r#"x"y"#, true),
                (r#"x"y"#, r#"x"y"#, true),
            ] {
                let mut values = json!({"first": first, "second": second});
                for choice in 0..choices {
                    values[format!("c{choice}")] = json!(selected >> choice & 1 == 1);
                }
                verdicts.push((values, aborts));
            }
            crate::tests::guard_oracle::assert_helm_verdicts(
                &execution.abort_predicate(),
                &verdicts,
            )?;
        }
    }
    Ok(())
}

/// A value that breaks the list it is printed into is refused although a loop below prints texts
/// that cannot be read: whether those are laid out differs per member and has no form for the whole
/// document, and the list does not depend on it. Helm 4.3.3 receipts over both choices, without and
/// with a member: a word, a number and a flag behind the fixed entry abort, a list renders.
#[test]
fn a_broken_list_is_refused_above_a_loop_of_unread_texts() -> eyre::Result<()> {
    use serde_json::json;

    let source = indoc::indoc! {r#"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: demo
        data:
          k0: {{ if .Values.c0 }}[{{ else }}{{ "{" }}{{ end }}a{{ if .Values.c0 }}]{{ else }}: b}{{ end }}
          env:
          - name: MODE
            value: fixed
          {{- with .Values.shared }}
        {{ (tpl (toYaml .) $) | indent 2 }}
          {{- end }}
          {{- with .Values.env }}
          {{- toYaml . | nindent 2 }}
          {{- end }}
          {{- range .Values.items }}
          {{ .name }}:
          {{- if .text }}
            {{ .text }}
          {{- else }}
        {{ .raw | indent 4 }}
          {{- end }}
          {{- end }}
    "#};
    let db = crate::analysis_db::IrAnalysisDb::new(&helm_schema_ast::DefineIndex::new());
    let execution = crate::value::tests::execute_document(source, Some("templates/map.yaml"), &db);
    let mut verdicts = Vec::new();
    for printed in ["shared", "env"] {
        for (value, aborts) in [
            (json!([]), false),
            (json!([{"name": "A", "value": "b"}]), false),
            (json!("word"), true),
            (json!("3"), true),
            (json!(1.5), true),
            (json!(true), true),
        ] {
            for choice in [false, true] {
                for items in [json!([]), json!([{"name": "x", "text": "t"}])] {
                    let mut values = json!({"c0": choice, "shared": [], "env": [], "items": items});
                    values[printed] = value.clone();
                    verdicts.push((values, aborts));
                }
            }
        }
    }
    crate::tests::guard_oracle::assert_helm_verdicts(&execution.abort_predicate(), &verdicts)
}

/// A file is refused only where every layout it can take fails, though each may fail in another
/// text. The values do not tell which layout a cluster capability selects. Helm 4.3.3 receipts,
/// rendered without and with `--api-versions example.com/v1`: both abort only where both texts hold
/// a double quote, and with one of them the other layout renders.
#[test]
fn a_file_with_one_layout_that_works_is_not_refused() -> eyre::Result<()> {
    use serde_json::json;

    let source = indoc::indoc! {r#"
        {{- if .Capabilities.APIVersions.Has "example.com/v1" }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: demo
        data:
          first: "{{ .Values.first }}"
        {{- else }}
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: demo
        data:
          second:
            - "{{ .Values.second }}"
        {{- end }}
    "#};
    let db = crate::analysis_db::IrAnalysisDb::new(&helm_schema_ast::DefineIndex::new());
    let execution = crate::value::tests::execute_document(source, Some("templates/map.yaml"), &db);
    let output = execution
        .placement
        .outputs
        .first()
        .ok_or_eyre("missing placement")?;
    assert!(output.layouts.len() > 1);
    crate::tests::guard_oracle::assert_helm_verdicts(
        &execution.abort_predicate(),
        &[
            (json!({"first": "x", "second": "y"}), false),
            (json!({"first": r#"x"y"#, "second": "y"}), false),
            (json!({"first": "x", "second": r#"x"y"#}), false),
            (json!({"first": r#"x"y"#, "second": r#"x"y"#}), true),
        ],
    )
}

/// Past the layout limit a rest of the file is unknown, and values that select it are not refused
/// for what the known layouts do. Helm 4.3.3 receipts over all 64 choices: the file aborts exactly
/// where `c0` prints the broken text.
#[test]
fn a_rest_that_is_not_laid_out_is_not_refused() -> eyre::Result<()> {
    let source = map_of_choices(
        6,
        concat!(
            "  {{- if .Values.c0 }}\n",
            "  first: \"{{ .Values.first }}\"\n",
            "  {{- end }}\n",
        ),
    );
    let db = crate::analysis_db::IrAnalysisDb::new(&helm_schema_ast::DefineIndex::new());
    let execution = crate::value::tests::execute_document(&source, Some("templates/map.yaml"), &db);
    let output = execution
        .placement
        .outputs
        .first()
        .ok_or_eyre("missing placement")?;
    assert!(output.unknown != Predicate::False, "{source}");
    let refused = execution.abort_predicate();
    for choices in 0..64_u32 {
        let mut values = serde_json::json!({"first": r#"x"y"#});
        for choice in 0..6 {
            values[format!("c{choice}")] = serde_json::json!(choices >> choice & 1 == 1);
        }
        let aborts = choices & 1 == 1;
        let holds = crate::tests::guard_oracle::predicate_holds(&refused, &values)?;
        assert!(aborts || !holds, "Helm renders {values}");
    }
    Ok(())
}

/// Helm's standard `fullname` helper branches on `contains $name .Release.Name`, an inexact
/// runtime choice whose arms emit the same single-scalar YAML skeleton. Zipping identical
/// skeletons preserves downstream manifest placements on default values (`fullnameOverride: ""`)
/// while retaining `fullnameOverride`'s own exact guard and rejecting YAML-breaking overrides.
/// Backed by `transfer/helm-receipts/textcap-include-scalar/`.
#[test]
fn fullname_capture_with_inexact_contains_preserves_downstream_placements_without_fullname_override()
 {
    let mut defines = helm_schema_ast::DefineIndex::new();
    defines.add_file_source(
        "templates/_helpers.tpl",
        indoc::indoc! {r#"
            {{- define "tc.name" -}}
            {{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" -}}
            {{- end -}}
            {{- define "tc.fullname" -}}
            {{- if .Values.fullnameOverride -}}
            {{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" -}}
            {{- else -}}
            {{- $name := default .Chart.Name .Values.nameOverride -}}
            {{- if contains $name .Release.Name -}}
            {{- .Release.Name | trunc 63 | trimSuffix "-" -}}
            {{- else -}}
            {{- printf "%s-%s" .Release.Name $name | trunc 63 | trimSuffix "-" -}}
            {{- end -}}
            {{- end -}}
            {{- end -}}
        "#},
    );
    let template = indoc::indoc! {r#"
        apiVersion: v1
        kind: Service
        metadata:
          name: {{ include "tc.fullname" . }}
          labels:
            app.kubernetes.io/name: {{ include "tc.name" . }}
        spec:
          ports:
            - name: metrics
              port: {{ .Values.service.metricsPort }}
    "#};
    let db = crate::analysis_db::IrAnalysisDb::new(&defines);
    let execution =
        crate::value::tests::execute_document(template, Some("templates/service.yaml"), &db);
    let documents: Vec<_> = execution.placed_documents().collect();
    sim_assert_eq!(have: documents.len(), want: 1);

    let symbolic = crate::SymbolicIrContext::new(&defines);
    let finalized = symbolic
        .generate_contract_ir_for_source(template, "templates/service.yaml")
        .finalize();
    let metric_uses: Vec<_> = finalized
        .uses()
        .iter()
        .filter(|u| u.source_expr == ValuesPath::parse("service.metricsPort"))
        .collect();
    assert!(
        !metric_uses.is_empty(),
        "expected placement for service.metricsPort"
    );
    let fullname_truthy = Predicate::truthy_path("fullnameOverride");
    let allows_empty_fullname = |cond: &helm_schema_core::GuardDnf| {
        cond.disjuncts().iter().any(|conj| {
            !conj.contains(&fullname_truthy) && conj.iter().all(|p| !p.contains_approximation())
        })
    };
    assert!(
        metric_uses
            .iter()
            .any(|u| allows_empty_fullname(&u.condition)),
        "expected service.metricsPort placement to remain active when fullnameOverride is empty; conditions = {:#?}",
        metric_uses.iter().map(|u| &u.condition).collect::<Vec<_>>()
    );
    let name_uses: Vec<_> = finalized
        .uses()
        .iter()
        .filter(|u| u.source_expr == ValuesPath::parse("nameOverride"))
        .collect();
    assert!(
        name_uses
            .iter()
            .any(|u| allows_empty_fullname(&u.condition)),
        "expected nameOverride label placement to remain active when fullnameOverride is empty; conditions = {:#?}",
        name_uses.iter().map(|u| &u.condition).collect::<Vec<_>>()
    );
    // `fullnameOverride` itself still retains its placement under `fullnameOverride:t`.
    let fn_uses: Vec<_> = finalized
        .uses()
        .iter()
        .filter(|u| u.source_expr == ValuesPath::parse("fullnameOverride"))
        .collect();
    assert!(
        !fn_uses.is_empty(),
        "expected fullnameOverride placement to be preserved"
    );
}

/// An inexact branch whose arms emit different YAML skeletons must NOT zip.
#[test]
fn inexact_choice_with_different_skeletons_does_not_zip() {
    let mut state = State::new(Value::nil());
    let decision = state
        .heap
        .arena
        .decision(Predicate::False, Predicate::False, Coverage::Partial);
    let mut yes = TextBuffer::default();
    yes.bytes(indoc::indoc! {"
        apiVersion: v1
        kind: ConfigMap
        data:
          a: 1
    "});
    let mut no = TextBuffer::default();
    no.bytes(indoc::indoc! {"
        apiVersion: v1
        kind: ConfigMap
        data:
          b: 2
    "});
    state.output = TextBuffer::join(decision, &yes, &no, &state.heap.arena);
    let graph = Rc::new(state.output);
    let placement = OutputPlacement::new(
        &graph,
        &Predicate::True,
        &state.heap.arena.predicate_memo,
        crate::value::FileOutput::Manifest,
        &mut super::SyntaxContexts::default(),
        &state.heap.arena.input_paths.borrow(),
        &state.heap.arena.input_objects.borrow(),
    );
    sim_assert_eq!(have: placement.layouts.len(), want: 2);
}

/// Inside a zipped hole, `occurrence_guard` keeps exact branches certified, intersects
/// observations shared across both arms of a partial decision, and never claims an
/// observation that appears on only one uncertified arm.
#[test]
fn zipped_hole_occurrence_guard_respects_exact_and_partial_decisions() {
    let fixture = fixture("name: ", "\n");
    let memo = &fixture.memo;
    let mk_id = |ordinal| ObservationId {
        program: 0,
        ordinal,
        span: Span::new(0, 1),
    };
    let id_exact = mk_id(10);
    let id_only_yes = mk_id(11);
    let id_shared = mk_id(12);
    let fn_guard = Predicate::truthy_path("fullnameOverride");
    let exact_dec =
        fixture
            .state
            .heap
            .arena
            .decision(fn_guard.clone(), fn_guard.negated(), Coverage::Exact);
    let partial_dec =
        fixture
            .state
            .heap
            .arena
            .decision(Predicate::False, Predicate::False, Coverage::Partial);
    let mk_leaf = |occs: Vec<ObservationId>| {
        Rc::new(TextBuffer {
            parts: vec![OutputNode {
                occurrences: occs,
                part: TextPart::Frozen(fixture.state.heap.freeze(&Value::string("x"))),
            }]
            .into(),
            ..TextBuffer::default()
        })
    };
    let partial_node = Rc::new(TextBuffer {
        parts: vec![OutputNode {
            occurrences: vec![id_only_yes, id_shared],
            part: TextPart::Select {
                decision: partial_dec,
                yes: mk_leaf(vec![id_only_yes, id_shared]),
                no: mk_leaf(vec![id_shared]),
            },
        }]
        .into(),
        ..TextBuffer::default()
    });
    let root = Rc::new(TextBuffer {
        parts: vec![OutputNode {
            occurrences: vec![id_exact, id_only_yes, id_shared],
            part: TextPart::Select {
                decision: exact_dec,
                yes: mk_leaf(vec![id_exact]),
                no: partial_node,
            },
        }]
        .into(),
        ..TextBuffer::default()
    });
    let node = super::NodeRef {
        buffer: root,
        index: 0,
        start: 0,
        indentation: 0,
        context: Rc::new(Vec::new()),
        serializer: None,
    };
    let term = super::PlacedTerm {
        range: Span::new(6, 14),
        placeholder: true,
        node: &node,
    };
    sim_assert_eq!(
        have: term.occurrence_guard(id_exact).map(|g| memo.normalize(g)),
        want: Some(memo.normalize(fn_guard.clone()))
    );
    sim_assert_eq!(
        have: term.occurrence_guard(id_only_yes).map(|g| memo.normalize(g)),
        want: Some(Predicate::False)
    );
    sim_assert_eq!(
        have: term.occurrence_guard(id_shared).map(|g| memo.normalize(g)),
        want: Some(memo.normalize(fn_guard.negated()))
    );
}

/// An inexact `eq (substr ...)` image-reference helper emits the same single-scalar YAML
/// skeleton on both arms (`image@sha256:...` vs `image:tag`), so downstream sibling fields
/// keep their placements without an `Approximate` output-choice guard.
#[test]
fn inexact_digest_tag_image_helper_preserves_downstream_placements() {
    let mut defines = helm_schema_ast::DefineIndex::new();
    defines.add_file_source(
        "templates/_helpers.tpl",
        indoc::indoc! {r#"
            {{- define "tc.image" -}}
            {{- if eq (substr 0 7 (toString .tag)) "sha256:" -}}
            {{- printf "%s@%s" .repository .tag -}}
            {{- else -}}
            {{- printf "%s:%s" .repository .tag -}}
            {{- end -}}
            {{- end -}}
        "#},
    );
    let template = indoc::indoc! {r#"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: app
        spec:
          template:
            spec:
              containers:
                - name: app
                  image: {{ include "tc.image" .Values.image }}
                  ports:
                    - containerPort: {{ .Values.port }}
    "#};
    let db = crate::analysis_db::IrAnalysisDb::new(&defines);
    let execution =
        crate::value::tests::execute_document(template, Some("templates/deploy.yaml"), &db);
    let documents: Vec<_> = execution.placed_documents().collect();
    sim_assert_eq!(have: documents.len(), want: 1);

    let symbolic = crate::SymbolicIrContext::new(&defines);
    let finalized = symbolic
        .generate_contract_ir_for_source(template, "templates/deploy.yaml")
        .finalize();
    let port_uses: Vec<_> = finalized
        .uses()
        .iter()
        .filter(|u| u.source_expr == ValuesPath::parse("port"))
        .collect();
    assert!(
        port_uses.iter().any(|u| {
            u.condition
                .disjuncts()
                .iter()
                .any(|conj| conj.iter().all(|p| !p.contains_approximation()))
        }),
        "expected port placement to survive below inexact image helper; conditions = {:#?}",
        port_uses.iter().map(|u| &u.condition).collect::<Vec<_>>()
    );
}

/// A capability-guarded inexact decision must never zip, even when both arms emit the same
/// YAML skeleton, so downstream capability guards remain intact.
#[test]
fn capability_guarded_choice_with_identical_skeletons_does_not_zip() {
    let mut state = State::new(Value::nil());
    let decision = state
        .heap
        .arena
        .capability_test("networking.k8s.io/v1".to_owned());
    let header = indoc::indoc! {"
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: "};
    let mut yes = TextBuffer::default();
    yes.bytes(header);
    yes.emit(
        state
            .heap
            .freeze(&Value::input(ValuesPath::parse("v1Name"))),
    );
    yes.bytes("\n");
    let mut no = TextBuffer::default();
    no.bytes(header);
    no.emit(
        state
            .heap
            .freeze(&Value::input(ValuesPath::parse("legacyName"))),
    );
    no.bytes("\n");
    state.output = TextBuffer::join(decision, &yes, &no, &state.heap.arena);
    let graph = Rc::new(state.output);
    let placement = OutputPlacement::new(
        &graph,
        &Predicate::True,
        &state.heap.arena.predicate_memo,
        crate::value::FileOutput::Manifest,
        &mut super::SyntaxContexts::default(),
        &state.heap.arena.input_paths.borrow(),
        &state.heap.arena.input_objects.borrow(),
    );
    sim_assert_eq!(have: placement.layouts.len(), want: 2);
}

/// A top-level conditional template spanning the entire file keeps its internal layout variants
/// separate instead of concatenating multiple root documents into one skeleton where an earlier
/// variant's trailing `range` would block `quoted_tokens` on a mutually-exclusive sibling variant.
#[test]
fn root_conditional_document_keeps_separate_layouts_without_cross_branch_range_pollution()
-> eyre::Result<()> {
    use serde_json::json;

    let source = indoc::indoc! {r#"
        {{- if eq .Values.kind "CronJob" }}
        apiVersion: batch/v1
        kind: CronJob
        metadata:
          name: demo
          {{- if .Values.cronJobAnnotations }}
          annotations:
            {{- .Values.cronJobAnnotations | toYaml | nindent 4 }}
          {{- end }}
          labels:
            app: demo
            {{- if .Values.commonLabels }}
            {{- .Values.commonLabels | toYaml | nindent 4 }}
            {{- end }}
        spec:
          schedule: "*/5 * * * *"
          jobTemplate:
            spec:
              template:
                spec:
                  containers:
                    - name: c
                      image: busybox
                      args:
                        - --fixed
                        {{- range $k, $v := .Values.cmdOptions }}
                        - {{ printf "--%s=%v" $k $v }}
                        {{- end }}
        {{- end }}
    "#};
    let db = crate::analysis_db::IrAnalysisDb::new(&helm_schema_ast::DefineIndex::new());
    let execution =
        crate::value::tests::execute_document(source, Some("templates/cronjob.yaml"), &db);
    // Helm aborts on scalar `metadata.annotations` (`json: cannot unmarshal string into
    // map[string]string`) on the `commonLabels: {}` branch even when `cmdOptions` is non-empty.
    crate::tests::guard_oracle::assert_helm_verdicts(
        &execution.abort_predicate(),
        &[
            (
                json!({
                    "kind": "CronJob",
                    "cronJobAnnotations": "3",
                    "commonLabels": {},
                    "cmdOptions": {"v": 3}
                }),
                true,
            ),
            (
                json!({
                    "kind": "CronJob",
                    "cronJobAnnotations": {"a": "b"},
                    "commonLabels": {},
                    "cmdOptions": {"v": 3}
                }),
                false,
            ),
        ],
    )
}

#[test]
fn bare_cr_and_explicit_block_scalar_are_not_preserved_by_untemplated_serializer() {
    use super::{
        PayloadStart, UntemplatedQuery, UntemplatedSite,
        untemplated_serializer_buffer_preservation, untemplated_serializer_preservation,
    };

    let state = State::new(Value::invalid());
    let inputs = BTreeMap::new();
    let memo = PredicateMemo::new();
    let site = UntemplatedSite {
        flow_node: false,
        start: PayloadStart::Line,
        required: 0,
        exact_column: Some(8),
        indentation: 8,
    };
    let check_const = |text: &str| {
        let frozen = state.heap.freeze(&Value::string(text));
        let mut remaining = 1024;
        let mut query = UntemplatedQuery {
            inputs: &inputs,
            memo: &memo,
            remaining: &mut remaining,
        };
        untemplated_serializer_preservation(&frozen, site, &mut query, 0)
    };

    // Review finding 6: bare `\r` escapes Sprig `nindent` to column 0 in go-yaml v2.
    sim_assert_eq!(
        have: check_const("a: \"1\"\rdata:\r  dump: |2-\r    x"),
        want: Predicate::False,
    );
    // Review finding 4: explicit block-scalar header shifts indentation under `nindent`.
    sim_assert_eq!(
        have: check_const("a: |2-\n   x\n  y"),
        want: Predicate::False,
    );
    // Benign indented mapping remains preserved.
    sim_assert_eq!(
        have: check_const("a: \"1\"\nb: \"2\""),
        want: Predicate::True,
    );

    // Review finding 6: bare `\r` or `\t` inside a capture buffer before a serialized payload
    // must not be treated as benign YAML indentation.
    let yaml_payload = state.heap.freeze(&Value::string("a: \"1\""));
    for prefix in ["\r", "\t"] {
        let buffer = TextBuffer {
            parts: vec![
                OutputNode::from(TextPart::Bytes(prefix.to_owned())),
                OutputNode::from(TextPart::Frozen(yaml_payload.clone())),
            ]
            .into(),
            counter: None,
        };
        let mut remaining = 1024;
        let mut query = UntemplatedQuery {
            inputs: &inputs,
            memo: &memo,
            remaining: &mut remaining,
        };
        sim_assert_eq!(
            have: untemplated_serializer_buffer_preservation(&buffer, site, &mut query, 0),
            want: Predicate::False,
        );
    }
}

#[test]
fn one_printed_map_costs_one_read_across_its_projections() -> eyre::Result<()> {
    use crate::value::text::TextTerm;
    use crate::value::{Field, Remainder};

    let mut state = State::new(Value::nil());
    let map = state.heap.map(Remainder::Closed);
    let id = state.map_target(&map).ok_or_eyre("missing map")?;
    for suffix in 'a'..='g' {
        let condition = Predicate::truthy_path(format!("include{suffix}"));
        let test =
            state
                .heap
                .arena
                .decision(condition.clone(), condition.negated(), Coverage::Exact);
        state.heap.write(
            &id,
            &format!("key{suffix}"),
            Field::select(test, Field::Present(Value::string("value")), Field::Absent),
        );
    }
    let printed = Value::frozen_text(
        TextTerm::Yaml {
            value: state.heap.freeze(&map),
            pretty: false,
        },
        BTreeSet::new(),
    );
    let projected = printed.restricted(&|_| None);
    sim_assert_eq!(have: state.heap.freeze(&projected).alternatives().len(), want: 128);
    let inputs = state.heap.arena.input_objects.borrow();
    let work = |value: &Value| {
        let mut remaining = super::TOKEN_WORK;
        let guard = super::untemplated_serializer_preservation(
            &state.heap.freeze(value),
            super::UntemplatedSite {
                flow_node: false,
                start: super::PayloadStart::Line,
                required: 0,
                exact_column: None,
                indentation: 0,
            },
            &mut super::UntemplatedQuery {
                inputs: &inputs,
                memo: &state.heap.arena.predicate_memo,
                remaining: &mut remaining,
            },
            0,
        );
        sim_assert_eq!(have: guard, want: Predicate::True);
        super::TOKEN_WORK - remaining
    };
    sim_assert_eq!(have: work(&projected), want: work(&printed));
    Ok(())
}

#[test]
fn repeated_splice_bounds_share_their_normal_form() {
    let memo = PredicateMemo::new();
    let active = super::Bounds::exact(Predicate::truthy_path("active"));
    let item = Predicate::truthy_path("list");
    let list = super::Bounds {
        must: Predicate::Or(vec![item.clone(), item]),
        may: Predicate::True,
    };
    let expected = super::Bounds::any(vec![!active.clone(), list.clone()]);
    let first = super::exposed_before(active.clone(), list.clone(), &memo);
    let next = super::exposed_before(active, list, &memo);
    sim_assert_eq!(have: &first.must, want: &expected.must.normalize_boolean());
    sim_assert_eq!(have: &first.may, want: &expected.may.normalize_boolean());
    assert_ne!(first.must, first.may);
    assert!(first.must.ptr_eq(&next.must));
    sim_assert_eq!(have: next.may, want: first.may);
}
