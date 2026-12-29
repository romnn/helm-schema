use super::eval::{Executor, normal};
use super::kinds::GoType;
use super::operations::TransferDemand;
use super::{
    AbortReason, ArgumentForm, Callee, Coverage, Datum, Exit, Flow, Invocation, Leaf, Normal,
    Operand, State, Value, ValueNode,
};
use super::{CallOutcome, CompletedExecution, Execution};
use crate::function_semantics::{SuccessType, function_semantics};
use crate::losses::lost;
use helm_schema_ast::TemplateExpr;
use helm_schema_core::{Guard, GuardValue, Predicate};
use std::rc::Rc;

struct Assembled {
    state: State,
    values: Vec<Operand>,
    pipe: Option<Value>,
}
struct ArgumentAssembly<'a> {
    next: &'a mut AssembledBuffer,
    exits: &'a mut super::ExitBuffer,
}
struct ValuePlan {
    value: Value,
    normal: Rc<super::FrozenTest>,
    failures: std::collections::BTreeMap<AbortReason, Rc<super::FrozenTest>>,
}

fn transfers_values(invocation: &Invocation) -> bool {
    let function = match &invocation.callee {
        Callee::Function(function) => function,
        Callee::Method {
            receiver: _,
            descriptor,
        } => {
            return descriptor.semantics().heap_effect
                == crate::function_semantics::HeapEffect::ReadOnly;
        }
    };
    if matches!(
        function.as_str(),
        "eq" | "ne" | "lt" | "le" | "gt" | "ge" | "has" | "mustHas" | "fail"
    ) {
        return false;
    }
    let semantics = function_semantics(function);
    if semantics.heap_effect != crate::function_semantics::HeapEffect::ReadOnly
        || semantics.input_read == crate::function_semantics::InputRead::Keyed
    {
        return false;
    }
    matches!(
        function.as_str(),
        "default" | "coalesce" | "ternary" | "without" | "mustWithout"
    ) || matches!(
        semantics.success,
        SuccessType::Fixed(
            GoType::Nil
                | GoType::Bool
                | GoType::String
                | GoType::Int
                | GoType::Int64
                | GoType::Uint64
                | GoType::Float64
        )
    )
}

impl Executor<'_> {
    #[tracing::instrument(skip_all, fields(function, site))]
    pub(super) fn invoke(
        &self,
        function: &str,
        arguments: &[TemplateExpr],
        pipe: Option<Value>,
        state: State,
        site: usize,
    ) -> Vec<Exit> {
        if let Some(receiver) = self.db.receiver_call(function) {
            return self.invoke_receiver(receiver, arguments, pipe.as_ref(), state, site);
        }
        self.invoke_callee(
            Callee::Function(function.to_owned()),
            arguments,
            pipe,
            state,
            site,
        )
    }

    pub(super) fn invoke_receiver(
        &self,
        receiver: crate::analysis_db::ReceiverCall,
        arguments: &[TemplateExpr],
        pipe: Option<&Value>,
        state: State,
        site: usize,
    ) -> Vec<Exit> {
        let crate::analysis_db::ReceiverCall { receiver, name } = receiver;
        let mut exits = super::ExitBuffer::default();
        for exit in self.expression(&receiver, state, site) {
            match exit.flow {
                Flow::Normal(normal) => {
                    let receiver = exit.state.consumed(&normal.value);
                    let descriptor = super::hosts::method(&receiver, &name);
                    exits.extend(self.invoke_callee(
                        Callee::Method {
                            receiver,
                            descriptor,
                        },
                        arguments,
                        pipe.cloned(),
                        exit.state,
                        site,
                    ));
                }
                flow => exits.push(Exit {
                    state: exit.state,
                    flow,
                }),
            }
        }
        exits.finish()
    }

    pub(super) fn invoke_callee(
        &self,
        callee: Callee,
        arguments: &[TemplateExpr],
        pipe: Option<Value>,
        state: State,
        site: usize,
    ) -> Vec<Exit> {
        let count = arguments.len() + usize::from(pipe.is_some());
        let semantics = callee.semantics();
        super::tpl_memo::note_call(&callee);
        let function = callee.function_name();
        if (semantics.accepts_arity(count) == Some(false)
            && !(function == Some("template") && count == 1))
            || (matches!(function, Some("and" | "or")) && count == 0)
        {
            return vec![Exit {
                state,
                flow: Flow::Abort(AbortReason::Arity),
            }];
        }
        if let Some(function @ ("and" | "or")) = function {
            let exits = self.short_circuit(function, arguments, pipe.as_ref(), state, site);
            return Self::complete_executed(
                Invocation {
                    callee,
                    operands: Vec::new(),
                    site: site as u64,
                },
                Execution { exits },
                false,
            )
            .into_exits();
        }
        let mut pending = vec![Assembled {
            state,
            values: Vec::new(),
            pipe,
        }];
        let mut exits = super::ExitBuffer::default();
        for (index, expression) in arguments.iter().enumerate() {
            let mut next = AssembledBuffer::default();
            for assembled in pending {
                self.assemble_argument(
                    expression,
                    assembled,
                    semantics.parameter(index),
                    site,
                    &mut ArgumentAssembly {
                        next: &mut next,
                        exits: &mut exits,
                    },
                );
            }
            pending = next.finish();
        }
        for assembled in pending {
            let validated = if let Some(pipe) = assembled.pipe {
                super::kinds::validate_parameter(
                    assembled.state,
                    pipe,
                    semantics.parameter(arguments.len()),
                    ArgumentForm::Evaluated,
                )
            } else {
                normal(assembled.state, Value::nil())
            };
            for exit in validated {
                match exit.flow {
                    Flow::Normal(normal) => {
                        let mut operands = assembled.values.clone();
                        if count > arguments.len() {
                            operands.push(Operand {
                                value: normal.value,
                                site: site as u64,
                                form: ArgumentForm::Evaluated,
                                local_validity: None,
                            });
                        }
                        for operand in &mut operands {
                            operand.value = exit.state.consumed(&operand.value);
                        }
                        exits.extend(
                            self.complete(
                                Invocation {
                                    callee: consumed_callee(&callee, &exit.state),
                                    operands,
                                    site: site as u64,
                                },
                                exit.state,
                            )
                            .into_exits(),
                        );
                    }
                    flow => exits.push(Exit {
                        state: exit.state,
                        flow,
                    }),
                }
            }
        }
        exits.finish()
    }
    fn assemble_argument(
        &self,
        expression: &TemplateExpr,
        assembled: Assembled,
        expected: Option<GoType>,
        site: usize,
        buffers: &mut ArgumentAssembly<'_>,
    ) {
        let local_validity = expression_local_validity(expression, &assembled.state);
        for exit in self.expression(expression, assembled.state, site) {
            match exit.flow {
                Flow::Normal(normal) => {
                    let value = match contextual_literal(expression, expected) {
                        Ok(Some(value)) => value,
                        Ok(None) => normal.value,
                        Err(reason) => {
                            buffers.exits.push(Exit {
                                state: exit.state,
                                flow: Flow::Abort(reason),
                            });
                            continue;
                        }
                    };
                    for validated in super::kinds::validate_parameter(
                        exit.state,
                        value,
                        expected,
                        argument_form(expression),
                    ) {
                        match validated.flow {
                            Flow::Normal(normal) => {
                                let mut values = assembled.values.clone();
                                values.push(Operand {
                                    value: normal.value,
                                    site: site as u64,
                                    form: argument_form(expression),
                                    local_validity: local_validity.clone(),
                                });
                                buffers.next.push(Assembled {
                                    state: validated.state,
                                    values,
                                    pipe: assembled.pipe.clone(),
                                });
                            }
                            Flow::Abort(reason) => buffers.exits.push(Exit {
                                state: validated.state,
                                flow: Flow::Abort(reason),
                            }),
                            Flow::Break(loop_id) => buffers.exits.push(Exit {
                                state: validated.state,
                                flow: Flow::Break(loop_id),
                            }),
                            Flow::Continue(loop_id) => buffers.exits.push(Exit {
                                state: validated.state,
                                flow: Flow::Continue(loop_id),
                            }),
                        }
                    }
                }
                flow => buffers.exits.push(Exit {
                    state: exit.state,
                    flow,
                }),
            }
        }
    }

    fn short_circuit(
        &self,
        function: &str,
        arguments: &[TemplateExpr],
        pipe: Option<&Value>,
        state: State,
        site: usize,
    ) -> Vec<Exit> {
        let mut pending = vec![state];
        let mut result = super::ExitBuffer::default();
        for (index, expression) in arguments.iter().enumerate() {
            let mut next = super::StateBuffer::default();
            for state in pending {
                for exit in self.expression(expression, state, site) {
                    match exit.flow {
                        Flow::Normal(normal) => {
                            if index + 1 == arguments.len() && pipe.is_none() {
                                result.extend(super::eval::normal(exit.state, normal.value));
                                continue;
                            }
                            let test = exit.state.test(&normal.value);
                            for taken in [true, false] {
                                if (taken && test.when_true == Predicate::False
                                    || !taken && test.when_false == Predicate::False)
                                    && test.coverage == Coverage::Exact
                                {
                                    continue;
                                }
                                let state = exit.state.fork(Rc::clone(&test), taken);
                                if state.path_is_infeasible() {
                                    continue;
                                }
                                if taken == (function == "or") {
                                    result.extend(super::eval::normal(state, normal.value.clone()));
                                } else {
                                    next.push(state);
                                }
                            }
                        }
                        flow => result.push(Exit {
                            state: exit.state,
                            flow,
                        }),
                    }
                }
            }
            pending = next.finish();
        }
        for state in pending {
            result.extend(normal(state, pipe.cloned().unwrap_or_else(Value::nil)));
        }
        result.finish()
    }
    #[tracing::instrument(skip_all)]
    pub(super) fn complete(&self, invocation: Invocation, state: State) -> CallOutcome {
        let mut remaining = super::MAX_SCALAR_DISPATCH_STATES;
        if matches!(
            invocation.callee.function_name(),
            Some("include" | "template" | "tpl")
        ) {
            if invocation.callee.function_name() == Some("tpl")
                && let Some(program) = invocation.operands.first()
                && super::text_actions::renders_verbatim(&program.value, &state)
            {
                let text = program.value.clone();
                return Self::complete_executed(
                    invocation,
                    Execution {
                        exits: normal(state, text),
                    },
                    true,
                );
            }
            return CallOutcome {
                execution: Execution {
                    exits: self.helper_alternatives(invocation, state, &mut remaining),
                },
            };
        }
        let values_fallback_source = values_fallback_source(&invocation, &state);
        let exits = if transfers_values(&invocation) {
            let mut state = state;
            // Each operand has one truth query across mutually exclusive value cases.
            // Different operands and invocations retain independent fallback choices.
            let mut queries = std::collections::BTreeMap::new();
            let plan = transfer_values(&invocation, &mut state, &mut remaining, &mut queries);
            finish_value_plan(plan, state)
        } else if matches!(
            invocation.callee.function_name(),
            Some("eq" | "ne" | "list" | "tuple" | "splitList" | "fail")
        ) {
            Self::transfer_invocation(&invocation, state, false, &mut remaining)
        } else {
            // A full binary split over `L` leaf combinations visits `2 * L - 1` states; keep
            // merges up to a quarter of `MAX_SCALAR_DISPATCH_STATES` split (leaving headroom
            // for `transfer_invocation` forks) and defer larger Cartesian products to
            // `merge_select_into`.
            let merge_split_limit = super::MAX_SCALAR_DISPATCH_STATES / 4;
            let skip_merge_sources = matches!(
                invocation.callee.function_name(),
                Some("merge" | "mustMerge" | "mergeOverwrite" | "mustMergeOverwrite")
            ) && merge_operands_leaf_product(
                &invocation.operands,
                &state,
                merge_split_limit + 1,
            ) > merge_split_limit;
            Self::transfer_alternatives(&invocation, state, skip_merge_sources, &mut remaining)
        };
        CompletedExecution {
            invocation,
            execution: Execution { exits },
            reconverge_helper: false,
            values_fallback_source,
        }
        .finish()
    }
    /// Completes a call whose exits are already executed (a helper body, a short-circuit form).
    #[tracing::instrument(skip_all, name = "complete")]
    pub(super) fn complete_executed(
        invocation: Invocation,
        execution: Execution,
        reconverge_helper: bool,
    ) -> CallOutcome {
        CompletedExecution {
            invocation,
            execution,
            reconverge_helper,
            values_fallback_source: None,
        }
        .finish()
    }

    fn helper_alternatives(
        &self,
        mut invocation: Invocation,
        state: State,
        remaining: &mut usize,
    ) -> Vec<Exit> {
        if *remaining > 0 {
            *remaining -= 1;
            if let Some(operand) = invocation.operands.first_mut() {
                operand.value = state.consumed(&operand.value);
                if let ValueNode::Select {
                    decision,
                    yes: _,
                    no: _,
                } = operand.value.node.as_ref()
                {
                    let decision = Rc::clone(decision);
                    let mut exits = super::ExitBuffer::default();
                    for taken in [true, false] {
                        let branch = state.fork(Rc::clone(&decision), taken);
                        if !branch.path_is_infeasible() {
                            exits.extend(self.helper_alternatives(
                                invocation.clone(),
                                branch,
                                remaining,
                            ));
                        }
                    }
                    return exits.finish();
                }
            }
        }
        self.helper(invocation, state).into_exits()
    }
    fn widen_exhausted_transfer_alternatives(
        invocation: &Invocation,
        mut state: State,
    ) -> Vec<Exit> {
        let mut arguments: Vec<Value> = invocation
            .operands
            .iter()
            .map(|operand| operand.value.clone())
            .collect();
        if let Callee::Method {
            receiver,
            descriptor: _,
        } = &invocation.callee
        {
            arguments.push(receiver.clone());
        }
        let lost = lost!(flat CallAlternatives, ExecutionAlternatives);
        if matches!(
            invocation.callee.function_name(),
            Some("merge" | "mustMerge" | "mergeOverwrite" | "mustMergeOverwrite")
        ) {
            let value = super::operations::widen_merge_destination(&arguments, &mut state, lost);
            return normal(state, value);
        }
        let influences = super::operations::inputs(&arguments, &state);
        if matches!(
            invocation.callee.function_name(),
            Some("deepCopy" | "mustDeepCopy")
        ) {
            return normal(state, Value::influenced(influences, lost));
        }
        match &invocation.callee {
            Callee::Function(function) => match function_semantics(function).heap_effect {
                crate::function_semantics::HeapEffect::ReadOnly => {}
                crate::function_semantics::HeapEffect::Operands
                | crate::function_semantics::HeapEffect::Unknown => {
                    super::operations::widen_operands(&arguments, &mut state, lost);
                }
            },
            Callee::Method {
                receiver: _,
                descriptor: crate::function_semantics::Method::Foreign(_),
            } => {
                super::operations::widen_operands(&arguments, &mut state, lost);
            }
            Callee::Method {
                receiver,
                descriptor: crate::function_semantics::Method::SemverRewrite(_),
            } => {
                super::operations::widen_operands(&arguments, &mut state, lost);
                super::hosts::rewrite_receiver(receiver, &arguments, &mut state);
            }
            Callee::Method {
                receiver: _,
                descriptor:
                    crate::function_semantics::Method::ValuesAsMap
                    | crate::function_semantics::Method::ValuesTable
                    | crate::function_semantics::Method::ValuesYaml
                    | crate::function_semantics::Method::FilesGet
                    | crate::function_semantics::Method::FilesGetBytes
                    | crate::function_semantics::Method::FilesGlob
                    | crate::function_semantics::Method::FilesLines
                    | crate::function_semantics::Method::FilesAsConfig
                    | crate::function_semantics::Method::FilesAsSecrets
                    | crate::function_semantics::Method::ApiVersionsHas
                    | crate::function_semantics::Method::KubeVersionGitVersion
                    | crate::function_semantics::Method::KubeVersionString,
            } => {}
        }
        normal(
            state,
            super::heap::unknown_member(&arguments, influences, lost),
        )
    }

    fn transfer_alternatives(
        invocation: &Invocation,
        state: State,
        skip_merge_sources: bool,
        remaining: &mut usize,
    ) -> Vec<Exit> {
        if *remaining == 0 {
            return Self::widen_exhausted_transfer_alternatives(invocation, state);
        }
        *remaining -= 1;
        let function_name = invocation.callee.function_name();
        let mut opaque = Vec::new();
        for (index, operand) in invocation.operands.iter().enumerate() {
            if operand_stored_verbatim(invocation, &state, index) {
                continue;
            }
            let value = state.consumed(&operand.value);
            if index >= 1 && skip_merge_sources && select_within_budget(&value, 64) {
                continue;
            }
            if index == 0 && reads_choice_whole(function_name, &value, &state) {
                continue;
            }
            if preserves_map_lookup_select(
                function_name,
                index,
                invocation.operands.len(),
                &value,
                &state,
            ) {
                continue;
            }
            if let ValueNode::Select {
                decision,
                yes,
                no: _,
            } = value.node.as_ref()
            {
                if function_name == Some("set")
                    && index == 0
                    && decision.coverage != Coverage::Exact
                    && decision.when_true == Predicate::False
                    && decision.when_false == Predicate::False
                    && let Some(map) = super::layers::writable_map_operand(&value)
                {
                    return Self::transfer_writable_receiver(
                        invocation,
                        &state,
                        decision,
                        Rc::ptr_eq(&map.node, &yes.node),
                        remaining,
                    );
                }
                if decision.is_opaque_choice() {
                    let preserves_select = match function_name {
                        Some("printf") => index >= 1,
                        Some("set") => index == 0 || index == 2,
                        Some("append" | "mustAppend" | "push" | "prepend" | "mustPrepend") => {
                            index == 0
                        }
                        Some(
                            "toString" | "print" | "println" | "splitList" | "join" | "toJson"
                            | "mustToJson" | "toPrettyJson" | "toRawJson" | "mustToRawJson"
                            | "toYaml" | "toYamlPretty" | "fromJson" | "mustFromJson" | "fromYaml"
                            | "fromJsonArray" | "fromYamlArray",
                        ) => true,
                        Some("merge" | "mustMerge" | "mergeOverwrite" | "mustMergeOverwrite") => {
                            select_within_budget(&value, 64)
                        }
                        _ => false,
                    };
                    if !preserves_select {
                        opaque.push((index, value.clone()));
                    }
                    continue;
                }
                let mut result = super::ExitBuffer::default();
                for taken in [true, false] {
                    let branch = state.fork(Rc::clone(decision), taken);
                    if !branch.path_is_infeasible() {
                        let mut selected = invocation.clone();
                        for operand in &mut selected.operands {
                            operand.value = branch.consumed(&operand.value);
                        }
                        result.extend(Self::transfer_alternatives(
                            &selected,
                            branch,
                            skip_merge_sources,
                            remaining,
                        ));
                    }
                }
                return result.finish();
            }
        }
        if opaque.is_empty() {
            return Self::transfer_invocation(invocation, state, skip_merge_sources, remaining);
        }
        let mut summarized = invocation.clone();
        for (index, value) in opaque {
            if let Some(operand) = summarized.operands.get_mut(index) {
                operand.value = summarize_opaque_operand(&value, &state);
            }
        }
        Self::transfer_invocation(&summarized, state, skip_merge_sources, remaining)
    }
    fn transfer_writable_receiver(
        invocation: &Invocation,
        state: &State,
        decision: &Rc<super::FrozenTest>,
        writable: bool,
        remaining: &mut usize,
    ) -> Vec<Exit> {
        let mut result = super::ExitBuffer::default();
        for taken in [true, false] {
            let mut branch = if taken == writable {
                state.survive(Rc::clone(decision), taken)
            } else {
                state.fork(Rc::clone(decision), taken)
            };
            if branch.path_is_infeasible() {
                continue;
            }
            let mut selected = invocation.clone();
            for operand in &mut selected.operands {
                operand.value = branch.consumed(&operand.value);
            }
            if taken == writable {
                result.extend(Self::transfer_alternatives(
                    &selected, branch, false, remaining,
                ));
            } else {
                branch.record_invocation_reads(&selected);
                result.push(Exit {
                    state: branch,
                    flow: Flow::Abort(AbortReason::Type),
                });
            }
        }
        result.finish()
    }

    #[tracing::instrument(skip_all)]
    fn transfer_invocation(
        invocation: &Invocation,
        mut state: State,
        skip_merge_sources: bool,
        remaining: &mut usize,
    ) -> Vec<Exit> {
        state.record_invocation_reads(invocation);
        let function = match &invocation.callee {
            Callee::Function(function) => function,
            Callee::Method {
                receiver: _,
                descriptor: _,
            } => {
                let plan = host_value_plan(invocation, &mut state);
                return finish_value_plan(plan, state);
            }
        };
        let function = function.as_str();
        let arguments: Vec<Value> = invocation
            .operands
            .iter()
            .map(|operand| operand.value.clone())
            .collect();
        // Complete input queries before dispatch to preserve snapshot and cache effects.
        let input_views = arguments
            .iter()
            .map(|value| state.heap.freeze(value).inputs())
            .collect::<Vec<_>>();
        let first = arguments.first().cloned().unwrap_or_else(Value::unknown);
        match function {
            "hasKey" => {
                let key = arguments.get(1).cloned().unwrap_or_else(Value::unknown);
                let Some(GuardValue::String(key)) = key.constant() else {
                    let presence = state
                        .at_symbolic_key(&first, &key, |state, key| {
                            state.field_presence(&first, key)
                        })
                        .unwrap_or_else(|lost| {
                            Value::influenced(input_views.into_iter().flatten().collect(), lost)
                        });
                    return normal(state, presence);
                };
                let presence = state.field_presence(&first, key);
                normal(state, presence)
            }
            "required" => super::kinds::required_subject(
                state,
                arguments.get(1).cloned().unwrap_or_else(Value::unknown),
                invocation
                    .operands
                    .get(1)
                    .and_then(|operand| operand.local_validity.as_ref()),
            ),
            "deepCopy" | "mustDeepCopy" => deep_copy_invocation(
                state,
                &first,
                invocation
                    .operands
                    .first()
                    .and_then(|operand| operand.local_validity.as_ref()),
            ),
            "eq" | "ne" => comparison_invocation(state, &arguments, function == "ne"),
            // It aborts whatever its message says, so the choices inside the message never divide
            // the call.
            "fail" => {
                // Adapter for ABORT3's S5 `Exit::aborted`: a `fail` under a certified partial guard
                // is a proved failure on its sufficient path, which placement alone drops.
                state.record_failure(&Predicate::True);
                vec![Exit {
                    state,
                    flow: Flow::Abort(AbortReason::Fail),
                }]
            }
            "has" | "mustHas" => membership_invocation(state, function, &arguments),
            "lt" | "le" | "gt" | "ge" => {
                super::ordering::ordering_invocation(state, function, &arguments)
            }
            _ => match super::operations::transfer(invocation, &mut state) {
                Ok(value) => {
                    let value = match function_semantics(function).success {
                        SuccessType::Fixed(kind) => stamp_success(value, kind),
                        SuccessType::Selected => value,
                    };
                    normal(state, value)
                }
                Err(TransferDemand::Abort(reason)) => vec![Exit {
                    state,
                    flow: Flow::Abort(reason),
                }],
                Err(TransferDemand::Choice(decision)) => Self::fork_transfer_demand(
                    invocation,
                    &state,
                    &decision,
                    false,
                    skip_merge_sources,
                    remaining,
                ),
                Err(TransferDemand::Survival(decision)) => Self::fork_transfer_demand(
                    invocation,
                    &state,
                    &decision,
                    true,
                    skip_merge_sources,
                    remaining,
                ),
            },
        }
    }

    fn fork_transfer_demand(
        invocation: &Invocation,
        state: &State,
        decision: &Rc<super::FrozenTest>,
        survive_true: bool,
        skip_merge_sources: bool,
        remaining: &mut usize,
    ) -> Vec<Exit> {
        let mut exits = super::ExitBuffer::default();
        for taken in [true, false] {
            let branch = if survive_true && taken {
                state.survive(Rc::clone(decision), true)
            } else {
                state.fork(Rc::clone(decision), taken)
            };
            if !branch.path_is_infeasible() {
                exits.extend(Self::transfer_alternatives(
                    invocation,
                    branch,
                    skip_merge_sources,
                    remaining,
                ));
            }
        }
        exits.finish()
    }
}
fn value_leaf(
    invocation: &Invocation,
    state: &mut State,
    queries: &mut std::collections::BTreeMap<usize, Option<Rc<super::FrozenTest>>>,
) -> Result<Value, TransferDemand> {
    state.record_invocation_reads(invocation);
    let Callee::Function(function) = &invocation.callee else {
        return Ok(Value::unknown());
    };
    let arguments: Vec<_> = invocation
        .operands
        .iter()
        .map(|operand| operand.value.clone())
        .collect();
    let first = arguments.first().cloned().unwrap_or_else(Value::unknown);
    let value = match function.as_str() {
        "kindIs" | "typeIs" | "typeIsLike" | "kindOf" | "typeOf" => {
            super::kinds::descriptor(state, function, &arguments)
        }
        "not" | "empty" => Value::select(
            state.test_with_unknown(&first, queries.entry(0).or_default()),
            Value::literal(GuardValue::Bool(false)),
            Value::literal(GuardValue::Bool(true)),
        ),
        "default" => {
            let given = arguments.get(1).unwrap_or(&first);
            state.join_local_values(
                state.test_with_unknown(given, queries.entry(1).or_default()),
                given,
                &first,
            )
        }
        "coalesce" => {
            let mut result = Value::nil();
            for (index, argument) in arguments.iter().enumerate().rev() {
                result = state.join_local_values(
                    state.test_with_unknown(argument, queries.entry(index).or_default()),
                    argument,
                    &result,
                );
            }
            result
        }
        "ternary" => {
            let condition = arguments.get(2).cloned().unwrap_or_else(Value::unknown);
            Value::select(
                state.test_with_unknown(&condition, queries.entry(2).or_default()),
                first,
                arguments.get(1).cloned().unwrap_or_else(Value::unknown),
            )
        }
        _ => super::operations::transfer(invocation, state)?,
    };
    Ok(match function_semantics(function).success {
        SuccessType::Fixed(kind) => stamp_success(value, kind),
        SuccessType::Selected => value,
    })
}

fn preserves_map_lookup_select(
    function: Option<&str>,
    index: usize,
    operand_count: usize,
    value: &Value,
    state: &State,
) -> bool {
    if !matches!(
        value.node.as_ref(),
        ValueNode::Select {
            decision: _,
            yes: _,
            no: _,
        }
    ) || !select_within_budget(value, 64)
    {
        return false;
    }
    match function {
        Some("get" | "hasKey") => index == 0,
        Some("dig") => {
            operand_count >= 3
                && index + 1 == operand_count
                && state.heap.freeze(value).go_type() == GoType::Map
        }
        _ => false,
    }
}

fn operand_stored_verbatim(invocation: &Invocation, state: &State, index: usize) -> bool {
    match invocation.callee.function_name() {
        Some("dict") => index % 2 == 1,
        Some("append" | "mustAppend" | "push" | "prepend" | "mustPrepend") => index == 1,
        Some("set") => index == 2 && state.values_install(invocation).is_none(),
        _ => false,
    }
}

/// Whether a transfer keeps the choice of its first operand inside its result, so that splitting
/// the call gains nothing: `omit` answers per member, and a list edit names items only where every
/// alternative of the list does.
fn reads_choice_whole(function: Option<&str>, value: &Value, state: &State) -> bool {
    match function {
        Some("omit") => true,
        Some("append" | "mustAppend" | "push" | "prepend" | "mustPrepend") => {
            !every_alternative_names_items(value, state, &mut 64)
        }
        _ => false,
    }
}

/// Whether every alternative of `value` is a list whose items are known one by one.
fn every_alternative_names_items(value: &Value, state: &State, budget: &mut usize) -> bool {
    let Some(next) = budget.checked_sub(1) else {
        return false;
    };
    *budget = next;
    match value.node.as_ref() {
        ValueNode::Select {
            decision: _,
            yes,
            no,
        } => {
            every_alternative_names_items(yes, state, budget)
                && every_alternative_names_items(no, state, budget)
        }
        ValueNode::Leaf(_) => super::operations::sequence_items(value, state).is_some(),
    }
}

fn merge_operands_leaf_product(operands: &[super::Operand], state: &State, limit: usize) -> usize {
    let mut product = 1_usize;
    for operand in operands {
        let value = state.consumed(&operand.value);
        let mut leaves = 0_usize;
        let mut stack = vec![&value];
        while let Some(current) = stack.pop() {
            match current.node.as_ref() {
                ValueNode::Select { decision, yes, no } if !decision.is_opaque_choice() => {
                    stack.push(yes);
                    stack.push(no);
                }
                ValueNode::Select {
                    decision: _,
                    yes: _,
                    no: _,
                }
                | ValueNode::Leaf(_) => {
                    leaves += 1;
                    if product.saturating_mul(leaves) >= limit {
                        return limit;
                    }
                }
            }
        }
        product = product.saturating_mul(leaves.max(1));
        if product >= limit {
            return limit;
        }
    }
    product
}

fn select_within_budget(value: &Value, mut budget: usize) -> bool {
    let mut stack = vec![value];
    while let Some(current) = stack.pop() {
        let Some(next) = budget.checked_sub(1) else {
            return false;
        };
        budget = next;
        if let ValueNode::Select {
            decision: _,
            yes,
            no,
        } = current.node.as_ref()
        {
            stack.push(yes);
            stack.push(no);
        }
    }
    true
}

fn summarize_opaque_operand(value: &Value, state: &State) -> Value {
    let summary = super::heap::unknown_member(
        std::slice::from_ref(value),
        state.heap.freeze(value).inputs(),
        lost!(flat Selector),
    );
    if let ValueNode::Leaf(Leaf {
        datum:
            Datum::Unknown(super::UnknownValue {
                types: _,
                aliases: super::Reach::Bounded(reach),
            }),
        origin: _,
    }) = summary.node.as_ref()
        && reach.objects.len() <= 8
        && let Some(strings) = super::string_contents::StringContents::of(value, state)
    {
        return Rc::new(strings).describe(summary, &state.heap);
    }
    summary
}

fn constant_value_test(state: &State, value: bool) -> Rc<super::FrozenTest> {
    state.heap.arena.decision(
        if value {
            Predicate::True
        } else {
            Predicate::False
        },
        if value {
            Predicate::False
        } else {
            Predicate::True
        },
        Coverage::Exact,
    )
}

fn consumed_callee(callee: &Callee, state: &State) -> Callee {
    match callee {
        Callee::Function(name) => Callee::Function(name.clone()),
        Callee::Method {
            receiver,
            descriptor,
        } => Callee::Method {
            receiver: state.consumed(receiver),
            descriptor: descriptor.clone(),
        },
    }
}

fn host_value_plan(invocation: &Invocation, state: &mut State) -> ValuePlan {
    ValuePlan {
        value: super::hosts::transfer(invocation, state),
        normal: constant_value_test(state, true),
        failures: std::collections::BTreeMap::default(),
    }
}

fn transfer_values(
    invocation: &Invocation,
    state: &mut State,
    remaining: &mut usize,
    queries: &mut std::collections::BTreeMap<usize, Option<Rc<super::FrozenTest>>>,
) -> ValuePlan {
    if *remaining == 0 {
        state.record_invocation_reads(invocation);
        let mut values: Vec<_> = invocation
            .operands
            .iter()
            .map(|operand| operand.value.clone())
            .collect();
        match &invocation.callee {
            Callee::Function(_) => {}
            Callee::Method {
                receiver,
                descriptor: _,
            } => values.push(receiver.clone()),
        }
        return ValuePlan {
            value: Value::influenced(
                super::operations::inputs(&values, state),
                lost!(flat HostMethod, ExecutionAlternatives),
            ),
            normal: constant_value_test(state, true),
            failures: std::collections::BTreeMap::default(),
        };
    }
    *remaining -= 1;
    let receiver = match &invocation.callee {
        Callee::Function(_) => None,
        Callee::Method {
            receiver,
            descriptor: _,
        } => Some(receiver),
    };
    let function = invocation.callee.function_name();
    for (index, value) in receiver
        .into_iter()
        .chain(invocation.operands.iter().map(|operand| &operand.value))
        .enumerate()
    {
        // The default is returned as supplied. Only its primary drives the test.
        if index == 0 && function == Some("default") {
            continue;
        }
        if let ValueNode::Select {
            decision,
            yes: _,
            no: _,
        } = value.node.as_ref()
        {
            if function == Some("coalesce")
                || super::operations::preserves_selected_text(invocation, state)
            {
                break;
            }
            return lift_value_choice(invocation, state, remaining, queries, decision);
        }
    }
    if matches!(
        &invocation.callee,
        Callee::Method {
            receiver: _,
            descriptor: _
        }
    ) {
        state.record_invocation_reads(invocation);
        return host_value_plan(invocation, state);
    }
    match value_leaf(invocation, state, queries) {
        Ok(value) => ValuePlan {
            value,
            normal: constant_value_test(state, true),
            failures: std::collections::BTreeMap::default(),
        },
        Err(TransferDemand::Choice(decision) | TransferDemand::Survival(decision)) => {
            lift_value_choice(invocation, state, remaining, queries, &decision)
        }
        // An aborting call yields no value: nothing flows from it.
        Err(TransferDemand::Abort(reason)) => ValuePlan {
            value: super::heap::unknown_member(
                &[],
                std::collections::BTreeSet::new(),
                lost!(flat HostMethod),
            ),
            normal: constant_value_test(state, false),
            failures: std::collections::BTreeMap::from([(
                reason,
                constant_value_test(state, true),
            )]),
        },
    }
}

fn lift_value_choice(
    invocation: &Invocation,
    state: &mut State,
    remaining: &mut usize,
    queries: &mut std::collections::BTreeMap<usize, Option<Rc<super::FrozenTest>>>,
    decision: &Rc<super::FrozenTest>,
) -> ValuePlan {
    let _lift =
        tracing::debug_span!(target: "helm_schema_ir::counters", "lift_value_choice").entered();
    let depth = state.active.len();
    let [yes, no] = [true, false].map(|taken| {
        state.active.push_branch(super::DecisionEdge {
            test: Rc::clone(decision),
            taken,
        });
        let plan = if state.path_is_infeasible() {
            ValuePlan {
                value: super::heap::unknown_member(
                    &[],
                    std::collections::BTreeSet::new(),
                    lost!(flat Selector),
                ),
                normal: constant_value_test(state, false),
                failures: std::collections::BTreeMap::default(),
            }
        } else {
            let mut invocation = invocation.clone();
            invocation.callee = consumed_callee(&invocation.callee, state);
            for operand in &mut invocation.operands {
                operand.value = state.consumed(&operand.value);
            }
            transfer_values(&invocation, state, remaining, queries)
        };
        state.active.truncate(depth);
        plan
    });
    join_value_plans(state, decision, yes, no)
}

fn join_value_plans(
    state: &mut State,
    decision: &Rc<super::FrozenTest>,
    yes: ValuePlan,
    no: ValuePlan,
) -> ValuePlan {
    let ValuePlan {
        value: yes_value,
        normal: yes_normal,
        failures: yes_failures,
    } = yes;
    let ValuePlan {
        value: no_value,
        normal: no_normal,
        failures: no_failures,
    } = no;
    let normal = state
        .heap
        .arena
        .choose_test(Rc::clone(decision), yes_normal, no_normal);
    let reasons: std::collections::BTreeSet<_> = yes_failures
        .keys()
        .chain(no_failures.keys())
        .copied()
        .collect();
    let failures = reasons
        .into_iter()
        .map(|reason| {
            let yes = yes_failures
                .get(&reason)
                .cloned()
                .unwrap_or_else(|| constant_value_test(state, false));
            let no = no_failures
                .get(&reason)
                .cloned()
                .unwrap_or_else(|| constant_value_test(state, false));
            (
                reason,
                state.heap.arena.choose_test(Rc::clone(decision), yes, no),
            )
        })
        .collect();
    let value = state.join_local_values(Rc::clone(decision), &yes_value, &no_value);
    ValuePlan {
        value,
        normal,
        failures,
    }
}

fn finish_value_plan(plan: ValuePlan, state: State) -> Vec<Exit> {
    let ValuePlan {
        value,
        normal: success,
        failures,
    } = plan;
    let known = std::cell::OnceCell::new();
    let outcome = |test: &super::FrozenTest| {
        test.constant_outcome().or_else(|| {
            known
                .get_or_init(|| state.heap.arena.path_guard(&state.active))
                .implies_test(test)
        })
    };
    if outcome(&success) == Some(true) {
        return normal(state, value);
    }
    if failures.len() == 1
        && let Some((&reason, failed)) = failures.first_key_value()
        && outcome(failed) == Some(true)
    {
        return vec![Exit {
            state,
            flow: Flow::Abort(reason),
        }];
    }
    let mut exits = Vec::new();
    if success.constant_outcome() != Some(false) {
        let branch = state.survive(success, true);
        if !branch.path_is_infeasible() {
            exits.extend(normal(branch, value));
        }
    }
    for (reason, failed) in failures {
        if failed.constant_outcome() == Some(false) {
            continue;
        }
        let branch = state.fork(failed, true);
        if !branch.path_is_infeasible() {
            exits.push(Exit {
                state: branch,
                flow: Flow::Abort(reason),
            });
        }
    }
    exits
}

struct ComparisonBudget {
    remaining: usize,
    truncated: bool,
}

struct ComparisonCase {
    active: super::path::Path,
    first: Value,
}

struct ComparisonExit {
    active: super::path::Path,
    flow: Flow,
}

/// Sprig `deepCopy` / `mustDeepCopy`: `copystructure.Copy` aborts on untyped `nil` or
/// `<no value>` (`reflect.Value.Type` on zero `Value`), while accepting typed nil maps and
/// every non-nil value.
fn deep_copy_invocation(
    state: State,
    argument: &Value,
    local_validity: Option<&super::validity::Heads>,
) -> Vec<Exit> {
    let subject = state.consumed_contents(argument);
    let failure_validity = local_validity.map(|binding_validity| {
        let path_validity = state.active.validity().cloned().unwrap_or_default();
        state
            .heap
            .arena
            .join_validity(&path_validity, binding_validity)
    });
    deep_copy_value(state, &subject, failure_validity.as_ref(), 0)
}

fn may_be_untyped_nil(value: &Value, depth: usize) -> bool {
    if depth > 8 {
        return false;
    }
    match value.node.as_ref() {
        ValueNode::Leaf(Leaf {
            datum:
                Datum::Scalar {
                    go_type: super::ScalarType::Nil | super::ScalarType::Invalid,
                    content: _,
                }
                | Datum::Unknown(super::UnknownValue {
                    types:
                        super::TypeCoverage::Scalar(super::ScalarType::Nil | super::ScalarType::Invalid),
                    aliases: _,
                }),
            origin: _,
        }) => true,
        ValueNode::Leaf(Leaf {
            datum:
                Datum::Unknown(super::UnknownValue {
                    types: super::TypeCoverage::Unresolved | super::TypeCoverage::InputNonMap,
                    aliases: _,
                }),
            origin,
        }) => origin
            .identity
            .as_ref()
            .is_some_and(|path| path.segments().next().is_some()),
        ValueNode::Select {
            decision: _,
            yes,
            no,
        } => may_be_untyped_nil(yes, depth + 1) || may_be_untyped_nil(no, depth + 1),
        ValueNode::Leaf(_) => false,
    }
}

fn deep_copy_value(
    mut state: State,
    subject: &Value,
    failure_validity: Option<&super::validity::Heads>,
    depth: usize,
) -> Vec<Exit> {
    if !may_be_untyped_nil(subject, 0) {
        let copied = super::operations::deep_copy(subject, &mut state);
        return normal(state, copied);
    }
    let abort = |mut branch: State| -> Exit {
        branch.record_failure_under(&Predicate::True, failure_validity);
        Exit {
            state: branch,
            flow: Flow::Abort(AbortReason::Type),
        }
    };
    match subject.node.as_ref() {
        ValueNode::Select { decision, yes, no } if depth < 8 => {
            let known = state.heap.arena.path_guard(&state.active);
            match decision
                .constant_outcome()
                .or_else(|| known.implies_test(decision))
            {
                Some(true) => deep_copy_value(state, yes, failure_validity, depth + 1),
                Some(false) => deep_copy_value(state, no, failure_validity, depth + 1),
                None => {
                    let mut exits = Vec::new();
                    let yes_branch = state.fork(Rc::clone(decision), true);
                    if !yes_branch.path_is_infeasible() {
                        exits.extend(deep_copy_value(
                            yes_branch,
                            yes,
                            failure_validity,
                            depth + 1,
                        ));
                    }
                    let no_branch = state.survive(Rc::clone(decision), false);
                    if !no_branch.path_is_infeasible() {
                        exits.extend(deep_copy_value(no_branch, no, failure_validity, depth + 1));
                    }
                    exits
                }
            }
        }
        ValueNode::Leaf(Leaf {
            datum:
                Datum::Scalar {
                    go_type: super::ScalarType::Nil | super::ScalarType::Invalid,
                    content: _,
                }
                | Datum::Unknown(super::UnknownValue {
                    types:
                        super::TypeCoverage::Scalar(super::ScalarType::Nil | super::ScalarType::Invalid),
                    aliases: _,
                }),
            origin: _,
        }) => vec![abort(state)],
        ValueNode::Leaf(Leaf {
            datum:
                Datum::Unknown(super::UnknownValue {
                    types: super::TypeCoverage::Unresolved | super::TypeCoverage::InputNonMap,
                    aliases: _,
                }),
            origin,
        }) if let Some(path) = origin
            .identity
            .as_ref()
            .filter(|path| path.segments().next().is_some()) =>
        {
            deep_copy_input_leaf(state, subject, path, failure_validity)
        }
        ValueNode::Leaf(_) | ValueNode::Select { .. } => {
            let copied = super::operations::deep_copy(subject, &mut state);
            normal(state, copied)
        }
    }
}

fn deep_copy_input_leaf(
    mut state: State,
    subject: &Value,
    path: &helm_schema_core::ValuesPath,
    failure_validity: Option<&super::validity::Heads>,
) -> Vec<Exit> {
    let nil = if path
        .segments()
        .any(helm_schema_core::Segment::is_each_member)
    {
        Predicate::from(helm_schema_core::Guard::Eq {
            path: path.clone(),
            value: helm_schema_core::GuardValue::Null,
        })
    } else {
        super::kinds::input_nil_predicate(path)
    };
    let decision = state
        .heap
        .arena
        .decision(nil.clone(), nil.negated(), super::Coverage::Exact);
    let known = state.heap.arena.path_guard(&state.active);
    let abort = |mut branch: State| -> Exit {
        branch.record_failure_under(&Predicate::True, failure_validity);
        Exit {
            state: branch,
            flow: Flow::Abort(AbortReason::Type),
        }
    };
    match decision
        .constant_outcome()
        .or_else(|| known.implies_test(&decision))
    {
        Some(true) => vec![abort(state)],
        Some(false) => {
            let copied = super::operations::deep_copy(subject, &mut state);
            normal(state, copied)
        }
        None => {
            let mut exits = Vec::new();
            let aborted = state.fork(Rc::clone(&decision), true);
            if !aborted.path_is_infeasible() {
                exits.push(abort(aborted));
            }
            let mut survived = state.survive(decision, false);
            if !survived.path_is_infeasible() {
                let copied = super::operations::deep_copy(subject, &mut survived);
                exits.extend(normal(survived, copied));
            }
            exits
        }
    }
}

/// Sprig `has`/`mustHas`: `reflect.DeepEqual` membership of the needle in a slice haystack.
///
/// A nil haystack follows the catalog's nil behavior, and any other haystack aborts. Template
/// integer literals never equal a loaded number, and float literals depend on the values
/// transport, so those members stay unknown rather than become equality atoms.
fn membership_invocation(mut state: State, function: &str, arguments: &[Value]) -> Vec<Exit> {
    use crate::function_semantics::NilBehavior;
    let [needle, haystack] = arguments else {
        return vec![Exit {
            state,
            flow: Flow::Abort(AbortReason::Arity),
        }];
    };
    let needle = state.consumed(needle);
    let haystack = state.consumed(haystack);
    state.record_requirement(
        &haystack,
        &Predicate::True,
        super::query::RequirementKind::NullableSliceArgument,
    );
    let unknown = || {
        stamp_success(
            Value::influenced(
                super::operations::inputs(&[needle.clone(), haystack.clone()], &state),
                lost!(flat Comparison),
            ),
            GoType::Bool,
        )
    };
    match state.heap.freeze(&haystack).go_type() {
        GoType::Nil => match function_semantics(function).nil_behavior {
            NilBehavior::Tolerates => normal(state, Value::literal(GuardValue::Bool(false))),
            NilBehavior::AlwaysAborts | NilBehavior::DirectAccessAborts => {
                if haystack.is_invalid() || haystack.identity().is_none() {
                    state.record_failure(&Predicate::True);
                }
                vec![Exit {
                    state,
                    flow: Flow::Abort(AbortReason::Type),
                }]
            }
        },
        GoType::Slice => {
            let value = super::operations::sequence_items(&haystack, &state).map_or_else(
                unknown,
                |items| {
                    let mut result = Value::literal(GuardValue::Bool(false));
                    for item in &items {
                        let member = deep_equal(&state, &needle, item)
                            .unwrap_or_else(|| unknown_comparison(&state, &needle, item));
                        let decision = state.test(&result);
                        result =
                            Value::select(decision, Value::literal(GuardValue::Bool(true)), member);
                    }
                    result
                },
            );
            normal(state, value)
        }
        GoType::Bool
        | GoType::String
        | GoType::Int
        | GoType::Int64
        | GoType::Uint64
        | GoType::Float64
        | GoType::Map => {
            if haystack.is_invalid() || haystack.identity().is_none() {
                state.record_failure(&Predicate::True);
            }
            vec![Exit {
                state,
                flow: Flow::Abort(AbortReason::Type),
            }]
        }
        GoType::Unknown => {
            let Some(path) = haystack.identity() else {
                let result = unknown();
                return normal(state, result);
            };
            let value = match needle.constant() {
                Some(literal @ (GuardValue::String(_) | GuardValue::Bool(_))) => {
                    equality_predicate(
                        &state,
                        Guard::ContainsEquals {
                            path: path.clone(),
                            value: literal.clone(),
                        }
                        .into(),
                        false,
                    )
                }
                Some(GuardValue::Null | GuardValue::Int(_) | GuardValue::Float(_)) | None => {
                    unknown()
                }
            };
            let accepted = Predicate::Or(vec![
                super::kinds::input_nil_predicate(path),
                Predicate::from(Guard::TypeIs {
                    path: path.clone(),
                    schema_type: "array".to_owned(),
                }),
            ])
            .normalize_boolean();
            super::kinds::validate_type_predicate(state, value, accepted)
        }
    }
}

/// `reflect.DeepEqual` of a needle and one constant member, when it is exact in every transport.
///
/// A string member equals exactly the string needles spelling it, so a needle derived through
/// executed text transforms (quoting, printing, trimming) lifts that one-word language to its
/// inputs.
pub(super) fn deep_equal(state: &State, needle: &Value, item: &Value) -> Option<Value> {
    let frozen = state.heap.freeze(item);
    let item_type = frozen.go_type();
    let needle_type = state.heap.freeze(needle).go_type();
    if item_type != GoType::Unknown && needle_type != GoType::Unknown && needle_type != item_type {
        return Some(Value::literal(GuardValue::Bool(false)));
    }
    let literal = &match item.constant() {
        Some(literal) => literal.clone(),
        // Distinct Go types can print the same text while comparing unequal.
        None if item_type == GoType::String => GuardValue::String(frozen.exact_text()?),
        None => return None,
    };
    if let Some(constant) = needle.constant() {
        let equal = needle_type == item_type
            && match (constant, literal) {
                (GuardValue::Float(left), GuardValue::Float(right)) => {
                    // `reflect.DeepEqual` compares float64 with `==`: NaN differs, -0 equals 0.
                    left.parse::<f64>()
                        .ok()?
                        .partial_cmp(&right.parse::<f64>().ok()?)
                        == Some(std::cmp::Ordering::Equal)
                }
                (left, right) => left == right,
            };
        return Some(Value::literal(GuardValue::Bool(equal)));
    }
    let Some(path) = needle.identity() else {
        return match (item_type, literal) {
            (GoType::String, GuardValue::String(_)) => text_equality(state, needle, item, false),
            _ => None,
        };
    };
    if needle_type != GoType::Unknown {
        return None;
    }
    let predicate = match (item_type, literal) {
        (GoType::Nil, _) | (_, GuardValue::Null) => super::kinds::input_nil_predicate(path),
        (GoType::String | GoType::Bool, GuardValue::String(_) | GuardValue::Bool(_)) => {
            Predicate::from(Guard::Eq {
                path: path.clone(),
                value: literal.clone(),
            })
        }
        // Loaded numbers are float64 or int64, never a template's int.
        (GoType::Int, GuardValue::Int(_)) => Predicate::False,
        _ => return None,
    };
    Some(equality_predicate(state, predicate, false))
}

fn comparison_invocation(mut state: State, arguments: &[Value], negated: bool) -> Vec<Exit> {
    if arguments.len() < 2 {
        return vec![Exit {
            state,
            flow: Flow::Abort(AbortReason::Arity),
        }];
    }
    let arguments: Vec<_> = arguments
        .iter()
        .map(|value| state.consumed(value))
        .collect();
    let first = arguments.first().cloned().unwrap_or_else(Value::unknown);
    let mut budget = ComparisonBudget {
        remaining: super::MAX_SCALAR_DISPATCH_STATES,
        truncated: false,
    };
    // Keep hypothetical loader paths local; the caller's original decisions survive every return.
    let caller_active = std::mem::take(&mut state.active);
    let accepted = comparison_success(&mut state, &first, &arguments, negated, &mut budget);
    state.active = caller_active;
    let Some(accepted) = accepted else {
        tracing::debug!(reason = ?super::BoundReason::ExecutionAlternatives, "widen comparison dispatch");
        let value = unknown_comparison_arguments(&state, &arguments);
        return normal(state, value);
    };
    state.record_requirement(
        &Value::nil(),
        &accepted.clone().negated(),
        super::query::RequirementKind::ComparisonFailure,
    );
    if accepted == Predicate::False {
        return super::kinds::validate_type_predicate(state, Value::nil(), accepted);
    }
    let value = comparison_result(&mut state, &arguments, negated, &mut budget);
    super::kinds::validate_type_predicate(state, value, accepted)
}

#[tracing::instrument(skip_all)]
fn comparison_success(
    state: &mut State,
    first: &Value,
    arguments: &[Value],
    negated: bool,
    budget: &mut ComparisonBudget,
) -> Option<Predicate> {
    if let Some(accepted) = binary_comparison_acceptance(state, first, arguments) {
        return Some(accepted);
    }
    comparison_success_explored(state, first, arguments, negated, budget)
}

fn binary_comparison_acceptance(
    state: &State,
    first: &Value,
    arguments: &[Value],
) -> Option<Predicate> {
    let [_, right] = arguments else {
        return None;
    };
    let left_type = state.heap.freeze(first).go_type();
    let right_type = state.heap.freeze(right).go_type();
    if left_type == GoType::Unknown && right_type == GoType::Unknown {
        return None;
    }
    if matches!(
        first.node.as_ref(),
        ValueNode::Leaf(Leaf {
            datum: _,
            origin: _
        })
    ) && matches!(
        right.node.as_ref(),
        ValueNode::Leaf(Leaf {
            datum: _,
            origin: _
        })
    ) {
        // A typed counterpart fixes the raw input's compatible loader domain.
        return Some(comparison_acceptance(state, first, right).unwrap_or(Predicate::True));
    }
    if left_type == GoType::Nil || right_type == GoType::Nil {
        return Some(Predicate::True);
    }
    // Uniform scalar alternatives cannot fail comparison; container nilness still needs dispatch.
    if !matches!(left_type, GoType::Map | GoType::Slice | GoType::Unknown)
        && !matches!(right_type, GoType::Map | GoType::Slice | GoType::Unknown)
        && (left_type == right_type || integer_type(left_type) && integer_type(right_type))
    {
        return Some(Predicate::True);
    }
    None
}

fn comparison_success_explored(
    state: &mut State,
    first: &Value,
    arguments: &[Value],
    negated: bool,
    budget: &mut ComparisonBudget,
) -> Option<Predicate> {
    let cases = first_comparison_cases(state, first, budget);
    if budget.truncated {
        return None;
    }
    let exits = comparison_walk(state, cases, arguments, negated, budget)?;
    if exits
        .iter()
        .all(|exit| super::output::flow_may_continue(&exit.flow, &exit.active))
    {
        return Some(Predicate::True);
    }
    let mut success = Vec::new();
    for exit in exits {
        if super::output::flow_may_continue(&exit.flow, &exit.active) {
            state.active = exit.active;
            success.push(state.feasible_path_predicate());
        }
    }
    Some(Predicate::Or(success).normalize_boolean())
}

fn first_comparison_cases(
    state: &mut State,
    first: &Value,
    budget: &mut ComparisonBudget,
) -> Vec<ComparisonCase> {
    if budget.remaining == 0 {
        budget.truncated = true;
        return Vec::new();
    }
    budget.remaining -= 1;
    let first = state.consumed(first);
    if let ValueNode::Select {
        decision,
        yes: _,
        no: _,
    } = first.node.as_ref()
    {
        let mut cases = Vec::new();
        let depth = state.active.len();
        for taken in [true, false] {
            comparison_push(state, Rc::clone(decision), taken);
            if !state.path_is_infeasible() {
                cases.extend(first_comparison_cases(
                    state,
                    &first.under(decision, taken),
                    budget,
                ));
            }
            state.active.truncate(depth);
        }
        return cases;
    }
    // Overlapping domains describe feasible loaders; none is published as a proven raw type.
    if let Some(alternatives) = super::kinds::input_type_alternatives(&first) {
        let mut cases = Vec::new();
        for alternative in alternatives {
            if budget.remaining == 0 {
                budget.truncated = true;
                break;
            }
            budget.remaining -= 1;
            let decision = state.heap.arena.decision(
                alternative.condition.clone(),
                alternative.condition.negated(),
                Coverage::Exact,
            );
            let mut active = state.active.clone();
            if decision.constant_outcome() != Some(true) {
                active.push_branch(super::DecisionEdge {
                    test: decision,
                    taken: true,
                });
            }
            cases.push(ComparisonCase {
                active,
                first: alternative.value,
            });
        }
        cases
    } else {
        vec![ComparisonCase {
            active: state.active.clone(),
            first,
        }]
    }
}

fn comparison_walk(
    state: &mut State,
    cases: Vec<ComparisonCase>,
    arguments: &[Value],
    negated: bool,
    budget: &mut ComparisonBudget,
) -> Option<Vec<ComparisonExit>> {
    let mut result = Vec::new();
    for case in cases {
        let mut pending = vec![case.active];
        for (index, right) in arguments.iter().enumerate().skip(1) {
            let mut next = Vec::new();
            for active in pending {
                state.active = active;
                for compared in compare_pair_inner(state, &case.first, right, negated, budget) {
                    if budget.truncated {
                        return None;
                    }
                    let Flow::Normal(normal_value) = compared.flow else {
                        result.push(compared);
                        continue;
                    };
                    state.active = compared.active;
                    let value = normal_value.value;
                    if index + 1 == arguments.len() {
                        result.push(comparison_normal(state, value));
                        continue;
                    }
                    let test = state.test(&value);
                    let depth = state.active.len();
                    for taken in [true, false] {
                        comparison_push(state, Rc::clone(&test), taken);
                        if !state.path_is_infeasible() {
                            if taken {
                                result.push(comparison_normal(
                                    state,
                                    Value::literal(GuardValue::Bool(true)),
                                ));
                            } else {
                                next.push(state.active.clone());
                            }
                        }
                        state.active.truncate(depth);
                    }
                }
            }
            pending = comparison_reconverge(
                state,
                next.into_iter()
                    .map(|active| ComparisonExit {
                        active,
                        flow: Flow::Normal(Normal {
                            value: Value::unknown(),
                        }),
                    })
                    .collect(),
            )
            .into_iter()
            .map(|exit| exit.active)
            .collect();
        }
    }
    Some(comparison_reconverge(state, result))
}

fn comparison_push(state: &mut State, test: Rc<super::FrozenTest>, taken: bool) {
    if test.constant_outcome() != Some(taken) {
        state
            .active
            .push_branch(super::DecisionEdge { test, taken });
    }
}

fn comparison_normal(state: &State, value: Value) -> ComparisonExit {
    ComparisonExit {
        active: state.active.clone(),
        flow: Flow::Normal(Normal { value }),
    }
}

fn comparison_reconverge(state: &State, exits: Vec<ComparisonExit>) -> Vec<ComparisonExit> {
    super::control::reconverge_continuations(exits, state)
        .into_iter()
        .map(|entry| entry.continuation)
        .collect()
}

impl super::control::Reconvergent for ComparisonExit {
    type Context = State;
    type Joined = super::path::Path;
    type Key = ();

    fn state<'a>(&'a self, context: &'a State) -> &'a State {
        context
    }
    fn active<'a>(&'a self, _context: &'a State) -> &'a super::path::Path {
        &self.active
    }
    fn key(&self, _context: &State) -> Option<Self::Key> {
        matches!(self.flow, Flow::Normal(_)).then_some(())
    }
    fn prepare_join(
        &self,
        _other: &Self,
        plan: &super::state::ContinuationJoin,
        _context: &State,
    ) -> Option<Self::Joined> {
        Some(plan.active.clone())
    }
    fn joined(
        self,
        other: Self,
        active: Self::Joined,
        decision: Rc<super::FrozenTest>,
        taken: bool,
        context: &State,
    ) -> Self {
        let (yes, no) = if taken {
            (&self, &other)
        } else {
            (&other, &self)
        };
        let (Flow::Normal(yes), Flow::Normal(no)) = (&yes.flow, &no.flow) else {
            return self;
        };
        let mut widened = std::collections::BTreeSet::new();
        let value = super::state::join_frame_value(
            decision,
            &yes.value,
            &no.value,
            &context.heap,
            &context.heap,
            &mut widened,
        );
        Self {
            active,
            flow: Flow::Normal(Normal { value }),
        }
    }
}

fn comparison_result(
    state: &mut State,
    arguments: &[Value],
    negated: bool,
    budget: &mut ComparisonBudget,
) -> Value {
    let Some(first) = arguments.first() else {
        return unknown_comparison_arguments(state, arguments);
    };
    let mut result = Value::literal(GuardValue::Bool(false));
    for right in arguments.iter().skip(1) {
        let pair = comparison_preimage(state, first, right, negated, budget);
        if budget.truncated {
            return unknown_comparison_arguments(state, arguments);
        }
        let decision = state.test(&result);
        // Every normal execution returns the disjunction, regardless of skipped incompatible pairs.
        result = Value::select(decision, Value::literal(GuardValue::Bool(true)), pair);
    }
    result
}

fn comparison_preimage(
    state: &mut State,
    left: &Value,
    right: &Value,
    negated: bool,
    budget: &mut ComparisonBudget,
) -> Value {
    let left = state.consumed(left);
    let right = state.consumed(right);
    consumed_comparison_preimage(state, &left, &right, negated, budget)
}

/// Keep the operand's decisions on the result and in scope for queries of a frozen leaf.
fn consumed_comparison_preimage(
    state: &mut State,
    left: &Value,
    right: &Value,
    negated: bool,
    budget: &mut ComparisonBudget,
) -> Value {
    if budget.remaining == 0 {
        budget.truncated = true;
        return unknown_comparison(state, left, right);
    }
    budget.remaining -= 1;
    let Some(decision) = comparison_selector(left, right) else {
        return comparison_value(state, left, right, negated);
    };
    let mut compare_arm = |state: &mut State, taken| {
        consumed_comparison_preimage(
            state,
            comparison_arm(left, &decision, taken),
            comparison_arm(right, &decision, taken),
            negated,
            budget,
        )
    };
    if let Some(taken) = decision.constant_outcome().or_else(|| {
        state
            .heap
            .arena
            .path_guard(&state.active)
            .implies_test(&decision)
    }) {
        return compare_arm(state, taken);
    }

    let depth = state.active.len();
    comparison_push(state, Rc::clone(&decision), true);
    let yes = compare_arm(state, true);
    state.active.truncate(depth);
    comparison_push(state, Rc::clone(&decision), false);
    let no = compare_arm(state, false);
    state.active.truncate(depth);

    Value::select(decision, yes, no)
}

fn comparison_arm<'a>(operand: &'a Value, selected: &super::FrozenTest, taken: bool) -> &'a Value {
    match operand.node.as_ref() {
        ValueNode::Select { decision, yes, no } if decision.id == selected.id => {
            if taken {
                yes
            } else {
                no
            }
        }
        ValueNode::Select {
            decision: _,
            yes: _,
            no: _,
        }
        | ValueNode::Leaf(Leaf {
            datum: _,
            origin: _,
        }) => operand,
    }
}

fn unknown_comparison_arguments(state: &State, arguments: &[Value]) -> Value {
    stamp_success(
        Value::influenced(
            super::operations::inputs(arguments, state),
            lost!(flat Comparison),
        ),
        GoType::Bool,
    )
}

fn compare_pair_inner(
    state: &mut State,
    left: &Value,
    right: &Value,
    negated: bool,
    budget: &mut ComparisonBudget,
) -> Vec<ComparisonExit> {
    let left = state.consumed(left);
    let right = state.consumed(right);
    if budget.remaining == 0 {
        budget.truncated = true;
        let value = unknown_comparison(state, &left, &right);
        return vec![comparison_normal(state, value)];
    }
    budget.remaining -= 1;
    let selected = comparison_selector(&left, &right);
    if let Some(decision) = selected {
        let mut exits = Vec::new();
        let depth = state.active.len();
        for taken in [true, false] {
            comparison_push(state, Rc::clone(&decision), taken);
            if !state.path_is_infeasible() {
                exits.extend(compare_pair_inner(
                    state,
                    &left.under(&decision, taken),
                    &right.under(&decision, taken),
                    negated,
                    budget,
                ));
            }
            state.active.truncate(depth);
        }
        return comparison_reconverge(state, exits);
    }
    let accepted = comparison_acceptance(state, &left, &right);
    let value = if accepted == Some(Predicate::False) {
        Value::nil()
    } else {
        comparison_value(state, &left, &right, negated)
    };
    let Some(accepted) = accepted else {
        return vec![comparison_normal(state, value)];
    };
    let decision = state
        .heap
        .arena
        .decision(accepted.clone(), accepted.negated(), Coverage::Exact);
    let outcome = decision.constant_outcome().or_else(|| {
        state
            .heap
            .arena
            .path_guard(&state.active)
            .implies_test(&decision)
    });
    let mut exits = Vec::new();
    let depth = state.active.len();
    for taken in [true, false] {
        if outcome.is_some_and(|outcome| outcome != taken) {
            continue;
        }
        if outcome.is_none() {
            comparison_push(state, Rc::clone(&decision), taken);
        }
        if !state.path_is_infeasible() {
            exits.push(ComparisonExit {
                active: state.active.clone(),
                flow: if taken {
                    Flow::Normal(Normal {
                        value: value.clone(),
                    })
                } else {
                    Flow::Abort(AbortReason::Type)
                },
            });
        }
        state.active.truncate(depth);
    }
    exits
}

fn comparison_selector(left: &Value, right: &Value) -> Option<Rc<super::FrozenTest>> {
    match (left.node.as_ref(), right.node.as_ref()) {
        (
            ValueNode::Select {
                decision,
                yes: _,
                no: _,
            },
            ValueNode::Leaf(Leaf {
                datum: _,
                origin: _,
            })
            | ValueNode::Select {
                decision: _,
                yes: _,
                no: _,
            },
        )
        | (
            ValueNode::Leaf(Leaf {
                datum: _,
                origin: _,
            }),
            ValueNode::Select {
                decision,
                yes: _,
                no: _,
            },
        ) => Some(Rc::clone(decision)),
        (
            ValueNode::Leaf(Leaf {
                datum: _,
                origin: _,
            }),
            ValueNode::Leaf(Leaf {
                datum: _,
                origin: _,
            }),
        ) => None,
    }
}

fn comparison_acceptance(state: &State, left: &Value, right: &Value) -> Option<Predicate> {
    let left_type = state.heap.freeze(left).go_type();
    let right_type = state.heap.freeze(right).go_type();
    if left_type == GoType::Nil || right_type == GoType::Nil {
        return Some(Predicate::True);
    }
    if left_type != GoType::Unknown && right_type != GoType::Unknown {
        if matches!(left_type, GoType::Map | GoType::Slice)
            || matches!(right_type, GoType::Map | GoType::Slice)
        {
            return Some(
                if left_type != right_type
                    || comparison_nilness(state, left) == Some(false)
                        && comparison_nilness(state, right) == Some(false)
                {
                    Predicate::False
                } else {
                    Predicate::True
                },
            );
        }
        return Some(
            if left_type == right_type || integer_type(left_type) && integer_type(right_type) {
                Predicate::True
            } else {
                Predicate::False
            },
        );
    }
    if let (Some(left_path), Some(right_path)) = (left.identity(), right.identity())
        && left_type == GoType::Unknown
        && right_type == GoType::Unknown
    {
        let mut accepted = vec![
            super::kinds::input_nil_predicate(left_path),
            super::kinds::input_nil_predicate(right_path),
        ];
        for kind in [GoType::Bool, GoType::String, GoType::Float64] {
            accepted.push(Predicate::all(vec![
                compatible_input_predicate(left_path, kind)?,
                compatible_input_predicate(right_path, kind)?,
            ]));
        }
        return Some(Predicate::Or(accepted).normalize_boolean());
    }
    let (path, other, other_type) = if left_type == GoType::Unknown {
        (left.identity()?, right, right_type)
    } else {
        (right.identity()?, left, left_type)
    };
    let mut accepted = vec![super::kinds::input_nil_predicate(path)];
    if !matches!(other_type, GoType::Map | GoType::Slice)
        || comparison_nilness(state, other) != Some(false)
    {
        accepted.push(compatible_input_predicate(path, other_type)?);
    }
    Some(Predicate::Or(accepted).normalize_boolean())
}

fn comparison_nilness(state: &State, value: &Value) -> Option<bool> {
    super::kinds::nilness(value).or_else(|| {
        (value.identity().is_some()
            && matches!(
                state.heap.freeze(value).go_type(),
                GoType::Map | GoType::Slice
            ))
        .then_some(false)
    })
}

fn comparison_value(state: &State, left: &Value, right: &Value, negated: bool) -> Value {
    let left_type = state.heap.freeze(left).go_type();
    let right_type = state.heap.freeze(right).go_type();
    let left_nil = comparison_nilness(state, left);
    let right_nil = comparison_nilness(state, right);
    let literal = if left_type == GoType::Nil {
        right_nil
    } else if right_type == GoType::Nil {
        left_nil
    } else if matches!(left_type, GoType::Map | GoType::Slice)
        || matches!(right_type, GoType::Map | GoType::Slice)
    {
        match (left_nil, right_nil) {
            (Some(left), Some(right)) => Some(left == right),
            (Some(false), None) | (None, Some(false)) => Some(false),
            (Some(true) | None, None) | (None, Some(true)) => None,
        }
    } else {
        None
    };
    if let Some(equal) = literal {
        return Value::literal(GuardValue::Bool(equal != negated));
    }
    if left.identity().is_some() && left.identity() == right.identity() {
        return Value::literal(GuardValue::Bool(!negated));
    }
    for (value, other_nil) in [(left, right_nil), (right, left_nil)] {
        if other_nil == Some(true)
            && let Some(path) = value.identity()
        {
            return equality_predicate(state, super::kinds::input_nil_predicate(path), negated);
        }
    }
    if left_type == GoType::Unknown
        && right_type == GoType::Unknown
        && let (Some(left_path), Some(right_path)) = (left.identity(), right.identity())
    {
        let nil_right = super::kinds::input_nil_predicate(right_path);
        let left_nil_value = equality_predicate(state, nil_right.clone(), negated);
        let right_nil_value = select_predicate(
            state,
            &nil_right,
            Value::literal(GuardValue::Bool(negated)),
            unknown_comparison(state, left, right),
        );
        return select_predicate(
            state,
            &super::kinds::input_nil_predicate(left_path),
            left_nil_value,
            right_nil_value,
        );
    }
    scalar_equality(state, left, right, negated)
}

fn unknown_comparison(state: &State, left: &Value, right: &Value) -> Value {
    stamp_success(
        Value::influenced(
            super::operations::inputs(&[left.clone(), right.clone()], state),
            lost!(flat Comparison),
        ),
        GoType::Bool,
    )
}

fn equality_predicate(state: &State, predicate: Predicate, negated: bool) -> Value {
    let predicate = if negated {
        predicate.negated()
    } else {
        predicate
    };
    select_predicate(
        state,
        &predicate,
        Value::literal(GuardValue::Bool(true)),
        Value::literal(GuardValue::Bool(false)),
    )
}

fn select_predicate(state: &State, predicate: &Predicate, yes: Value, no: Value) -> Value {
    let decision =
        state
            .heap
            .arena
            .decision(predicate.clone(), predicate.negated(), Coverage::Exact);
    Value::select(decision, yes, no)
}

fn compatible_input_predicate(
    path: &helm_schema_core::ValuesPath,
    kind: GoType,
) -> Option<Predicate> {
    let kind = if integer_type(kind) {
        GoType::Int64
    } else {
        kind
    };
    super::kinds::input_type_domain(path, kind).map(|domain| domain.possible)
}

fn integer_type(kind: GoType) -> bool {
    matches!(kind, GoType::Int | GoType::Int64 | GoType::Uint64)
}

/// Whether a string `value` equals `text`.
pub(super) fn string_equality(state: &State, value: &Value, text: &str) -> Value {
    scalar_equality(state, value, &Value::string(text), false)
}

fn scalar_equality(state: &State, left: &Value, right: &Value, negated: bool) -> Value {
    if let (Some(left_literal), Some(right_literal)) = (left.constant(), right.constant()) {
        let equal = if let (GuardValue::Float(left_number), GuardValue::Float(right_number)) =
            (left_literal, right_literal)
        {
            match (left_number.parse::<f64>(), right_number.parse::<f64>()) {
                (Ok(left), Ok(right)) => {
                    left.partial_cmp(&right) == Some(std::cmp::Ordering::Equal)
                }
                (Err(_), Ok(_) | Err(_)) | (Ok(_), Err(_)) => {
                    return unknown_comparison(state, left, right);
                }
            }
        } else {
            left_literal == right_literal
        };
        return Value::literal(GuardValue::Bool(equal != negated));
    }
    let pair = left
        .identity()
        .zip(right.constant())
        .or_else(|| right.identity().zip(left.constant()));
    let order = if negated {
        super::ordering::Order::NotEqual
    } else {
        super::ordering::Order::Equal
    };
    if let Some(GuardValue::Int(bound)) = right.constant()
        && let Some(value) = super::ordering::integer_comparison(state, left, order, *bound)
    {
        return value;
    }
    if let Some(GuardValue::Int(bound)) = left.constant()
        && let Some(value) = super::ordering::integer_comparison(state, right, order, *bound)
    {
        return value;
    }
    if pair.is_none()
        && let Some(value) = text_equality(state, left, right, negated)
    {
        return value;
    }
    if let Some((path, literal)) = pair {
        let predicate = if *literal == GuardValue::Null {
            super::kinds::input_nil_predicate(path)
        } else {
            Predicate::from(Guard::Eq {
                path: path.clone(),
                value: literal.clone(),
            })
        };
        equality_predicate(state, predicate, negated)
    } else {
        unknown_comparison(state, left, right)
    }
}

/// Equality with a string literal is membership in the one-word language, lifted through the
/// other operand's executed text transforms.
fn text_equality(state: &State, left: &Value, right: &Value, negated: bool) -> Option<Value> {
    let (value, text) = match (left.constant(), right.constant()) {
        (None, Some(GuardValue::String(text))) => (left, text),
        (Some(GuardValue::String(text)), None) => (right, text),
        _ => return None,
    };
    let pattern = helm_schema_core::ValuePattern::String {
        pattern: format!("^{}$", helm_schema_core::escape_regex_literal(text)),
    };
    let super::relationship::LexicalPreimage {
        mut matched,
        mut unmatched,
        mut exact,
    } = super::operations::lexical_preimage(state, value, &pattern)?;
    if text.is_empty() && !exact && state.heap.freeze(value).go_type() == GoType::String {
        // A text can be known to print something where nothing tells which words it prints.
        let empty = super::text_actions::string_emptiness(value, state);
        let memo = &state.heap.arena.predicate_memo;
        exact = empty.predicate().is_some();
        matched = memo.normalize(Predicate::Or(vec![matched, empty.when_true()]));
        unmatched = memo.normalize(Predicate::Or(vec![
            unmatched,
            empty.when_false_with_memo(memo),
        ]));
    }
    if !exact && matched == Predicate::False && unmatched == Predicate::False {
        return None;
    }
    let (holds, fails) = if negated {
        (unmatched, matched)
    } else {
        (matched, unmatched)
    };
    let influences = super::operations::inputs(std::slice::from_ref(value), state);
    Some(super::ordering::certified_truth(
        state, holds, fails, exact, influences,
    ))
}

fn expression_local_validity(
    expression: &TemplateExpr,
    state: &State,
) -> Option<super::validity::Heads> {
    match expression {
        TemplateExpr::Parenthesized(inner) => expression_local_validity(inner, state),
        TemplateExpr::Variable(name) => {
            let name = if name.is_empty() { "$" } else { name.as_str() };
            state.read_local_validity(name)
        }
        TemplateExpr::Field(path) if path.is_empty() => state.dot_validity(),
        _ => None,
    }
}

fn argument_form(expression: &TemplateExpr) -> ArgumentForm {
    match expression {
        TemplateExpr::Literal(_) => ArgumentForm::DirectLiteral,
        TemplateExpr::Field(path) | TemplateExpr::Selector { operand: _, path }
            if !path.is_empty() =>
        {
            ArgumentForm::DirectLookup
        }
        TemplateExpr::Field(_)
        | TemplateExpr::Selector {
            operand: _,
            path: _,
        }
        | TemplateExpr::Variable(_)
        | TemplateExpr::Pipeline(_)
        | TemplateExpr::Parenthesized(_)
        | TemplateExpr::VariableDefinition { name: _, value: _ }
        | TemplateExpr::Assignment { name: _, value: _ }
        | TemplateExpr::Call {
            function: _,
            args: _,
        }
        | TemplateExpr::Unknown(_) => ArgumentForm::Evaluated,
    }
}

fn contextual_literal(
    expression: &TemplateExpr,
    expected: Option<GoType>,
) -> Result<Option<Value>, super::AbortReason> {
    use super::ScalarType;
    use helm_schema_ast::Literal;
    let kind = match expected {
        Some(GoType::Int) => ScalarType::Int,
        Some(GoType::Int64) => ScalarType::Int64,
        Some(GoType::Uint64) => ScalarType::Uint64,
        Some(GoType::Float64) => ScalarType::Float64,
        Some(
            GoType::Nil
            | GoType::Bool
            | GoType::String
            | GoType::Map
            | GoType::Slice
            | GoType::Unknown,
        )
        | None => return Ok(None),
    };
    let content = match expression {
        TemplateExpr::Literal(Literal::Int(integer)) => {
            if kind == ScalarType::Uint64 && *integer < 0 {
                return Err(AbortReason::Type);
            }
            if kind == ScalarType::Float64 {
                return Ok(GuardValue::float(
                    integer
                        .to_string()
                        .parse::<f64>()
                        .map_err(|_| AbortReason::Type)?,
                )
                .map(|value| {
                    Value::scalar(
                        kind,
                        Some(super::scalar_value::ScalarContent::Literal(value)),
                    )
                }));
            }
            GuardValue::Int(*integer)
        }
        TemplateExpr::Literal(Literal::Float(number)) => {
            if kind == ScalarType::Float64 {
                return Ok(None);
            }
            if number.fract() != 0.0 || kind == ScalarType::Uint64 && *number < 0.0 {
                return Err(AbortReason::Type);
            }
            if number.abs() > 9_007_199_254_740_991.0 {
                return Ok(Some(Value::unknown()));
            }
            GuardValue::Int(
                format!("{number:.0}")
                    .parse::<i64>()
                    .map_err(|_| AbortReason::Type)?,
            )
        }
        _ => return Ok(None),
    };
    Ok(Some(Value::scalar(
        kind,
        Some(super::scalar_value::ScalarContent::Literal(content)),
    )))
}

fn stamp_success(value: Value, kind: GoType) -> Value {
    let ValueNode::Leaf(Leaf {
        datum: Datum::Unknown(unknown),
        origin,
    }) = value.node.as_ref()
    else {
        return value;
    };
    if origin.identity.is_some() {
        return value;
    }
    let datum = match kind {
        GoType::Nil => Datum::Scalar {
            go_type: super::ScalarType::Nil,
            content: None,
        },
        GoType::Bool => Datum::Scalar {
            go_type: super::ScalarType::Bool,
            content: None,
        },
        GoType::String => Datum::Scalar {
            go_type: super::ScalarType::String,
            content: None,
        },
        GoType::Int => Datum::Scalar {
            go_type: super::ScalarType::Int,
            content: None,
        },
        GoType::Int64 => Datum::Scalar {
            go_type: super::ScalarType::Int64,
            content: None,
        },
        GoType::Uint64 => Datum::Scalar {
            go_type: super::ScalarType::Uint64,
            content: None,
        },
        GoType::Float64 => Datum::Scalar {
            go_type: super::ScalarType::Float64,
            content: None,
        },
        GoType::Map | GoType::Slice => Datum::Unknown(super::UnknownValue {
            types: if kind == GoType::Map {
                super::TypeCoverage::Map(super::MapType::Interface)
            } else {
                super::TypeCoverage::Sequence
            },
            aliases: unknown.aliases.clone(),
        }),
        GoType::Unknown => return value,
    };
    Value {
        node: Rc::new(ValueNode::Leaf(Leaf {
            datum,
            origin: origin.clone(),
        })),
    }
}

fn summarize_assembled(assembled: Vec<Assembled>) -> Vec<Assembled> {
    let count = assembled
        .first()
        .map_or(0, |assembled| assembled.values.len());
    let has_pipe = assembled
        .first()
        .is_some_and(|assembled| assembled.pipe.is_some());
    super::control::summarize_exits(
        assembled
            .into_iter()
            .map(|assembled| {
                let values = assembled
                    .values
                    .into_iter()
                    .map(
                        |Operand {
                             value,
                             site: _,
                             form: _,
                             local_validity: _,
                         }| value,
                    )
                    .chain(assembled.pipe)
                    .collect();
                Exit {
                    state: assembled.state,
                    flow: Flow::Normal(Normal {
                        value: Value::sequence(values),
                    }),
                }
            })
            .collect(),
    )
    .into_iter()
    .map(|exit| {
        let value = match exit.flow {
            Flow::Normal(normal) => normal.value,
            Flow::Abort(_) | Flow::Break(_) | Flow::Continue(_) => Value::unknown(),
        };
        Assembled {
            state: exit.state,
            values: vec![
                Operand {
                    value: value.clone(),
                    site: 0,
                    form: ArgumentForm::Evaluated,
                    local_validity: None,
                };
                count
            ],
            pipe: has_pipe.then_some(value),
        }
    })
    .collect()
}

impl CallOutcome {
    pub(super) fn into_exits(self) -> Vec<Exit> {
        self.execution.exits
    }
}
#[cfg(test)]
impl super::DocumentExecution {
    pub(crate) fn invocations(&self) -> impl Iterator<Item = &super::ExecutedInvocationRecord> {
        self.exits.iter().flat_map(|exit| &exit.state.invocations)
    }
    pub(crate) fn invocation_records_complete(&self) -> bool {
        self.exits
            .iter()
            .all(|exit| exit.state.invocations_complete())
    }
}
#[cfg(test)]
impl super::ExecutedInvocationRecord {
    pub(crate) fn invocation(&self) -> u64 {
        self.invocation
    }
    pub(crate) fn function(&self) -> &str {
        &self.function
    }
}

#[derive(Default)]
struct AssembledBuffer {
    values: Vec<Assembled>,
    summarized: bool,
}
impl AssembledBuffer {
    fn push(&mut self, value: Assembled) {
        self.values.push(value);
        if self.summarized || self.values.len() > 4096 {
            self.summarized = true;
            self.values = summarize_assembled(std::mem::take(&mut self.values));
        }
    }
    fn finish(self) -> Vec<Assembled> {
        super::control::reconverge_continuations(self.values, &())
            .into_iter()
            .map(|entry| entry.continuation)
            .collect()
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct AssemblyKey {
    continuation: super::state::ContinuationKey,
    pipe: bool,
    operands: Vec<OperandKey>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct OperandKey {
    site: u64,
    form: ArgumentForm,
}

impl super::control::Reconvergent for Assembled {
    type Context = ();
    type Joined = State;
    type Key = AssemblyKey;
    fn state<'a>(&'a self, _context: &'a ()) -> &'a State {
        &self.state
    }

    fn prepare_join(
        &self,
        other: &Self,
        plan: &super::state::ContinuationJoin,
        _context: &(),
    ) -> Option<State> {
        State::join_branches(plan, &self.state, &other.state)
    }
    fn key(&self, _context: &()) -> Option<Self::Key> {
        Some(AssemblyKey {
            continuation: self.state.continuation_key(),
            pipe: self.pipe.is_some(),
            operands: self
                .values
                .iter()
                .map(
                    |Operand {
                         value: _,
                         site,
                         form,
                         local_validity: _,
                     }| OperandKey {
                        site: *site,
                        form: *form,
                    },
                )
                .collect(),
        })
    }

    fn joined(
        self,
        other: Self,
        mut state: State,
        decision: Rc<super::FrozenTest>,
        taken: bool,
        _context: &(),
    ) -> Self {
        let (yes, no) = if taken {
            (&self, &other)
        } else {
            (&other, &self)
        };
        let mut widened = std::collections::BTreeSet::new();
        let mut join_value = |yes_value: &Value, no_value: &Value| {
            super::state::join_frame_value(
                Rc::clone(&decision),
                yes_value,
                no_value,
                &yes.state.heap,
                &no.state.heap,
                &mut widened,
            )
        };
        let values = yes
            .values
            .iter()
            .zip(&no.values)
            .map(|(yes, no)| {
                let Operand {
                    value,
                    site,
                    form,
                    local_validity,
                } = yes;
                let joined_validity = match (local_validity, &no.local_validity) {
                    (Some(left), Some(right)) => Some(state.heap.arena.join_validity(left, right)),
                    _ => None,
                };
                Operand {
                    value: join_value(value, &no.value),
                    site: *site,
                    form: *form,
                    local_validity: joined_validity,
                }
            })
            .collect();
        let pipe = match (&yes.pipe, &no.pipe) {
            (Some(yes), Some(no)) => Some(join_value(yes, no)),
            (None, None) => None,
            (Some(_), None) | (None, Some(_)) => return self,
        };
        let condition = state.path_predicate();
        for path in widened {
            let validity = state.validity_reading_path(&condition, &path);
            state.reads.insert(super::RuntimeRead {
                path,
                condition: condition.clone(),
                validity,
                coverage: super::ReadCoverage::UnknownRegion,
            });
        }
        Self {
            state,
            values,
            pipe,
        }
    }
}

#[cfg(test)]
#[path = "../tests/runtime_comparison_work.rs"]
mod comparison_work_tests;

fn values_fallback_source(
    invocation: &Invocation,
    state: &State,
) -> Option<crate::ValuesDefaultSource> {
    if !matches!(
        invocation.callee.function_name(),
        Some("mergeOverwrite" | "mustMergeOverwrite")
    ) {
        return None;
    }
    let [fallback, supplied] = invocation.operands.as_slice() else {
        return None;
    };
    let inputs = state.heap.arena.input_objects.borrow();
    let query = super::relationship::RelationshipQuery::new(
        &inputs,
        &state.heap.arena.predicate_memo,
        1024,
    );
    let source_path = query.fallback_source_path(&fallback.value, &state.heap.version)?;
    let target_path = query.fallback_source_path(&supplied.value, &state.heap.version)?;
    (target_path.segments().next().is_none() && source_path.segments().next().is_some()).then_some(
        crate::ValuesDefaultSource {
            target_path,
            source_path,
        },
    )
}

fn returned_map_objects(
    value: &Value,
    state: &State,
) -> std::collections::BTreeMap<super::ObjectId, super::SnapshotId> {
    let mut pending = vec![value];
    let mut seen = std::collections::BTreeSet::new();
    let mut objects = std::collections::BTreeMap::new();
    while let Some(value) = pending.pop() {
        if !seen.insert(Rc::as_ptr(&value.node)) {
            continue;
        }
        match value.node.as_ref() {
            ValueNode::Select {
                decision: _,
                yes,
                no,
            } => pending.extend([yes, no]),
            ValueNode::Leaf(Leaf {
                datum:
                    Datum::Map {
                        target: Some(object),
                        view: _,
                    },
                origin: _,
            }) => {
                if let Some(version) = state.heap.version.object(object) {
                    objects.insert(object.clone(), version.revision);
                }
            }
            ValueNode::Leaf(_) => {}
        }
    }
    objects
}

impl CompletedExecution {
    fn finish(mut self) -> CallOutcome {
        let Some(first) = self.execution.exits.first() else {
            return CallOutcome {
                execution: self.execution,
            };
        };
        let invocation = first.state.heap.arena.next_invocation.get();
        first.state.heap.arena.next_invocation.set(invocation + 1);
        let function = self.invocation.callee.name();
        for exit in &mut self.execution.exits {
            for slot in exit.state.reserve_invocation() {
                exit.state
                    .invocations
                    .push(super::ExecutedInvocationRecord {
                        condition: slot.condition,
                        ordinal: slot.ordinal,
                        invocation,
                        program: exit.state.program,
                        site: self.invocation.site,
                        function: function.to_owned(),
                        values_fallback: self.values_fallback_source.as_ref().and_then(|source| {
                            let Flow::Normal(normal) = &exit.flow else {
                                return None;
                            };
                            let result = returned_map_objects(&normal.value, &exit.state);
                            (!result.is_empty()).then(|| {
                                Rc::new(super::ExecutedValuesFallback {
                                    result,
                                    source: source.clone(),
                                })
                            })
                        }),
                    });
            }
        }
        if self.reconverge_helper {
            self.execution.exits = super::control::reconverge(self.execution.exits);
        }
        CallOutcome {
            execution: self.execution,
        }
    }
}

#[cfg(test)]
#[path = "../tests/runtime_value_plan.rs"]
mod tests;
