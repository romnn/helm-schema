use std::collections::BTreeSet;
use std::rc::Rc;

use super::eval::{Executor, normal};
use super::namespace::{Namespace, TemplateLookup, TemplateResolution};
use super::relationship::{TextTransform, ValueOperation};
use super::string_contents::{AssumedCall, CallResult, StringContents};
use super::{
    AbortReason, CallKey, CallOutcome, Execution, Exit, Flow, FrozenValue, Invocation, LoopFrame,
    Origin, ScalarType, State, TextBuffer, Value, ValueNode,
};
use crate::analysis_db::{ParsedProgram, ParsedTemplateSource};
use crate::losses::lost;
use helm_schema_core::{GuardValue, ValuesPath};

pub(super) struct HelperBranch {
    pub(super) state: State,
    pub(super) target: HelperTarget,
    /// The program as read before the body runs, specialized to exact bytes when available.
    pub(super) tpl_source: Option<FrozenValue>,
}

enum HelperDispatch {
    Verbatim(State),
    Call(HelperBranch),
}

struct CallerFrame {
    program: u64,
    namespace: Rc<Namespace>,
    output: TextBuffer,
    loops: Vec<LoopFrame>,
}

impl CallerFrame {
    fn take_from(state: &mut State) -> Self {
        Self {
            program: state.program,
            namespace: Rc::clone(&state.namespace),
            output: std::mem::take(&mut state.output),
            loops: std::mem::take(&mut state.loops),
        }
    }
}

pub(super) enum HelperTarget {
    Program(Rc<ParsedProgram>),
    Abort(AbortReason),
    Unknown,
}

impl HelperTarget {
    pub(super) fn call_key(
        &self,
        state: &State,
        function: &str,
        operand: Option<&Value>,
    ) -> CallKey {
        let caller = state.calls.last().and_then(|call| call.provenance.as_ref());
        let (program, provenance) = match self {
            Self::Program(program) => {
                let provenance = if function == "tpl" {
                    caller.cloned()
                } else if let Some(GuardValue::String(name)) = operand.and_then(Value::constant) {
                    Some(Rc::new(super::HelperProvenance {
                        name: name.clone(),
                        caller: caller.cloned(),
                        body_offset: program.body_offset(),
                    }))
                } else {
                    None
                };
                (Some(program.id()), provenance)
            }
            Self::Abort(_) | Self::Unknown => (None, None),
        };
        CallKey {
            namespace: state.namespace.id(),
            program,
            provenance,
        }
    }
}

impl Executor<'_> {
    #[tracing::instrument(skip_all, fields(function = invocation.callee.name(), helper = ?invocation.operands.first().and_then(|operand| operand.value.constant())))]
    pub(super) fn helper(&self, invocation: Invocation, mut state: State) -> CallOutcome {
        let Some(function) = invocation.callee.function_name().map(str::to_string) else {
            let mut state = state;
            state.mark_invocation_incomplete();
            super::operations::invalidate(&mut state, lost!(HelperTarget, Opaque));
            return Self::complete_executed(
                invocation,
                Execution {
                    exits: normal(state, Value::unknown()),
                },
                false,
            );
        };
        let arguments: Vec<_> = invocation
            .operands
            .iter()
            .map(|operand| operand.value.clone())
            .collect();
        let caller = CallerFrame::take_from(&mut state);
        let argument = arguments.get(1).cloned().unwrap_or_else(Value::nil);
        let target_validity = state.selected_target_validity(invocation.operands.first());
        let tpl_operand = arguments
            .first()
            .filter(|_| function == "tpl")
            .map(|value| state.heap.freeze(value));
        let targets = match (&tpl_operand, arguments.first()) {
            (Some(source), _) => super::text::programs(source, &state, self.db),
            (None, Some(name)) => super::text::names(&state.heap.freeze(name), &state),
            (None, None) => super::text::Target::Unknown,
        };
        let branches = self.helper_branches(
            targets,
            state,
            tpl_operand.as_ref(),
            target_validity.as_ref(),
        );
        // Programs that run in full. No other branch runs them only to prove that they just read.
        let executed: Vec<_> = branches
            .iter()
            .filter_map(|branch| match branch {
                HelperDispatch::Call(HelperBranch {
                    target: HelperTarget::Program(program),
                    state: _,
                    tpl_source: _,
                }) if tpl_operand.is_some() => Some(Rc::clone(program)),
                HelperDispatch::Call(_) | HelperDispatch::Verbatim(_) => None,
            })
            .collect();
        let mut exits = super::ExitBuffer::default();
        for branch in branches {
            let branch = match branch {
                HelperDispatch::Verbatim(mut state) => {
                    state.output = caller.output.clone();
                    state.loops.clone_from(&caller.loops);
                    let text = arguments.first().map(|program| state.consumed(program));
                    exits.extend(normal(state, text.unwrap_or_else(Value::unknown)));
                    continue;
                }
                HelperDispatch::Call(branch) => branch,
            };
            let tpl_source = branch.tpl_source.clone();
            let mut branch_exits = self.execute_helper_branch(
                &function,
                branch,
                &argument,
                &arguments,
                target_validity.clone(),
                &executed,
            );
            restore_caller(&function, &caller, tpl_source.as_ref(), &mut branch_exits);
            exits.extend(branch_exits);
        }
        Self::complete_executed(invocation, Execution { exits: exits.exits }, true)
    }

    fn named_branches(
        name: &str,
        state: State,
        target_validity: Option<&super::validity::Heads>,
    ) -> Vec<HelperBranch> {
        let namespace = Rc::clone(&state.namespace);
        namespace
            .resolve(name, state, target_validity)
            .into_iter()
            .map(|lookup| {
                let TemplateLookup { state, resolution } = lookup;
                HelperBranch {
                    state,
                    target: match resolution {
                        TemplateResolution::Found(program) => HelperTarget::Program(program),
                        TemplateResolution::Missing => {
                            HelperTarget::Abort(AbortReason::MissingTemplate)
                        }
                        TemplateResolution::Unknown => HelperTarget::Unknown,
                    },
                    tpl_source: None,
                }
            })
            .collect()
    }

    fn helper_branches(
        &self,
        target: super::text::Target,
        state: State,
        source: Option<&FrozenValue>,
        target_validity: Option<&super::validity::Heads>,
    ) -> Vec<HelperDispatch> {
        use super::text::Target;
        let mut pending = vec![(state, Rc::new(target), source.cloned())];
        let mut branches = Vec::new();
        while let Some((state, target, tpl_source)) = pending.pop() {
            let target = match (target.as_ref(), tpl_source.as_ref()) {
                (Target::Choice { decision, yes, no }, _) => {
                    for (taken, arm) in [(false, no), (true, yes)] {
                        let branch = state.fork(Rc::clone(decision), taken);
                        if !branch.path_is_infeasible() {
                            // The branch runs this arm of the program and no other.
                            let operand = tpl_source
                                .as_ref()
                                .filter(|_| !matches!(arm.as_ref(), Target::Itself))
                                .map(|program| {
                                    let arm = program.value.under(decision, taken);
                                    FrozenValue::at(Rc::clone(&program.heap), arm)
                                });
                            pending.push((branch, Rc::clone(arm), operand));
                        }
                    }
                    continue;
                }
                (Target::Spelled(name), None) => {
                    branches.extend(
                        Self::named_branches(name, state, target_validity)
                            .into_iter()
                            .map(HelperDispatch::Call),
                    );
                    continue;
                }
                (Target::Spelled(text), Some(operand)) => {
                    let source = self.db.parsed_source(text, None, "gotpl");
                    branches.extend(
                        Self::tpl_program_branches(&source, state, operand)
                            .into_iter()
                            .map(HelperDispatch::Call),
                    );
                    continue;
                }
                (Target::Itself, _) if source.is_some() => {
                    branches.push(HelperDispatch::Verbatim(state));
                    continue;
                }
                (Target::Unknown | Target::Itself, _) => HelperTarget::Unknown,
            };
            branches.push(HelperDispatch::Call(HelperBranch {
                state,
                target,
                tpl_source,
            }));
        }
        branches
    }

    pub(super) fn tpl_program_branches(
        source: &ParsedTemplateSource,
        state: State,
        tpl_source: &FrozenValue,
    ) -> Vec<HelperBranch> {
        let program = Rc::clone(&source.root);
        let build = state.namespace.overlay(source, &state.heap.arena);
        build
            .install(state)
            .into_iter()
            .map(|exit| HelperBranch {
                state: exit.state,
                target: match exit.flow {
                    Flow::Normal(_) => HelperTarget::Program(Rc::clone(&program)),
                    Flow::Abort(reason) => HelperTarget::Abort(reason),
                    Flow::Break(_) | Flow::Continue(_) => HelperTarget::Unknown,
                },
                tpl_source: Some(tpl_source.clone()),
            })
            .collect()
    }

    fn execute_helper_branch(
        &self,
        function: &str,
        branch: HelperBranch,
        argument: &Value,
        arguments: &[Value],
        target_validity: Option<super::validity::Heads>,
        executed: &[Rc<ParsedProgram>],
    ) -> Vec<Exit> {
        let HelperBranch {
            mut state,
            target,
            tpl_source,
        } = branch;
        let operand = arguments.first().map(|value| state.consumed(value));
        let call = target.call_key(&state, function, operand.as_ref());
        let recursive = state.calls.len() >= 16
            || call.program.is_some()
                && state.calls.iter().any(|parent| {
                    parent.namespace == call.namespace && parent.program == call.program
                });
        state.enter_call(argument, target_validity);
        state.calls.push(call);
        match target {
            HelperTarget::Abort(reason) => vec![Exit {
                state,
                flow: Flow::Abort(reason),
            }],
            HelperTarget::Program(program) if !recursive && program.syntax().is_some() => {
                if function == "tpl" {
                    return self.execute_memoized_tpl(&program, state, argument);
                }
                self.parsed_body(&program, state)
            }
            target @ (HelperTarget::Program(_) | HelperTarget::Unknown) => {
                let branch = HelperBranch {
                    state,
                    target,
                    tpl_source,
                };
                self.opaque_branch(function, branch, (argument, arguments), recursive, executed)
            }
        }
    }

    /// A call whose body does not run here: one nested too deep, or one no source is known of.
    fn opaque_branch(
        &self,
        function: &str,
        branch: HelperBranch,
        (argument, arguments): (&Value, &[Value]),
        recursive: bool,
        executed: &[Rc<ParsedProgram>],
    ) -> Vec<Exit> {
        let HelperBranch {
            mut state,
            target,
            tpl_source,
        } = branch;
        let influences = super::operations::inputs(arguments, &state);
        state.mark_invocation_incomplete();
        let read_only_inputs = match &target {
            HelperTarget::Program(program) => program.syntax().is_some_and(|syntax| {
                let targets = super::write_footprint::local_targets(
                    program.source(),
                    syntax,
                    &state.namespace,
                );
                super::stage0_diagnostics::certificate(
                    program.source(),
                    &state.namespace,
                    targets.as_ref(),
                );
                targets.is_some()
            }),
            HelperTarget::Abort(_) | HelperTarget::Unknown => false,
        };
        let printed = match &target {
            HelperTarget::Program(program)
                if recursive && read_only_inputs && function == "include" =>
            {
                self.printed_by_recursion(program, argument, &state)
            }
            HelperTarget::Program(_) | HelperTarget::Abort(_) | HelperTarget::Unknown => None,
        };
        let program = matches!(target, HelperTarget::Unknown)
            .then_some(tpl_source.as_ref())
            .flatten();
        let lost = match &target {
            HelperTarget::Unknown if program.is_some() => {
                lost!(OpaqueTpl, Opaque)
            }
            HelperTarget::Unknown => lost!(HelperTarget, Opaque),
            HelperTarget::Program(_) if recursive => {
                lost!(HelperRecursion, CallDepth)
            }
            HelperTarget::Program(_) | HelperTarget::Abort(_) => {
                lost!(HelperTarget)
            }
        };
        // An unknown `tpl` program keeps the heap untouched and records its reach in the
        // validity chain of the scopes its context can write (ADR 0072 §2, §5). Where no
        // satisfiable atom can be stated, fall back to widening the subchart's `.Values`
        // or `argument`'s full reach.
        let named = program
            .map(|program| self.default_program_reads(program, argument, &state))
            .unwrap_or_default();
        let write = program.map_or(super::state::OpaqueTplWrite::WidenArgument, |program| {
            let read_only = self.defaults_only_reading(program, argument, &state, executed);
            state.write_opaque_tpl(program, argument, read_only, self.db)
        });
        let states = if read_only_inputs {
            vec![state]
        } else {
            match write {
                super::state::OpaqueTplWrite::Retained => vec![state],
                super::state::OpaqueTplWrite::WidenInstanceValues => {
                    super::operations::widen_instance_values(argument, arguments, state, lost)
                }
                super::state::OpaqueTplWrite::WidenArgument => {
                    super::operations::opaque_call(argument, arguments, state, lost)
                }
            }
        };
        states
            .into_iter()
            .flat_map(|mut state| {
                state.reads = state.reads.union(&named);
                let value = printed
                    .as_ref()
                    .and_then(|result| match result {
                        CallResult::Substring => Some(
                            unknown_helper_text(influences.clone(), lost)
                                .derived(state.heap.freeze(argument), ValueOperation::Substring),
                        ),
                        CallResult::Serialized { encoder, strings } => {
                            super::operations::encoded_strings(
                                encoder,
                                strings,
                                influences.clone(),
                                lost,
                                &mut state,
                            )
                        }
                    })
                    .unwrap_or_else(|| unknown_helper_text(influences.clone(), lost));
                state.output.emit(state.heap.freeze(&value));
                normal(state, value)
            })
            .collect()
    }
}

impl Executor<'_> {
    /// A property preserved by every returning call of a read-only recursive helper.
    fn printed_by_recursion(
        &self,
        program: &ParsedProgram,
        argument: &Value,
        state: &State,
    ) -> Option<CallResult> {
        let string = state.heap.freeze(argument).go_type() == super::kinds::GoType::String;
        if let Some(assumed) = state.assumed_call(program.id()) {
            let applies = match &assumed.result {
                CallResult::Substring => string,
                CallResult::Serialized {
                    strings,
                    encoder: _,
                } => strings.cover(argument, state),
            };
            return applies.then(|| assumed.result.clone());
        }
        if string && self.prints_substring(program, state) {
            return Some(CallResult::Substring);
        }
        let mut encoder = "toYaml";
        let mut strings = Rc::new(StringContents::of(argument, state)?);
        // A round that fails names another encoder or drops one of the three facts beside the first.
        for _ in 0..5 {
            let (printed_by, kept) = self.print_under(encoder, program, &strings, state)?;
            if printed_by == encoder && kept.states_as_much_as(&strings) {
                return Some(CallResult::Serialized { encoder, strings });
            }
            encoder = printed_by;
            strings = Rc::new(kept);
        }
        None
    }

    /// A fresh parameter prevents an unrelated unknown string from proving the hypothesis.
    fn prints_substring(&self, program: &ParsedProgram, state: &State) -> bool {
        let parameter = state.heap.arena.snapshot();
        let string = Value::scalar(ScalarType::String, None);
        let argument = string.clone().derived(
            state.heap.freeze(&string),
            ValueOperation::StringParameter(parameter),
        );
        let mut returned = false;
        let mut proof = SubstringProof {
            parameter,
            work: super::work::WorkBudget::new(64),
        };
        for exit in self.assuming(program, state, &argument, CallResult::Substring) {
            match exit.flow {
                Flow::Abort(_) => {}
                Flow::Normal(_) if proof.buffer(&exit.state.output) => returned = true,
                Flow::Normal(_) | Flow::Break(_) | Flow::Continue(_) => return false,
            }
        }
        returned
    }

    fn assuming(
        &self,
        program: &ParsedProgram,
        state: &State,
        argument: &Value,
        result: CallResult,
    ) -> Vec<Exit> {
        let mut state = state.clone();
        state.enter_call(argument, None);
        state.assume_call(AssumedCall {
            program: program.id(),
            result,
        });
        state.output = TextBuffer::default();
        self.parsed_body(program, state)
    }

    /// Runs the body with an argument of which only `strings` are known, under the
    /// [`AssumedCall`] that its calls print what `encoder` makes of such a value. The encoder
    /// whose text is all that every return prints, and which of `strings` hold of what it encodes.
    fn print_under(
        &self,
        encoder: &'static str,
        program: &ParsedProgram,
        strings: &Rc<StringContents>,
        state: &State,
    ) -> Option<(&'static str, StringContents)> {
        let argument = super::operations::known_by_its_strings(
            strings,
            BTreeSet::new(),
            lost!(HelperRecursion, CallDepth),
            state,
        );
        let assumed = CallResult::Serialized {
            strings: Rc::clone(strings),
            encoder,
        };
        let mut printed_by = None;
        let mut kept = strings.as_ref().clone();
        for exit in &self.assuming(program, state, &argument, assumed) {
            let Exit { state, flow } = exit;
            match flow {
                Flow::Abort(_) => {}
                Flow::Normal(_) => {
                    for (encoder, value) in super::text::sole_serializations(&state.output)? {
                        if *printed_by.get_or_insert(encoder) != encoder {
                            return None;
                        }
                        let found = StringContents::of_frozen(value, state)?;
                        kept = kept.also_in(&found, &state.heap.arena.predicate_memo)?;
                    }
                }
                Flow::Break(_) | Flow::Continue(_) => return None,
            }
        }
        Some((printed_by?, kept))
    }
}

struct SubstringProof {
    parameter: super::SnapshotId,
    work: super::work::WorkBudget,
}

impl SubstringProof {
    fn buffer(&mut self, buffer: &TextBuffer) -> bool {
        if !self.work.charge(1) {
            return false;
        }
        let Some(node) = buffer.parts.single() else {
            return buffer.parts.is_empty();
        };
        match node.content() {
            super::TextPart::Frozen(value) => self.value(&value.value),
            super::TextPart::Select {
                yes,
                no,
                decision: _,
            } => self.buffer(yes) && self.buffer(no),
            super::TextPart::Bytes(_)
            | super::TextPart::Unknown(_)
            | super::TextPart::Repeat(_) => false,
        }
    }

    fn value(&mut self, value: &Value) -> bool {
        if !self.work.charge(1) {
            return false;
        }
        if let Some(edit) = value.operation_preimage() {
            if let ValueOperation::StringParameter(id) = edit.operation {
                return id == self.parameter;
            }
            return matches!(
                edit.operation,
                ValueOperation::Substring
                    | ValueOperation::Trim
                    | ValueOperation::Text(
                        TextTransform::TrimPrefix(_)
                            | TextTransform::TrimSuffix(_)
                            | TextTransform::TrimAll(_)
                            | TextTransform::Truncate(_)
                            | TextTransform::Cut(_)
                    )
            ) && self.value(&edit.source.value);
        }
        match value.node.as_ref() {
            ValueNode::Select {
                yes,
                no,
                decision: _,
            } => self.value(yes) && self.value(no),
            ValueNode::Leaf(super::Leaf { datum, origin: _ }) => {
                let super::Datum::Text(text) = datum else {
                    return false;
                };
                matches!(text.term(), super::text::TextTerm::Capture { graph, strip_marker: false } if self.buffer(graph))
            }
        }
    }
}

fn restore_caller(
    function: &str,
    caller: &CallerFrame,
    tpl_source: Option<&FrozenValue>,
    exits: &mut [Exit],
) {
    for exit in exits {
        exit.state.program = caller.program;
        exit.state.namespace = Rc::clone(&caller.namespace);
        exit.state.leave_call();
        exit.state.calls.pop();
        exit.state.loops = caller.loops.clone();
        let returned = if function == "tpl" {
            let result = exit.state.output.stripped_value();
            tpl_source.map_or_else(
                || result.clone(),
                |source| {
                    Value::frozen_text(
                        super::text::TextTerm::Tpl {
                            source: source.clone(),
                            result: exit.state.heap.freeze(&result),
                        },
                        result.inputs(),
                    )
                },
            )
        } else {
            super::text::printed_by_helper(&exit.state.output)
        };
        exit.state.output = caller.output.clone();
        if let Flow::Normal(normal) = &mut exit.flow {
            normal.value = returned;
        }
    }
}

fn unknown_helper_text(
    influences: BTreeSet<ValuesPath>,
    lost: &'static crate::losses::Lost,
) -> Value {
    Value {
        node: Rc::new(super::ValueNode::Leaf(super::Leaf {
            datum: super::Datum::Scalar {
                go_type: ScalarType::String,
                content: None,
            },
            origin: Origin {
                lost: (!influences.is_empty()).then_some(lost),
                read: None,
                derivation: None,
                identity: None,
                influences,
            },
        })),
    }
}

#[cfg(test)]
#[path = "../tests/runtime_helper_text_budget.rs"]
pub(super) mod tests;
