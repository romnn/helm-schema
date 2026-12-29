use super::eval::{Executor, local_name, normal};
use super::relationship::{Item, RelationshipQuery, ValueOperation};
use super::{
    Coverage, Datum, Exit, Flow, Leaf, Normal, ObjectData, Remainder, State, Value, ValueNode,
};
use crate::losses::lost;
use helm_schema_ast::TemplateExpr;
use helm_schema_core::{
    CollectionDomain, CollectionQuantifier, Conjunction, Guard, GuardValue, Predicate,
    PredicateKind, Segment, ValuesPath,
};
use helm_schema_syntax::{ActionKind, ControlKind, Span, TemplateAction, TextTrim, trim_text_span};
use std::collections::BTreeSet;
use std::rc::Rc;

struct Program<'a> {
    source: &'a str,
    path: Option<&'a str>,
    syntax: &'a crate::analysis_db::ParsedProgramSyntax,
}
#[derive(Clone, Copy)]
struct Window {
    start: usize,
    end: usize,
}
const MAX_RANGE_ENTRIES: usize = 32;

struct RangeEntry {
    key: Value,
    value: Value,
    present: Option<Rc<super::FrozenTest>>,
}
enum RangeInput {
    Exact(Vec<RangeEntry>),
    Summary(RangeSummary),
    Invalid,
}
struct RangeSummary {
    first: Option<RangeEntry>,
    key: Option<Value>,
    member: Value,
}
/// One execution of a range body, split by where each exit continues.
struct LoopPass {
    backedge: Vec<Exit>,
    breaks: Vec<Exit>,
    other: Vec<Exit>,
}

struct RangeExits {
    completed: Vec<Exit>,
    backedge: Vec<Exit>,
    continuation: Option<Rc<super::RepeatedOutput>>,
}

impl RangeExits {
    fn into_exits(self, source: &Value) -> impl Iterator<Item = Exit> {
        let Self {
            completed,
            backedge,
            continuation,
        } = self;
        completed
            .into_iter()
            .chain(backedge.into_iter().map(move |mut exit| {
                if matches!(exit.flow, Flow::Normal(_)) {
                    // A finished range statement references no object.
                    exit.flow = Flow::Normal(Normal {
                        value: super::heap::unknown_member(
                            &[],
                            BTreeSet::new(),
                            lost!(flat LoopSummary),
                        ),
                    });
                    if let Some(continuation) = &continuation {
                        exit.state.output.repeat(Rc::clone(continuation));
                    } else {
                        let unknown = super::heap::unknown_member(
                            &[],
                            source.inputs(),
                            lost!(flat LoopSummary),
                        );
                        exit.state.output.emit(exit.state.heap.freeze(&unknown));
                    }
                }
                exit
            }))
    }
}

impl LoopPass {
    fn record_repeated_failures(
        &mut self,
        entry: &State,
        collection: &ValuesPath,
        enter: &Rc<super::FrozenTest>,
    ) {
        let condition = super::output::RuntimeCondition::at_requirement(entry);
        let backedge = &mut self.backedge;
        self.other.retain_mut(|exit| {
            if !matches!(
                exit.flow,
                Flow::Abort(super::AbortReason::Type | super::AbortReason::Fail)
            ) || !exit.state.active.exported_coverage_exact()
            {
                return true;
            }
            let super::path::Divergence {
                common: _,
                left,
                right,
            } = entry.active.diverge(&exit.state.active);
            if !left.is_empty() {
                return true;
            }
            // A valid two-variable range visits its first member exactly when the collection is truthy.
            let mut guards = vec![Predicate::from(Guard::Truthy {
                path: collection.clone(),
            })];
            guards.extend(right.into_iter().filter_map(|link| {
                let edge = link.edge();
                (link.kind().is_exported() && !Rc::ptr_eq(&edge.test, enter)).then(|| {
                    if edge.taken {
                        edge.test.when_true.clone()
                    } else {
                        edge.test.when_false.clone()
                    }
                })
            }));
            let live = Predicate::all(guards);
            let live = if matches!(exit.flow, Flow::Abort(super::AbortReason::Fail)) {
                let Some(lifted) = key_match_failure(collection, &live) else {
                    return true;
                };
                lifted
            } else {
                live
            };
            if live.contains_approximation()
                || live
                    .value_paths()
                    .iter()
                    .any(|path| path.segments().any(Segment::is_each_member))
            {
                return true;
            }
            exit.state.record_consumption(
                ValuesPath::default(),
                super::ConsumptionDomain::KnownFailure,
                &[],
                &live,
                &condition,
                &entry.body_loops(),
            );
            // The exact failure already belongs to the loop's entry proof.
            // Its observations survive without treating the failed body as a file-wide alternative.
            for next in backedge.iter_mut() {
                next.state.retain_loop_facts(&exit.state);
            }
            backedge.is_empty()
        });
    }

    fn covers_repetition(&self, entry: &State, scope: super::loops::CarriedScope<'_>) -> bool {
        self.repeats(|exit| super::loops::covers(entry, &exit.state, scope))
    }

    fn repeats(&self, covers: impl Fn(&Exit) -> bool) -> bool {
        // On a successful render a member can be skipped only by leaving the loop.
        // A stable backedge gives the next member the same input and bindings.
        self.breaks.is_empty()
            && self
                .other
                .iter()
                .all(|exit| matches!(exit.flow, Flow::Abort(_)))
            && self.backedge.iter().chain(&self.other).all(covers)
    }

    /// Whether the pass repeats once every atom it stated `holds`.
    fn repeats_where(
        &self,
        entry: &State,
        scope: super::loops::CarriedScope<'_>,
        holds: impl Fn(&Predicate) -> bool,
    ) -> bool {
        self.repeats(|exit| {
            // The atoms the pass stated beyond the entry's hold already under the restriction
            // that `holds` stands for.
            let arena = &entry.heap.arena;
            let stated = arena.validity_atoms_since(&exit.state.validity, &entry.validity);
            if !stated.iter().all(|ok| ok.as_ref().is_some_and(&holds)) {
                return false;
            }
            let mut covered = entry.clone();
            covered.validity = arena.join_validity(&entry.validity, &exit.state.validity);
            super::loops::covers(&covered, &exit.state, scope)
        })
    }

    /// The weakest restriction on the ranged collection under which the `tpl` programs of the
    /// pass only read, so that it repeats for every member.
    fn harmless_members(
        &self,
        entry: &State,
        scope: super::loops::CarriedScope<'_>,
        collection: &ValuesPath,
        member: &ValuesPath,
    ) -> Option<Guard> {
        let restriction = |pattern| Guard::MatchesValue {
            path: collection.clone(),
            pattern,
        };
        if let Some(region) = entry
            .read_only_defaults()
            .and_then(|defaults| defaults.region(collection))
        {
            let restriction = restriction(region);
            let harmless = Predicate::from(restriction.clone());
            if self.repeats_where(entry, scope, |ok| harmless.exactly_implies(ok)) {
                return Some(restriction);
            }
        }
        self.repeats_where(entry, scope, |ok| {
            super::text_actions::is_action_free_member_input(ok, member)
        })
        .then(|| restriction(helm_schema_core::ValuePattern::TemplateActionFree.into()))
    }

    fn always_aborts(&self, entry: &State, scope: super::loops::CarriedScope<'_>) -> bool {
        self.backedge.is_empty() && !self.other.is_empty() && self.covers_repetition(entry, scope)
    }

    fn output_continuation(
        &self,
        entry: &State,
        source: &Value,
    ) -> Option<Rc<super::RepeatedOutput>> {
        let outputs = |exits: &[Exit]| {
            exits
                .iter()
                .map(|exit| exit.state.output.suffix_after(&entry.output))
                .collect::<Option<Vec<_>>>()
        };
        Some(Rc::new(super::RepeatedOutput {
            bodies: outputs(&self.backedge)?,
            breaks: outputs(&self.breaks)?,
            inputs: source.inputs(),
        }))
    }

    fn finish_input_range(self, entry: &State, source: &Value) -> RangeExits {
        let continuation = self.output_continuation(entry, source);
        let Self {
            mut backedge,
            breaks,
            mut other,
        } = self;
        for exit in backedge.iter_mut().chain(&mut other) {
            exit.state.retain_rendered_uses_since(entry);
        }
        other.extend(breaks);
        RangeExits {
            completed: other,
            backedge,
            continuation,
        }
    }

    fn member_demands(
        &self,
        prior: &super::history::History<super::Consumption>,
        member: &helm_schema_core::ValuesPath,
    ) -> Vec<&super::Consumption> {
        super::Consumption::distinct(
            self.backedge
                .iter()
                .chain(&self.breaks)
                .chain(&self.other)
                .flat_map(|exit| exit.state.consumptions.since(prior))
                .filter(|fact| {
                    (&fact.path == member || fact.path.is_descendant_of(member))
                        && matches!(
                            fact.domain,
                            super::ConsumptionDomain::Known { .. }
                                | super::ConsumptionDomain::KnownFailure
                        )
                }),
        )
    }
}

fn key_match_failure(collection: &ValuesPath, live: &Predicate) -> Option<Predicate> {
    let conjunction = Conjunction::new([live.clone()]);
    let mut pattern = None;
    let mut guards = Vec::new();
    for test in conjunction.as_slice() {
        if let PredicateKind::Guard(Guard::RangeKeyMatches {
            path,
            pattern: regex,
        }) = test.kind()
        {
            if path != collection || pattern.replace(regex).is_some() {
                return None;
            }
        } else {
            guards.push(test.clone());
        }
    }
    // A repeating range with a failing key rejects the whole collection.
    guards.push(Predicate::from(Guard::CollectionPattern {
        path: collection.clone(),
        domain: CollectionDomain::ObjectKeys,
        quantifier: CollectionQuantifier::Any,
        pattern: pattern?.clone(),
    }));
    Some(Predicate::all(guards))
}

fn input_member_pass(
    entry: &mut State,
    collection: &ValuesPath,
    source: &Value,
    bindings: &RangeBindings,
    enter: &Rc<super::FrozenTest>,
    run: impl Fn(State, &RangeEntry) -> LoopPass,
) -> Option<LoopPass> {
    let rebound = bindings.rebound();
    let scope = super::loops::CarriedScope {
        frames: entry.frames.len(),
        rebound: &rebound,
    };
    let mut member = collection.clone();
    member.push_each_member();
    if entry
        .heap
        .version
        .member_input_may_be_written(&member, super::heap_snapshot::MemberRead::Slot)
    {
        return None;
    }
    let key = if bindings.key.is_some() {
        let map_key = first_range_key(entry, source, collection);
        input_range_key(entry, collection, map_key)
    } else {
        Value::unknown()
    };
    let representative = RangeEntry {
        present: None,
        key,
        value: Value::input(member.clone()),
    };
    let mut pass = run(entry.fork(Rc::clone(enter), true), &representative);
    let stable = pass.covers_repetition(entry, scope);
    if stable && bindings.key.is_some() {
        pass.record_repeated_failures(entry, collection, enter);
        return Some(pass);
    }
    let demands = pass.member_demands(&entry.consumptions, &member);
    let emits = emits_stable_single_var_pass(entry, &pass, stable);
    if demands.is_empty() && !emits {
        return None;
    }
    let mut restrictions = Vec::new();
    if bindings.key.is_none()
        && entry.heap.freeze(&entry.consumed(source)).go_type() == super::kinds::GoType::Unknown
    {
        if demands.is_empty() {
            return single_var_range_pass(entry, collection, member, enter, scope, &run);
        }
        let index = Value::scalar(
            super::ScalarType::Int64,
            Some(super::scalar_value::ScalarContent::Literal(
                GuardValue::Int(0),
            )),
        );
        let first = run(
            entry.clone(),
            &RangeEntry {
                present: None,
                key: Value::unknown(),
                value: index,
            },
        );
        // A positive count that gets past index zero can print different text.
        if !first.always_aborts(entry, scope) {
            let either =
                single_var_range_pass(entry, collection, member.clone(), enter, scope, &run);
            if either.is_some() {
                return either;
            }
            restrictions.push(Guard::NotTypeIs {
                path: collection.clone(),
                schema_type: "integer".to_owned(),
            });
        }
    }
    if stable && restrictions.is_empty() {
        return Some(pass);
    }
    if !stable {
        restrictions.push(
            pass.harmless_members(entry, scope, collection, &member)
                .unwrap_or_else(|| Guard::AtMostOneMember {
                    path: collection.clone(),
                }),
        );
    }
    for fact in demands {
        let mut fact = fact.clone();
        fact.restrict_to(&restrictions);
        entry.consumptions.push(fact);
    }
    None
}

fn emits_stable_single_var_pass(entry: &State, pass: &LoopPass, stable: bool) -> bool {
    stable
        && pass.other.is_empty()
        && pass.breaks.is_empty()
        && pass
            .backedge
            .iter()
            .any(|exit| exit.state.output.parts.len() > entry.output.parts.len())
}

/// Executes a single-variable range over an untyped input whose runtime element is either a
/// collection member (`array | object`) or an `int64` count (`0..n`) under `--set` (ADR 0044).
fn single_var_range_pass(
    entry: &State,
    collection: &ValuesPath,
    member: ValuesPath,
    enter: &Rc<super::FrozenTest>,
    scope: super::loops::CarriedScope<'_>,
    run: &impl Fn(State, &RangeEntry) -> LoopPass,
) -> Option<LoopPass> {
    // One test: a round runs only over a list, a map or a count. A demand on a member keeps a plain
    // chain of tests, which "an array or an object" would branch.
    let count = Predicate::from(Guard::TypeIs {
        path: collection.clone(),
        schema_type: "integer".to_owned(),
    });
    let is_collection = entry
        .heap
        .arena
        .decision(count.negated(), count, Coverage::Exact);
    let selected = Value::select(
        is_collection,
        Value::input(member),
        Value::scalar(super::ScalarType::Int64, None),
    );
    let selected_pass = run(
        entry.fork(Rc::clone(enter), true),
        &RangeEntry {
            present: None,
            key: Value::unknown(),
            value: selected,
        },
    );
    selected_pass
        .covers_repetition(entry, scope)
        .then_some(selected_pass)
}

fn input_range_key(state: &State, collection: &ValuesPath, map_key: Value) -> Value {
    let array = Predicate::from(Guard::TypeIs {
        path: collection.clone(),
        schema_type: "array".to_owned(),
    });
    Value::select(
        state
            .heap
            .arena
            .decision(array.clone(), array.negated(), Coverage::Exact),
        Value::scalar(super::ScalarType::Int, None),
        map_key,
    )
}

fn input_range_enter(state: &State, path: &ValuesPath) -> Rc<super::FrozenTest> {
    let nonempty = Predicate::from(Guard::Range { path: path.clone() });
    state
        .heap
        .arena
        .decision(nonempty.clone(), nonempty.negated(), Coverage::Exact)
}

/// Two-variable `range` in Go `text/template` accepts only maps, slices, and nil (never integers).
/// When the collection is an unmodified input whose reach guard already proves it truthy (with no
/// prior opaque write able to clear it), zero iterations can occur only on non-iterable inputs
/// where `range` aborts.
fn range_zero_iterations_possible(
    state: &State,
    input: Option<&ValuesPath>,
    two_variables: bool,
) -> bool {
    !input.is_some_and(|path| {
        two_variables
            && state
                .validity_reading_path(&Predicate::True, path)
                .is_none()
            && !state
                .heap
                .arena
                .predicate_memo
                .may_be_true(Predicate::all(vec![
                    super::validity::over_approximate(&state.path_predicate()),
                    Predicate::truthy_path(path.encode()).negated(),
                ]))
    })
}

fn enter_range_iteration(
    mut state: State,
    bindings: &RangeBindings,
    input: Option<&ValuesPath>,
    source: &Value,
    entry_value: &Value,
    entry_key: Option<&Value>,
    id: Option<super::LoopId>,
) -> State {
    state.enter_scope(Some(entry_value.clone()));
    if let Some(name) = &bindings.key {
        // An index or a map key carries no heap reference.
        let key = entry_key
            .cloned()
            .unwrap_or_else(|| summarized_range_key(&state, input, source));
        bind_range(&mut state, name, key, bindings.assignment);
    }
    if let Some(name) = &bindings.value {
        bind_range(&mut state, name, entry_value.clone(), bindings.assignment);
    }
    if let Some(id) = id {
        state.loops.push(super::LoopFrame { id, in_else: false });
    }
    state
}

fn summarized_range_key(state: &State, input: Option<&ValuesPath>, source: &Value) -> Value {
    let described = |key| described_range_key(state, source, key);
    match input {
        None if state.heap.freeze(source).go_type() == super::kinds::GoType::Map => described(
            Value::scalar(super::ScalarType::String, None)
                .with_influences(source.inputs(), lost!(flat Range)),
        ),
        None => described(super::heap::unknown_member(
            &[],
            source.inputs(),
            lost!(flat Range),
        )),
        Some(path) => input_range_key(
            state,
            path,
            described(Value::scalar(super::ScalarType::String, None)),
        ),
    }
}

/// The map key a pass over the input `collection` binds. An enclosing range can bind a different
/// key of the same collection.
fn first_range_key(entry: &State, source: &Value, collection: &ValuesPath) -> Value {
    let key = |content| Value::scalar(super::ScalarType::String, content);
    if entry.in_loop_body() {
        described_range_key(entry, source, key(None))
    } else {
        key(Some(super::scalar_value::ScalarContent::RangeKey(
            collection.clone(),
        )))
    }
}

/// A key of some entry of `collection`: it is one of the strings the collection holds.
fn described_range_key(state: &State, collection: &Value, key: Value) -> Value {
    match super::string_contents::StringContents::of(collection, state) {
        Some(strings) => Rc::new(strings.of_one_string()).describe(key, &state.heap),
        None => key,
    }
}

impl Executor<'_> {
    #[cfg(test)]
    pub(super) fn body(&self, source: &str, path: Option<&str>, state: State) -> Vec<Exit> {
        let source = self.db.parsed_source(source, path, path.unwrap_or("gotpl"));
        self.parsed_body(&source.root, state)
    }

    pub(super) fn parsed_body(
        &self,
        parsed: &crate::analysis_db::ParsedProgram,
        state: State,
    ) -> Vec<Exit> {
        let program = state.heap.arena.program();
        self.execute_parsed_body(
            parsed.source(),
            parsed.source_path(),
            parsed.syntax(),
            state,
            program,
        )
    }

    pub(super) fn parsed_file_body(
        &self,
        source: &str,
        path: Option<&str>,
        syntax: Option<&crate::analysis_db::ParsedProgramSyntax>,
        state: State,
        occurrence: &super::session::FileOccurrence,
    ) -> Vec<Exit> {
        self.execute_parsed_body(source, path, syntax, state, occurrence.program)
    }

    fn execute_parsed_body(
        &self,
        source: &str,
        path: Option<&str>,
        syntax: Option<&crate::analysis_db::ParsedProgramSyntax>,
        mut state: State,
        program: u64,
    ) -> Vec<Exit> {
        state.program = program;
        let Some(syntax) = syntax.filter(|syntax| !syntax.tree.root_node().has_error()) else {
            state.invocation_records_complete = false;
            super::operations::invalidate(&mut state, lost!(UnparsedAction));
            state.output.emit(state.heap.freeze(&Value::unknown()));
            return normal(state, Value::unknown());
        };
        // A loop-free body whose static text-term upper bound fits below `OUTPUT_EVENT_LIMIT`
        // cannot overflow an initially empty output buffer.
        if state.output.parts.is_empty()
            && syntax
                .text_term_bound
                .is_some_and(|bound| bound < super::output::OUTPUT_EVENT_LIMIT)
        {
            state.output.counter = None;
        }
        let program = Program {
            source,
            path,
            syntax,
        };
        self.window(
            &program,
            Window {
                start: 0,
                end: source.len(),
            },
            normal(state, Value::nil()),
        )
    }
    fn window(&self, program: &Program<'_>, window: Window, exits: Vec<Exit>) -> Vec<Exit> {
        let mut exits = super::window_exits::WindowExits::new(exits);
        let mut cursor = window.start;
        let mut index = program
            .syntax
            .actions
            .partition_point(|action| action.span.start < window.start);
        while let Some(action) = program
            .syntax
            .actions
            .get(index)
            .copied()
            .filter(|action| action.span.start < window.end)
        {
            let span = literal_span(program, index, Span::new(cursor, action.span.start));
            let bytes = program.source.get(span.start..span.end).unwrap_or_default();
            exits.emit_bytes(span, program.path, bytes);
            cursor = action.span.end;
            let mut next = exits.next_buffer();
            for chunk in exits.into_chunks() {
                let mut exit = match chunk {
                    super::window_exits::WindowChunk::Single(exit) => *exit,
                    super::window_exits::WindowChunk::Terminal(run) => {
                        next.forward(run);
                        continue;
                    }
                };
                if !matches!(exit.flow, Flow::Normal(_)) {
                    next.push(exit);
                    continue;
                }
                match action.kind {
                    ActionKind::Output {
                        expr_span: _,
                        render_indent: _,
                    }
                    | ActionKind::Assign => {
                        next.extend(self.output_action(program, action, exit.state));
                    }
                    ActionKind::RegionOpen {
                        region,
                        kind,
                        region_end,
                    } => {
                        next.extend(
                            self.region(program, action, region, kind, region_end, exit.state),
                        );
                    }
                    ActionKind::Break | ActionKind::Continue => {
                        let is_break = matches!(action.kind, ActionKind::Break);
                        let target = if is_break {
                            exit.state.break_target()
                        } else {
                            exit.state.continue_target()
                        };
                        if let Some(id) = target {
                            exit.flow = if is_break {
                                Flow::Break(id)
                            } else {
                                Flow::Continue(id)
                            };
                        } else {
                            super::operations::invalidate(&mut exit.state, lost!(UnknownVariable));
                        }
                        next.push(exit);
                    }
                    ActionKind::TemplateComment => next.push(exit),
                    ActionKind::RegionBranch { region: _ }
                    | ActionKind::RegionEnd { region: _ }
                    | ActionKind::Error => {
                        super::operations::invalidate(&mut exit.state, lost!(UnparsedAction));
                        next.push(exit);
                    }
                }
            }
            exits = next.finish();
            if let ActionKind::RegionOpen {
                region_end,
                region: _,
                kind: _,
            } = action.kind
            {
                cursor = region_end;
                index = program
                    .syntax
                    .actions
                    .partition_point(|action| action.span.start < region_end);
            } else {
                index += 1;
            }
        }
        let span = literal_span(program, index, Span::new(cursor, window.end));
        exits.emit_bytes(
            span,
            program.path,
            program.source.get(span.start..span.end).unwrap_or_default(),
        );
        exits.into_exits()
    }
    fn output_action(
        &self,
        program: &Program<'_>,
        action: TemplateAction,
        state: State,
    ) -> Vec<Exit> {
        let rendered = matches!(action.kind, ActionKind::Output { .. });
        let expressions = program
            .syntax
            .expressions
            .at(action.span)
            .map(|parsed| parsed.expressions.as_ref())
            .unwrap_or_default();
        let mut action_exits = normal(state, Value::nil());
        for expression in expressions {
            let mut evaluated = super::ExitBuffer::default();
            for exit in action_exits {
                match exit.flow {
                    Flow::Normal(_) => {
                        evaluated.extend(self.expression(
                            expression,
                            exit.state,
                            action.span.start,
                        ));
                    }
                    flow => evaluated.push(Exit {
                        state: exit.state,
                        flow,
                    }),
                }
            }
            action_exits = evaluated.finish();
        }
        for exit in &mut action_exits {
            if let Flow::Normal(value) = &exit.flow {
                exit.state
                    .observe(action.span, program.path, &value.value, rendered);
            }
        }
        action_exits
    }
    fn region(
        &self,
        program: &Program<'_>,
        opener: TemplateAction,
        region: usize,
        kind: ControlKind,
        end: usize,
        mut state: State,
    ) -> Vec<Exit> {
        if kind == ControlKind::Define {
            return normal(state, Value::nil());
        }
        if kind == ControlKind::Block {
            let mut exits = if let Some(call) = program.syntax.block_calls.get(&opener.span.start) {
                self.expression(call, state, opener.span.start)
            } else {
                super::operations::invalidate(&mut state, lost!(UnparsedAction));
                normal(state, Value::unknown())
            };
            for exit in &mut exits {
                if let Flow::Normal(value) = &exit.flow {
                    exit.state
                        .observe(opener.span, program.path, &value.value, true);
                }
            }
            return exits;
        }
        let boundaries: Vec<_> = program.syntax.actions.iter().copied().filter(|action| action.span.start > opener.span.start && action.span.start < end && matches!(action.kind, ActionKind::RegionBranch { region: candidate } | ActionKind::RegionEnd { region: candidate } if candidate == region)).collect();
        if kind == ControlKind::Range {
            return self.range(program, opener, &boundaries, state);
        }
        let entry = state.active.clone();
        state.enter_scope(None);
        let mut pending = vec![state];
        let mut results = super::ExitBuffer::default();
        let mut header = opener;
        for boundary in &boundaries {
            let mut next = super::StateBuffer::default();
            for state in pending {
                let expression = program
                    .syntax
                    .expressions
                    .at(header.span)
                    .and_then(|parsed| parsed.expressions.first());
                let evaluated = match expression {
                    Some(expression) => self.expression(expression, state, header.span.start),
                    None => normal(state, Value::literal(GuardValue::Bool(true))),
                };
                for mut exit in evaluated {
                    let Flow::Normal(value) = exit.flow else {
                        results.push(exit);
                        continue;
                    };
                    exit.state
                        .observe(header.span, program.path, &value.value, false);
                    let test = exit.state.test(&value.value);
                    for taken in [true, false] {
                        if test.coverage == Coverage::Exact
                            && (if taken {
                                &test.when_true
                            } else {
                                &test.when_false
                            }) == &Predicate::False
                        {
                            continue;
                        }
                        let mut state = exit.state.fork(Rc::clone(&test), taken);
                        if state.path_is_infeasible() {
                            continue;
                        }
                        if taken {
                            let dot = (kind == ControlKind::With && expression.is_some())
                                .then(|| value.value.clone());
                            state.enter_scope(dot);
                            let mut branch = self.window(
                                program,
                                Window {
                                    start: header.span.end,
                                    end: boundary.span.start,
                                },
                                normal(state, Value::nil()),
                            );
                            for exit in &mut branch {
                                exit.state.leave_scope();
                            }
                            results.extend(branch);
                        } else {
                            next.push(state);
                        }
                    }
                }
            }
            pending = next.finish();
            header = *boundary;
            if matches!(boundary.kind, ActionKind::RegionEnd { .. }) {
                break;
            }
        }
        for state in pending {
            results.extend(normal(state, Value::nil()));
        }
        let mut results = results.exits;
        for exit in &mut results {
            exit.state.leave_scope();
        }
        settled(&entry, reconverge(results))
    }
    #[tracing::instrument(skip_all)]
    fn range(
        &self,
        program: &Program<'_>,
        opener: TemplateAction,
        boundaries: &[TemplateAction],
        mut state: State,
    ) -> Vec<Exit> {
        let entry = state.active.clone();
        state.enter_scope(None);
        let node = node_at(
            program.syntax.tree.root_node(),
            opener.span.start,
            "range_action",
        );
        let header =
            node.and_then(|node| helm_schema_ast::range_header_from_source(node, program.source));
        let expression = header.as_ref().map(helm_schema_ast::TemplateHeader::expr);
        let source = expression.map(|expression| match expression {
            TemplateExpr::VariableDefinition { value, .. }
            | TemplateExpr::Assignment { value, .. } => value.as_ref(),
            other => other,
        });
        let evaluated = match source {
            Some(expression) => self.expression(expression, state, opener.span.start),
            None => normal(state, Value::unknown()),
        };
        let Some(first_boundary) = boundaries.first() else {
            return evaluated;
        };
        let body = Window {
            start: opener.span.end,
            end: first_boundary.span.start,
        };
        let bindings = range_bindings(node, expression, program.source, body);
        let mut results = super::ExitBuffer::default();
        for mut exit in evaluated {
            let Flow::Normal(value) = exit.flow else {
                results.push(exit);
                continue;
            };
            exit.state.record_requirement(
                &value.value,
                &Predicate::True,
                super::query::RequirementKind::Range {
                    allow_integer: bindings.key.is_none(),
                },
            );
            exit.state.record_container_read(&value.value);
            exit.state
                .observe(opener.span, program.path, &value.value, false);
            for (mut state, ranged_value, domain) in
                range_inputs(exit.state, value.value, bindings.key.is_some())
            {
                for name in [bindings.key.as_deref(), bindings.value.as_deref()]
                    .into_iter()
                    .flatten()
                {
                    bind_range(&mut state, name, ranged_value.clone(), bindings.assignment);
                }
                for (state, input) in self
                    .range_cases(state, &ranged_value, domain, program, &bindings)
                    .into_iter()
                    .flatten()
                {
                    match input {
                        RangeInput::Exact(entries) => results.extend(
                            self.exact_range(program, boundaries, &bindings, entries, state),
                        ),
                        RangeInput::Summary(summary) => results.extend(self.unknown_range(
                            program,
                            boundaries,
                            &state,
                            &ranged_value,
                            &bindings,
                            summary,
                        )),
                        RangeInput::Invalid => results.push(Exit {
                            state,
                            flow: Flow::Abort(super::AbortReason::Type),
                        }),
                    }
                }
            }
        }
        // The enclosing continuation sees the heap and outer assignments, but no range
        // declarations or value from its body. Join after those bindings leave scope.
        let mut results = results.exits;
        for exit in &mut results {
            exit.state.leave_scope();
            if let Flow::Normal(normal) = &mut exit.flow {
                normal.value = Value::nil();
            }
        }
        settled(&entry, reconverge(results))
    }
    fn range_cases(
        &self,
        state: State,
        value: &Value,
        domain: RangeInput,
        program: &Program<'_>,
        bindings: &RangeBindings,
    ) -> [Option<(State, RangeInput)>; 2] {
        if !matches!(
            &domain,
            RangeInput::Summary(RangeSummary {
                first: None,
                key: _,
                member: _
            })
        ) {
            return [Some((state, domain)), None];
        }
        let Some((collection, known)) = default_range(&state, value, self.db, program, bindings)
        else {
            return [Some((state, domain)), None];
        };
        let decision = state
            .heap
            .arena
            .decision(known.clone(), known.negated(), Coverage::Exact);
        let mut exact = state.fork(Rc::clone(&decision), true);
        let residual = state.fork(decision, false);
        let exact = if exact.path_is_infeasible() {
            None
        } else {
            let entries = match collection {
                DefaultRange::List(items) => sequence_entries(items.iter().map(|item| {
                    super::operations::decode_with_numbers(item, &mut exact, loaded_number)
                })),
                DefaultRange::Map { path, keys } => {
                    // Go sorts and collects map entries before executing the body.
                    keys.into_iter()
                        .map(|key| {
                            let present = Predicate::from(Guard::HasKey {
                                path: path.clone(),
                                key: key.clone(),
                            });
                            let present = exact.heap.arena.decision(
                                present.clone(),
                                present.negated(),
                                Coverage::Exact,
                            );
                            RangeEntry {
                                value: exact.field(value, &key),
                                key: Value::string(&key),
                                present: Some(present),
                            }
                        })
                        .collect()
                }
            };
            Some((exact, RangeInput::Exact(entries)))
        };
        let residual = (!residual.path_is_infeasible()).then_some((residual, domain));
        [exact, residual]
    }

    fn exact_range(
        &self,
        program: &Program<'_>,
        boundaries: &[TemplateAction],
        bindings: &RangeBindings,
        entries: Vec<RangeEntry>,
        mut state: State,
    ) -> Vec<Exit> {
        let id = state.loop_id(bindings.body.start as u64);
        if entries.is_empty() {
            return self.range_else(program, boundaries, state, id);
        }
        let mut results = Vec::new();
        if let Some(present) = entries
            .iter()
            .map(|entry| entry.present.as_ref().map(|test| test.when_true.clone()))
            .collect::<Option<Vec<_>>>()
        {
            let nonempty = Predicate::Or(present);
            let decision =
                state
                    .heap
                    .arena
                    .decision(nonempty.clone(), nonempty.negated(), Coverage::Exact);
            let empty = state.fork(Rc::clone(&decision), false);
            if !empty.path_is_infeasible() {
                results.extend(self.range_else(program, boundaries, empty, id));
            }
            state = state.fork(decision, true);
            if state.path_is_infeasible() {
                return results;
            }
        }
        let Some(id) = id else {
            results.extend(normal(state, Value::unknown()));
            return results;
        };
        results.extend(self.range_entries(program, bindings, entries, id, state));
        results
    }
    #[tracing::instrument(skip_all, fields(members = entries.len()))]
    fn range_entries(
        &self,
        program: &Program<'_>,
        bindings: &RangeBindings,
        entries: Vec<RangeEntry>,
        id: super::LoopId,
        state: State,
    ) -> Vec<Exit> {
        let mut pending = normal(state, Value::nil());
        let mut breaks = super::ExitBuffer::default();
        for entry in entries {
            let mut next = super::ExitBuffer::default();
            for mut exit in pending {
                if !matches!(exit.flow, Flow::Normal(_)) {
                    next.push(exit);
                    continue;
                }
                if let Some(present) = &entry.present {
                    let skipped = exit.state.fork(Rc::clone(present), false);
                    if !skipped.path_is_infeasible() {
                        next.extend(normal(skipped, Value::nil()));
                    }
                    exit.state = exit.state.fork(Rc::clone(present), true);
                    if exit.state.path_is_infeasible() {
                        continue;
                    }
                }
                if let Some(name) = &bindings.key {
                    bind_range(
                        &mut exit.state,
                        name,
                        entry.key.clone(),
                        bindings.assignment,
                    );
                }
                if let Some(name) = &bindings.value {
                    bind_range(
                        &mut exit.state,
                        name,
                        entry.value.clone(),
                        bindings.assignment,
                    );
                }
                exit.state.enter_scope(Some(entry.value.clone()));
                exit.state
                    .loops
                    .push(super::LoopFrame { id, in_else: false });
                let body_exits = self.window(
                    program,
                    Window {
                        start: bindings.body.start,
                        end: bindings.body.end,
                    },
                    normal(exit.state, Value::nil()),
                );
                for mut exit in body_exits {
                    exit.state.loops.pop();
                    exit.state.leave_scope();
                    match exit.flow {
                        Flow::Break(target) if target == id => {
                            exit.flow = Flow::Normal(Normal {
                                value: Value::nil(),
                            });
                            breaks.push(exit);
                        }
                        Flow::Continue(target) if target == id => {
                            exit.flow = Flow::Normal(Normal {
                                value: Value::nil(),
                            });
                            next.push(exit);
                        }
                        Flow::Normal(_) | Flow::Abort(_) | Flow::Break(_) | Flow::Continue(_) => {
                            next.push(exit);
                        }
                    }
                }
            }
            pending = next.finish();
        }
        pending.extend(breaks.finish());
        pending
    }
    #[tracing::instrument(skip_all, fields(exact_first = summary.first.is_some()))]
    fn unknown_range(
        &self,
        program: &Program<'_>,
        boundaries: &[TemplateAction],
        state: &State,
        value: &Value,
        bindings: &RangeBindings,
        summary: RangeSummary,
    ) -> Vec<Exit> {
        let RangeSummary { first, key, member } = summary;
        let id = state.loop_id(bindings.body.start as u64);
        let input = if first.is_none() && id.is_some() && !bindings.assignment {
            member_collection(state, value)
        } else {
            None
        };
        let iteration = |state: State, entry_value: &Value, entry_key: Option<&Value>| {
            enter_range_iteration(
                state,
                bindings,
                input.as_ref(),
                value,
                entry_value,
                entry_key.or(key.as_ref()),
                id,
            )
        };
        let mut exits = Vec::new();
        let mut entry_state = state.clone();
        let enter = input.as_ref().map(|path| input_range_enter(state, path));
        let zero_iterations_possible =
            range_zero_iterations_possible(state, input.as_ref(), bindings.key.is_some());
        let members = input
            .as_ref()
            .filter(|collection| !state.named_members().contains(collection))
            .zip(enter.as_ref())
            .and_then(|(collection, enter)| {
                let pass = input_member_pass(
                    &mut entry_state,
                    collection,
                    value,
                    bindings,
                    enter,
                    |start, entry| {
                        let mut start = iteration(start, &entry.value, Some(&entry.key));
                        start.name_member_of(collection);
                        self.loop_pass(program, bindings.body, start, id)
                    },
                )?;
                if zero_iterations_possible {
                    exits.extend(self.range_else(
                        program,
                        boundaries,
                        state.fork(Rc::clone(enter), false),
                        id,
                    ));
                }
                Some(pass)
            });
        let range = if let Some(pass) = members {
            pass.finish_input_range(state, value)
        } else {
            if first.is_none() {
                let test = enter.unwrap_or_else(|| summary_range_enter(state, value, bindings));
                let constant = test.constant_outcome();
                if zero_iterations_possible && constant != Some(true) {
                    exits.extend(self.range_else(
                        program,
                        boundaries,
                        entry_state.fork(Rc::clone(&test), false),
                        id,
                    ));
                }
                if constant == Some(false) {
                    return exits;
                }
                entry_state = entry_state.fork(test, true);
            }
            self.iterate_members(
                program,
                bindings,
                &|state, entry| {
                    iteration(
                        state,
                        entry.map_or(&member, |entry| &entry.value),
                        entry.map(|entry| &entry.key),
                    )
                },
                &entry_state,
                value,
                first.as_ref(),
            )
        };
        exits.extend(range.into_exits(value));
        exits
    }

    /// Runs the members of a range from `state`: the first iteration from the exact entry
    /// state, then the Rest post-fixpoint when that iteration changed a carried component.
    /// Returns the exits that leave the loop's control (aborts, outer loops) and the states that
    /// continue after it.
    fn iterate_members(
        &self,
        program: &Program<'_>,
        bindings: &RangeBindings,
        iteration: &dyn Fn(State, Option<&RangeEntry>) -> State,
        state: &State,
        source: &Value,
        first_entry: Option<&RangeEntry>,
    ) -> RangeExits {
        // ADR 0072 §6: the first iteration runs from the entry state with its exact member
        // when known. A pass using the summary member can stand for later iterations if its
        // backedges stay inside the entry state.
        // Each iteration declares its binders afresh, so their values never carry over.
        let id = state.loop_id(bindings.body.start as u64);
        let rebound = bindings.rebound();
        let scope = super::loops::CarriedScope {
            frames: state.frames.len(),
            rebound: &rebound,
        };
        let mut first = self.loop_pass(
            program,
            bindings.body,
            iteration(state.clone(), first_entry),
            id,
        );
        for exit in first
            .backedge
            .iter_mut()
            .chain(&mut first.breaks)
            .chain(&mut first.other)
        {
            exit.state.retain_rendered_uses_since(state);
        }
        let stable = first_entry.is_none()
            && first
                .backedge
                .iter()
                .all(|exit| super::loops::covers(state, &exit.state, scope));
        let continuation = if stable && !first.backedge.is_empty() {
            first.output_continuation(state, source)
        } else {
            None
        };
        let LoopPass {
            backedge,
            breaks,
            mut other,
        } = first;
        other.extend(breaks);
        if backedge.is_empty() || stable {
            return RangeExits {
                completed: other,
                backedge,
                continuation,
            };
        }
        let mut leaving = Vec::new();
        let starts = if first_entry.is_some() {
            // A summarized known collection has more than one member.
            backedge
                .into_iter()
                .map(|exit| super::loops::Carried::new(exit.state))
                .collect()
        } else {
            let more =
                state
                    .heap
                    .arena
                    .decision(Predicate::False, Predicate::False, Coverage::Partial);
            backedge
                .into_iter()
                .map(|exit| {
                    leaving.push(Exit {
                        state: exit.state.fork(Rc::clone(&more), false),
                        flow: exit.flow,
                    });
                    super::loops::Carried::new(exit.state.fork(Rc::clone(&more), true))
                })
                .collect()
        };
        let (finished, repeating, rest_continuation) = self.rest_fixpoint(
            program,
            bindings.body,
            &|state| iteration(state, None),
            id,
            starts,
            scope,
            source,
        );
        other.extend(finished);
        leaving.extend(repeating);
        RangeExits {
            completed: other,
            backedge: leaving,
            continuation: rest_continuation,
        }
    }

    /// Runs the Rest passes from the states after the first iteration until one pass stays
    /// inside the states it started from (a post-fixpoint over every carried component).
    /// Earlier proved observations and terminal exits survive the carried-state joins.
    #[expect(
        clippy::too_many_arguments,
        reason = "threads range source alongside fixpoint state to summarize repeated output"
    )]
    fn rest_fixpoint(
        &self,
        program: &Program<'_>,
        body: Window,
        iteration: &dyn Fn(State) -> State,
        id: Option<super::LoopId>,
        mut starts: Vec<super::loops::Carried>,
        scope: super::loops::CarriedScope<'_>,
        source: &Value,
    ) -> (Vec<Exit>, Vec<Exit>, Option<Rc<super::RepeatedOutput>>) {
        let mut passes = 0;
        let mut leaving = Vec::new();
        loop {
            passes += 1;
            let mut results = starts
                .iter()
                .map(|start| self.loop_pass(program, body, iteration(start.state.clone()), id))
                .collect::<Vec<_>>();
            let stable = starts.iter().zip(&results).all(|(start, pass)| {
                pass.backedge
                    .iter()
                    .all(|exit| start.covers(&exit.state, scope))
            });
            let rest_continuation = stable
                .then(|| {
                    let mut bodies = Vec::new();
                    let mut breaks = Vec::new();
                    for (start, pass) in starts.iter().zip(&results) {
                        if start.state.output.has_unknown_part() {
                            return None;
                        }
                        for exit in &pass.backedge {
                            if exit.state.output.has_unknown_part() {
                                return None;
                            }
                            bodies.push(exit.state.output.suffix_after(&start.state.output)?);
                        }
                        for exit in &pass.breaks {
                            if exit.state.output.has_unknown_part() {
                                return None;
                            }
                            breaks.push(exit.state.output.suffix_after(&start.state.output)?);
                        }
                    }
                    Some(Rc::new(super::RepeatedOutput {
                        bodies,
                        breaks,
                        inputs: source.inputs(),
                    }))
                })
                .flatten();
            for pass in &mut results {
                leaving.append(&mut pass.breaks);
                leaving.append(&mut pass.other);
            }
            if stable {
                tracing::debug!(passes, "range fixpoint");
                return (
                    leaving,
                    results.into_iter().flat_map(|pass| pass.backedge).collect(),
                    rest_continuation,
                );
            }
            // Up to the pass bound a changed field of an exact map widens alone; past it every
            // uncovered object widens whole, and past twice the bound every uncovered location
            // becomes the top summary. Each top round tops a carried location not topped before,
            // so the transfer terminates within the loop's own carried locations.
            let widening = if passes < super::loops::MAX_LOOP_PASSES {
                super::loops::Widening::Fields
            } else if passes < 2 * super::loops::MAX_LOOP_PASSES {
                super::loops::Widening::Objects
            } else {
                super::loops::Widening::Top
            };
            if passes == super::loops::MAX_LOOP_PASSES {
                let _bound =
                    tracing::debug_span!(target: "helm_schema_ir::counters", "loop_fixpoint_bound")
                        .entered();
            }
            if passes == 2 * super::loops::MAX_LOOP_PASSES {
                let _bound =
                    tracing::debug_span!(target: "helm_schema_ir::counters", "loop_fixpoint_top")
                        .entered();
            }
            for (start, pass) in starts.iter_mut().zip(&results) {
                for exit in &pass.backedge {
                    start.widen(&exit.state, scope, widening);
                }
            }
        }
    }

    /// One execution of a range body: backedge (normal end or `continue`), this loop's
    /// `break`s, and every other exit (aborts, outer loops).
    fn loop_pass(
        &self,
        program: &Program<'_>,
        body: Window,
        state: State,
        id: Option<super::LoopId>,
    ) -> LoopPass {
        let mut pass = LoopPass {
            backedge: Vec::new(),
            breaks: Vec::new(),
            other: Vec::new(),
        };
        for mut exit in self.window(program, body, normal(state, Value::nil())) {
            if id.is_some() {
                exit.state.loops.pop();
            }
            exit.state.leave_scope();
            match &exit.flow {
                Flow::Break(target) if Some(*target) == id => {
                    exit.flow = Flow::Normal(Normal {
                        value: Value::nil(),
                    });
                    pass.breaks.push(exit);
                }
                Flow::Continue(target) if Some(*target) == id => {
                    exit.flow = Flow::Normal(Normal {
                        value: Value::nil(),
                    });
                    pass.backedge.push(exit);
                }
                Flow::Normal(_) => pass.backedge.push(exit),
                Flow::Abort(_) | Flow::Break(_) | Flow::Continue(_) => pass.other.push(exit),
            }
        }
        pass.backedge = reconverge(pass.backedge);
        pass
    }
    fn range_else(
        &self,
        program: &Program<'_>,
        boundaries: &[TemplateAction],
        mut state: State,
        id: Option<super::LoopId>,
    ) -> Vec<Exit> {
        let Some((branch, end)) = boundaries
            .split_first()
            .and_then(|(branch, rest)| rest.last().map(|end| (branch, end)))
        else {
            return normal(state, Value::nil());
        };
        if let Some(id) = id {
            state.loops.push(super::LoopFrame { id, in_else: true });
        }
        let mut exits = self.window(
            program,
            Window {
                start: branch.span.end,
                end: end.span.start,
            },
            normal(state, Value::nil()),
        );
        for exit in &mut exits {
            if id.is_some() {
                exit.state.loops.pop();
            }
            if let Flow::Break(target) = exit.flow
                && Some(target) == id
            {
                exit.flow = Flow::Normal(Normal {
                    value: Value::nil(),
                });
            }
        }
        exits
    }
}

fn literal_span(program: &Program<'_>, next: usize, span: Span) -> Span {
    let previous = next
        .checked_sub(1)
        .and_then(|index| program.syntax.actions.get(index));
    let following = program.syntax.actions.get(next);
    trim_text_span(
        program.source,
        span,
        TextTrim {
            start: previous
                .is_some_and(|action| action.span.end == span.start && action.trim_right),
            end: following.is_some_and(|action| action.span.start == span.end && action.trim_left),
        },
    )
    .unwrap_or_else(|| Span::new(span.start, span.start))
}

/// A shared walk needs the same entry test and no arm-specific binding.
/// An unknown collection can be an integer, whose truth does not decide entry.
fn range_inputs(
    state: State,
    value: Value,
    two_variables: bool,
) -> Vec<(State, Value, RangeInput)> {
    let input = |mut state: State, value: Value| {
        let domain = range_domain(&mut state, &value, two_variables);
        (state, value, domain)
    };
    let choice = state.consumed(&value);
    if !matches!(choice.node.as_ref(), ValueNode::Select { .. }) {
        return vec![input(state, value)];
    }
    let arms = range_arms(state.clone(), value.clone(), 8)
        .into_iter()
        .map(|(branch, collection)| input(branch, collection))
        .collect::<Vec<_>>();
    if arms.len() > 1
        && range_enters_iff_truthy(&state, &value, 8)
        && arms
            .iter()
            .all(|(branch, collection, domain)| match domain {
                RangeInput::Summary(summary) => {
                    summary.first.is_none()
                        && summary.key.is_none()
                        && member_collection(branch, collection).is_none()
                }
                RangeInput::Exact(_) | RangeInput::Invalid => false,
            })
    {
        vec![input(state, value)]
    } else {
        arms
    }
}

/// The collection is chosen once, before the loop binds its first key and value.
/// Each arm has its own entry test even when neither length is known.
fn range_arms(state: State, value: Value, depth: usize) -> Vec<(State, Value)> {
    if depth == 0 {
        return vec![(state, value)];
    }
    let consumed = state.consumed(&value);
    let super::ValueNode::Select { decision, yes, no } = consumed.node.as_ref() else {
        return vec![(state, value)];
    };
    let mut arms = Vec::new();
    for (taken, arm) in [(true, yes), (false, no)] {
        let branch = state.fork(Rc::clone(decision), taken);
        if !branch.path_is_infeasible() {
            arms.extend(range_arms(branch, arm.clone(), depth - 1));
        }
    }
    if arms.is_empty() {
        vec![(state, value)]
    } else {
        arms
    }
}

fn member_collection(state: &State, value: &Value) -> Option<ValuesPath> {
    let value = state.consumed(value);
    let path = value.identity()?.clone();
    if !matches!(
        state.heap.freeze(&value).go_type(),
        super::kinds::GoType::Map | super::kinds::GoType::Slice | super::kinds::GoType::Unknown
    ) || state
        .heap
        .arena
        .input_objects
        .borrow()
        .get(&path)
        .is_some_and(|backing| state.heap.version.has_allocated_object(&backing.object))
    {
        return None;
    }
    Some(path)
}

/// In Go `text/template`, `range` over a slice, map, or nil enters its body iff `isTrue(value)`
/// (`len > 0` for slices and maps, `false` for nil). Integers differ (`range -1` has 0 iterations
/// while `isTrue(-1)` is true), so a single binding needs proof of the collection kind.
fn range_enters_iff_truthy(state: &State, value: &Value, depth: usize) -> bool {
    let consumed = state.consumed(value);
    if let ValueNode::Select {
        decision: _,
        yes,
        no,
    } = consumed.node.as_ref()
    {
        return depth > 0
            && range_enters_iff_truthy(state, yes, depth - 1)
            && range_enters_iff_truthy(state, no, depth - 1);
    }
    matches!(
        state.heap.freeze(&consumed).go_type(),
        super::kinds::GoType::Slice | super::kinds::GoType::Map | super::kinds::GoType::Nil
    )
}

fn summary_range_enter(
    state: &State,
    value: &Value,
    bindings: &RangeBindings,
) -> Rc<super::FrozenTest> {
    // A materialized map at this path cannot change the length of the non-map arm.
    let consumed = state.consumed(value);
    if let ValueNode::Leaf(Leaf {
        datum:
            Datum::Unknown(super::UnknownValue {
                types: super::TypeCoverage::InputNonMap,
                ..
            }),
        ..
    }) = consumed.node.as_ref()
        && let Some(path) = consumed.identity()
    {
        return input_range_enter(state, path);
    }
    // Two bindings rule out integers on every successful render, even after a write
    // leaves the collection's concrete kind unknown.
    if bindings.key.is_some() || range_enters_iff_truthy(state, value, 8) {
        return state.test(value);
    }
    state
        .heap
        .arena
        .decision(Predicate::False, Predicate::False, Coverage::Partial)
}

enum DefaultRange {
    Map { path: ValuesPath, keys: Vec<String> },
    List(Vec<serde_json::Value>),
}

/// JSON equality fixes the number but cannot distinguish the two Go types Helm loads.
fn loaded_number(state: &State, number: &serde_json::Number) -> Value {
    let channel = state
        .heap
        .arena
        .decision(Predicate::False, Predicate::False, Coverage::Partial);
    let integer = number.as_i64().map(GuardValue::Int);
    let float = number
        .as_f64()
        .filter(|n| *n != 0.0)
        .and_then(GuardValue::float);
    Value::select(
        channel,
        Value::scalar(
            super::ScalarType::Int64,
            integer.map(super::scalar_value::ScalarContent::Literal),
        ),
        Value::scalar(
            super::ScalarType::Float64,
            float.map(super::scalar_value::ScalarContent::Literal),
        ),
    )
}

/// Freshly decoded list members can stand in for the live ones only if no write escapes.
fn read_only_range(program: &Program<'_>, bindings: &RangeBindings) -> bool {
    let span = Span::new(bindings.body.start, bindings.body.end);
    !bindings.assignment
        && super::write_footprint::local_targets_in(program.source, program.syntax, span, None)
            .is_some_and(|targets| targets.is_empty())
}

fn default_range(
    state: &State,
    value: &Value,
    db: &crate::analysis_db::IrAnalysisDb,
    program: &Program<'_>,
    bindings: &RangeBindings,
) -> Option<(DefaultRange, Predicate)> {
    use helm_schema_core::ValuePattern;

    let snapshot = state.heap.freeze(&state.consumed(value));
    let mut budget = super::work::WorkBudget::new(1024);
    // A copy inherits its frozen source's keys except where a later write shadows a slot.
    // Walking from the live map inward keeps the outermost write to each key.
    let mut frozen = &snapshot;
    let mut written = std::collections::BTreeMap::new();
    while let Some(id) = super::query::map_object_id(&frozen.value)
        && let Some(storage) = frozen.heap.borrowed_object(id)
        && let ObjectData::Map {
            fields,
            remainder: Remainder::Layered(layers),
        } = &storage.data
        && let Some(source) = layers.deep_source().or_else(|| layers.shallow_source())
    {
        if storage.multiplicity != super::Multiplicity::Singleton
            || frozen.heap.store.has_unknown_write()
            || !budget.charge(1 + fields.len())
        {
            return None;
        }
        for (key, field) in fields.iter() {
            written.entry(key).or_insert(field);
        }
        frozen = source;
    }
    let ValueNode::Leaf(Leaf { datum, origin }) = frozen.value.node.as_ref() else {
        return None;
    };
    if origin.derivation.is_some() {
        return None;
    }
    let inputs = state.heap.arena.input_objects.borrow();
    let mut query = super::relationship::RelationshipQuery::new(
        &inputs,
        &state.heap.arena.predicate_memo,
        budget.remaining,
    );
    let path = query.direct_input_path(datum, origin)?;
    let defaults = db.chart_default(&path)?;
    if frozen.heap.unindexed_input_members_may_be_written(&path) {
        return None;
    }
    let unchanged = query.original_unchanged_guard(&path, &frozen.heap)?;
    if let Some(items) = defaults.as_array() {
        if items.is_empty()
            || items.len() > MAX_RANGE_ENTRIES
            || !read_only_range(program, bindings)
        {
            return None;
        }
        let literal = super::text::value_literal(&defaults, &mut 1024, 20, |_| true)?;
        let known = Predicate::all(vec![
            unchanged,
            super::text::default_equality(&path, literal),
        ]);
        known.node_work(1024)?;
        return Some((DefaultRange::List(items.clone()), known));
    }
    let fields = defaults.as_object()?;
    if fields.is_empty() || fields.len() > MAX_RANGE_ENTRIES {
        return None;
    }
    let mut keys = fields.keys().cloned().collect::<Vec<_>>();
    keys.sort_unstable();
    // The range reads values from the live map, so only membership must agree.
    let mut guards = vec![unchanged];
    for (key, field) in written {
        let present = super::query::field_presence_value(field.clone(), &Value::unknown());
        let decision = state.test(&present);
        let [yes, no] = decision.certified_guards()?;
        let original = Predicate::from(Guard::HasKey {
            path: path.clone(),
            key: key.clone(),
        });
        guards.push(Predicate::Or(vec![
            Predicate::all(vec![original.clone(), yes.clone()]),
            Predicate::all(vec![original.negated(), no.clone()]),
        ]));
    }
    let known = Predicate::all(vec![
        Predicate::all(guards),
        Predicate::from(Guard::TypeIs {
            path: path.clone(),
            schema_type: "object".to_owned(),
        }),
        Predicate::from(Guard::MatchesValue {
            path: path.clone(),
            pattern: ValuePattern::Object {
                keys: Box::new(ValuePattern::StringEnum(keys.clone())),
                values: Box::new(ValuePattern::Any),
            }
            .into(),
        }),
    ]);
    known.node_work(1024)?;
    Some((DefaultRange::Map { path, keys }, known))
}

fn range_domain(state: &mut State, value: &Value, two_variables: bool) -> RangeInput {
    use super::kinds::GoType;

    let value = state.consumed_contents(value);
    match state.heap.freeze(&value).go_type() {
        GoType::Nil => return RangeInput::Exact(Vec::new()),
        GoType::Bool | GoType::String | GoType::Float64 => return RangeInput::Invalid,
        GoType::Int | GoType::Int64 | GoType::Uint64 => {
            return integer_entries(&value, two_variables);
        }
        GoType::Map | GoType::Slice | GoType::Unknown => {}
    }
    match entries(state, &value) {
        Some(entries) if entries.len() <= MAX_RANGE_ENTRIES => RangeInput::Exact(entries),
        Some(entries) => {
            tracing::debug!(reason = ?super::BoundReason::LoopMembers, "widen range");
            let mut entries = entries.into_iter();
            let first = entries.next();
            let source = state.heap.freeze(&value);
            let member = summarized_member(state, entries.as_slice(), value.inputs())
                .derived(source, ValueOperation::Item(Item::Any));
            RangeInput::Summary(RangeSummary {
                first,
                key: None,
                member,
            })
        }
        None if value
            .operation_preimage()
            .and_then(super::relationship::Derivation::int_progression)
            .is_some() =>
        {
            let member = Value::scalar(super::ScalarType::Int, None)
                .derived(state.heap.freeze(&value), ValueOperation::Item(Item::Any));
            RangeInput::Summary(RangeSummary {
                first: None,
                key: Some(Value::scalar(super::ScalarType::Int, None)),
                member,
            })
        }
        // A member references only what the collection reaches when the range begins.
        None => {
            let member = Value::with_influences(
                Value::leaf(Datum::Unknown(super::UnknownValue {
                    types: super::TypeCoverage::Unresolved,
                    aliases: super::operations::member_aliases(&value, state),
                })),
                value.inputs(),
                lost!(flat Range),
            );
            let source = state.heap.freeze(&value);
            let (key, item) =
                merged_range_member(state, &value).map_or((None, Item::Any), |merged| {
                    let key = Value::scalar(super::ScalarType::String, None).derived(
                        source.clone(),
                        ValueOperation::Item(Item::MergedKey(Rc::clone(&merged))),
                    );
                    (Some(key), Item::MergedValue(merged))
                });
            RangeInput::Summary(RangeSummary {
                first: None,
                key,
                member: member.derived(source, ValueOperation::Item(item)),
            })
        }
    }
}

fn merged_range_member(state: &State, value: &Value) -> Option<Rc<super::merged::MergedMember>> {
    let id = super::query::map_object_id(value)?;
    let heap = &state.heap;
    let storage = heap.version.object(id)?;
    let ObjectData::Map {
        fields,
        remainder: Remainder::Layered(layers),
    } = &storage.data
    else {
        return None;
    };
    if !fields.is_empty() || !layers.has_merges() {
        return None;
    }
    RelationshipQuery::new(
        &heap.arena.input_objects.borrow(),
        &heap.arena.predicate_memo,
        1024,
    )
    .merged_member(&heap.version, id)
}

// A final iteration may use any entry; only their common scalar type survives the summary.
fn summarized_member(
    state: &State,
    entries: &[RangeEntry],
    inputs: BTreeSet<helm_schema_core::ValuesPath>,
) -> Value {
    let mut common = None;
    for entry in entries {
        let value = state.consumed(&entry.value);
        let ValueNode::Leaf(Leaf {
            datum:
                Datum::Scalar {
                    go_type,
                    content: _,
                },
            origin: _,
        }) = value.node.as_ref()
        else {
            return super::heap::unknown_member(
                &entry_values(entries),
                inputs,
                lost!(flat LoopSummary),
            );
        };
        if common.is_some_and(|common| common != *go_type) {
            return super::heap::unknown_member(
                &entry_values(entries),
                inputs,
                lost!(flat LoopSummary),
            );
        }
        common = Some(*go_type);
    }
    match common {
        Some(kind) => {
            Value::with_influences(Value::scalar(kind, None), inputs, lost!(flat LoopSummary))
        }
        None => {
            super::heap::unknown_member(&entry_values(entries), inputs, lost!(flat LoopSummary))
        }
    }
}

fn entry_values(entries: &[RangeEntry]) -> Vec<Value> {
    entries.iter().map(|entry| entry.value.clone()).collect()
}

fn integer_entries(value: &Value, two_variables: bool) -> RangeInput {
    if two_variables {
        return RangeInput::Invalid;
    }
    let ValueNode::Leaf(Leaf {
        datum: Datum::Scalar {
            go_type,
            content: _,
        },
        origin: _,
    }) = value.node.as_ref()
    else {
        return RangeInput::Summary(RangeSummary {
            first: None,
            key: None,
            member: Value::influenced(value.inputs(), lost!(flat Range)),
        });
    };
    let Some(GuardValue::Int(count)) = value.constant() else {
        return RangeInput::Summary(RangeSummary {
            first: None,
            key: None,
            member: Value::with_influences(
                Value::scalar(*go_type, None),
                value.inputs(),
                lost!(flat Range),
            ),
        });
    };
    let entry = |index| {
        let value = Value::scalar(
            *go_type,
            Some(super::scalar_value::ScalarContent::Literal(
                GuardValue::Int(index),
            )),
        );
        RangeEntry {
            present: None,
            key: value.clone(),
            value,
        }
    };
    if *count > 32 {
        tracing::debug!(reason = ?super::BoundReason::LoopMembers, "widen range");
        return RangeInput::Summary(RangeSummary {
            first: Some(entry(0)),
            key: None,
            member: Value::with_influences(
                Value::scalar(*go_type, None),
                value.inputs(),
                lost!(flat Range),
            ),
        });
    }
    RangeInput::Exact((0..*count).map(entry).collect())
}

fn entries(state: &State, value: &Value) -> Option<Vec<RangeEntry>> {
    match value.node.as_ref() {
        ValueNode::Leaf(Leaf {
            datum: Datum::Strings(slice),
            origin: _,
        }) => Some(
            (0..slice.length)
                .map(|index| RangeEntry {
                    present: None,
                    key: range_index(index),
                    value: Value::leaf(Datum::Slot {
                        backing: slice.backing.clone(),
                        index: slice.start + index,
                    }),
                })
                .collect(),
        ),
        ValueNode::Leaf(Leaf {
            datum: Datum::Sequence(sequence),
            origin: _,
        }) => Some(sequence_entries(sequence.items()?.iter().cloned())),
        ValueNode::Leaf(Leaf {
            datum: Datum::Map {
                target: None,
                view: _,
            },
            origin: _,
        }) => Some(Vec::new()),
        ValueNode::Leaf(Leaf {
            datum:
                Datum::Map {
                    target: Some(id),
                    view: _,
                },
            origin: _,
        }) => {
            let storage = state.heap.version.object(id)?;
            let ObjectData::Map {
                fields,
                remainder: Remainder::Closed,
            } = &storage.data
            else {
                return None;
            };
            fields
                .iter()
                .filter_map(|(key, field)| match state.consumed_field(field) {
                    super::Field::Absent => None,
                    super::Field::Present(value) => Some(Some(RangeEntry {
                        present: None,
                        key: Value::string(key),
                        value: state.consumed(&value),
                    })),
                    super::Field::Unknown
                    | super::Field::Select {
                        decision: _,
                        yes: _,
                        no: _,
                    } => Some(None),
                })
                .collect()
        }
        ValueNode::Leaf(Leaf {
            datum: Datum::Unknown(_),
            origin: _,
        }) => {
            let items = value.operation_preimage()?.int_progression()?.items()?;
            Some(sequence_entries(
                items
                    .into_iter()
                    .map(|item| Value::literal(GuardValue::Int(item))),
            ))
        }
        ValueNode::Leaf(Leaf {
            datum:
                Datum::Text(_)
                | Datum::Scalar {
                    go_type: _,
                    content: _,
                }
                | Datum::Slot {
                    backing: _,
                    index: _,
                },
            origin: _,
        })
        | ValueNode::Select {
            decision: _,
            yes: _,
            no: _,
        } => None,
    }
}

fn sequence_entries(items: impl Iterator<Item = Value>) -> Vec<RangeEntry> {
    items
        .enumerate()
        .map(|(index, value)| RangeEntry {
            present: None,
            key: range_index(index),
            value,
        })
        .collect()
}
fn bind_range(state: &mut State, name: &str, value: Value, assignment: bool) {
    let name = local_name(name);
    if assignment {
        state.assign(name, value);
    } else {
        state.bind(name.to_owned(), value);
    }
}
fn node_at<'a>(
    node: tree_sitter::Node<'a>,
    start: usize,
    kind: &str,
) -> Option<tree_sitter::Node<'a>> {
    if node.start_byte() == start && node.kind() == kind {
        return Some(node);
    }
    let mut walker = node.walk();
    node.named_children(&mut walker)
        .filter(|node| node.start_byte() <= start && node.end_byte() > start)
        .find_map(|node| node_at(node, start, kind))
}

pub(super) fn bound_exits(exits: Vec<Exit>) -> Vec<Exit> {
    if exits.len() <= super::MAX_EXECUTION_ALTERNATIVES {
        return exits;
    }
    tracing::debug!(
        reason = ?super::BoundReason::ExecutionAlternatives,
        alternatives = exits.len(),
        "widen execution"
    );
    summarize_exits(exits)
}

/// What a group of exits summarized into one depends on and may reference.
struct GroupDependencies {
    inputs: std::collections::BTreeSet<helm_schema_core::ValuesPath>,
    referenced: Vec<Value>,
    reads: super::read_set::ReadSet,
}

fn group_dependencies(group: &[Exit]) -> GroupDependencies {
    let mut inputs = std::collections::BTreeSet::new();
    let mut referenced = Vec::new();
    let mut snapshots = std::collections::BTreeSet::new();
    let mut reads = super::read_set::ReadSet::default();
    for exit in group {
        for read in exit.state.reads.iter_recorded() {
            if read.coverage.is_requirement() {
                continue;
            }
            inputs.insert(read.path.clone());
            reads.insert(super::RuntimeRead {
                path: read.path.clone(),
                coverage: read.coverage,
                condition: Predicate::True,
                validity: None,
            });
        }
        if snapshots.insert(exit.state.heap.version.id.ordinal) {
            inputs.extend(exit.state.heap.freeze(&Value::unknown()).reachable_inputs());
        }
        for frame in &exit.state.frames {
            for value in frame.bindings.values().chain(frame.dot.iter()) {
                inputs.extend(value.inputs());
                referenced.push(value.clone());
            }
        }
        if let Flow::Normal(normal) = &exit.flow {
            inputs.extend(normal.value.inputs());
            referenced.push(normal.value.clone());
        }
    }
    let mut regions = std::collections::BTreeSet::new();
    super::read_set::ReadSet::regions(group.iter().map(|exit| &exit.state.reads), |_| true)
        .visit(|_, paths| regions.extend(paths.iter().cloned()));
    inputs.extend(regions.iter().cloned());
    reads.insert_regions(&regions, &Predicate::True);
    GroupDependencies {
        inputs,
        referenced,
        reads,
    }
}

pub(super) fn summarize_exits(exits: Vec<Exit>) -> Vec<Exit> {
    let mut groups: Vec<Vec<Exit>> = Vec::new();
    for exit in exits {
        if let Some(group) = groups.iter_mut().find(|group| {
            group
                .first()
                .is_some_and(|first| same_flow(&first.flow, &exit.flow))
        }) {
            group.push(exit);
        } else {
            groups.push(vec![exit]);
        }
    }
    groups
        .into_iter()
        .filter_map(|mut group| {
            let GroupDependencies {
                inputs,
                referenced,
                reads,
            } = group_dependencies(&group);
            let mut representative = group.pop()?;
            // The summary widens only the continuation (ADR 0072 §10): every member's recorded
            // consumptions, reads, sites and text sites survive under their own conditions.
            for exit in &group {
                representative.state.retain_loop_facts(&exit.state);
            }
            let history = std::mem::take(&mut representative.state.reads);
            if group
                .iter()
                .any(|exit| exit.state.namespace.id() != representative.state.namespace.id())
            {
                representative.state.namespace =
                    super::namespace::Namespace::unknown(&representative.state.heap.arena);
            }
            representative.state.invocation_records_complete = false;
            super::operations::invalidate(&mut representative.state, lost!(flat LoopSummary));
            let widened: super::read_set::ReadSet = representative
                .state
                .reads
                .iter()
                .filter(|read| !read.coverage.is_requirement())
                .map(|read| super::RuntimeRead {
                    path: read.path.clone(),
                    coverage: read.coverage,
                    condition: Predicate::True,
                    validity: None,
                })
                .collect();
            representative.state.reads = reads.union(&widened).union(&history);
            // Each summary references only what some member's values referenced.
            let summary =
                super::heap::unknown_member(&referenced, inputs.clone(), lost!(flat LoopSummary));
            for frame in &mut representative.state.frames {
                let frame = Rc::make_mut(frame);
                for value in frame.bindings.values_mut() {
                    *value = summary.clone();
                }
                if let Some(dot) = &mut frame.dot {
                    *dot = summary.clone();
                }
            }
            let test = representative.state.heap.arena.decision(
                Predicate::False,
                Predicate::False,
                Coverage::Partial,
            );
            representative.state.active =
                super::path::Path::from_edges([super::DecisionEdge { test, taken: true }]);
            // Recorded sites keep their placements' facts only where the output stays exact.
            representative.state.output_widened = true;
            representative.state.observation_count = super::output::BranchCounts::default();
            representative.state.output.clear();
            representative.state.output.emit(
                representative
                    .state
                    .heap
                    .freeze(&Value::influenced(inputs.clone(), lost!(flat LoopSummary))),
            );
            if let Flow::Normal(normal) = &mut representative.flow {
                normal.value = summary;
            }
            Some(representative)
        })
        .collect()
}
fn settled(entry: &super::path::Path, mut exits: Vec<Exit>) -> Vec<Exit> {
    settle_exits(entry, &mut exits);
    exits
}

/// Re-kinds as survival the branch links a region's continuations all took (ADR 0072 §2).
///
/// An abort ends the render on its edge's whole runtime region, however partially the edge's
/// predicate describes that region, so only the flow decides which exits continue.
pub(super) fn settle_exits(entry: &super::path::Path, exits: &mut [Exit]) {
    let mut paths = exits
        .iter_mut()
        .filter(|exit| !matches!(exit.flow, Flow::Abort(_)))
        .map(|exit| &mut exit.state.active)
        .collect::<Vec<_>>();
    super::path::settle_survival(entry, &mut paths);
}

fn same_flow(left: &Flow, right: &Flow) -> bool {
    match (left, right) {
        (Flow::Normal(_), Flow::Normal(_)) | (Flow::Abort(_), Flow::Abort(_)) => true,
        (Flow::Break(left), Flow::Break(right)) | (Flow::Continue(left), Flow::Continue(right)) => {
            left == right
        }
        (Flow::Normal(_), Flow::Abort(_) | Flow::Break(_) | Flow::Continue(_))
        | (Flow::Abort(_), Flow::Normal(_) | Flow::Break(_) | Flow::Continue(_))
        | (Flow::Break(_), Flow::Normal(_) | Flow::Abort(_) | Flow::Continue(_))
        | (Flow::Continue(_), Flow::Normal(_) | Flow::Abort(_) | Flow::Break(_)) => false,
    }
}

impl super::ExitBuffer {
    pub(super) fn push(&mut self, exit: Exit) {
        self.exits.push(exit);
        if self.summarized {
            self.exits = summarize_exits(std::mem::take(&mut self.exits));
        } else if self.exits.len() > 4096 {
            self.summarized = true;
            super::tpl_memo::note_truncation();
            self.exits = bound_exits(std::mem::take(&mut self.exits));
        }
    }
    pub(super) fn extend(&mut self, exits: impl IntoIterator<Item = Exit>) {
        for exit in exits {
            self.push(exit);
        }
    }
    pub(super) fn finish(self) -> Vec<Exit> {
        reconverge(self.exits)
    }
}
impl super::StateBuffer {
    pub(super) fn push(&mut self, state: State) {
        // A buffered continuation carries no value of its own: it references no object.
        self.exits.push(Exit {
            state,
            flow: Flow::Normal(Normal {
                value: super::heap::unknown_member(
                    &[],
                    std::collections::BTreeSet::new(),
                    lost!(flat LoopSummary),
                ),
            }),
        });
    }
    pub(super) fn finish(self) -> Vec<State> {
        self.exits
            .finish()
            .into_iter()
            .map(|exit| exit.state)
            .collect()
    }
}

pub(super) trait Reconvergent: Sized {
    type Context;
    type Joined;
    type Key: Ord;
    fn state<'a>(&'a self, context: &'a Self::Context) -> &'a State;
    fn active<'a>(&'a self, context: &'a Self::Context) -> &'a super::path::Path {
        &self.state(context).active
    }
    fn prepare_join(
        &self,
        other: &Self,
        plan: &super::state::ContinuationJoin,
        context: &Self::Context,
    ) -> Option<Self::Joined>;
    fn key(&self, context: &Self::Context) -> Option<Self::Key>;
    fn joined(
        self,
        other: Self,
        state: Self::Joined,
        decision: Rc<super::FrozenTest>,
        taken: bool,
        context: &Self::Context,
    ) -> Self;
}

pub(super) struct IndexedContinuation<T> {
    pub(super) index: usize,
    pub(super) continuation: T,
}

pub(super) fn reconverge(exits: Vec<Exit>) -> Vec<Exit> {
    reconverge_continuations(exits, &())
        .into_iter()
        .map(|entry| entry.continuation)
        .collect()
}

#[tracing::instrument(skip_all, fields(inputs = exits.len(), kind = std::any::type_name::<T>(), scans = tracing::field::Empty))]
pub(super) fn reconverge_continuations<T: Reconvergent>(
    exits: Vec<T>,
    context: &T::Context,
) -> Vec<IndexedContinuation<T>> {
    if exits.len() < 2 {
        return exits
            .into_iter()
            .enumerate()
            .map(|(index, continuation)| IndexedContinuation {
                index,
                continuation,
            })
            .collect();
    }
    let mut scans = 0_u64;
    let mut slots: Vec<Option<T>> = Vec::new();
    let mut pending = std::collections::BTreeMap::<T::Key, Vec<usize>>::new();
    for mut exit in exits {
        if let Some(key) = exit.key(context) {
            let candidates = pending.entry(key).or_default();
            let mut cursor = candidates.len();
            while let Some(position) = cursor.checked_sub(1) {
                cursor = position;
                let Some(index) = candidates.get(position).copied() else {
                    continue;
                };
                let Some(other) = slots.get(index).and_then(Option::as_ref) else {
                    continue;
                };
                scans += 1;
                let plan = exit
                    .state(context)
                    .heap
                    .arena
                    .join_paths(exit.active(context), other.active(context));
                if let Some(state) = exit.prepare_join(other, &plan, context)
                    && let Some(other) = slots.get_mut(index).and_then(Option::take)
                {
                    exit = exit.joined(other, state, plan.decision, plan.taken, context);
                    candidates.remove(position);
                    // A successful join may reconcile a previously declined storage shape.
                    cursor = candidates.len();
                }
            }
            candidates.push(slots.len());
        }
        slots.push(Some(exit));
    }
    tracing::Span::current().record("scans", scans);
    slots
        .into_iter()
        .enumerate()
        .filter_map(|(index, slot)| {
            slot.map(|continuation| IndexedContinuation {
                index,
                continuation,
            })
        })
        .collect()
}

impl Reconvergent for Exit {
    type Context = ();
    type Joined = State;
    type Key = super::state::ContinuationKey;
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
        matches!(self.flow, Flow::Normal(_)).then(|| self.state.continuation_key())
    }
    fn joined(
        self,
        other: Self,
        mut state: State,
        decision: Rc<super::FrozenTest>,
        taken: bool,
        _context: &(),
    ) -> Self {
        let (Flow::Normal(value), Flow::Normal(other_value)) = (&self.flow, &other.flow) else {
            return self;
        };
        let mut widened = std::collections::BTreeSet::new();
        let (yes, no) = if taken {
            (&self, &other)
        } else {
            (&other, &self)
        };
        let (yes_value, no_value) = if taken {
            (&value.value, &other_value.value)
        } else {
            (&other_value.value, &value.value)
        };
        let value = super::state::join_frame_value(
            decision,
            yes_value,
            no_value,
            &yes.state.heap,
            &no.state.heap,
            &mut widened,
        );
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
        Exit {
            state,
            flow: Flow::Normal(Normal { value }),
        }
    }
}

fn range_index(index: usize) -> Value {
    i64::try_from(index).map_or_else(
        |_| Value::unknown(),
        |index| Value::literal(GuardValue::Int(index)),
    )
}

struct RangeBindings {
    key: Option<String>,
    value: Option<String>,
    assignment: bool,
    body: Window,
}
impl RangeBindings {
    fn rebound(&self) -> BTreeSet<String> {
        [&self.key, &self.value]
            .into_iter()
            .flatten()
            .filter(|_| !self.assignment)
            .map(|name| local_name(name).to_owned())
            .collect()
    }
}

fn range_bindings(
    node: Option<tree_sitter::Node<'_>>,
    expression: Option<&TemplateExpr>,
    source: &str,
    body: Window,
) -> RangeBindings {
    let key_name =
        node.and_then(|node| helm_schema_ast::range_destructured_key_variable(node, source));
    let value_name = node
        .and_then(|node| helm_schema_ast::range_destructured_value_variable(node, source))
        .or_else(|| expression.and_then(helm_schema_ast::range_variable_name_expr));
    let assignment = node.is_some_and(helm_schema_ast::range_uses_assignment);
    RangeBindings {
        key: key_name,
        value: value_name,
        assignment,
        body,
    }
}
