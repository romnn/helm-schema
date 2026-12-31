//! Names what the chart's default programs read, and which of them only read.
//!
//! An unknown `tpl` program may hold any of the default programs printed into it, beside text
//! nothing knows. No execution of the whole program then names the inputs such a default reads,
//! and an input nothing names is refused as undeclared. So each default runs on its own, once
//! per chart root it sees, and only the keys it reads below a chart's root are kept: what a read
//! demands, a map to hold the member it names included, holds only where the values still hold
//! that default.

use std::collections::BTreeSet;
use std::rc::Rc;

use ahash::{AHashMap, AHashSet};
use helm_schema_core::ValuesPath;

use crate::analysis_db::{ParsedProgram, ParsedProgramId, ParsedTemplateSource};

use super::eval::Executor;
use super::helpers::{HelperBranch, HelperTarget};
use super::namespace::NamespaceId;
use super::operations::map_leaves;
use super::read_only_defaults::{DefaultPrograms, ReadOnlyDefaults};
use super::read_set::ReadSet;
use super::{Field, FrozenValue, HeapVersion, ObjectData, ObjectId, ReadCoverage, State, Value};

/// One default program on one version of the maps it runs against.
#[derive(Clone, PartialEq, Eq, Hash)]
struct DefaultRun {
    program: ParsedProgramId,
    helpers: NamespaceId,
    root: Vec<(ObjectId, u64)>,
}

#[derive(Default)]
struct DefaultNames {
    paths: BTreeSet<(ReadCoverage, ValuesPath)>,
    /// The default programs that unknown programs inside this one may hold.
    nested: Vec<DefaultRun>,
}

struct DefaultCall {
    run: DefaultRun,
    source: Rc<ParsedTemplateSource>,
    argument: Value,
    heap: Rc<HeapVersion>,
    /// The state of the call that may hold the program.
    state: State,
}

/// What each default program read, by run.
#[derive(Default)]
pub(super) struct DefaultReads {
    named: AHashMap<DefaultRun, DefaultNames>,
    /// Where a default program is running: the ones its own unknown programs may hold.
    nested: Option<Vec<DefaultCall>>,
    /// The programs that one call's run did not show to only read. Later calls assume that they
    /// may write, since a chart can print one large default at a thousand places.
    may_write: AHashSet<(ParsedProgramId, NamespaceId)>,
}

impl DefaultReads {
    /// Whether a default program is running on its own.
    pub(super) fn is_running(&self) -> bool {
        self.nested.is_some()
    }
}

impl Executor<'_> {
    /// The chart defaults that only read when `program` prints them and the call that `state`
    /// has entered runs it. A default that the function catalogue cannot clear, such as a helper
    /// whose writing branch needs a key that a chart's root does not have, runs on the call's own
    /// maps, and what that run shows holds for this call alone.
    pub(super) fn defaults_only_reading(
        &self,
        program: &FrozenValue,
        argument: &Value,
        state: &State,
        executed: &[Rc<ParsedProgram>],
    ) -> Option<Rc<ReadOnlyDefaults>> {
        let defaults = state.heap.arena.default_programs.get()?;
        let known = defaults.read_only(&state.namespace);
        if self.default_reads.borrow().is_running() {
            return known;
        }
        let reading = own_programs(defaults, program, executed)
            .filter(|source| {
                !known
                    .as_ref()
                    .is_some_and(|known| known.admits(source.root.source()))
                    && self.only_reads_here(source, argument, state)
            })
            .map(|source| source.root.source().to_owned())
            .collect();
        defaults.read_only_with(&state.namespace, reading)
    }

    fn only_reads_here(
        &self,
        source: &Rc<ParsedTemplateSource>,
        argument: &Value,
        state: &State,
    ) -> bool {
        let program = (source.root.id(), state.namespace.helpers());
        if self.default_reads.borrow().may_write.contains(&program)
            || !super::read_only_defaults::closes_its_actions(source)
            || !super::write_footprint::is_safe_to_respell(&source.root)
        {
            return false;
        }
        let Some(mut probe) = state.detached() else {
            return false;
        };
        // How deep the call is decides nothing it does.
        probe.calls.clear();
        let elsewhere = super::operations::maps_assumed_elsewhere(argument, &mut state.clone());
        let text = probe.heap.freeze(&Value::string(source.root.source()));
        self.default_reads.borrow_mut().nested = Some(Vec::new());
        let only_reads = Self::tpl_program_branches(source, probe, &text)
            .into_iter()
            .all(|branch| {
                let HelperBranch {
                    mut state,
                    target,
                    tpl_source: _,
                } = branch;
                let call = target.call_key(&state, "tpl", None);
                state.calls.push(call);
                match target {
                    HelperTarget::Program(program) => {
                        self.only_reads_from(&program, state, elsewhere.clone())
                    }
                    HelperTarget::Verbatim | HelperTarget::Abort(_) | HelperTarget::Unknown => {
                        false
                    }
                }
            });
        let mut known = self.default_reads.borrow_mut();
        known.nested = None;
        if !only_reads {
            known.may_write.insert(program);
        }
        only_reads
    }

    /// The inputs that default programs under `program`'s own inputs read when the running call
    /// executes them against `argument`. `executed` holds the programs the call runs in full.
    pub(super) fn default_program_reads(
        &self,
        program: &FrozenValue,
        argument: &Value,
        state: &State,
        executed: &[Rc<ParsedProgram>],
    ) -> ReadSet {
        let mut reads = ReadSet::default();
        let Some(defaults) = state.heap.arena.default_programs.get() else {
            return reads;
        };
        // A context nothing knows may be the chart's own root.
        let known = !map_leaves(argument).is_empty();
        let Some(argument) = known.then_some(argument).or_else(|| state.executing_root()) else {
            return reads;
        };
        let (heap, root) = default_scope(argument, state);
        let mut pending: Vec<DefaultCall> = own_programs(defaults, program, executed)
            .map(|source| DefaultCall {
                run: DefaultRun {
                    program: source.root.id(),
                    helpers: state.namespace.helpers(),
                    root: root.clone(),
                },
                source,
                argument: argument.clone(),
                heap: Rc::clone(&heap),
                state: state.clone(),
            })
            .collect();
        if let Some(nested) = &mut self.default_reads.borrow_mut().nested {
            nested.append(&mut pending);
            return reads;
        }
        let mut runs: Vec<DefaultRun> = pending.iter().map(|pending| pending.run.clone()).collect();
        while let Some(next) = pending.pop() {
            pending.extend(self.run_default(next));
        }
        let known = self.default_reads.borrow();
        let mut seen = AHashSet::new();
        let mut paths = BTreeSet::new();
        while let Some(run) = runs.pop() {
            if let Some(named) = known.named.get(&run)
                && seen.insert(run)
            {
                paths.extend(named.paths.iter().cloned());
                runs.extend(named.nested.iter().cloned());
            }
        }
        let condition = state.path_predicate();
        for coverage in [
            ReadCoverage::ExactPath,
            ReadCoverage::UnknownRegion,
            ReadCoverage::OpaqueValuesRoot,
        ] {
            let covered = paths
                .iter()
                .filter(|(kind, _)| *kind == coverage)
                .map(|(_, path)| path.clone())
                .collect();
            reads.insert_batch(covered, coverage, &condition, None);
        }
        reads
    }

    /// Runs one default program unless its reads are known, and returns the ones its own
    /// unknown programs may hold.
    fn run_default(&self, pending: DefaultCall) -> Vec<DefaultCall> {
        let DefaultCall {
            run,
            source,
            argument,
            heap,
            state,
        } = pending;
        if self.default_reads.borrow().named.contains_key(&run) {
            return Vec::new();
        }
        let Some(mut probe) = state.detached() else {
            return Vec::new();
        };
        // The names do not depend on how deep the call was.
        probe.calls.clear();
        probe.heap.version = heap;
        probe.frames.clear();
        probe.enter_call(&argument, None);
        self.default_reads.borrow_mut().nested = Some(Vec::new());
        let text = probe.heap.freeze(&Value::string(source.root.source()));
        let mut paths = BTreeSet::new();
        for branch in Self::tpl_program_branches(&source, probe, &text) {
            let HelperBranch {
                mut state,
                target,
                tpl_source: _,
            } = branch;
            let call = target.call_key(&state, "tpl", None);
            state.calls.push(call);
            if let HelperTarget::Program(program) = target {
                for exit in self.execute_memoized_tpl(&program, state, &argument) {
                    let charts = exit.state.heap.arena.instance_objects.borrow();
                    paths.extend(exit.state.reads.iter_recorded().map(|read| {
                        let coverage = match read.coverage {
                            ReadCoverage::UnknownRegion | ReadCoverage::OpaqueValuesRoot => {
                                read.coverage
                            }
                            ReadCoverage::ExactPath
                            | ReadCoverage::DefaultFallback
                            | ReadCoverage::RootMergeFallback
                            | ReadCoverage::SerializedInfluence
                            | ReadCoverage::MemberHost { allows_nil: _ }
                            | ReadCoverage::MapArgument { allows_nil: _ } => {
                                ReadCoverage::ExactPath
                            }
                        };
                        (coverage, root_key(&read.path, charts.values()))
                    }));
                }
            }
        }
        let mut known = self.default_reads.borrow_mut();
        let nested = known.nested.take().unwrap_or_default();
        known.named.insert(
            run,
            DefaultNames {
                paths,
                nested: nested.iter().map(|pending| pending.run.clone()).collect(),
            },
        );
        nested
    }
}

/// The default programs under `program`'s own inputs, without those that another branch of the
/// call runs as the program they make.
fn own_programs(
    defaults: &DefaultPrograms,
    program: &FrozenValue,
    executed: &[Rc<ParsedProgram>],
) -> impl Iterator<Item = Rc<ParsedTemplateSource>> {
    defaults
        .under(&program.inputs())
        .into_iter()
        .filter(move |source| {
            !executed
                .iter()
                .any(|program| program.source().contains(source.root.source()))
        })
}

/// The key directly below its chart's root through which `path` reads. Only a root refuses keys
/// that nothing names, and naming a deeper one would state that every value above it is a map.
fn root_key<'a>(path: &ValuesPath, roots: impl Iterator<Item = &'a ValuesPath>) -> ValuesPath {
    let below_root = roots
        .filter(|root| path.is_descendant_of(root))
        .map(|root| root.segments().len() + 1)
        .max();
    let mut key = path.clone();
    while below_root.is_some_and(|length| key.segments().len() > length)
        && let Some(parent) = key.parent()
    {
        key = parent;
    }
    key
}

/// The heap a default program runs against, and the maps it can name there.
///
/// Before the default text runs, the unknown text around it may have written any value. On a
/// chart's own root the first heap therefore decides no branch too early, and one run answers
/// for every later version. Any other map exists only in the heap of its call.
fn default_scope(argument: &Value, state: &State) -> (Rc<HeapVersion>, Vec<(ObjectId, u64)>) {
    let roots = map_leaves(argument);
    let charts = state.heap.arena.instance_objects.borrow();
    let heap = state
        .heap
        .arena
        .first_heap
        .get()
        .filter(|_| roots.iter().all(|root| charts.contains_key(root)))
        .unwrap_or(&state.heap.version);
    let mut maps = Vec::new();
    for root in roots {
        let Some(object) = heap.object(&root) else {
            continue;
        };
        maps.push((root, object.revision.ordinal));
        if let ObjectData::Map {
            fields,
            remainder: _,
        } = &object.data
            && let Some(Field::Present(values)) = fields.get("Values")
        {
            maps.extend(map_leaves(values).into_iter().filter_map(|values| {
                let object = heap.object(&values)?;
                Some((values, object.revision.ordinal))
            }));
        }
    }
    (Rc::clone(heap), maps)
}
