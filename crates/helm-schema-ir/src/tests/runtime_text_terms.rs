use color_eyre::eyre::{self, OptionExt as _};
use helm_schema_ast::DefineIndex;
use serde_json::json;
use test_util::prelude::sim_assert_eq;

use super::TextTerm;
use crate::analysis_db::IrAnalysisDb;
use crate::value::tests::execute_document;
use crate::value::{Datum, FrozenValue, Leaf, ValueNode};

impl crate::value::Value {
    pub(in crate::value) fn under_runtime(
        &self,
        guard: &crate::value::guard::RuntimeGuard,
    ) -> Self {
        self.restricted(&|decision| guard.implies_test(decision))
    }
}

#[test]
fn frozen_indentation_rejects_expansion_before_allocating_output() {
    use std::collections::BTreeSet;

    use crate::value::guard::RuntimeGuard;
    use crate::value::{State, Value};

    let state = State::new(Value::nil());
    let text = ["line"; 17].join("\n");
    let value = Value::frozen_text(
        TextTerm::Indent {
            value: state.heap.freeze(&Value::string(&text)),
            width: 4096,
            newline: true,
        },
        BTreeSet::new(),
    );
    sim_assert_eq!(have: value.under_runtime(&RuntimeGuard::True), want: value.clone());
    sim_assert_eq!(have: state.heap.freeze(&value).exact_text(), want: None);
}

#[test]
fn frozen_yaml_shared_collection_expansion_charges_the_query_budget() -> eyre::Result<()> {
    use std::collections::BTreeSet;

    use crate::value::Value;
    use crate::value::guard::RuntimeGuard;

    let mut source = "{{ $x := dict \"leaf\" \"value\" }}".to_owned();
    for _ in 0..20 {
        source.push_str("{{ $x = dict \"left\" $x \"right\" $x }}");
    }
    source.push_str("{{ $x }}");
    let db = IrAnalysisDb::new(&DefineIndex::new());
    let execution = execute_document(&source, Some("templates/NOTES.txt"), &db);
    let site = execution
        .sites()
        .filter(|site| site.rendered())
        .last()
        .ok_or_eyre("missing collection")?;
    let mut remaining = 64;
    sim_assert_eq!(have: site.value().json_with(&mut crate::value::output::JsonQuery { preserve_nil_collections: false, remaining: Some(&mut remaining), outcome: &|_| None, choice: None, leaf: None }).is_none(), want: true);
    sim_assert_eq!(have: remaining, want: 0);
    let value = Value::frozen_text(
        TextTerm::Yaml {
            value: site.value().clone(),
            pretty: false,
        },
        BTreeSet::new(),
    );
    for _ in 0..3 {
        sim_assert_eq!(have: value.under_runtime(&RuntimeGuard::True), want: value.clone());
    }
    Ok(())
}

#[test]
fn encoded_text_retains_the_operand_snapshot_and_catalog_alphabet() -> eyre::Result<()> {
    use helm_schema_core::ValuesPath;

    use crate::function_semantics::{OutputBehavior, function_semantics};

    for function in ["b64enc", "sha1sum", "sha256sum", "sha512sum", "adler32sum"] {
        let source = format!("{{{{ $encoded := {function} .Values.payload }}}}{{{{ $encoded }}}}");
        let db = IrAnalysisDb::new(&DefineIndex::new());
        let execution = execute_document(&source, Some("templates/NOTES.txt"), &db);
        let site = execution
            .sites()
            .filter(|site| site.rendered())
            .last()
            .ok_or_eyre("missing encoded emission")?;
        let TextTerm::Encoded { value, alphabet } = term(site.value())? else {
            eyre::bail!("missing frozen encoded term");
        };
        sim_assert_eq!(have: OutputBehavior::Encoded(*alphabet), want: function_semantics(function).behavior);
        sim_assert_eq!(have: value.identity(), want: Some(&ValuesPath::parse("payload")));
        sim_assert_eq!(have: site.value().inputs(), want: value.inputs());
        sim_assert_eq!(have: site.value().exact_text(), want: None);
    }
    Ok(())
}

#[test]
fn selected_text_keeps_the_frozen_operand_on_each_arm() -> eyre::Result<()> {
    use helm_schema_core::ValuesPath;

    for function in ["sha256sum", "b64enc", "toYaml", "toYamlPretty"] {
        let source = indoc::formatdoc! {r#"
            {{{{- $text := "original" -}}}}
            {{{{- if .Values.change -}}}}{{{{- $text = "other" -}}}}{{{{- end -}}}}
            {{{{ {function} $text }}}}
        "#};
        let db = IrAnalysisDb::new(&DefineIndex::new());
        let execution = execute_document(&source, Some("templates/NOTES.txt"), &db);
        let site = execution
            .sites()
            .filter(|site| site.rendered())
            .last()
            .ok_or_eyre("missing selected output")?;
        let selected = &site.value().value;
        let (decision, yes, no) = if let Some(TextTerm::Encoded { value, .. }) =
            super::shared_projection(selected).map(|op| op.term)
        {
            let ValueNode::Select { decision, yes, no } = value.value.node.as_ref() else {
                eyre::bail!("missing selected operand for {function}");
            };
            (decision, yes.clone(), no.clone())
        } else {
            let ValueNode::Select { decision, yes, no } = selected.node.as_ref() else {
                eyre::bail!("missing serializer arms for {function}");
            };
            let input = |arm: &crate::value::Value| -> eyre::Result<crate::value::Value> {
                let text = super::shared_projection(arm).ok_or_eyre("missing operation")?;
                let TextTerm::Yaml { value, pretty } = text.term else {
                    eyre::bail!("missing serializer for {function}");
                };
                sim_assert_eq!(have: *pretty, want: function == "toYamlPretty");
                Ok(value.value.clone())
            };
            (decision, input(yes)?, input(no)?)
        };
        sim_assert_eq!(have: yes, want: crate::value::Value::string("other"));
        sim_assert_eq!(have: no, want: crate::value::Value::string("original"));
        assert!(
            decision
                .when_true
                .value_paths()
                .contains(&ValuesPath::parse("change"))
        );
    }
    Ok(())
}

#[test]
fn frozen_yaml_exact_subset_composes_with_indentation() -> eyre::Result<()> {
    use helm_schema_core::GuardValue;

    use crate::value::guard::RuntimeGuard;

    for (expression, normal, pretty) in [
        ("true", "true", "true"),
        ("17", "17", "17"),
        (r#""hello""#, "hello", "hello"),
        (r#""yes""#, "\"yes\"", "\"yes\""),
        ("dict", "{}", "{}"),
        ("list", "[]", "[]"),
        (r#"fromJsonArray "null""#, "null", "[]"),
        (r#"fromJson "null""#, "null", "{}"),
        (
            r#"dict "items" (fromJsonArray "null")"#,
            "items: null",
            "items: []",
        ),
        (r#"list (fromJson "null")"#, "- null", "- {}"),
        (
            r#"dict "items" (list "alpha" "beta")"#,
            indoc::indoc! {"
                items:
                - alpha
                - beta"},
            indoc::indoc! {"
                items:
                  - alpha
                  - beta"},
        ),
        (
            r#"list (dict "alpha" (list 1 2))"#,
            indoc::indoc! {"
                - alpha:
                  - 1
                  - 2"},
            indoc::indoc! {"
                - alpha:
                    - 1
                    - 2"},
        ),
    ] {
        for (function, expected) in [("toYaml", normal), ("toYamlPretty", pretty)] {
            let source = format!("{{{{ {function} ({expression}) | indent 2 | nindent 1 }}}}");
            let db = IrAnalysisDb::new(&DefineIndex::new());
            let execution = execute_document(&source, Some("templates/NOTES.txt"), &db);
            let site = execution
                .sites()
                .filter(|site| site.rendered())
                .last()
                .ok_or_eyre("missing YAML emission")?;
            let actual = site.value().value.under_runtime(&RuntimeGuard::True);
            let expected = super::indent(&super::indent(expected, 2, false), 1, true);
            sim_assert_eq!(have: actual.constant().cloned(), want: Some(GuardValue::String(expected)), "{source}");
        }
    }
    Ok(())
}

#[test]
fn frozen_yaml_long_map_keys_keep_explicit_key_spelling_unknown() -> eyre::Result<()> {
    for length in [128, 129] {
        let key = "a".repeat(length);
        for function in ["toYaml", "toYamlPretty"] {
            let source = format!("{{{{ {function} (dict {key:?} \"value\") }}}}");
            let db = IrAnalysisDb::new(&DefineIndex::new());
            let execution = execute_document(&source, Some("templates/NOTES.txt"), &db);
            let site = execution
                .sites()
                .filter(|site| site.rendered())
                .last()
                .ok_or_eyre("missing YAML emission")?;
            let expected = (length == 128).then(|| format!("{key}: value"));
            sim_assert_eq!(have: site.value().exact_text(), want: expected, "{function}, length={length}");
        }
    }
    Ok(())
}

#[test]
fn frozen_yaml_unsupported_spelling_keeps_the_frozen_term() -> eyre::Result<()> {
    use crate::value::guard::RuntimeGuard;

    for expression in [r#""line\nbreak""#, r#"dict "a10" 1 "a2" 2"#, "1.25"] {
        let source = format!("{{{{ toYaml ({expression}) }}}}");
        let db = IrAnalysisDb::new(&DefineIndex::new());
        let execution = execute_document(&source, Some("templates/NOTES.txt"), &db);
        let site = execution
            .sites()
            .filter(|site| site.rendered())
            .last()
            .ok_or_eyre("missing YAML emission")?;
        sim_assert_eq!(have: site.value().value.under_runtime(&RuntimeGuard::True), want: site.value().value.clone());
    }
    Ok(())
}

#[test]
fn frozen_yaml_resolves_outer_choices_without_changing_the_snapshot() {
    use std::collections::BTreeSet;

    use helm_schema_core::{GuardValue, Predicate};

    use crate::value::guard::RuntimeGuard;
    use crate::value::{Coverage, State, Value};

    let state = State::new(Value::nil());
    let predicate = Predicate::truthy_path("enabled");
    let decision =
        state
            .heap
            .arena
            .decision(predicate.clone(), predicate.negated(), Coverage::Exact);
    let selected = Value::select(
        std::rc::Rc::clone(&decision),
        Value::string("yes"),
        Value::string("hello"),
    );
    let frozen = state.heap.freeze(&selected);
    let serialized = Value::frozen_text(
        TextTerm::Yaml {
            value: frozen.clone(),
            pretty: false,
        },
        BTreeSet::new(),
    );
    let projected = serialized.under_runtime(&RuntimeGuard::True);
    for (taken, text) in [(true, "\"yes\""), (false, "hello")] {
        sim_assert_eq!(have: projected.under(&decision, taken).constant().cloned(), want: Some(GuardValue::String(text.to_owned())));
    }
    sim_assert_eq!(have: frozen.value, want: selected);
    for pretty in [false, true] {
        let scalar_nil = Value::frozen_text(
            TextTerm::Yaml {
                value: state.heap.freeze(&Value::nil()),
                pretty,
            },
            BTreeSet::new(),
        );
        sim_assert_eq!(have: scalar_nil.under_runtime(&RuntimeGuard::True).constant().cloned(), want: Some(GuardValue::String("null".to_owned())));
    }
}

#[test]
fn repeated_specialization_retains_the_branch_of_a_mixed_text_choice() {
    use std::rc::Rc;

    use helm_schema_core::{GuardValue, Predicate, ValuesPath};

    use crate::value::guard::RuntimeGuard;
    use crate::value::{Coverage, State, TextBuffer, Value};

    for literal_taken in [true, false] {
        let state = State::new(Value::nil());
        let condition = Predicate::truthy_path("enabled");
        let decision =
            state
                .heap
                .arena
                .decision(condition.clone(), condition.negated(), Coverage::Exact);
        let mut literal = TextBuffer::default();
        literal.bytes("fixed");
        let mut input = TextBuffer::default();
        input.emit(
            state
                .heap
                .freeze(&Value::input(ValuesPath::parse("payload"))),
        );
        let graph = if literal_taken {
            TextBuffer::join(Rc::clone(&decision), &literal, &input, &state.heap.arena)
        } else {
            TextBuffer::join(Rc::clone(&decision), &input, &literal, &state.heap.arena)
        };
        let captured = super::capture(&graph, false);
        let mut actual = captured.under_runtime(&RuntimeGuard::True);

        // Until the decision is known, both arms belong to the same frozen graph.
        for _ in 0..128 {
            assert!(Rc::ptr_eq(&actual.node, &captured.node));
            sim_assert_eq!(have: actual.under(&decision, literal_taken).constant().cloned(), want: Some(GuardValue::String("fixed".to_owned())));
            sim_assert_eq!(have: actual.under(&decision, !literal_taken), want: captured.clone());
            actual = actual.under_runtime(&RuntimeGuard::True);
        }
    }
}

#[test]
fn mixed_text_truth_and_length_queries_preserve_the_selected_literal() {
    use std::rc::Rc;

    use helm_schema_core::{Predicate, ValuesPath};

    use crate::value::{Coverage, DecisionEdge, State, TextBuffer, Value};

    for literal_taken in [true, false] {
        let state = State::new(Value::nil());
        let condition = Predicate::truthy_path("enabled");
        let decision =
            state
                .heap
                .arena
                .decision(condition.clone(), condition.negated(), Coverage::Exact);
        let mut literal = TextBuffer::default();
        literal.bytes("fixed");
        let mut input = TextBuffer::default();
        input.emit(
            state
                .heap
                .freeze(&Value::input(ValuesPath::parse("payload"))),
        );
        let graph = if literal_taken {
            TextBuffer::join(Rc::clone(&decision), &literal, &input, &state.heap.arena)
        } else {
            TextBuffer::join(Rc::clone(&decision), &input, &literal, &state.heap.arena)
        };
        let captured = super::capture(&graph, false);
        let snapshots = state.heap.arena.next_snapshot.get();

        // Querying a string as a map must terminate without consuming its alternatives again.
        // Truth keeps the known nonempty arm and leaves the input arm uncertain.
        for _ in 0..32 {
            sim_assert_eq!(have: state.map_length(&captured), want: None);
            let truth = state.test(&captured);
            let literal_guard = state.heap.arena.runtime_path(&[DecisionEdge {
                test: Rc::clone(&decision),
                taken: literal_taken,
            }]);
            let input_guard = state.heap.arena.runtime_path(&[DecisionEdge {
                test: Rc::clone(&decision),
                taken: !literal_taken,
            }]);
            sim_assert_eq!(have: literal_guard.implies_test(&truth), want: Some(true));
            sim_assert_eq!(have: input_guard.implies_test(&truth), want: None);
            sim_assert_eq!(have: state.heap.arena.next_snapshot.get(), want: snapshots);
        }
    }
}

#[test]
fn exhausted_text_projection_retains_one_frozen_graph_across_repeated_queries() {
    use std::collections::BTreeSet;
    use std::rc::Rc;

    use helm_schema_core::{GuardValue, Predicate};

    use crate::value::guard::RuntimeGuard;
    use crate::value::{Coverage, DecisionEdge, State, TextBuffer, Value};

    let state = State::new(Value::nil());
    let mut graph = TextBuffer::default();
    let mut decisions = Vec::new();
    for index in 0..12 {
        let condition = Predicate::truthy_path(format!("choice{index}"));
        let decision =
            state
                .heap
                .arena
                .decision(condition.clone(), condition.negated(), Coverage::Exact);
        let mut yes = graph.clone();
        yes.bytes("L");
        let mut no = graph.clone();
        no.bytes("R");
        graph = TextBuffer::join(Rc::clone(&decision), &yes, &no, &state.heap.arena);
        decisions.push(decision);
    }
    let captured = super::capture(&graph, false);
    let mut actual = captured.clone();
    let mut sizes = Vec::new();

    // Every execution is literal, but enumerating 4096 strings exceeds the query's work budget.
    // Publishing a partial frontier would give its captured leaves fresh budgets on each query.
    for _ in 0..3 {
        actual = actual.under_runtime(&RuntimeGuard::True);
        let mut nodes = BTreeSet::new();
        let mut pending = vec![&actual];
        while let Some(value) = pending.pop() {
            if !nodes.insert(Rc::as_ptr(&value.node)) {
                continue;
            }
            match value.node.as_ref() {
                ValueNode::Select {
                    decision: _,
                    yes,
                    no,
                } => pending.extend([yes, no]),
                ValueNode::Leaf(_) => {}
            }
        }
        sizes.push(nodes.len());
    }
    sim_assert_eq!(have: sizes, want: vec![1, 1, 1]);
    sim_assert_eq!(have: &actual, want: &captured);

    // Complete contexts still resolve the retained graph to its exact text.
    for (taken, text) in [(true, "L"), (false, "R")] {
        let edges = decisions
            .iter()
            .map(|test| DecisionEdge {
                test: Rc::clone(test),
                taken,
            })
            .collect::<Vec<_>>();
        let selected = captured.under_runtime(&state.heap.arena.runtime_path(&edges));
        sim_assert_eq!(have: selected.constant().cloned(), want: Some(GuardValue::String(text.repeat(12))));
    }
}

fn term(value: &FrozenValue) -> eyre::Result<&TextTerm> {
    match value.value.node.as_ref() {
        ValueNode::Leaf(Leaf {
            datum: Datum::Text(text),
            origin: _,
        }) => Ok(text.0.as_ref()),
        other => eyre::bail!("expected a frozen text term, got {other:?}"),
    }
}

#[test]
fn shared_capture_debug_is_bounded_and_independent_of_allocation_addresses() -> eyre::Result<()> {
    use helm_schema_core::ValuesPath;

    use crate::value::{State, TextBuffer, Value};

    for _ in 0..2 {
        let state = State::new(Value::nil());
        let mut graph = TextBuffer::default();
        graph.emit(
            state
                .heap
                .freeze(&Value::input(ValuesPath::parse("payload"))),
        );
        let mut captured = super::capture(&graph, false);
        for depth in 1..=32 {
            let previous = state.heap.freeze(&captured);
            let mut graph = TextBuffer::default();
            graph.emit(previous.clone());
            graph.emit(previous);
            captured = super::capture(&graph, false);

            // Each level shares its predecessor twice; formatting must not expand those paths.
            if [1, 8, 32].contains(&depth) {
                let frozen = state.heap.freeze(&captured);
                let rendered = format!("{:?}", term(&frozen)?);
                sim_assert_eq!(have: rendered.as_str(), want: "Capture { terms: 2, strip_marker: false, .. }", "depth={depth}");
            }
        }
    }
    Ok(())
}

#[test]
fn serialization_and_indentation_keep_the_frozen_operand_and_operation_order() -> eyre::Result<()> {
    for (function, expected_pretty) in [("toYaml", false), ("toYamlPretty", true)] {
        for before in ["before", "before-value", "before: value"] {
            let source = indoc::formatdoc! {r#"
            {{{{- $object := dict "t" "{before}" -}}}}
            {{{{- $text := {function} $object -}}}}
            {{{{- $_ := set $object "t" "after" -}}}}
            {{{{ $text | indent 2 | nindent 3 }}}}
        "#};
            let db = IrAnalysisDb::new(&DefineIndex::new());
            let execution = execute_document(&source, Some("templates/NOTES.txt"), &db);
            let site = execution
                .sites()
                .filter(|site| site.rendered())
                .last()
                .ok_or_eyre("missing emission")?;
            // Helm 4.2.3 renders these bytes in transfer/helm-receipts/tpl-serialization-unit.txt.
            if before != "before: value" {
                sim_assert_eq!(have: site.value().exact_text(), want: Some(format!("\n     t: {before}")));
                continue;
            }
            // The retained operation graph covers a spelling outside the byte query's domain.
            sim_assert_eq!(have: site.value().exact_text(), want: None);
            let TextTerm::Indent {
                value,
                width,
                newline,
            } = term(site.value())?
            else {
                eyre::bail!("missing outer nindent");
            };
            sim_assert_eq!(have: (*width, *newline), want: (3, true));
            let TextTerm::Indent {
                value,
                width,
                newline,
            } = term(value)?
            else {
                eyre::bail!("missing inner indent");
            };
            sim_assert_eq!(have: (*width, *newline), want: (2, false));
            let TextTerm::Yaml { value, pretty } = term(value)? else {
                eyre::bail!("missing frozen YAML serialization");
            };
            sim_assert_eq!(have: *pretty, want: expected_pretty);
            sim_assert_eq!(have: value.json(), want: Some(json!({"t": before})));
        }
    }
    Ok(())
}

#[test]
fn guarded_tpl_yaml_emitter_matches_helm_bytes() {
    let source = json!({
        "a": "{{ 'a' }}",
        "httpGet": {
            "path": "{{ printf `%s/ready` .Values.httpPathPrefix }}",
            "port": "http-metrics",
        },
        "list": [{"key": ["/foo", "::", "127.0.0.1/8", ""]}],
        "n": 5,
    });
    let expected = indoc::indoc! {r#"
        a: '{{ ''a'' }}'
        httpGet:
          path: '{{ printf `%s/ready` .Values.httpPathPrefix }}'
          port: http-metrics
        list:
        - key:
          - /foo
          - '::'
          - 127.0.0.1/8
          - ""
        "n": 5
    "#}
    .trim_end();
    sim_assert_eq!(have: super::yaml_bytes(&source, false, 0, &mut 128).ok().as_deref(), want: Some(expected));
}

#[test]
fn guarded_tpl_probe_keeps_the_unchanged_copy_arm() {
    use helm_schema_core::Predicate;

    for probe in ["startupProbe", "livenessProbe", "readinessProbe"] {
        let defaults = json!({"controller": {"probes": {(probe): {
            "httpGet": {"path": r#"{{ fail "configured" }}"#, "port": "http"},
        }}}});
        let db = IrAnalysisDb::with_policy(
            &DefineIndex::new(),
            crate::SymbolicPolicy {
                chart_defaults: Some(std::sync::Arc::new(defaults)),
                ..crate::SymbolicPolicy::default()
            },
        );
        for mutate in [false, true] {
            let edit = if mutate {
                format!(
                    r#"{{{{ $_ := set $saved.Values.controller.probes.{probe}.httpGet "path" "/live" }}}}"#
                )
            } else {
                String::new()
            };
            let source = indoc::formatdoc! {r#"
                {{{{ define "restore.root" }}}}
                {{{{ if .Values.restore }}}}
                {{{{ $saved := deepCopy $ }}}}
                {edit}
                {{{{ $_ := set $ "Values" $saved.Values }}}}
                {{{{ end }}}}
                {{{{ end }}}}
                {{{{ $_ := include "restore.root" . }}}}
                {{{{ tpl (toYaml .Values.controller.probes.{probe} | indent 12) . }}}}
            "#};
            let execution = execute_document(&source, Some("templates/probe.yaml"), &db);
            let failure = Predicate::Or(
                execution
                    .exits
                    .iter()
                    .filter(|exit| {
                        matches!(
                            exit.flow,
                            crate::value::Flow::Abort(crate::value::AbortReason::Fail)
                        )
                    })
                    .map(|exit| exit.state.path_predicate())
                    .collect(),
            );
            let restore = Predicate::truthy_path("restore");
            let memo = helm_schema_core::PredicateMemo::default();
            assert!(
                memo.may_be_true(Predicate::all(vec![failure.clone(), restore.negated()])),
                "{probe}: {failure:?}"
            );
            sim_assert_eq!(
                have: memo.may_be_true(Predicate::all(vec![failure.clone(), restore])),
                want: !mutate,
                "{probe}: {failure:?}"
            );
        }
    }
}

/// What each choice of a printed value is recognized as, inside the indentation all of them share.
fn spellings(printed: &FrozenValue) -> Vec<Option<crate::value::yaml::DetectedSerializer>> {
    use std::rc::Rc;

    let mut found = Vec::new();
    let mut pending = vec![printed.clone()];
    while let Some(FrozenValue { value, heap }) = pending.pop() {
        if let ValueNode::Select {
            decision: _,
            yes,
            no,
        } = value.node.as_ref()
        {
            pending.extend([no, yes].map(|arm| FrozenValue::at(Rc::clone(&heap), arm.clone())));
            continue;
        }
        if let ValueNode::Leaf(Leaf {
            datum: Datum::Text(text),
            origin: _,
        }) = value.node.as_ref()
            && let TextTerm::Indent {
                value: inner,
                width,
                newline,
            } = text.term()
            && let ValueNode::Select {
                decision: _,
                yes,
                no,
            } = inner.value.node.as_ref()
        {
            pending.extend([no, yes].map(|arm| {
                let term = TextTerm::Indent {
                    value: FrozenValue::at(Rc::clone(&inner.heap), arm.clone()),
                    width: *width,
                    newline: *newline,
                };
                let line = crate::value::Value::frozen_text(term, arm.inputs());
                FrozenValue::at(Rc::clone(&heap), line)
            }));
            continue;
        }
        found.push(crate::value::yaml::detect_serializer(&FrozenValue::at(
            heap, value,
        )));
    }
    found
}

/// A serialized probe keeps its one spelling across the call. Only where the defaults hold a
/// program and it runs, the call prints that program's own text, which no serializer spelled.
#[test]
fn guarded_tpl_keeps_one_serialized_spelling_across_the_call() {
    let spelling = crate::value::yaml::DetectedSerializer {
        lead_prefix: concat!('\n', "        ").to_owned(),
        trail_suffix: String::new(),
        indent_width: 8,
        flow_node: false,
        unknown_guard: helm_schema_core::Predicate::False,
        prefix_safe_guard: helm_schema_core::Predicate::True,
        non_serializer_indent: usize::MAX,
        non_serializer_starts_newline: true,
    };
    for (path, runs) in [("/live", false), ("{{ .Values.path }}", true)] {
        let db = IrAnalysisDb::with_policy(
            &DefineIndex::new(),
            crate::SymbolicPolicy {
                chart_defaults: Some(std::sync::Arc::new(json!({
                    "probe": {"httpGet": {"path": path, "port": "http"}},
                }))),
                ..crate::SymbolicPolicy::default()
            },
        );
        let execution = execute_document(
            "{{ with .Values.probe }}{{ tpl (toYaml .) $ | nindent 8 }}{{ end }}",
            Some("templates/probe.yaml"),
            &db,
        );
        let printed: Vec<_> = execution
            .sites()
            .filter(|site| site.rendered())
            .flat_map(|site| spellings(site.value()))
            .collect();
        let mut serialized = 0;
        for found in printed.iter().flatten() {
            serialized += 1;
            sim_assert_eq!(have: found, want: &spelling, "{path}");
        }
        assert!(serialized > 0, "{path}");
        sim_assert_eq!(have: printed.contains(&None), want: runs, "{path}");
    }
}

#[test]
fn guarded_tpl_does_not_invent_decimal_bytes_for_pretty_yaml_numbers() {
    // Helm's numeric input forms render differently in transfer/helm-receipts/tpl-scalar-spelling.txt.
    let defines = DefineIndex::new();
    for (serializer, number, expect_fail) in [
        ("toYamlPretty", 0, false),
        ("toYamlPretty", 999_999, true),
        ("toYamlPretty", 1_000_000, false),
        ("toYaml", 1_000_000, true),
    ] {
        let db = IrAnalysisDb::with_policy(
            &defines,
            crate::SymbolicPolicy {
                chart_defaults: Some(std::sync::Arc::new(json!({"amount": number}))),
                ..crate::SymbolicPolicy::default()
            },
        );
        let source = format!(
            r#"{{{{ $_ := tpl (replace "{number}" `{{{{ fail "decimal" }}}}` ({serializer} .Values.amount)) . }}}}"#
        );
        let execution = execute_document(&source, Some("templates/number.yaml"), &db);
        sim_assert_eq!(have: has_fail(&execution), want: expect_fail, "{number}");
    }
}

#[test]
fn guarded_tpl_uses_sprig_spelling_for_selected_nil() {
    // Helm's nil spelling is recorded in transfer/helm-receipts/tpl-scalar-spelling.txt.
    for (spelling, expect_fail) in [("<no value>", false), ("<nil>", true)] {
        let source = format!(
            r#"{{{{ $s := toString (ternary nil "ok" .Values.stop) }}}}{{{{ $_ := tpl (replace "{spelling}" `{{{{ fail "formatted" }}}}` $s) . }}}}"#
        );
        let db = IrAnalysisDb::new(&DefineIndex::new());
        let execution = execute_document(&source, Some("templates/format.yaml"), &db);
        sim_assert_eq!(have: has_fail(&execution), want: expect_fail, "{spelling}");
    }
}

fn has_fail(execution: &crate::value::DocumentExecution) -> bool {
    execution.exits.iter().any(|exit| {
        matches!(
            exit.flow,
            crate::value::Flow::Abort(crate::value::AbortReason::Fail)
        )
    })
}

#[test]
fn guarded_tpl_yaml_quotes_trailing_colons() {
    for pretty in [false, true] {
        for text in [":", "::", ":::", "abc:", "fe80:"] {
            sim_assert_eq!(
                have: super::yaml_bytes(&json!(text), pretty, 0, &mut 32).ok(),
                want: Some(format!("'{text}'")),
                "{text}, pretty={pretty}"
            );
        }
    }
}

#[test]
fn guarded_tpl_yaml_checks_the_iterated_key_order() {
    assert!(super::yaml_keys_in_order(["a", "z"].into_iter()));
    assert!(!super::yaml_keys_in_order(["z", "a"].into_iter()));
    assert!(!super::yaml_keys_in_order(["a10", "a2"].into_iter()));
}

#[test]
fn shared_joins_visit_each_slice_once() {
    use crate::value::relationship::{SequencePartsPreservation, ValueOperation};
    use crate::value::{State, Value};
    use helm_schema_core::ValuesPath;

    let state = State::new(Value::nil());
    let mut list = Value::input(ValuesPath::parse("extra"));
    for depth in 1..=12 {
        let parts = Value::sequence(vec![list.clone(), list]);
        list = Value::unknown().derived(
            state.heap.freeze(&parts),
            ValueOperation::SequenceParts(SequencePartsPreservation::AllSlices),
        );
        let mut visits = 0;
        let mut remaining = depth + 1;
        let frozen = state.heap.freeze(&list);
        let filled = frozen
            .sequence_checks(&mut remaining, |_, _, _| visits += 1)
            .map(|test| test.must);
        sim_assert_eq!(have: remaining, want: 0);
        let mut short = depth;
        sim_assert_eq!(have: frozen.sequence_checks(&mut short, |_, _, _| {}).map(|test| test.must), want: None);
        sim_assert_eq!(have: visits, want: 1, "depth {depth}");
        sim_assert_eq!(have: filled, want: Some(helm_schema_core::Predicate::truthy_path("extra")));
    }
}

#[test]
fn ten_sources_charge_each_shared_run_once() -> eyre::Result<()> {
    use crate::value::merged::Bounds;
    use crate::value::{Coverage, State, Value};
    use helm_schema_core::{Predicate, ValuesPath};

    let state = State::new(Value::nil());
    let heap = &state.heap;
    let mut list = Value::sequence(Vec::new());
    let mut paths = Vec::new();
    for n in 1..=10 {
        let path = ValuesPath::parse(&format!("source{n}"));
        paths.push(path.clone());
        let source = Value::input(path);
        // An opaque choice can repeat the entire prefix. The number of
        // positions doubles, while each source remains reachable on both arms.
        // Only the empty list, which reads no input, is seen at two snapshots.
        let test = heap
            .arena
            .decision(Predicate::False, Predicate::False, Coverage::Partial);
        let twice = Value::from_runs(vec![list.clone(), list.clone()], heap);
        let choice = Value::select(test, twice, list);
        list = Value::from_runs(vec![choice, source], heap);
        let frozen = heap.freeze(&list);
        let mut remaining = 255;
        let mut seen = Vec::new();
        let filled = frozen
            .sequence_checks(&mut remaining, |path, slice, guard| {
                assert!(slice);
                sim_assert_eq!(have: guard, want: Predicate::True);
                seen.push(path.clone());
            })
            .ok_or_eyre("source placement")?;
        sim_assert_eq!(have: 255 - remaining, want: 2 + 4 * n);
        seen.sort();
        let mut expected = paths.clone();
        expected.sort();
        sim_assert_eq!(have: seen, want: expected);
        let mut remaining = 255;
        let test = frozen
            .nonempty(&state, &mut remaining)
            .ok_or_eyre("nonempty")?;
        sim_assert_eq!(have: 255 - remaining, want: 2 + 4 * n);
        sim_assert_eq!(have: &test.when_true, want: &filled.must);
        sim_assert_eq!(have: test.coverage, want: Coverage::Exact);
        let mut remaining = 255;
        let mut reads = 0;
        let member = frozen
            .sequence_test(&state, &mut remaining, |_, part| {
                reads += 1;
                Bounds::decided(part.identity() == paths.first())
            })
            .ok_or_eyre("membership")?;
        sim_assert_eq!(have: 255 - remaining, want: 2 + 4 * n);
        sim_assert_eq!(have: reads, want: n + 2);
        sim_assert_eq!(have: member.constant_outcome(), want: Some(true));
    }
    Ok(())
}

#[test]
fn guarded_sequence_distinguishes_decisions_and_snapshots() -> eyre::Result<()> {
    use crate::value::{Coverage, State, Value};
    use helm_schema_core::{Predicate, ValuesPath};
    let state = State::new(Value::nil());
    let other = State::new(Value::nil());
    let input = Value::input(ValuesPath::parse("extra"));
    let run = |name: &str| {
        let p = Predicate::truthy_path(name);
        let test = state
            .heap
            .arena
            .decision(p.clone(), p.negated(), Coverage::Exact);
        Value::select(test, input.clone(), Value::sequence(Vec::new()))
    };
    let left = run("left");
    let right = run("right");
    let a = Value::from_runs(vec![left.clone(), left.clone(), right], &state.heap);
    let b = Value::from_runs(vec![left], &other.heap);
    let list = Value::from_runs(vec![a, b], &state.heap);
    let mut guards = Vec::new();
    let filled = state
        .heap
        .freeze(&list)
        .sequence_checks(&mut 64, |_, _, guard| guards.push(guard));
    sim_assert_eq!(have: filled.is_some(), want: true);
    let [both, other] = guards.as_slice() else {
        eyre::bail!("one visit in each snapshot: {guards:?}");
    };
    let left = Predicate::truthy_path("left");
    let either = Predicate::Or(vec![left.clone(), Predicate::truthy_path("right")]);
    assert!(either.exactly_implies(both) && both.exactly_implies(&either));
    sim_assert_eq!(have: other, want: &left);
    Ok(())
}

#[test]
fn guarded_sequence_keeps_both_shared_ends_and_one_run_per_append() -> eyre::Result<()> {
    use crate::value::{Coverage, State, Value};
    use helm_schema_core::Predicate;
    let state = State::new(Value::nil());
    let decision = |name: &str| {
        let predicate = Predicate::truthy_path(name);
        state
            .heap
            .arena
            .decision(predicate.clone(), predicate.negated(), Coverage::Exact)
    };
    let branch = |word| Value::sequence(["first", word, "last"].map(Value::string).to_vec());
    let mut list =
        Value::join_sequences(&decision("pick"), &branch("a"), &branch("b"), &state.heap)
            .ok_or_eyre("a list on both arms")?;
    let mut guarded = Vec::new();
    let mut remaining = crate::value::MAX_SCALAR_DISPATCH_STATES;
    state
        .heap
        .freeze(&list)
        .stream_guarded_items(&state, false, &mut remaining, |present, _| {
            guarded.push(present.is_some());
            std::ops::ControlFlow::Continue(())
        })
        .ok_or_eyre("ordered entries")?;
    sim_assert_eq!(have: guarded, want: vec![false, false, false]);
    for n in 1..=160 {
        let mut parts = list.edit_runs();
        parts.push(Value::sequence(vec![Value::string("new")]));
        let added = Value::from_runs(parts, &state.heap);
        list = Value::join_sequences(&decision(&format!("extra{n}")), &added, &list, &state.heap)
            .ok_or_eyre("shared prefix")?;
        sim_assert_eq!(have: list.edit_runs().len(), want: 3+n);
    }
    let mut count = 0_usize;
    let mut optional = 0_usize;
    let mut linear_budget = 512;
    state
        .heap
        .freeze(&list)
        .stream_guarded_items(&state, false, &mut linear_budget, |present, _| {
            count += 1;
            optional += usize::from(present.is_some());
            std::ops::ControlFlow::Continue(())
        })
        .ok_or_eyre("stream past 128 optional entries")?;
    sim_assert_eq!(have: count, want: 163);
    sim_assert_eq!(have: optional, want: 160);
    assert!(512 - linear_budget <= 350);
    Ok(())
}

#[test]
fn shared_doubled_list_dag_bounds_ordered_stream_work() -> eyre::Result<()> {
    use crate::value::{Coverage, MAX_SCALAR_DISPATCH_STATES, State, Value};
    use helm_schema_core::Predicate;

    let state = State::new(Value::nil());
    let decision = |name: &str| {
        let predicate = Predicate::truthy_path(name);
        state
            .heap
            .arena
            .decision(predicate.clone(), predicate.negated(), Coverage::Exact)
    };
    let base = Value::sequence(vec![Value::string("a")]);
    // Small shared run keeps multiplicity within budget.
    let doubled_once = Value::from_runs(vec![base.clone(), base.clone()], &state.heap);
    let mut small_items = Vec::new();
    let mut small_remaining = MAX_SCALAR_DISPATCH_STATES;
    state
        .heap
        .freeze(&doubled_once)
        .stream_guarded_items(&state, false, &mut small_remaining, |_, item| {
            small_items.push(item);
            std::ops::ControlFlow::Continue(())
        })
        .ok_or_eyre("small shared run fits budget")?;
    sim_assert_eq!(have: small_items.len(), want: 2);

    // An 18-level conditional `concat $xs $xs` DAG aborts cleanly at the caller's work allowance
    // instead of unrolling 2^18 paths.
    let mut list = base;
    for level in 1..=18 {
        let doubled = Value::from_runs(vec![list.clone(), list.clone()], &state.heap);
        list = Value::join_sequences(
            &decision(&format!("g{level}")),
            &doubled,
            &list,
            &state.heap,
        )
        .ok_or_eyre("doubled sequence")?;
    }
    let frozen = state.heap.freeze(&list);

    let mut range_remaining = MAX_SCALAR_DISPATCH_STATES;
    let mut range_visited = 0_usize;
    let range_result = frozen.stream_guarded_items(&state, false, &mut range_remaining, |_, _| {
        range_visited += 1;
        std::ops::ControlFlow::Continue(())
    });
    sim_assert_eq!(have: range_result, want: None);
    sim_assert_eq!(have: range_remaining, want: 0);
    assert!(range_visited <= MAX_SCALAR_DISPATCH_STATES);

    let mut join_remaining = MAX_SCALAR_DISPATCH_STATES;
    let mut join_visited = 0_usize;
    let join_result =
        frozen.stream_guarded_parts(&state, true, &mut join_remaining, &|_, _| None, |_, _| {
            join_visited += 1;
            std::ops::ControlFlow::Continue(())
        });
    sim_assert_eq!(have: join_result, want: None);
    sim_assert_eq!(have: join_remaining, want: 0);
    assert!(join_visited <= MAX_SCALAR_DISPATCH_STATES);

    let mut decided_remaining = MAX_SCALAR_DISPATCH_STATES;
    let mut decided_visited = 0_usize;
    let decided_result = state.heap.version.stream_decided_runs(
        &list,
        &mut decided_remaining,
        &mut decided_visited,
        |_, _| Some(true),
        |visited, _, _, _| {
            *visited += 1;
            Some(())
        },
    );
    sim_assert_eq!(have: decided_result, want: None);
    sim_assert_eq!(have: decided_remaining, want: 0);
    assert!(decided_visited <= MAX_SCALAR_DISPATCH_STATES);
    Ok(())
}

#[test]
fn rendered_marker_keeps_observations_inside_the_choice() -> eyre::Result<()> {
    use crate::value::{Coverage, ObservationId, OutputNode, State, TextBuffer, TextPart, Value};
    use helm_schema_core::Predicate;
    use helm_schema_syntax::Span;
    use std::rc::Rc;

    let state = State::new(Value::nil());
    let guard = Predicate::truthy_path("pick");
    let decision = state
        .heap
        .arena
        .decision(guard.clone(), guard.negated(), Coverage::Exact);
    let site = |ordinal| ObservationId {
        program: 1,
        ordinal,
        span: Span::new(0, 1),
    };
    let arm = |ordinal, bytes: &str| {
        TextBuffer::immutable_text(vec![OutputNode {
            occurrences: vec![site(ordinal)],
            part: TextPart::Bytes(bytes.to_owned()),
        }])
    };
    let mut graph = TextBuffer::default();
    graph.bytes("a<no");
    graph.select(decision, arm(1, " value>"), arm(2, " value><no value>"));
    graph.bytes("b");
    let rendered = super::rendered_capture(&Rc::new(graph)).ok_or_eyre("no rendered span")?;
    let node = rendered
        .parts
        .single()
        .ok_or_eyre("expected a single spelling")?;
    sim_assert_eq!(have: rendered.exact_text(), want: Some("ab".to_owned()));
    sim_assert_eq!(have: &node.occurrences, want: &vec![site(1), site(2)]);
    Ok(())
}

#[test]
fn cat_has_the_same_spacing_as_the_helm_render() -> eyre::Result<()> {
    for (arguments, expected) in [
        (r#""a" nil "b""#, "a b"),
        (r#""a" "" "b""#, "a  b"),
        (r#"" a" nil "" 7 "b ""#, " a  7 b "),
        (r#""" "a" """#, " a "),
        ("nil", ""),
    ] {
        let source = format!("{{{{ cat {arguments} }}}}");
        let db = IrAnalysisDb::new(&DefineIndex::new());
        let execution = execute_document(&source, Some("templates/NOTES.txt"), &db);
        let site = execution
            .sites()
            .filter(|site| site.rendered())
            .last()
            .ok_or_eyre("missing cat emission")?;
        sim_assert_eq!(have: site.value().exact_text().as_deref(), want: Some(expected), "{source}");
    }
    Ok(())
}
