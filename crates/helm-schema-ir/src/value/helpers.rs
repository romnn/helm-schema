use std::collections::BTreeSet;
use std::rc::Rc;

use super::eval::{Executor, normal};
use super::namespace::{Namespace, TemplateLookup, TemplateResolution};
use super::{
    AbortReason, CallKey, CallOutcome, Execution, Exit, Flow, Invocation, Leaf, LoopId, Origin,
    ScalarType, State, TextBuffer, Value, ValueNode,
};
use crate::analysis_db::{ParsedProgram, ParsedTemplateSource};
use crate::losses::lost;
use helm_schema_core::{Guard, GuardValue, Predicate, Segment, ValuesPath};

struct HelperBranch {
    state: State,
    target: HelperTarget,
    /// Effective `tpl` source value on this branch, set to the literal default string on the
    /// chart-authored default arm so downstream consumers treat it like a literal `tpl`.
    tpl_source: Option<Value>,
}

struct CallerFrame {
    program: u64,
    namespace: Rc<Namespace>,
    output: TextBuffer,
    loops: Vec<LoopId>,
}

enum HelperTarget {
    Program(Rc<ParsedProgram>),
    Abort(AbortReason),
    Unknown,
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
        let caller = CallerFrame {
            program: state.program,
            namespace: Rc::clone(&state.namespace),
            output: std::mem::take(&mut state.output),
            loops: std::mem::take(&mut state.loops),
        };
        let argument = arguments.get(1).cloned().unwrap_or_else(Value::nil);
        let target_validity = state.selected_target_validity(invocation.operands.first());
        let branches = self.helper_branches(
            &function,
            arguments.first(),
            state,
            target_validity.as_ref(),
        );
        let mut exits = super::ExitBuffer::default();
        for branch in branches {
            let tpl_source = branch.tpl_source.clone();
            let mut branch_exits = self.execute_helper_branch(
                &function,
                branch,
                &argument,
                &arguments,
                target_validity.clone(),
            );
            restore_caller(
                &function,
                &caller,
                tpl_source
                    .as_ref()
                    .or_else(|| invocation.operands.first().map(|operand| &operand.value)),
                &mut branch_exits,
            );
            exits.extend(branch_exits);
        }
        Self::complete_executed(invocation, Execution { exits: exits.exits }, true)
    }

    fn helper_branches(
        &self,
        function: &str,
        program: Option<&Value>,
        state: State,
        target_validity: Option<&super::validity::Heads>,
    ) -> Vec<HelperBranch> {
        match program.and_then(Value::constant) {
            Some(GuardValue::String(name)) if function == "tpl" => {
                let source = self.db.parsed_source(name, None, "gotpl");
                Self::tpl_program_branches(&source, state, None)
            }
            Some(GuardValue::String(name)) => {
                let namespace = Rc::clone(&state.namespace);
                namespace
                    .resolve(name, state, target_validity)
                    .into_iter()
                    .map(|lookup| {
                        let TemplateLookup { state, resolution } = lookup;
                        HelperBranch {
                            state,
                            target: match resolution {
                                TemplateResolution::Found(program) => {
                                    HelperTarget::Program(program)
                                }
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
            None if function == "tpl" => {
                if let Some((path, default_source, parsed)) =
                    program.and_then(|value| default_tpl_program(value, self.db))
                {
                    // Branch on whether the runtime input equals its chart-authored default
                    // (ADR 0049): the default arm runs the parsed default program, while the
                    // overridden arm keeps the analysis-validity atom.
                    let equal = Predicate::from(Guard::Eq {
                        path: path.clone(),
                        value: GuardValue::String(default_source.to_owned()),
                    });
                    let decision = state.heap.arena.decision(
                        equal.clone(),
                        equal.negated(),
                        super::Coverage::Exact,
                    );
                    let mut branches = Vec::new();
                    let then_state = state.fork(Rc::clone(&decision), true);
                    if !then_state.path_is_infeasible() {
                        branches.extend(Self::tpl_program_branches(
                            &parsed,
                            then_state,
                            Some(&Value::string(default_source)),
                        ));
                    }
                    let else_state = state.fork(decision, false);
                    if !else_state.path_is_infeasible() {
                        branches.push(HelperBranch {
                            state: else_state,
                            target: HelperTarget::Unknown,
                            tpl_source: None,
                        });
                    }
                    return branches;
                }
                vec![HelperBranch {
                    state,
                    target: HelperTarget::Unknown,
                    tpl_source: None,
                }]
            }
            Some(
                GuardValue::Null | GuardValue::Bool(_) | GuardValue::Int(_) | GuardValue::Float(_),
            )
            | None => vec![HelperBranch {
                state,
                target: HelperTarget::Unknown,
                tpl_source: None,
            }],
        }
    }

    fn tpl_program_branches(
        source: &ParsedTemplateSource,
        state: State,
        tpl_source: Option<&Value>,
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
                tpl_source: tpl_source.cloned(),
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
    ) -> Vec<Exit> {
        let HelperBranch {
            mut state,
            target,
            tpl_source: _,
        } = branch;
        let program = match &target {
            HelperTarget::Program(program) => Some(program.id()),
            HelperTarget::Abort(_) | HelperTarget::Unknown => None,
        };
        let call = CallKey {
            namespace: state.namespace.id(),
            program,
        };
        let recursive = state.calls.len() >= 8 || program.is_some() && state.calls.contains(&call);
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
                // An execution summary can replace an empty prefix with one placeholder.
                if program
                    .syntax()
                    .and_then(|syntax| syntax.text_term_bound)
                    .is_some_and(|bound| bound < super::output::OUTPUT_EVENT_LIMIT)
                {
                    state.output.counter = None;
                }
                self.parsed_body(&program, state)
            }
            HelperTarget::Program(_) | HelperTarget::Unknown => {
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
                let program = matches!(target, HelperTarget::Unknown)
                    .then(|| arguments.first())
                    .flatten()
                    .filter(|_| function == "tpl");
                // An unknown program is analyzed under the assumption that it writes nothing:
                // facts recorded after it are claimed only where it holds no template action
                // (ADR 0072 §2, §5). Helm executes it against its data argument alone, in a
                // cloned template namespace (`engine.go` `tpl`, `include`), so the assumption
                // belongs to the chart instance that argument (or else the executing file)
                // belongs to. Where it cannot be stated, its effect is still an unknown write to
                // what that argument reaches.
                let assumed =
                    program.is_some_and(|program| state.assume_action_free(program, argument));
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
                let states = if !assumed && !read_only_inputs {
                    super::operations::opaque_call(argument, arguments, state, lost)
                } else {
                    vec![state]
                };
                states
                    .into_iter()
                    .flat_map(|mut state| {
                        let value = unknown_helper_text(influences.clone(), lost);
                        state.output.emit(state.heap.freeze(&value));
                        normal(state, value)
                    })
                    .collect()
            }
        }
    }
}

fn default_tpl_program<'a>(
    program: &'a Value,
    db: &'a crate::analysis_db::IrAnalysisDb,
) -> Option<(ValuesPath, &'a str, Rc<ParsedTemplateSource>)> {
    let mut budget = 32_usize;
    default_tpl_program_within(program, db, &mut budget)
}

fn default_tpl_program_within<'a>(
    program: &'a Value,
    db: &'a crate::analysis_db::IrAnalysisDb,
    budget: &mut usize,
) -> Option<(ValuesPath, &'a str, Rc<ParsedTemplateSource>)> {
    let next = budget.checked_sub(1)?;
    *budget = next;
    match program.node.as_ref() {
        ValueNode::Select { decision, yes, no } => {
            if let Some((path, default_source, parsed)) =
                default_tpl_program_within(yes, db, budget)
            {
                let equal = Predicate::from(Guard::Eq {
                    path: path.clone(),
                    value: GuardValue::String(default_source.to_owned()),
                });
                if equal.exactly_implies(&decision.when_true) {
                    return Some((path, default_source, parsed));
                }
            }
            if let Some((path, default_source, parsed)) = default_tpl_program_within(no, db, budget)
            {
                let equal = Predicate::from(Guard::Eq {
                    path: path.clone(),
                    value: GuardValue::String(default_source.to_owned()),
                });
                if equal.exactly_implies(&decision.when_false) {
                    return Some((path, default_source, parsed));
                }
            }
            None
        }
        ValueNode::Leaf(Leaf { datum, origin }) => {
            if origin.derivation.is_none()
                && let Some(path) = &origin.identity
            {
                if path.segments().any(Segment::is_each_member) {
                    return None;
                }
                let (default_source, parsed) = db.chart_default_tpl_source(path)?;
                return Some((path.clone(), default_source, parsed));
            }
            if let Some(derivation) = &origin.derivation
                && matches!(
                    derivation.operation,
                    super::relationship::ValueOperation::Format(
                        super::relationship::TextFormat::String
                            | super::relationship::TextFormat::Value
                    ) | super::relationship::ValueOperation::Copy
                )
            {
                return default_tpl_program_within(&derivation.source.value, db, budget);
            }
            if let super::Datum::Text(text) = datum {
                return default_tpl_text_program(text.term(), db, budget);
            }
            None
        }
    }
}

fn default_tpl_text_program<'a>(
    term: &'a super::text::TextTerm,
    db: &'a crate::analysis_db::IrAnalysisDb,
    budget: &mut usize,
) -> Option<(ValuesPath, &'a str, Rc<ParsedTemplateSource>)> {
    let next = budget.checked_sub(1)?;
    *budget = next;
    match term {
        super::text::TextTerm::Resolved { term, literal: _ } => {
            default_tpl_text_program(term, db, budget)
        }
        super::text::TextTerm::Capture {
            graph,
            strip_marker,
        } => {
            let mut inner = None;
            for part in &graph.parts {
                match part.content() {
                    super::TextPart::Frozen(value) if inner.is_none() => inner = Some(&value.value),
                    super::TextPart::Bytes(bytes) if bytes.is_empty() => {}
                    _ => return None,
                }
            }
            let (path, default_source, parsed) = default_tpl_program_within(inner?, db, budget)?;
            (!*strip_marker || !default_source.contains("<no value>")).then_some((
                path,
                default_source,
                parsed,
            ))
        }
        _ => None,
    }
}

fn restore_caller(
    function: &str,
    caller: &CallerFrame,
    tpl_source: Option<&Value>,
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
                            source: exit.state.heap.freeze(source),
                            result: exit.state.heap.freeze(&result),
                        },
                        result.inputs(),
                    )
                },
            )
        } else {
            super::text::capture(&exit.state.output, false)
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
