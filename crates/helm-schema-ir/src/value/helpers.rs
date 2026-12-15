use std::collections::BTreeSet;
use std::rc::Rc;

use super::eval::{Executor, normal};
use super::namespace::{Namespace, TemplateLookup, TemplateResolution};
use super::{
    AbortReason, CallKey, CallOutcome, Execution, Exit, Flow, Invocation, Leaf, LoopFrame, Origin,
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
    loops: Vec<LoopFrame>,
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
        let recursive = state.calls.len() >= 16 || program.is_some() && state.calls.contains(&call);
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
                let write = program
                    .map_or(super::state::OpaqueTplWrite::WidenArgument, |program| {
                        state.write_opaque_tpl(program, argument, self.db)
                    });
                let states = if read_only_inputs {
                    vec![state]
                } else {
                    match write {
                        super::state::OpaqueTplWrite::Retained => vec![state],
                        super::state::OpaqueTplWrite::WidenInstanceValues => {
                            super::operations::widen_instance_values(
                                argument, arguments, state, lost,
                            )
                        }
                        super::state::OpaqueTplWrite::WidenArgument => {
                            super::operations::opaque_call(argument, arguments, state, lost)
                        }
                    }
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

/// Extends `action_free` for an unknown `tpl` call over a ranged input collection (`collection.*`)
/// whose chart-authored default programs are proved read-only and `define`-free.
///
/// Any member that is either template-action-free or literally equal to one of those proved
/// read-only default programs cannot mutate the heap or template namespace when passed to `tpl`.
pub(super) fn ranged_default_readonly_tpl_ok(
    program: &Value,
    action_free: &Predicate,
    state: &State,
    db: &crate::analysis_db::IrAnalysisDb,
) -> Option<Predicate> {
    let mut budget = 32_usize;
    let mut branch_guards = Vec::new();
    let Some(member) = ranged_tpl_member_within(program, &mut branch_guards, &mut budget) else {
        return composite_ranged_default_readonly_tpl_ok(program, action_free, state, db);
    };
    if member.collection.segments().any(Segment::is_each_member) {
        return None;
    }
    let mut wildcard = member.collection.clone();
    wildcard.push_each_member();
    if !ranged_collection_unchanged(state, &member, &wildcard) {
        return None;
    }
    let taf = Predicate::from(Guard::MatchesValue {
        path: member.collection.clone(),
        pattern: helm_schema_core::ValuePattern::TemplateActionFree.into(),
    });
    if !taf_implies_ranged_action_free(state, &taf, member.member_path.as_ref(), action_free) {
        return None;
    }
    // On a `toYaml` branch (e.g. the `!typeIs "string"` arm of `common.tplvalues.render`), string
    // defaults cannot reach this branch whenever the active path proves the member is not a
    // string; every non-string member in `safe_collection` must satisfy `TemplateActionFree`, so
    // `toYaml` produces no template actions.
    if member.yaml_serialized
        && !active_path_excludes_string(state, &member.leaf_node, member.member_path.as_ref())
    {
        return None;
    }
    let readonly_defaults = collect_readonly_ranged_defaults(state, db, &member, &branch_guards);
    if readonly_defaults.is_empty() {
        return None;
    }
    let safe_collection = safe_ranged_collection_pattern(readonly_defaults);
    let safe = Predicate::from(Guard::MatchesValue {
        path: member.collection,
        pattern: safe_collection.into(),
    });
    if *action_free == taf {
        return Some(safe);
    }
    Some(
        state
            .heap
            .arena
            .predicate_memo
            .normalize(Predicate::Or(vec![action_free.clone(), safe])),
    )
}

fn safe_ranged_collection_pattern(
    readonly_defaults: Vec<String>,
) -> helm_schema_core::ValuePattern {
    let safe_member = helm_schema_core::ValuePattern::AnyOf(vec![
        helm_schema_core::ValuePattern::TemplateActionFree,
        helm_schema_core::ValuePattern::StringEnum(readonly_defaults),
    ]);
    helm_schema_core::ValuePattern::AnyOf(vec![
        helm_schema_core::ValuePattern::TemplateActionFree,
        helm_schema_core::ValuePattern::Object {
            keys: Box::new(helm_schema_core::ValuePattern::Any),
            values: Box::new(safe_member.clone()),
        },
        helm_schema_core::ValuePattern::Array {
            prefix: Vec::new(),
            items: Some(Box::new(safe_member)),
        },
    ])
}

/// Extends `action_free` for a direct `range`/`tpl` loop over a composite sequence (`prepend`,
/// `append`, `without`, `concat`, or a preserving loop summary) containing an unchanged input
/// collection whose chart-authored default programs are proved read-only and `define`-free.
fn composite_ranged_default_readonly_tpl_ok(
    program: &Value,
    action_free: &Predicate,
    state: &State,
    db: &crate::analysis_db::IrAnalysisDb,
) -> Option<Predicate> {
    if *action_free == Predicate::False {
        return None;
    }
    let mut budget = 32_usize;
    let source = composite_ranged_tpl_source(program, &mut budget)?;
    if source.identity().is_some() {
        return None;
    }
    let mut disjuncts = Vec::new();
    for collection in super::text_actions::template_action_free_paths(action_free)
        .into_iter()
        .take(16)
    {
        let member_programs = db.chart_default_member_programs(&collection);
        if member_programs.is_empty() {
            continue;
        }
        let mut readonly_defaults = std::collections::BTreeSet::new();
        for default_source in member_programs {
            let parsed = db.parsed_source(default_source, None, "gotpl");
            if parsed_tpl_is_read_only(&parsed, &state.namespace) {
                readonly_defaults.insert(default_source.to_owned());
            }
        }
        if readonly_defaults.is_empty() {
            continue;
        }
        let mut wildcard = collection.clone();
        wildcard.push_each_member();
        if state
            .heap
            .version
            .member_input_may_be_written(&wildcard, super::heap_snapshot::MemberRead::Contents)
            || source
                .heap
                .member_input_may_be_written(&wildcard, super::heap_snapshot::MemberRead::Contents)
        {
            continue;
        }
        let unchanged = {
            let inputs = state.heap.arena.input_objects.borrow();
            let mut query = super::relationship::RelationshipQuery::new(
                &inputs,
                &state.heap.arena.predicate_memo,
                128,
            );
            query.original_unchanged(&collection, &state.heap.version)
                && query.original_unchanged(&collection, &source.heap)
        };
        if !unchanged {
            continue;
        }
        let Some(rest_clean) =
            super::text_actions::action_free_modulo_collection(&source.value, state, &collection)
        else {
            continue;
        };
        let safe = Predicate::from(Guard::MatchesValue {
            path: collection,
            pattern: safe_ranged_collection_pattern(readonly_defaults.into_iter().collect()).into(),
        });
        disjuncts.push(Predicate::all(vec![rest_clean, safe]));
    }
    if disjuncts.is_empty() {
        return None;
    }
    let mut all = Vec::with_capacity(disjuncts.len() + 1);
    all.push(action_free.clone());
    all.extend(disjuncts);
    Some(
        state
            .heap
            .arena
            .predicate_memo
            .normalize(Predicate::Or(all)),
    )
}

fn composite_ranged_tpl_source<'a>(
    program: &'a Value,
    budget: &mut usize,
) -> Option<&'a super::FrozenValue> {
    let next = budget.checked_sub(1)?;
    *budget = next;
    let ValueNode::Leaf(Leaf { datum, origin }) = program.node.as_ref() else {
        return None;
    };
    if let Some(derivation) = &origin.derivation {
        match &derivation.operation {
            super::relationship::ValueOperation::Item(_) => {
                return Some(&derivation.source);
            }
            super::relationship::ValueOperation::Format(
                super::relationship::TextFormat::String | super::relationship::TextFormat::Value,
            )
            | super::relationship::ValueOperation::Copy => {
                return composite_ranged_tpl_source(&derivation.source.value, budget);
            }
            _ => {}
        }
    }
    if let super::Datum::Text(text) = datum {
        return composite_ranged_tpl_text_source(text.term(), budget);
    }
    None
}

fn composite_ranged_tpl_text_source<'a>(
    term: &'a super::text::TextTerm,
    budget: &mut usize,
) -> Option<&'a super::FrozenValue> {
    let next = budget.checked_sub(1)?;
    *budget = next;
    match term {
        super::text::TextTerm::Resolved { term, literal: _ } => {
            composite_ranged_tpl_text_source(term, budget)
        }
        super::text::TextTerm::Capture {
            graph,
            strip_marker: false,
        } => {
            let mut inner = None;
            for part in &graph.parts {
                match part.content() {
                    super::TextPart::Frozen(value) if inner.is_none() => inner = Some(&value.value),
                    super::TextPart::Bytes(bytes) if bytes.is_empty() => {}
                    _ => return None,
                }
            }
            composite_ranged_tpl_source(inner?, budget)
        }
        _ => None,
    }
}

/// Extends `action_free` for an unknown `tpl` call over a concrete input path (directly or
/// through `toYaml` / `quote`) whose chart-authored default string is proved read-only and
/// `define`-free.
pub(super) fn scalar_default_readonly_tpl_ok(
    program: &Value,
    action_free: &Predicate,
    state: &State,
    db: &crate::analysis_db::IrAnalysisDb,
) -> Option<Predicate> {
    let mut budget = 32_usize;
    let mut wrappers = Vec::new();
    let path = scalar_tpl_input_within(program, &mut wrappers, &mut budget)?;
    if path.segments().any(Segment::is_each_member) {
        return None;
    }
    if state
        .heap
        .version
        .member_input_may_be_written(&path, super::heap_snapshot::MemberRead::Contents)
    {
        return None;
    }
    let (default_source, parsed) = db.chart_default_tpl_source(&path)?;
    if !parsed_tpl_is_read_only(&parsed, &state.namespace) {
        return None;
    }
    if !wrappers.is_empty()
        && !wrapped_default_source_is_read_only(default_source, &wrappers, &state.namespace, db)
    {
        return None;
    }
    let exact_default = Predicate::from(Guard::Eq {
        path,
        value: GuardValue::String(default_source.to_owned()),
    });
    if *action_free == Predicate::False {
        return Some(exact_default);
    }
    Some(
        state
            .heap
            .arena
            .predicate_memo
            .normalize(Predicate::Or(vec![action_free.clone(), exact_default])),
    )
}

#[derive(Clone, Copy)]
enum ScalarTplWrapper {
    Yaml,
    Quote,
}

fn parsed_tpl_is_read_only(
    parsed: &ParsedTemplateSource,
    namespace: &super::namespace::Namespace,
) -> bool {
    parsed.declarations.is_empty()
        && parsed.error.is_none()
        && parsed.inventory == crate::analysis_db::DefinitionInventory::Complete
        && parsed
            .root
            .syntax()
            .is_some_and(|syntax| !syntax.tree.root_node().has_error())
        && super::write_footprint::program_is_read_only(&parsed.root, namespace)
}

fn encode_yaml_scalar_candidates(source: &str) -> Option<Vec<String>> {
    if !source.is_ascii() {
        return None;
    }
    let has_control = source
        .bytes()
        .any(|byte| byte.is_ascii_control() && byte != b'\n');
    let mut candidates = Vec::new();
    if has_control {
        // Go `yaml.Marshal` switches to double-quoted escapes for control characters (`\t`, `\r`, ...).
        candidates.push(encode_go_quote(source)?);
    } else if source.contains('\n') {
        let mut block = String::from("|-\n");
        for line in source.split('\n') {
            block.push_str("  ");
            block.push_str(line);
            block.push('\n');
        }
        block.pop();
        candidates.push(block);
        if source.starts_with('\n')
            || source.ends_with('\n')
            || source
                .split('\n')
                .any(|line| line.ends_with(' ') || line.starts_with(' '))
        {
            candidates.push(encode_go_quote(source)?);
        }
    } else {
        // Go `sigs.k8s.io/yaml` (`gopkg.in/yaml.v2` / `v3`) encodes single-line template strings
        // as single-quoted YAML scalars, doubling `'` -> `''` (so `{{ 'a' }}` becomes invalid Go
        // template syntax `'{{ ''a'' }}'`).
        candidates.push(format!("'{}'", source.replace('\'', "''")));
    }
    candidates.sort();
    candidates.dedup();
    Some(candidates)
}

fn encode_go_quote(source: &str) -> Option<String> {
    if !source.is_ascii()
        || source
            .bytes()
            .any(|byte| byte.is_ascii_control() && !matches!(byte, b'\n' | b'\r' | b'\t'))
    {
        return None;
    }
    serde_json::to_string(source).ok()
}

fn wrapped_default_source_is_read_only(
    default_source: &str,
    wrappers: &[ScalarTplWrapper],
    namespace: &super::namespace::Namespace,
    db: &crate::analysis_db::IrAnalysisDb,
) -> bool {
    let mut texts = vec![default_source.to_owned()];
    for &wrapper in wrappers {
        let mut next = Vec::new();
        for text in &texts {
            match wrapper {
                ScalarTplWrapper::Yaml => {
                    let Some(encoded) = encode_yaml_scalar_candidates(text) else {
                        return false;
                    };
                    next.extend(encoded);
                }
                ScalarTplWrapper::Quote => {
                    let Some(encoded) = encode_go_quote(text) else {
                        return false;
                    };
                    next.push(encoded);
                }
            }
            if next.len() > 8 {
                return false;
            }
        }
        next.sort();
        next.dedup();
        texts = next;
    }
    texts.iter().all(|encoded| {
        let reparsed = db.parsed_source(encoded, None, "gotpl");
        parsed_tpl_is_read_only(&reparsed, namespace)
    })
}

fn scalar_tpl_input_within(
    program: &Value,
    wrappers: &mut Vec<ScalarTplWrapper>,
    budget: &mut usize,
) -> Option<ValuesPath> {
    let next = budget.checked_sub(1)?;
    *budget = next;
    let ValueNode::Leaf(Leaf { datum, origin }) = program.node.as_ref() else {
        return None;
    };
    if origin.derivation.is_none()
        && let Some(path) = &origin.identity
    {
        return Some(path.clone());
    }
    if let Some(derivation) = &origin.derivation
        && matches!(
            derivation.operation,
            super::relationship::ValueOperation::Format(
                super::relationship::TextFormat::String | super::relationship::TextFormat::Value
            ) | super::relationship::ValueOperation::Copy
        )
    {
        return scalar_tpl_input_within(&derivation.source.value, wrappers, budget);
    }
    if let super::Datum::Text(text) = datum {
        return scalar_tpl_text_input(text.term(), wrappers, budget);
    }
    None
}

fn scalar_tpl_text_input(
    term: &super::text::TextTerm,
    wrappers: &mut Vec<ScalarTplWrapper>,
    budget: &mut usize,
) -> Option<ValuesPath> {
    let next = budget.checked_sub(1)?;
    *budget = next;
    match term {
        super::text::TextTerm::Resolved { term, literal: _ } => {
            scalar_tpl_text_input(term, wrappers, budget)
        }
        super::text::TextTerm::Yaml { value, pretty: _ } => {
            let path = scalar_tpl_input_within(&value.value, wrappers, budget)?;
            wrappers.push(ScalarTplWrapper::Yaml);
            Some(path)
        }
        super::text::TextTerm::Quote { value } => {
            let path = scalar_tpl_input_within(&value.value, wrappers, budget)?;
            wrappers.push(ScalarTplWrapper::Quote);
            Some(path)
        }
        super::text::TextTerm::Capture {
            graph,
            strip_marker: _,
        } => {
            let mut inner = None;
            for part in &graph.parts {
                match part.content() {
                    super::TextPart::Frozen(value) if inner.is_none() => inner = Some(&value.value),
                    super::TextPart::Bytes(bytes) if bytes.is_empty() => {}
                    _ => return None,
                }
            }
            scalar_tpl_input_within(inner?, wrappers, budget)
        }
        super::text::TextTerm::Encoded {
            value: _,
            alphabet: _,
        }
        | super::text::TextTerm::Json {
            value: _,
            pretty: _,
            escape_html: _,
            literal: _,
        }
        | super::text::TextTerm::Tpl {
            source: _,
            result: _,
        }
        | super::text::TextTerm::Indent {
            value: _,
            width: _,
            newline: _,
        } => None,
    }
}

fn ranged_collection_unchanged(
    state: &State,
    member: &RangedTplMember,
    wildcard: &ValuesPath,
) -> bool {
    if state
        .heap
        .version
        .member_input_may_be_written(wildcard, super::heap_snapshot::MemberRead::Contents)
    {
        return false;
    }
    let inputs = state.heap.arena.input_objects.borrow();
    let mut query =
        super::relationship::RelationshipQuery::new(&inputs, &state.heap.arena.predicate_memo, 128);
    query.original_unchanged(&member.collection, &state.heap.version)
        && member
            .source_heap
            .as_ref()
            .is_none_or(|heap| query.original_unchanged(&member.collection, heap))
}

fn taf_implies_ranged_action_free(
    state: &State,
    taf: &Predicate,
    member_path: Option<&ValuesPath>,
    action_free: &Predicate,
) -> bool {
    state
        .heap
        .arena
        .predicate_memo
        .exactly_implies(taf, action_free)
        || member_path.is_some_and(|member| {
            let member_taf = Predicate::from(Guard::MatchesValue {
                path: member.clone(),
                pattern: helm_schema_core::ValuePattern::TemplateActionFree.into(),
            });
            state
                .heap
                .arena
                .predicate_memo
                .exactly_implies(&member_taf, action_free)
                || super::text_actions::is_action_free_member_input(action_free, member)
        })
}

fn collect_readonly_ranged_defaults(
    state: &State,
    db: &crate::analysis_db::IrAnalysisDb,
    member: &RangedTplMember,
    branch_guards: &[RangedBranchGuard],
) -> Vec<String> {
    let mut readonly_defaults = std::collections::BTreeSet::new();
    for default_source in db.chart_default_member_programs(&member.collection) {
        if member.yaml_serialized {
            let branch_ok = branch_guards.iter().all(|guard| {
                matches!(guard, RangedBranchGuard::Predicate(predicate) if *predicate == Predicate::True)
            });
            if !branch_ok {
                continue;
            }
        } else {
            if member.strip_marker && default_source.contains("<no value>") {
                continue;
            }
            let branch_ok = branch_guards.iter().all(|guard| match guard {
                RangedBranchGuard::StringCheck(subject) => Rc::ptr_eq(subject, &member.leaf_node),
                RangedBranchGuard::Predicate(predicate) => {
                    if let Some(member_path) = &member.member_path {
                        let equal = Predicate::from(Guard::Eq {
                            path: member_path.clone(),
                            value: GuardValue::String(default_source.to_owned()),
                        });
                        state
                            .heap
                            .arena
                            .predicate_memo
                            .exactly_implies(&equal, predicate)
                    } else {
                        *predicate == Predicate::True
                    }
                }
            });
            if !branch_ok {
                continue;
            }
        }
        let parsed = db.parsed_source(default_source, None, "gotpl");
        if !parsed_tpl_is_read_only(&parsed, &state.namespace) {
            continue;
        }
        readonly_defaults.insert(default_source.to_owned());
    }
    readonly_defaults.into_iter().collect()
}

fn active_path_excludes_string(
    state: &State,
    leaf_node: &Rc<ValueNode>,
    member_path: Option<&ValuesPath>,
) -> bool {
    for link in state.active.links() {
        let edge = link.edge();
        if !edge.taken
            && edge
                .test
                .string_check
                .as_ref()
                .is_some_and(|subject| Rc::ptr_eq(subject, leaf_node))
        {
            return true;
        }
        if let Some(member) = member_path {
            let not_string = Predicate::from(Guard::TypeIs {
                path: member.clone(),
                schema_type: "string".to_owned(),
            })
            .negated();
            let edge_pred = if edge.taken {
                &edge.test.when_true
            } else {
                &edge.test.when_false
            };
            if edge.test.coverage == super::Coverage::Exact
                && state
                    .heap
                    .arena
                    .predicate_memo
                    .exactly_implies(edge_pred, &not_string)
            {
                return true;
            }
        }
    }
    false
}

enum RangedBranchGuard {
    Predicate(Predicate),
    StringCheck(Rc<ValueNode>),
}

struct RangedTplMember {
    collection: ValuesPath,
    member_path: Option<ValuesPath>,
    source_heap: Option<Rc<super::HeapVersion>>,
    leaf_node: Rc<ValueNode>,
    strip_marker: bool,
    yaml_serialized: bool,
}

fn ranged_tpl_member_within(
    program: &Value,
    branch_guards: &mut Vec<RangedBranchGuard>,
    budget: &mut usize,
) -> Option<RangedTplMember> {
    let next = budget.checked_sub(1)?;
    *budget = next;
    match program.node.as_ref() {
        ValueNode::Select { decision, yes, no } => {
            let saved = branch_guards.len();
            if let Some(subject) = &decision.string_check {
                branch_guards.push(RangedBranchGuard::StringCheck(Rc::clone(subject)));
                if let Some(found) = ranged_tpl_member_within(yes, branch_guards, budget) {
                    return Some(found);
                }
                branch_guards.truncate(saved);
                return None;
            }
            let [when_true, when_false] = decision.certified_guards()?;
            if *when_true != Predicate::False {
                branch_guards.push(RangedBranchGuard::Predicate(when_true.clone()));
                if let Some(found) = ranged_tpl_member_within(yes, branch_guards, budget) {
                    return Some(found);
                }
                branch_guards.truncate(saved);
            }
            if *when_false != Predicate::False {
                branch_guards.push(RangedBranchGuard::Predicate(when_false.clone()));
                if let Some(found) = ranged_tpl_member_within(no, branch_guards, budget) {
                    return Some(found);
                }
                branch_guards.truncate(saved);
            }
            None
        }
        ValueNode::Leaf(Leaf { datum, origin }) => {
            if origin.derivation.is_none()
                && let Some(path) = &origin.identity
                && path.segments().last().is_some_and(Segment::is_each_member)
                && let Some(collection) = path.parent()
            {
                return Some(RangedTplMember {
                    collection,
                    member_path: Some(path.clone()),
                    source_heap: None,
                    leaf_node: Rc::clone(&program.node),
                    strip_marker: false,
                    yaml_serialized: false,
                });
            }
            if let Some(derivation) = &origin.derivation {
                match &derivation.operation {
                    super::relationship::ValueOperation::Item(_) => {
                        if let Some(collection) = derivation.source.identity() {
                            return Some(RangedTplMember {
                                collection: collection.clone(),
                                member_path: None,
                                source_heap: Some(Rc::clone(&derivation.source.heap)),
                                leaf_node: Rc::clone(&program.node),
                                strip_marker: false,
                                yaml_serialized: false,
                            });
                        }
                    }
                    super::relationship::ValueOperation::Format(
                        super::relationship::TextFormat::String
                        | super::relationship::TextFormat::Value,
                    )
                    | super::relationship::ValueOperation::Copy => {
                        return ranged_tpl_member_within(
                            &derivation.source.value,
                            branch_guards,
                            budget,
                        );
                    }
                    _ => {}
                }
            }
            if let super::Datum::Text(text) = datum {
                return ranged_tpl_text_member(text.term(), branch_guards, budget);
            }
            None
        }
    }
}

fn ranged_tpl_text_member(
    term: &super::text::TextTerm,
    branch_guards: &mut Vec<RangedBranchGuard>,
    budget: &mut usize,
) -> Option<RangedTplMember> {
    let next = budget.checked_sub(1)?;
    *budget = next;
    match term {
        super::text::TextTerm::Resolved { term, literal: _ } => {
            ranged_tpl_text_member(term, branch_guards, budget)
        }
        super::text::TextTerm::Yaml { value, pretty: _ } => {
            let mut found = ranged_tpl_member_within(&value.value, branch_guards, budget)?;
            found.yaml_serialized = true;
            Some(found)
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
            let mut found = ranged_tpl_member_within(inner?, branch_guards, budget)?;
            found.strip_marker |= *strip_marker;
            Some(found)
        }
        _ => None,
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
