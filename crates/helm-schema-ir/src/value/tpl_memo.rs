//! Memoization of pure `tpl` executions across repeated calls (ADR 0069, ADR 0072 §11).
//!
//! Only deterministic, transitively read-only, untruncated executions that allocate nothing
//! escaping are cached.
//! Each cached summary is executed from an empty root path and re-guarded under each caller's
//! active path, analysis validity, and requirement scope on replay.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::rc::Rc;

use ahash::{AHashMap, AHashSet};
use helm_schema_core::Predicate;

use crate::analysis_db::{ParsedProgram, ParsedProgramId};

use super::eval::Executor;
use super::heap_store::Store;
use super::namespace::NamespaceId;
use super::{
    CallKey, Callee, Consumption, Datum, ExecutedInvocationRecord, ExecutedSite, ExecutedText,
    Exit, Field, Flow, HeapVersion, Leaf, Multiplicity, ObjectData, ObjectId, ObjectVersion,
    OutputNode, Remainder, RuntimeRead, State, TextBuffer, TextPart, Value, ValueNode,
};

const MAX_MEMO_ENTRIES: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct MemoKey {
    program: ParsedProgramId,
    namespace: NamespaceId,
    calls: Vec<CallKey>,
    /// Whether a loop of the program names its member depends on the loops around the call.
    members: Vec<helm_schema_core::ValuesPath>,
}

#[derive(Debug)]
struct CachedExit {
    flow: Flow,
    active: super::path::Path,
    validity: super::validity::Heads,
    output: TextBuffer,
    output_widened: bool,
    sites: Vec<ExecutedSite>,
    text_sites: Vec<ExecutedText>,
    reads: Vec<RuntimeRead>,
    consumptions: Vec<Consumption>,
    invocations: Vec<ExecutedInvocationRecord>,
    invocation_records_complete: bool,
}

#[derive(Debug)]
struct CachedSummary {
    argument: Value,
    entry_heap: Rc<HeapVersion>,
    /// Instance root whose `"Template"` field was never read during the summary run.
    root_template_ignored: Option<(ObjectId, ObjectId)>,
    /// Program ordinals owned by observations in this summary, remapped on same-file repeats.
    programs: Vec<u64>,
    exits: Vec<CachedExit>,
}

/// Per-analysis cache of pure `tpl` summaries (ADR 0072 §11).
#[derive(Debug, Default)]
pub(super) struct MemoTable {
    entries: AHashMap<MemoKey, Vec<CachedSummary>>,
    total_entries: usize,
    unmemoizable: AHashSet<ParsedProgramId>,
}

#[derive(Debug)]
struct ScopeFrame {
    watched: AHashSet<u64>,
    watched_read: bool,
    nondeterministic: bool,
    truncated: bool,
}

thread_local! {
    static ACTIVE_DEPTH: Cell<usize> = const { Cell::new(0) };
    static ACTIVE_SCOPES: RefCell<Vec<ScopeFrame>> = const { RefCell::new(Vec::new()) };
}

struct MemoScope {
    active: bool,
}

struct ScopeOutcome {
    watched_read: bool,
    nondeterministic: bool,
    truncated: bool,
}

impl MemoScope {
    fn enter(watched: AHashSet<u64>) -> Self {
        ACTIVE_SCOPES.with(|scopes| {
            scopes.borrow_mut().push(ScopeFrame {
                watched,
                watched_read: false,
                nondeterministic: false,
                truncated: false,
            });
        });
        ACTIVE_DEPTH.with(|depth| depth.set(depth.get() + 1));
        Self { active: true }
    }

    fn finish(mut self) -> ScopeOutcome {
        self.active = false;
        let frame = pop_scope();
        match frame {
            Some(frame) => ScopeOutcome {
                watched_read: frame.watched_read,
                nondeterministic: frame.nondeterministic,
                truncated: frame.truncated,
            },
            None => ScopeOutcome {
                watched_read: true,
                nondeterministic: true,
                truncated: true,
            },
        }
    }
}

impl Drop for MemoScope {
    fn drop(&mut self) {
        if self.active {
            let _ = pop_scope();
        }
    }
}

fn pop_scope() -> Option<ScopeFrame> {
    ACTIVE_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
    ACTIVE_SCOPES.with(|scopes| {
        let mut scopes = scopes.borrow_mut();
        let frame = scopes.pop()?;
        if let Some(parent) = scopes.last_mut() {
            parent.nondeterministic |= frame.nondeterministic;
            parent.truncated |= frame.truncated;
        }
        Some(frame)
    })
}

/// Records an object read when a memoization summary run is active on this thread.
pub(super) fn note_object_read(ordinal: u64) {
    if ACTIVE_DEPTH.with(Cell::get) == 0 {
        return;
    }
    ACTIVE_SCOPES.with(|scopes| {
        for frame in scopes.borrow_mut().iter_mut() {
            if frame.watched.contains(&ordinal) {
                frame.watched_read = true;
            }
        }
    });
}

/// Records whether an invoked callee is deterministic when a summary run is active.
pub(super) fn note_call(callee: &Callee) {
    if ACTIVE_DEPTH.with(Cell::get) == 0 {
        return;
    }
    if !callee.semantics().is_deterministic() {
        ACTIVE_SCOPES.with(|scopes| {
            for frame in scopes.borrow_mut().iter_mut() {
                frame.nondeterministic = true;
            }
        });
    }
}

/// Records exit-buffer truncation when a summary run is active.
pub(super) fn note_truncation() {
    if ACTIVE_DEPTH.with(Cell::get) == 0 {
        return;
    }
    ACTIVE_SCOPES.with(|scopes| {
        for frame in scopes.borrow_mut().iter_mut() {
            frame.truncated = true;
        }
    });
}

impl Executor<'_> {
    /// Executes a parsed `tpl` program with ADR 0072 §11 memoization when eligible.
    ///
    /// Deterministic, transitively read-only, untruncated executions are summarized from an empty
    /// root path and re-guarded under each caller's path and validity.
    /// Mutating, non-deterministic, or truncated programs execute directly against the caller.
    pub(super) fn execute_memoized_tpl(
        &self,
        program: &Rc<ParsedProgram>,
        state: State,
        argument: &Value,
    ) -> Vec<Exit> {
        let arena = Rc::clone(&state.heap.arena);
        if state.heap.version.store.has_unknown_write()
            || self.tpl_memo.borrow().unmemoizable.contains(&program.id())
            // Such a run names the inputs of the defaults inside it for its own caller only.
            || self.default_reads.borrow().is_running()
        {
            return self.execute_program_direct(program, state);
        }
        let key = MemoKey {
            program: program.id(),
            namespace: state.namespace.id(),
            calls: state.calls.clone(),
            members: state.named_members().to_vec(),
        };

        // Cache lookup
        let hit = {
            let memo = self.tpl_memo.borrow();
            memo.entries.get(&key).and_then(|candidates| {
                candidates.iter().find_map(|entry| {
                    (entry.argument == *argument
                        && heap_compatible(
                            &entry.entry_heap,
                            &state.heap.version,
                            argument,
                            entry.root_template_ignored.as_ref(),
                        ))
                    .then(|| replay_summary(entry, &state))
                })
            })
        };
        if let Some(exits) = hit {
            let _hit =
                tracing::debug_span!(target: "helm_schema_ir::counters", "default_tpl_memo_hit")
                    .entered();
            return exits;
        }

        // Clean-path summary execution
        let Some(summary_state) = state.detached() else {
            return self.execute_program_direct(program, state);
        };
        let entry_heap = Rc::clone(&state.heap.version);
        let root_template = root_template_watch(argument, &entry_heap, &arena);
        let scope = MemoScope::enter(
            root_template
                .iter()
                .map(|(_, template)| template.ordinal)
                .collect(),
        );
        let summary_exits = self.execute_program_direct(program, summary_state);
        let outcome = scope.finish();

        // Eligibility check: deterministic, untruncated, transitively read-only
        let read_only = !outcome.nondeterministic
            && !outcome.truncated
            && summary_exits
                .iter()
                .all(|exit| heap_is_readonly(&entry_heap, &exit.state.heap.version));
        if !read_only {
            self.tpl_memo.borrow_mut().unmemoizable.insert(program.id());
            return self.execute_program_direct(program, state);
        }

        let template_used = outcome.watched_read
            || root_template.as_ref().is_some_and(|(_, template)| {
                summary_exits
                    .iter()
                    .any(|exit| buffer_references_object(&exit.state.output, template))
            });
        let summary = build_summary(
            argument.clone(),
            entry_heap,
            (!template_used).then_some(root_template).flatten(),
            summary_exits,
        );
        let replayed = replay_summary(&summary, &state);
        let mut memo = self.tpl_memo.borrow_mut();
        if memo.total_entries < MAX_MEMO_ENTRIES {
            memo.entries.entry(key).or_default().push(summary);
            memo.total_entries += 1;
        }
        replayed
    }

    /// Whether `program`, run from `state`, leaves every map as it was on every exit, and runs no
    /// unknown program that may not. A run that looks into one of `elsewhere` shows nothing.
    pub(super) fn only_reads_from(
        &self,
        program: &Rc<ParsedProgram>,
        state: State,
        elsewhere: AHashSet<u64>,
    ) -> bool {
        let entry = Rc::clone(&state.heap.version);
        let scope = MemoScope::enter(elsewhere);
        let kept = !entry.store.has_unknown_write()
            && self
                .execute_program_direct(program, state)
                .iter()
                .all(|exit| {
                    exit.state.validity.is_empty()
                        && heap_is_readonly(&entry, &exit.state.heap.version)
                });
        let ScopeOutcome {
            watched_read,
            nondeterministic,
            truncated,
        } = scope.finish();
        kept && !watched_read && !nondeterministic && !truncated
    }

    fn execute_program_direct(&self, program: &Rc<ParsedProgram>, state: State) -> Vec<Exit> {
        self.parsed_body(program, state)
    }
}

impl State {
    /// This call on its own: the same heap, program scope and frame, with no path, output or
    /// facts of the caller, and independent of the caller's choice of program.
    pub(super) fn detached(&self) -> Option<Self> {
        let mut call_frame = self.frames.last().cloned()?;
        Rc::make_mut(&mut call_frame).target_validity = None;
        Some(Self {
            heap: self.heap.fork(),
            frames: vec![call_frame],
            active: super::path::Path::default(),
            validity: super::validity::Heads::default(),
            output: TextBuffer::default(),
            output_widened: false,
            observation_count: super::output::BranchCounts::default(),
            invocation_count: super::output::BranchCounts::default(),
            sites: super::history::History::default(),
            text_sites: super::history::History::default(),
            reads: super::read_set::ReadSet::default(),
            consumptions: super::history::History::default(),
            calls: self.calls.clone(),
            program: self.program,
            namespace: Rc::clone(&self.namespace),
            invocations: super::history::History::default(),
            invocation_records_complete: true,
            loops: Vec::new(),
        })
    }
}

fn build_summary(
    argument: Value,
    entry_heap: Rc<HeapVersion>,
    root_template_ignored: Option<(ObjectId, ObjectId)>,
    exits: Vec<Exit>,
) -> CachedSummary {
    let mut programs = BTreeSet::new();
    let cached_exits = exits
        .into_iter()
        .map(|exit| {
            let Exit { state, flow } = exit;
            let sites: Vec<ExecutedSite> = state.sites.iter().cloned().collect();
            let text_sites: Vec<ExecutedText> = state.text_sites.iter().cloned().collect();
            for site in &sites {
                programs.insert(site.program);
            }
            for site in &text_sites {
                programs.insert(site.program);
            }
            let reads: Vec<RuntimeRead> = state.reads.iter().cloned().collect();
            let consumptions: Vec<Consumption> = state.consumptions.iter().cloned().collect();
            let invocations: Vec<ExecutedInvocationRecord> =
                state.invocations.iter().cloned().collect();
            CachedExit {
                flow,
                active: state.active,
                validity: state.validity,
                output: state.output,
                output_widened: state.output_widened,
                sites,
                text_sites,
                reads,
                consumptions,
                invocations,
                invocation_records_complete: state.invocation_records_complete,
            }
        })
        .collect();
    CachedSummary {
        argument,
        entry_heap,
        root_template_ignored,
        programs: programs.into_iter().collect(),
        exits: cached_exits,
    }
}

struct ReplayCaller<'a> {
    caller: &'a State,
    program_map: AHashMap<u64, u64>,
    reach: Predicate,
    exact: bool,
    exported_guard: super::guard::RuntimeGuard,
    path_predicate: Predicate,
    fact_validity: Option<helm_schema_core::Validity>,
    text_validity: Option<helm_schema_core::Validity>,
    instance_validity: Option<helm_schema_core::Validity>,
}

impl<'a> ReplayCaller<'a> {
    fn new(summary: &CachedSummary, caller: &'a State) -> Self {
        let reach = caller.active.exported_predicate();
        let exact = caller.active.exported_coverage_exact();
        let exported_guard = caller.heap.arena.exported_path_guard(&caller.active);
        let path_predicate = caller.path_predicate();
        let fact_validity = caller.fact_validity();
        let instance_validity = if caller.validity.has_instance_scopes() {
            caller.instance_validity()
        } else {
            fact_validity.clone()
        };
        let text_validity = if caller.validity.has_instance_scopes() {
            if caller.active.is_empty() {
                instance_validity.clone()
            } else {
                caller.validity_reading(&path_predicate, BTreeSet::new)
            }
        } else {
            fact_validity.clone()
        };
        Self {
            caller,
            program_map: replay_programs(summary, caller),
            reach,
            exact,
            exported_guard,
            path_predicate,
            fact_validity,
            text_validity,
            instance_validity,
        }
    }

    fn remap(&self, program: u64) -> u64 {
        self.program_map.get(&program).copied().unwrap_or(program)
    }

    fn replay_sites(&self, cached: &CachedExit, state: &mut State) {
        for site in &cached.sites {
            let caller_site_validity = if self.caller.validity.has_instance_scopes() {
                self.caller
                    .validity_reading_frozen(&self.path_predicate, &site.value)
            } else {
                self.fact_validity.clone()
            };
            let mut cloned = site.clone();
            cloned.program = self.remap(cloned.program);
            cloned.coverage_exact &= self.exact;
            cloned.condition = cloned.condition.reguard(
                &self.caller.active,
                caller_site_validity,
                &self.reach,
                self.exact,
            );
            state.sites.push(cloned);
        }

        for site in &cached.text_sites {
            let mut cloned = site.clone();
            cloned.program = self.remap(cloned.program);
            cloned.coverage_exact &= self.exact;
            cloned.condition = cloned.condition.reguard(
                &self.caller.active,
                self.text_validity.clone(),
                &self.reach,
                self.exact,
            );
            state.text_sites.push(cloned);
        }

        for record in &cached.invocations {
            let mut cloned = record.clone();
            cloned.program = self.remap(cloned.program);
            cloned.condition = cloned.condition.reguard(
                &self.caller.active,
                self.instance_validity.clone(),
                &self.reach,
                self.exact,
            );
            state.invocations.push(cloned);
        }
    }

    fn replay_consumptions(&self, consumptions: &[Consumption], state: &mut State) {
        for consumption in consumptions {
            let caller_cons_validity = if self.caller.validity.has_instance_scopes() {
                self.caller.validity_reading(&self.path_predicate, || {
                    if consumption.path.segments().next().is_none()
                        && matches!(consumption.domain, super::ConsumptionDomain::KnownFailure)
                    {
                        BTreeSet::new()
                    } else {
                        BTreeSet::from([consumption.path.clone()])
                    }
                })
            } else {
                self.fact_validity.clone()
            };
            let caller_cons_validity =
                if matches!(consumption.domain, super::ConsumptionDomain::KnownFailure) {
                    let target = self.caller.selected_target_validity(None);
                    let target = target
                        .and_then(|heads| self.caller.heap.arena.validity_of(&heads, |_| true));
                    self.caller
                        .heap
                        .arena
                        .conjoined_validity([caller_cons_validity, target])
                } else {
                    caller_cons_validity
                };
            if let Some(reguarded) = consumption.reguard(
                &self.exported_guard,
                caller_cons_validity,
                &self.reach,
                self.exact,
                &self.caller.heap.arena,
            ) {
                state.consumptions.push(reguarded);
            }
        }
    }
}

fn replay_summary(summary: &CachedSummary, caller: &State) -> Vec<Exit> {
    let arena = &caller.heap.arena;
    let ctx = ReplayCaller::new(summary, caller);
    let mut replayed = Vec::with_capacity(summary.exits.len());
    for cached in &summary.exits {
        let mut state = caller.clone();
        for link in cached.active.links() {
            state.active.push(link.edge().clone(), link.kind());
        }
        if state.path_is_infeasible() {
            continue;
        }
        state.validity =
            arena.reguard_heads(&caller.validity, &cached.validity, &ctx.reach, ctx.exact);
        state.output = cached.output.remap_programs(&ctx.program_map);
        state.output_widened |= cached.output_widened;
        state.invocation_records_complete &= cached.invocation_records_complete;

        ctx.replay_sites(cached, &mut state);
        replay_reads(&cached.reads, caller, &mut state, &ctx.reach, ctx.exact);
        ctx.replay_consumptions(&cached.consumptions, &mut state);

        replayed.push(Exit {
            state,
            flow: cached.flow.clone(),
        });
    }
    replayed
}

fn replay_programs(summary: &CachedSummary, caller: &State) -> AHashMap<u64, u64> {
    let arena = &caller.heap.arena;
    // Remap summary observation program IDs only when the current file already holds any of them.
    let mut program_map = AHashMap::new();
    if !summary.programs.is_empty() {
        let collides = caller
            .sites
            .iter()
            .any(|site| summary.programs.contains(&site.program))
            || caller
                .text_sites
                .iter()
                .any(|site| summary.programs.contains(&site.program));
        if collides {
            for &program in &summary.programs {
                program_map.insert(program, arena.program());
            }
        }
    }

    program_map
}

fn replay_reads(
    reads: &[RuntimeRead],
    caller: &State,
    state: &mut State,
    caller_reach: &Predicate,
    caller_exact: bool,
) {
    if reads.is_empty() {
        return;
    }
    let arena = &caller.heap.arena;
    let caller_path = caller.path_predicate();
    let caller_validity = caller.fact_validity();
    let has_instance_scopes = caller.validity.has_instance_scopes();
    let use_mask_cache = has_instance_scopes && caller.validity.len() <= 128;
    let caller_instance = use_mask_cache
        .then(|| super::operations::executing_values_path(caller))
        .flatten();
    let mut cond_cache: ahash::AHashMap<usize, Predicate> = ahash::AHashMap::new();
    let mut cond_mask_cache: ahash::AHashMap<usize, u128> = ahash::AHashMap::new();
    let mut path_mask_cache: ahash::AHashMap<&helm_schema_core::ValuesPath, u128> =
        ahash::AHashMap::new();
    let mut mask_validity_cache: ahash::AHashMap<u128, Option<helm_schema_core::Validity>> =
        ahash::AHashMap::new();
    let mut summary_validity_cache: ahash::AHashMap<u64, Option<helm_schema_core::Validity>> =
        ahash::AHashMap::new();

    for read in reads {
        let condition = cond_cache
            .entry(read.condition.node_id())
            .or_insert_with(|| {
                if caller_path == Predicate::True {
                    arena.predicate_memo.normalize(read.condition.clone())
                } else if read.condition == Predicate::True {
                    arena.predicate_memo.normalize(caller_path.clone())
                } else {
                    arena.predicate_memo.normalize(Predicate::all(vec![
                        caller_path.clone(),
                        read.condition.clone(),
                    ]))
                }
            })
            .clone();
        if condition == Predicate::False {
            continue;
        }
        let caller_read_validity = if use_mask_cache {
            let cond_mask = *cond_mask_cache
                .entry(condition.node_id())
                .or_insert_with(|| {
                    let paths = condition.value_paths();
                    arena.validity_scope_mask_for_paths(
                        &caller.validity,
                        &paths,
                        caller_instance.as_ref(),
                    )
                });
            let path_mask = *path_mask_cache.entry(&read.path).or_insert_with(|| {
                super::Arena::validity_scope_mask_for_path(
                    &caller.validity,
                    &read.path,
                    caller_instance.as_ref(),
                )
            });
            mask_validity_cache
                .entry(cond_mask | path_mask)
                .or_insert_with(|| {
                    arena.validity_for_scope_mask(&caller.validity, cond_mask | path_mask)
                })
                .clone()
        } else if has_instance_scopes {
            caller.validity_reading(&condition, || BTreeSet::from([read.path.clone()]))
        } else {
            caller_validity.clone()
        };
        let summary_validity = read.validity.as_ref().and_then(|validity| {
            summary_validity_cache
                .entry(validity.key())
                .or_insert_with(|| arena.reguard_validity(validity, caller_reach, caller_exact))
                .clone()
        });
        let validity = arena.conjoined_validity([caller_read_validity, summary_validity]);
        state.reads.insert(RuntimeRead {
            coverage: read.coverage,
            path: read.path.clone(),
            condition,
            validity,
        });
    }
}

fn root_template_watch(
    argument: &Value,
    heap: &HeapVersion,
    arena: &super::Arena,
) -> Option<(ObjectId, ObjectId)> {
    let ValueNode::Leaf(Leaf {
        datum: Datum::Map {
            view: _,
            target: Some(root_id),
        },
        origin: _,
    }) = argument.node.as_ref()
    else {
        return None;
    };
    if !arena.instance_objects.borrow().contains_key(root_id) {
        return None;
    }
    let ObjectData::Map {
        fields,
        remainder: _,
    } = &heap.store.borrowed(root_id)?.data
    else {
        return None;
    };
    let Field::Present(template_value) = fields.get("Template")? else {
        return None;
    };
    let ValueNode::Leaf(Leaf {
        datum: Datum::Map {
            view: _,
            target: Some(template_id),
        },
        origin: _,
    }) = template_value.node.as_ref()
    else {
        return None;
    };
    Some((root_id.clone(), template_id.clone()))
}

fn is_unmodified_input_map(version: &ObjectVersion) -> bool {
    version.multiplicity == Multiplicity::Singleton
        && matches!(
            &version.data,
            ObjectData::Map {
                fields,
                remainder: Remainder::Input,
            } if fields.is_empty()
        )
}

fn heap_is_readonly(entry: &HeapVersion, exit: &HeapVersion) -> bool {
    if std::ptr::eq(entry, exit) {
        return true;
    }
    if !entry.store.shares_epoch(&exit.store) {
        return false;
    }
    for id in Store::differing(&entry.store, &exit.store) {
        match (entry.store.object(id), exit.store.object(id)) {
            (Some(before), Some(after)) => {
                if !Rc::ptr_eq(&before, &after)
                    && (before.data != after.data || before.multiplicity != after.multiplicity)
                {
                    return false;
                }
            }
            (Some(_), None) => return false,
            (None, Some(after)) => {
                if exit.input_paths.get(id).is_some() && !is_unmodified_input_map(&after) {
                    return false;
                }
            }
            (None, None) => {}
        }
    }
    true
}

fn heap_compatible(
    entry: &Rc<HeapVersion>,
    caller: &Rc<HeapVersion>,
    argument: &Value,
    root_template_ignored: Option<&(ObjectId, ObjectId)>,
) -> bool {
    if Rc::ptr_eq(entry, caller) {
        return true;
    }
    if !entry.arena.ptr_eq(&caller.arena) || !entry.store.shares_epoch(&caller.store) {
        return false;
    }
    for id in Store::differing(&entry.store, &caller.store) {
        let before = entry.store.object(id);
        let after = caller.store.object(id);
        if let (Some(before), Some(after)) = (&before, &after) {
            if Rc::ptr_eq(before, after) {
                continue;
            }
            if root_template_ignored.is_some_and(|(root_id, _)| root_id == id)
                && maps_equal_except_template(entry, caller, before, after)
            {
                continue;
            }
            if before.data == after.data && before.multiplicity == after.multiplicity {
                continue;
            }
            return false;
        }
        match (before, after) {
            (Some(before), None) => {
                if entry.input_paths.get(id).is_some() && !is_unmodified_input_map(&before) {
                    return false;
                }
                if root_template_ignored.is_some_and(|(_, template_id)| template_id == id) {
                    continue;
                }
                if value_directly_references(argument, id) {
                    return false;
                }
            }
            (None, Some(after)) => {
                if caller.input_paths.get(id).is_some() && !is_unmodified_input_map(&after) {
                    return false;
                }
            }
            (Some(_), Some(_)) | (None, None) => {}
        }
    }
    true
}

fn maps_equal_except_template(
    left_heap: &HeapVersion,
    right_heap: &HeapVersion,
    left: &ObjectVersion,
    right: &ObjectVersion,
) -> bool {
    if left.multiplicity != right.multiplicity {
        return false;
    }
    let (
        ObjectData::Map {
            fields: left_fields,
            remainder: left_remainder,
        },
        ObjectData::Map {
            fields: right_fields,
            remainder: right_remainder,
        },
    ) = (&left.data, &right.data)
    else {
        return false;
    };
    if left_remainder != right_remainder {
        return false;
    }
    let left_count = left_fields
        .keys()
        .filter(|key| key.as_str() != "Template")
        .count();
    let right_count = right_fields
        .keys()
        .filter(|key| key.as_str() != "Template")
        .count();
    if left_count != right_count {
        return false;
    }
    left_fields
        .iter()
        .filter(|(key, _)| key.as_str() != "Template")
        .all(|(key, field)| match right_fields.get(key) {
            Some(other) if other == field => true,
            Some(other) if key.as_str() == "Files" => {
                files_fields_equal(left_heap, right_heap, field, other)
            }
            Some(_) | None => false,
        })
}

fn files_fields_equal(
    left_heap: &HeapVersion,
    right_heap: &HeapVersion,
    left: &Field,
    right: &Field,
) -> bool {
    let (Field::Present(left), Field::Present(right)) = (left, right) else {
        return false;
    };
    let (
        ValueNode::Leaf(Leaf {
            datum:
                Datum::Map {
                    view: left_view,
                    target: Some(left_id),
                },
            origin: left_origin,
        }),
        ValueNode::Leaf(Leaf {
            datum:
                Datum::Map {
                    view: right_view,
                    target: Some(right_id),
                },
            origin: right_origin,
        }),
    ) = (left.node.as_ref(), right.node.as_ref())
    else {
        return false;
    };
    if left_view != right_view || left_origin != right_origin {
        return false;
    }
    match (
        left_heap.store.borrowed(left_id),
        right_heap.store.borrowed(right_id),
    ) {
        (Some(left), Some(right)) => {
            left.multiplicity == right.multiplicity && left.data == right.data
        }
        _ => false,
    }
}

fn value_directly_references(value: &Value, target: &ObjectId) -> bool {
    let mut pending = Vec::new();
    let mut objects = BTreeSet::new();
    let mut inputs = BTreeSet::new();
    pending.push(value.clone());
    while let Some(current) = pending.pop() {
        match current.node.as_ref() {
            ValueNode::Select {
                decision: _,
                yes,
                no,
            } => {
                pending.push(yes.clone());
                pending.push(no.clone());
            }
            ValueNode::Leaf(_) => {
                let _ = super::heap::value_references(
                    &current,
                    &mut pending,
                    &mut objects,
                    &mut inputs,
                );
                if objects.contains(target) {
                    return true;
                }
            }
        }
    }
    false
}

fn buffer_references_object(buffer: &TextBuffer, target: &ObjectId) -> bool {
    buffer.parts.iter().any(|node| {
        let OutputNode {
            occurrences: _,
            part,
        } = node;
        match part {
            TextPart::Bytes(_) | TextPart::Unknown(_) => false,
            TextPart::Frozen(frozen) => value_directly_references(&frozen.value, target),
            TextPart::Select {
                decision: _,
                yes,
                no,
            } => buffer_references_object(yes, target) || buffer_references_object(no, target),
            TextPart::Repeat(repeated) => repeated
                .bodies
                .iter()
                .chain(&repeated.breaks)
                .any(|body| buffer_references_object(body, target)),
        }
    })
}
