use std::collections::BTreeMap;
use std::rc::Rc;

use super::{
    Consumption, DecisionEdge, Frame, FrameBoundary, FrozenTest, Heap, LoopFrame, LoopId, State,
    Value,
};
use crate::losses::lost;

pub(super) struct ContinuationJoin {
    pub(super) decision: Rc<FrozenTest>,
    pub(super) active: super::path::Path,
    pub(super) taken: bool,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct FrameLayout {
    parent: Option<u64>,
    boundary: FrameBoundary,
    names: Vec<String>,
    has_dot: bool,
}

impl super::Arena {
    fn frame_layout(&self, layout: FrameLayout) -> u64 {
        let mut layouts = self.frames.borrow_mut();
        let next = layouts.len() as u64;
        *layouts.entry(layout).or_insert(next)
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct ContinuationKey {
    arena: *const super::Arena,
    program: u64,
    frame: Option<u64>,
    calls: Vec<super::CallKey>,
    namespace: super::namespace::NamespaceId,
    loops: Vec<LoopFrame>,
}

/// How [`State::write_opaque_tpl`] handles the heap after an unknown `tpl` call.
pub(super) enum OpaqueTplWrite {
    /// Heap stays untouched (effect was action-free, unreachable, read-only, or recorded in the
    /// validity chain).
    Retained,
    /// Widen only the subchart instance's own `.Values` subtree while leaving shared `.Release`
    /// intact (matching `validity_scopes`'s subchart isolation boundary).
    WidenInstanceValues,
    /// Fall back to widening the full call argument via [`super::operations::opaque_call`].
    WidenArgument,
}

impl State {
    pub(super) fn with_heap(argument: Value, heap: Heap) -> Self {
        let frame = Frame::call(
            argument,
            heap.arena.call(),
            None,
            &super::validity::Heads::default(),
            None,
            Vec::new(),
            &heap.arena,
        );
        let namespace = super::namespace::Namespace::unknown(&heap.arena);
        Self {
            heap,
            frames: vec![frame],
            active: super::path::Path::default(),
            validity: super::validity::Heads::default(),
            output: super::TextBuffer::default(),
            output_widened: false,
            observation_count: super::output::BranchCounts::default(),
            invocation_count: super::output::BranchCounts::default(),
            sites: super::history::History::default(),
            text_sites: super::history::History::default(),
            reads: super::read_set::ReadSet::default(),
            consumptions: super::history::History::default(),
            calls: Vec::new(),
            program: 0,
            namespace,
            invocations: super::history::History::default(),
            invocation_records_complete: true,
            loops: Vec::new(),
        }
    }

    pub(super) fn mark_invocation_incomplete(&mut self) {
        self.invocation_records_complete = false;
    }

    pub(super) fn join_local_values(
        &mut self,
        decision: Rc<FrozenTest>,
        yes: &Value,
        no: &Value,
    ) -> Value {
        let mut widened = std::collections::BTreeSet::new();
        let value = join_frame_value(decision, yes, no, &self.heap, &self.heap, &mut widened);
        let condition = self.path_predicate();
        for path in widened {
            let validity = self.validity_reading_path(&condition, &path);
            self.reads.insert(super::RuntimeRead {
                path,
                condition: condition.clone(),
                validity,
                coverage: super::ReadCoverage::UnknownRegion,
            });
        }
        value
    }

    pub(super) fn continuation_key(&self) -> ContinuationKey {
        ContinuationKey {
            arena: Rc::as_ptr(&self.heap.arena),
            program: self.program,
            frame: self.frames.last().map(|frame| frame.continuation),
            calls: self.calls.clone(),
            namespace: self.namespace.id(),
            loops: self.loops.clone(),
        }
    }

    pub(super) fn bind(&mut self, name: String, value: Value) {
        let parent = self
            .frames
            .iter()
            .rev()
            .nth(1)
            .map(|frame| frame.continuation);
        let validity = &self.validity;
        if let Some(frame) = self.frames.last_mut() {
            let frame = Rc::make_mut(frame);
            if validity.is_empty() {
                frame.binding_validity.remove(&name);
            } else {
                frame
                    .binding_validity
                    .insert(name.clone(), validity.clone());
            }
            if frame.bindings.insert(name, value).is_none() {
                frame.continuation = self.heap.arena.frame_layout(FrameLayout {
                    parent,
                    boundary: frame.boundary,
                    names: frame.bindings.keys().cloned().collect(),
                    has_dot: frame.dot.is_some(),
                });
            }
        }
    }

    pub(super) fn assign(&mut self, name: &str, value: Value) -> bool {
        let validity = &self.validity;
        for frame in self.frames.iter_mut().rev() {
            if frame.bindings.contains_key(name) {
                let frame = Rc::make_mut(frame);
                if let Some(binding) = frame.bindings.get_mut(name) {
                    *binding = value;
                    if validity.is_empty() {
                        frame.binding_validity.remove(name);
                    } else {
                        frame
                            .binding_validity
                            .insert(name.to_owned(), validity.clone());
                    }
                    return true;
                }
            }
            if matches!(frame.boundary, FrameBoundary::Call(_)) {
                break;
            }
        }
        false
    }

    pub(super) fn read_local(&self, name: &str) -> Option<&Value> {
        for frame in self.frames.iter().rev() {
            if let Some(value) = frame.bindings.get(name) {
                return Some(value);
            }
            if matches!(frame.boundary, FrameBoundary::Call(_)) {
                break;
            }
        }
        None
    }

    /// Returns the analysis validity active when local `name` was last bound or assigned
    /// (`None` means unbound).
    pub(super) fn read_local_validity(&self, name: &str) -> Option<super::validity::Heads> {
        for frame in self.frames.iter().rev() {
            if frame.bindings.contains_key(name) {
                return Some(
                    frame
                        .binding_validity
                        .get(name)
                        .cloned()
                        .unwrap_or_default(),
                );
            }
            if matches!(frame.boundary, FrameBoundary::Call(_)) {
                break;
            }
        }
        None
    }

    pub(super) fn read_root(&self) -> Option<&Value> {
        self.read_local("$")
    }

    /// The context the running file was rendered with.
    pub(super) fn executing_root(&self) -> Option<&Value> {
        self.frames.first()?.bindings.get("$")
    }

    pub(super) fn dot(&self) -> Option<&Value> {
        for frame in self.frames.iter().rev() {
            if let Some(dot) = &frame.dot {
                return Some(dot);
            }
            if matches!(frame.boundary, FrameBoundary::Call(_)) {
                break;
            }
        }
        None
    }

    /// Returns the analysis validity active when the innermost `.` was bound
    /// (`None` means no active `.`).
    pub(super) fn dot_validity(&self) -> Option<super::validity::Heads> {
        for frame in self.frames.iter().rev() {
            if frame.dot.is_some() {
                return Some(frame.dot_validity.clone().unwrap_or_default());
            }
            if matches!(frame.boundary, FrameBoundary::Call(_)) {
                break;
            }
        }
        None
    }

    pub(super) fn enter_scope(&mut self, dot: Option<Value>) {
        let continuation = self.heap.arena.frame_layout(FrameLayout {
            parent: self.frames.last().map(|frame| frame.continuation),
            boundary: FrameBoundary::Lexical,
            names: Vec::new(),
            has_dot: dot.is_some(),
        });
        let dot_validity =
            (dot.is_some() && !self.validity.is_empty()).then(|| self.validity.clone());
        self.frames.push(Rc::new(Frame {
            continuation,
            bindings: BTreeMap::new(),
            binding_validity: BTreeMap::new(),
            dot,
            dot_validity,
            target_validity: None,
            members: self.named_members().to_vec(),
            assumed: None,
            boundary: FrameBoundary::Lexical,
        }));
    }

    /// The inputs whose member at hand has the name `input.*`. A loop over one of them runs
    /// through its other members too, so its own member stays without a name.
    pub(super) fn named_members(&self) -> &[helm_schema_core::ValuesPath] {
        self.frames.last().map_or(&[], |frame| &frame.members)
    }

    pub(super) fn name_member_of(&mut self, collection: &helm_schema_core::ValuesPath) {
        if let Some(frame) = self.frames.last_mut() {
            Rc::make_mut(frame).members.push(collection.clone());
        }
    }

    pub(super) fn leave_scope(&mut self) -> bool {
        if self
            .frames
            .last()
            .is_some_and(|frame| frame.boundary == FrameBoundary::Lexical)
        {
            self.frames.pop();
            true
        } else {
            false
        }
    }

    pub(super) fn selected_target_validity(
        &self,
        operand: Option<&super::Operand>,
    ) -> Option<super::validity::Heads> {
        let caller = self
            .frames
            .iter()
            .rev()
            .find(|frame| matches!(frame.boundary, FrameBoundary::Call(_)))
            .and_then(|frame| frame.target_validity.as_ref());
        let name = operand.and_then(|operand| {
            if operand.form == super::ArgumentForm::DirectLiteral {
                None
            } else {
                Some(operand.local_validity.as_ref().unwrap_or(&self.validity))
            }
        });
        join_optional_validity(&self.heap.arena, caller, name).filter(|heads| !heads.is_empty())
    }

    pub(super) fn enter_call(
        &mut self,
        argument: &Value,
        target_validity: Option<super::validity::Heads>,
    ) {
        let argument = self.evaluated_member_entry(argument);
        self.frames.push(Frame::call(
            argument,
            self.heap.arena.call(),
            self.frames.last().map(|frame| frame.continuation),
            &self.validity,
            target_validity,
            self.named_members().to_vec(),
            &self.heap.arena,
        ));
    }

    /// Assumes `call` within the call just entered.
    pub(super) fn assume_call(&mut self, call: super::string_contents::AssumedCall) {
        if let Some(frame) = self.frames.last_mut() {
            Rc::make_mut(frame).assumed = Some(Rc::new(call));
        }
    }

    /// What calls of `program` are assumed to print here.
    pub(super) fn assumed_call(
        &self,
        program: crate::analysis_db::ParsedProgramId,
    ) -> Option<Rc<super::string_contents::AssumedCall>> {
        self.frames
            .iter()
            .rev()
            .filter_map(|frame| frame.assumed.as_ref())
            .find(|assumed| assumed.program == program)
            .cloned()
    }

    pub(super) fn enter_file_call(
        &mut self,
        argument: &Value,
        occurrence: &super::session::FileOccurrence,
    ) {
        let argument = self.evaluated_member_entry(argument);
        self.frames.push(Frame::call(
            argument,
            occurrence.call,
            self.frames.last().map(|frame| frame.continuation),
            &self.validity,
            None,
            self.named_members().to_vec(),
            &self.heap.arena,
        ));
    }

    pub(super) fn leave_call(&mut self) -> bool {
        let Some(boundary) = self
            .frames
            .iter()
            .rposition(|frame| matches!(frame.boundary, FrameBoundary::Call(_)))
        else {
            return false;
        };
        if boundary == 0 {
            return false;
        }
        self.frames.truncate(boundary);
        true
    }

    pub(super) fn loop_id(&self, ordinal: u64) -> Option<LoopId> {
        self.frames
            .iter()
            .rev()
            .find_map(|frame| match frame.boundary {
                FrameBoundary::Call(call) => Some(LoopId { call, ordinal }),
                FrameBoundary::Lexical => None,
            })
    }

    /// Enclosing `range` bodies (excluding `range ... else` frames) for binders and loop keys.
    pub(super) fn body_loops(&self) -> Vec<LoopId> {
        self.loops
            .iter()
            .filter(|frame| !frame.in_else)
            .map(|frame| frame.id)
            .collect()
    }

    /// Whether execution is dynamically inside at least one `range` body (matching Go's
    /// `text/template/parse` `rangeDepth > 0` check for `break`/`continue`).
    pub(super) fn in_loop_body(&self) -> bool {
        self.loops.iter().any(|frame| !frame.in_else)
    }

    /// Loop frame targeted by `{{ break }}`: the innermost `range` (body or `else`), provided
    /// execution is dynamically inside at least one enclosing `range` body.
    pub(super) fn break_target(&self) -> Option<LoopId> {
        self.in_loop_body()
            .then(|| self.loops.last().map(|frame| frame.id))
            .flatten()
    }

    /// Loop frame targeted by `{{ continue }}`: the innermost enclosing `range` body.
    pub(super) fn continue_target(&self) -> Option<LoopId> {
        self.loops
            .iter()
            .rev()
            .find(|frame| !frame.in_else)
            .map(|frame| frame.id)
    }

    /// The chart defaults that only read as `tpl` programs in the current template namespace.
    pub(super) fn read_only_defaults(
        &self,
    ) -> Option<Rc<super::read_only_defaults::ReadOnlyDefaults>> {
        self.heap
            .arena
            .default_programs
            .get()?
            .read_only(&self.namespace)
    }

    /// The condition under which `program` only reads, or `None` when it always does here.
    fn opaque_tpl_read_only(
        &self,
        program: &super::FrozenValue,
    ) -> Option<helm_schema_core::Predicate> {
        let mut remaining = 16_384;
        let read_only = super::text_actions::read_only_program(
            program,
            self.read_only_defaults(),
            &self.heap.arena.input_objects.borrow(),
            &self.heap.arena.predicate_memo,
            &mut remaining,
        );
        if remaining == 0 {
            let _bound =
                tracing::debug_span!(target: "helm_schema_ir::counters", "action_free_bound")
                    .entered();
        }
        (read_only != helm_schema_core::Predicate::True
            && !self.path_implies_action_free(&read_only))
        .then_some(read_only)
    }

    fn opaque_write_scope(
        &self,
        argument: &Value,
        scopes: &[helm_schema_core::ValuesPath],
    ) -> super::validity::OpaqueWriteScope {
        let owner_subchart = super::operations::instance_values_path(argument, self)
            .filter(|path| path.segments().next().is_some());
        let exec_subchart = super::operations::executing_values_path(self)
            .filter(|path| path.segments().next().is_some());
        let in_subchart = owner_subchart.is_some() || exec_subchart.is_some();
        let subchart_own_scope_only = owner_subchart
            .as_ref()
            .is_some_and(|owner| scopes == std::slice::from_ref(owner));
        let reaches_shared_global = owner_subchart.is_some()
            || exec_subchart.as_ref().is_some_and(|owner| {
                let mut subchart_global = owner.clone();
                subchart_global.push("global");
                scopes.iter().any(|scope| {
                    scope == owner
                        || owner.is_descendant_of(scope)
                        || scope == &subchart_global
                        || scope.is_descendant_of(&subchart_global)
                })
            });
        super::validity::OpaqueWriteScope {
            in_subchart,
            subchart_own_scope_only,
            reaches_shared_global,
        }
    }

    fn record_shared_global_atom(
        &mut self,
        reach: &helm_schema_core::Predicate,
        exact_reach: bool,
        reaches_shared_global: bool,
    ) {
        if reaches_shared_global {
            self.validity = self.heap.arena.append_validity_scopes(
                &self.validity,
                &[super::validity::shared_nested_global_scope()],
                super::validity::Atom {
                    reach: reach.clone(),
                    exact_reach,
                    ok: None,
                },
            );
        }
    }

    /// Records an unknown `tpl` call (ADR 0072 §2, §5): leaves the heap untouched and appends
    /// `reach ⇒ ok` to the validity chains of the scopes `argument` may write, or directs the
    /// caller to widen only the subchart's own `.Values` subtree or `argument`'s full reach.
    pub(super) fn write_opaque_tpl(
        &mut self,
        program: &super::FrozenValue,
        argument: &Value,
        db: &crate::analysis_db::IrAnalysisDb,
    ) -> OpaqueTplWrite {
        let Some(action_free) = self.opaque_tpl_read_only(program) else {
            return OpaqueTplWrite::Retained;
        };
        let ok = (action_free != helm_schema_core::Predicate::False
            && !action_free.contains_approximation())
        .then_some(action_free);
        // The exported links give a necessary condition of reaching the call.
        // Keep the write-free predicate for lowering, where it can be encodable on its own.
        let reach = self
            .heap
            .arena
            .predicate_memo
            .normalize(self.active.exported_predicate());
        if reach == helm_schema_core::Predicate::False {
            return OpaqueTplWrite::Retained;
        }
        let scopes = match super::operations::tpl_write_effect(argument, self) {
            super::operations::TplWriteEffect::ReadOnly => return OpaqueTplWrite::Retained,
            super::operations::TplWriteEffect::BoundedNonInstance => {
                if ok.is_none() {
                    return OpaqueTplWrite::WidenArgument;
                }
                super::operations::validity_scopes(argument, self)
            }
            super::operations::TplWriteEffect::Scoped(scopes) => scopes,
        };
        let write_scope = self.opaque_write_scope(argument, &scopes);
        let mut record_scopes = scopes;
        if write_scope.reaches_shared_global {
            record_scopes.push(super::validity::shared_nested_global_scope());
        }
        let exact_reach = self.active.exported_coverage_exact();
        if self
            .heap
            .arena
            .validity_covers_atom(&self.validity, &record_scopes, &reach, ok.as_ref())
        {
            return OpaqueTplWrite::Retained;
        }
        if ok.is_none() {
            if super::operations::tpl_context_already_widened(argument, self) {
                self.record_shared_global_atom(
                    &reach,
                    exact_reach,
                    write_scope.reaches_shared_global,
                );
                return if write_scope.subchart_own_scope_only {
                    OpaqueTplWrite::Retained
                } else {
                    OpaqueTplWrite::WidenArgument
                };
            }
            let enabled_implies_reach = (!write_scope.in_subchart || exact_reach)
                && self
                    .heap
                    .arena
                    .instance_enabled
                    .borrow()
                    .as_ref()
                    .is_some_and(|enabled| {
                        super::validity::predicate_implies(
                            enabled,
                            &reach,
                            &self.heap.arena.predicate_memo,
                        )
                    });
            if reach == helm_schema_core::Predicate::True || enabled_implies_reach {
                self.record_shared_global_atom(
                    &reach,
                    exact_reach,
                    write_scope.reaches_shared_global,
                );
                return OpaqueTplWrite::WidenArgument;
            }
        }
        let atom = super::validity::Atom {
            reach,
            exact_reach,
            ok,
        };
        match self.heap.arena.append_validity_if_satisfiable(
            &self.validity,
            &record_scopes,
            atom,
            write_scope,
            db.chart_defaults().map(std::sync::Arc::as_ref),
        ) {
            super::validity::AppendValidity::Appended(next) => {
                self.validity = next;
                OpaqueTplWrite::Retained
            }
            super::validity::AppendValidity::WidenValues(next) => {
                self.validity = next;
                OpaqueTplWrite::WidenInstanceValues
            }
            super::validity::AppendValidity::Unsatisfiable(next) => {
                self.validity = next;
                OpaqueTplWrite::WidenArgument
            }
        }
    }

    fn path_implies_action_free(&self, action_free: &helm_schema_core::Predicate) -> bool {
        if action_free.node_work(512).is_none() {
            return false;
        }
        let targets = action_free.value_paths();
        if targets.is_empty() {
            return false;
        }
        let mut context = self
            .active
            .links()
            .into_iter()
            .rev()
            .filter(|link| link.kind().is_exported())
            .map(|link| link.edge().test.possible_predicate(link.edge().taken))
            .filter(|predicate| {
                predicate.node_work(512).is_some()
                    && predicate.value_paths().iter().any(|path| {
                        targets.iter().any(|target| {
                            path == target
                                || path.is_descendant_of(target)
                                || target.is_descendant_of(path)
                        })
                    })
            })
            .take(16)
            .collect::<Vec<_>>();
        if context.is_empty() {
            return false;
        }
        context.push(action_free.negated());
        let counterexample = helm_schema_core::Predicate::all(context);
        counterexample.node_work(512).is_some()
            && !self.heap.arena.predicate_memo.may_be_true(counterexample)
    }

    /// The continuation that took one outcome of a template branch.
    pub(super) fn fork(&self, test: Rc<FrozenTest>, taken: bool) -> Self {
        self.fork_as(test, taken, super::path::LinkKind::Branch)
    }

    /// The outcome of a dependency test fixed from the coalesced document before rendering.
    pub(super) fn fork_activation(&self, test: Rc<FrozenTest>, taken: bool) -> Self {
        self.fork_as(test, taken, super::path::LinkKind::Activation)
    }

    /// The continuation that passed a check whose other outcome aborts the render.
    pub(super) fn survive(&self, test: Rc<FrozenTest>, taken: bool) -> Self {
        self.fork_as(test, taken, super::path::LinkKind::Survival)
    }

    #[tracing::instrument(skip_all, name = "fork")]
    fn fork_as(&self, test: Rc<FrozenTest>, taken: bool, kind: super::path::LinkKind) -> Self {
        let mut active = self.active.clone();
        let forced = test.constant_outcome() == Some(taken);
        if !forced {
            active.push_with_validity(DecisionEdge { test, taken }, kind, self.validity.clone());
        }
        let mut output = self.output.clone();
        output.set_ambient(&active, &self.heap.arena);
        let output_widened = if self.output_widened {
            let runtime = self.heap.arena.path_guard(&active);
            output.is_widened_under(&runtime, &self.heap.arena)
                || self
                    .observation_count
                    .overflow_under(&runtime, &self.heap.arena)
        } else {
            false
        };
        Self {
            heap: self.heap.fork(),
            frames: self.frames.clone(),
            active,
            validity: self.validity.clone(),
            output,
            output_widened,
            observation_count: self.observation_count.clone(),
            invocation_count: self.invocation_count.clone(),
            sites: self.sites.clone(),
            text_sites: self.text_sites.clone(),
            reads: self.reads.clone(),
            consumptions: self.consumptions.clone(),
            calls: self.calls.clone(),
            program: self.program,
            namespace: Rc::clone(&self.namespace),
            invocations: self.invocations.clone(),
            invocation_records_complete: self.invocation_records_complete,
            loops: self.loops.clone(),
        }
    }
}

impl Frame {
    pub(super) fn call(
        argument: Value,
        call: u64,
        parent: Option<u64>,
        validity: &super::validity::Heads,
        target_validity: Option<super::validity::Heads>,
        members: Vec<helm_schema_core::ValuesPath>,
        arena: &super::Arena,
    ) -> Rc<Self> {
        let boundary = FrameBoundary::Call(call);
        let continuation = arena.frame_layout(FrameLayout {
            parent,
            boundary,
            names: vec!["$".to_owned()],
            has_dot: true,
        });
        let binding_validity = if validity.is_empty() {
            BTreeMap::new()
        } else {
            BTreeMap::from([("$".to_owned(), validity.clone())])
        };
        let dot_validity = (!validity.is_empty()).then(|| validity.clone());
        Rc::new(Self {
            continuation,
            bindings: BTreeMap::from([("$".to_owned(), argument.clone())]),
            binding_validity,
            dot: Some(argument),
            dot_validity,
            target_validity,
            members,
            assumed: None,
            boundary,
        })
    }
}

impl super::Arena {
    pub(super) fn program(&self) -> u64 {
        let program = self.next_program.get();
        self.next_program.set(program + 1);
        program
    }

    pub(super) fn call(&self) -> u64 {
        let call = self.next_call.get();
        self.next_call.set(call + 1);
        call
    }
}

impl State {
    #[tracing::instrument(skip_all)]
    pub(super) fn join_branches(
        plan: &ContinuationJoin,
        left: &Self,
        right: &Self,
    ) -> Option<Self> {
        let (yes, no) = if plan.taken {
            (left, right)
        } else {
            (right, left)
        };
        Self::join_guarded(&plan.decision, plan.active.clone(), yes, no)
    }

    fn join_guarded(
        decision: &Rc<FrozenTest>,
        active: super::path::Path,
        yes: &Self,
        no: &Self,
    ) -> Option<Self> {
        let State {
            heap: yes_heap,
            frames: yes_frames,
            active: _,
            validity: _,
            reads: _,
            consumptions: _,
            calls: yes_calls,
            program: yes_program,
            namespace: yes_namespace,
            loops: yes_loops,
            output: _,
            output_widened: _,
            observation_count: _,
            invocation_count: _,
            sites: _,
            text_sites: _,
            invocations: _,
            invocation_records_complete: _,
        } = yes;
        let State {
            heap: no_heap,
            frames: no_frames,
            active: _,
            validity: _,
            reads: _,
            consumptions: _,
            calls: no_calls,
            program: no_program,
            namespace: no_namespace,
            loops: no_loops,
            output: _,
            output_widened: _,
            observation_count: _,
            invocation_count: _,
            sites: _,
            text_sites: _,
            invocations: _,
            invocation_records_complete: _,
        } = no;
        if !Rc::ptr_eq(&yes_heap.arena, &no_heap.arena)
            || yes_program != no_program
            || yes_namespace.id() != no_namespace.id()
            || yes_calls != no_calls
            || yes_loops != no_loops
            || yes_frames.len() != no_frames.len()
        {
            return None;
        }

        if yes_frames.last().map(|frame| frame.continuation)
            != no_frames.last().map(|frame| frame.continuation)
        {
            return None;
        }
        let (yes_prepared, no_prepared) = prepare_merged_input_baselines(yes, no);
        let yes_heap = yes_prepared.as_ref().map_or(&yes.heap, |state| &state.heap);
        let no_heap = no_prepared.as_ref().map_or(&no.heap, |state| &state.heap);
        let mut heap = yes_heap.clone();
        if let Err(err) = heap.join(decision, yes_heap, no_heap) {
            tracing::trace!(?err, "decline incompatible branch heap join");
            return None;
        }
        let mut widened_inputs = std::collections::BTreeSet::new();
        let frames = join_frames(
            decision,
            &yes.frames,
            &no.frames,
            &yes.heap,
            &no.heap,
            &mut widened_inputs,
        )?;
        let validity = yes.heap.arena.join_validity(&yes.validity, &no.validity);
        let mut joined = Self {
            heap,
            frames,
            active,
            validity,
            output: super::TextBuffer::default(),
            output_widened: false,
            observation_count: super::output::BranchCounts::default(),
            invocation_count: super::output::BranchCounts::default(),
            sites: super::history::History::default(),
            text_sites: super::history::History::default(),
            reads: yes.reads.union(&no.reads),
            consumptions: yes.consumptions.union_by_hashed(
                &no.consumptions,
                PartialEq::eq,
                Consumption::history_fingerprint,
            ),
            calls: yes.calls.clone(),
            program: yes.program,
            namespace: Rc::clone(&yes.namespace),
            invocations: super::history::History::default(),
            invocation_records_complete: true,
            loops: yes.loops.clone(),
        };
        joined.observe_join_coverage(widened_inputs);
        joined.merge_observations(decision, yes, no);
        Some(joined)
    }
    fn observe_join_coverage(
        &mut self,
        widened_inputs: std::collections::BTreeSet<helm_schema_core::ValuesPath>,
    ) {
        let condition = self.path_predicate();
        for path in widened_inputs {
            let validity = self.validity_reading_path(&condition, &path);
            self.reads.insert(super::RuntimeRead {
                path,
                condition: condition.clone(),
                validity,
                coverage: super::ReadCoverage::UnknownRegion,
            });
        }
        self.reads
            .observe_heap(Rc::clone(&self.heap.version), condition);
    }
}

pub(super) const MAX_JOIN_LEAVES: usize = 128;

pub(super) fn value_join_fits(yes: &Value, no: &Value) -> bool {
    value_join_fits_with_budget(yes, no, &mut super::work::WorkBudget::new(usize::MAX))
}

pub(super) fn value_join_fits_with_budget(
    yes: &Value,
    no: &Value,
    budget: &mut super::work::WorkBudget,
) -> bool {
    if Rc::ptr_eq(&yes.node, &no.node) {
        return true;
    }
    let mut pending = vec![yes, no];
    let mut seen = ahash::AHashSet::new();
    let mut leaves = 0;
    while let Some(value) = pending.pop() {
        if !seen.insert(Rc::as_ptr(&value.node)) {
            continue;
        }
        if !budget.charge(4) {
            return false;
        }
        match value.node.as_ref() {
            super::ValueNode::Leaf(super::Leaf {
                datum: _,
                origin: _,
            }) => {
                leaves += 1;
                if leaves > MAX_JOIN_LEAVES {
                    return false;
                }
            }
            super::ValueNode::Select {
                decision: _,
                yes,
                no,
            } => {
                pending.push(yes);
                pending.push(no);
            }
        }
    }
    true
}
pub(super) fn join_frame_value(
    decision: Rc<FrozenTest>,
    yes: &Value,
    no: &Value,
    yes_heap: &Heap,
    no_heap: &Heap,
    widened: &mut std::collections::BTreeSet<helm_schema_core::ValuesPath>,
) -> Value {
    if Rc::ptr_eq(&yes.node, &no.node) {
        return yes.clone();
    }
    if value_join_fits(yes, no) {
        return Value::select(decision, yes.clone(), no.clone());
    }
    let mut inputs = yes_heap.freeze(yes).inputs();
    inputs.extend(no_heap.freeze(no).inputs());
    widened.extend(inputs.iter().cloned());
    tracing::debug!(reason = "value_fanout", "widen joined binding");
    super::heap::unknown_member([yes, no], inputs, lost!(flat FrameJoin))
}

fn join_frames(
    decision: &Rc<FrozenTest>,
    yes_frames: &[Rc<Frame>],
    no_frames: &[Rc<Frame>],
    yes_heap: &super::Heap,
    no_heap: &super::Heap,
    widened_inputs: &mut std::collections::BTreeSet<helm_schema_core::ValuesPath>,
) -> Option<Vec<Rc<Frame>>> {
    yes_frames
        .iter()
        .zip(no_frames)
        .map(|(yes, no)| {
            if Rc::ptr_eq(yes, no) {
                return Some(Rc::clone(yes));
            }
            let Frame {
                continuation,
                bindings: yes_bindings,
                binding_validity: yes_binding_validity,
                dot: yes_dot,
                dot_validity: yes_dot_validity,
                target_validity: yes_target_validity,
                members,
                assumed,
                boundary,
            } = yes.as_ref();
            let Frame {
                continuation: _,
                bindings: no_bindings,
                binding_validity: no_binding_validity,
                dot: no_dot,
                dot_validity: no_dot_validity,
                target_validity: no_target_validity,
                members: _,
                assumed: _,
                boundary: _,
            } = no.as_ref();
            let mut binding_validity = BTreeMap::new();
            let bindings = yes_bindings
                .iter()
                .filter_map(|(name, yes)| {
                    no_bindings.get(name).map(|no| {
                        if let Some(joined) = join_optional_validity(
                            &yes_heap.arena,
                            yes_binding_validity.get(name),
                            no_binding_validity.get(name),
                        ) {
                            binding_validity.insert(name.clone(), joined);
                        }
                        (
                            name.clone(),
                            join_frame_value(
                                Rc::clone(decision),
                                yes,
                                no,
                                yes_heap,
                                no_heap,
                                widened_inputs,
                            ),
                        )
                    })
                })
                .collect();
            let dot = match (yes_dot, no_dot) {
                (Some(yes), Some(no)) => Some(join_frame_value(
                    Rc::clone(decision),
                    yes,
                    no,
                    yes_heap,
                    no_heap,
                    widened_inputs,
                )),
                (None, None) => None,
                (Some(_), None) | (None, Some(_)) => return None,
            };
            let dot_validity = join_optional_validity(
                &yes_heap.arena,
                yes_dot_validity.as_ref(),
                no_dot_validity.as_ref(),
            );
            Some(Rc::new(Frame {
                continuation: *continuation,
                bindings,
                binding_validity,
                dot,
                dot_validity,
                target_validity: join_optional_validity(
                    &yes_heap.arena,
                    yes_target_validity.as_ref(),
                    no_target_validity.as_ref(),
                ),
                members: members.clone(),
                // Both arms run the same call.
                assumed: assumed.clone(),
                boundary: *boundary,
            }))
        })
        .collect::<Option<Vec<_>>>()
}

fn join_optional_validity(
    arena: &super::Arena,
    left: Option<&super::validity::Heads>,
    right: Option<&super::validity::Heads>,
) -> Option<super::validity::Heads> {
    match (left, right) {
        (None, None) => None,
        (Some(head), None) | (None, Some(head)) => Some(head.clone()),
        (Some(left), Some(right)) => Some(arena.join_validity(left, right)),
    }
}

/// Materializes one-sided input objects on the missing branch whenever that branch has an
/// ancestor with open merge layers, so `Heap::join` joins against the missing branch's own
/// derived layers rather than another branch's state.
fn prepare_merged_input_baselines(yes: &State, no: &State) -> (Option<State>, Option<State>) {
    if !yes.heap.arena.layered.get() {
        return (None, None);
    }
    let (only_in_yes, only_in_no) = super::heap_store::Store::one_sided_identities(
        &yes.heap.version.store,
        &no.heap.version.store,
    );
    if only_in_yes.is_empty() && only_in_no.is_empty() {
        return (None, None);
    }
    let materialize = |side: &State, missing: Vec<super::ObjectId>| -> Option<State> {
        let needed: Vec<(super::ObjectId, helm_schema_core::ValuesPath)> = {
            let paths = side.heap.arena.input_paths.borrow();
            let input_objects = side.heap.arena.input_objects.borrow();
            missing
                .into_iter()
                .filter_map(|id| {
                    let path = paths.get(&id)?;
                    super::layers::ancestor_has_merges_in(&side.heap.version, &input_objects, path)
                        .then(|| (id, path.clone()))
                })
                .collect()
        };
        if needed.is_empty() {
            return None;
        }
        let mut prepared = side.clone();
        let snapshot = Rc::clone(&side.heap.version);
        for (id, path) in needed {
            let remainder = prepared
                .derived_input_remainder_at(&snapshot, &path)
                .unwrap_or(super::Remainder::Input);
            let storage = super::ObjectVersion {
                revision: prepared.heap.arena.snapshot(),
                multiplicity: super::Multiplicity::Singleton,
                data: super::ObjectData::Map {
                    fields: Rc::default(),
                    remainder,
                },
                strings: None,
            };
            prepared.heap.install(id, storage);
        }
        Some(prepared)
    };
    (materialize(yes, only_in_no), materialize(no, only_in_yes))
}
