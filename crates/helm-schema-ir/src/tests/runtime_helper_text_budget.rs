use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::{Executor, HelperBranch, HelperTarget, State, Value};
use crate::analysis_db::IrAnalysisDb;
use crate::value::output::OUTPUT_EVENT_LIMIT;
use crate::value::{Exit, Flow, TextBuffer};
use color_eyre::eyre::{self, OptionExt as _};
use helm_schema_ast::DefineIndex;
use helm_schema_core::ValuesPath;
use test_util::prelude::sim_assert_eq;
use tracing_subscriber::prelude::*;

struct OutputCrossings(Arc<AtomicUsize>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for OutputCrossings {
    fn on_new_span(
        &self,
        attributes: &tracing::span::Attributes<'_>,
        _id: &tracing::span::Id,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let metadata = attributes.metadata();
        if metadata.target() == "helm_schema_ir::counters" && metadata.name() == "output_bound" {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
}

pub(in crate::value) fn count_crossings<T>(run: impl FnOnce() -> T) -> (T, usize) {
    let crossings = Arc::new(AtomicUsize::new(0));
    let subscriber = tracing_subscriber::registry().with(OutputCrossings(Arc::clone(&crossings)));
    let value = tracing::subscriber::with_default(subscriber, run);
    (value, crossings.load(Ordering::Relaxed))
}

pub(in crate::value) fn run_capture(
    source: &str,
    argument: &Value,
    state: State,
) -> eyre::Result<TextBuffer> {
    let db = IrAnalysisDb::new(&DefineIndex::new());
    let program = db.parsed_source(source, None, "capture");
    let executions = Executor::new(&db).execute_helper_branch(
        "include",
        HelperBranch {
            state,
            target: HelperTarget::Program(Rc::clone(&program.root)),
            tpl_source: None,
        },
        argument,
        &[],
        None,
        &[],
    );
    sim_assert_eq!(have: executions.len(), want: 1);
    let Exit { state, flow } = executions.into_iter().next().ok_or_eyre("missing exit")?;
    assert!(matches!(flow, Flow::Normal(_)));
    Ok(state.output)
}

#[test]
fn bounded_helper_capture_keeps_terms_through_symbolic_forks_and_joins() -> eyre::Result<()> {
    let output = run_capture(
        "before{{ if . }}same{{ else }}same{{ end }}after",
        &Value::input(ValuesPath::parse("choice")),
        State::new(Value::nil()),
    )?;
    assert!(output.counter.is_none());
    sim_assert_eq!(have: output.exact_text(), want: Some("beforesameafter".to_owned()));

    let pairs = (OUTPUT_EVENT_LIMIT / 2) - 1;
    let source = r#"x{{ "y" }}"#.repeat(pairs) + "z";
    let output = run_capture(&source, &Value::nil(), State::new(Value::nil()))?;
    assert!(output.counter.is_none());
    sim_assert_eq!(have: output.exact_text(), want: Some("xy".repeat(pairs) + "z"));
    Ok(())
}

#[test]
fn oversized_and_repeated_capture_widen_past_the_output_event_limit() -> eyre::Result<()> {
    let pairs = OUTPUT_EVENT_LIMIT / 2;
    let flat = r#"x{{ "y" }}"#.repeat(pairs);
    let repeated =
        r#"{{ range 32 }}{{ range 32 }}x{{ "y" }}x{{ "y" }}{{ end }}{{ end }}"#.to_owned();
    for source in [flat, repeated] {
        let (output, crossings) =
            count_crossings(|| run_capture(&source, &Value::nil(), State::new(Value::nil())));
        let output = output?;
        assert!(output.counter.is_some());
        sim_assert_eq!(have: output.exact_text(), want: Some("xy".repeat(pairs)));
        sim_assert_eq!(have: crossings, want: 0);
        let (output, crossings) = count_crossings(|| {
            run_capture(&(source + "z"), &Value::nil(), State::new(Value::nil()))
        });
        let output = output?;
        assert!(output.counter.is_some());
        sim_assert_eq!(have: output.exact_text(), want: None);
        sim_assert_eq!(have: crossings, want: 1);
    }
    Ok(())
}

#[test]
fn long_helper_keeps_the_output_prefix_through_repeated_overflow() -> eyre::Result<()> {
    let pairs = OUTPUT_EVENT_LIMIT / 2;
    let prefix = r#"x{{ "y" }}"#.repeat(pairs);
    let argument = Value::input(ValuesPath::parse("tail"));
    for suffix in ["{{ . }}".to_owned(), "{{ . }}x".repeat(193)] {
        let source = prefix.clone() + &suffix;
        let output = run_capture(&source, &argument, State::new(Value::nil()))?;
        let retained = TextBuffer::immutable_text(
            output
                .parts
                .iter()
                .take(OUTPUT_EVENT_LIMIT)
                .cloned()
                .collect::<Vec<_>>(),
        );
        sim_assert_eq!(have: retained.exact_text(), want: Some("xy".repeat(pairs)));
        sim_assert_eq!(have: output.exact_text(), want: None);
        assert!(output.inputs().contains(&ValuesPath::parse("tail")));
    }
    Ok(())
}

#[test]
fn partial_helper_text_retains_the_lines_until_a_branch_is_known() -> eyre::Result<()> {
    use crate::value::{OutputNode, TextPart, text};

    let state = State::new(Value::nil());
    let argument = Value::input(ValuesPath::parse("zone"));
    let output = run_capture("{{ if . }}zone: {{ . }}{{ end }}", &argument, state.clone())?;
    let Some(TextPart::Select { decision, .. }) = output.parts.single().map(OutputNode::content)
    else {
        eyre::bail!("missing optional line");
    };
    let value = text::capture(&output, false);
    sim_assert_eq!(have: state.consumed(&value), want: value.clone());
    sim_assert_eq!(have: value.under(decision, false), want: Value::string(""));
    Ok(())
}
